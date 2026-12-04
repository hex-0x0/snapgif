//! Dialog to preview a finished GIF, trim its start and end, or discard it.

use std::{
    cell::{Cell, RefCell},
    fs::File,
    io::{BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use adw::prelude::*;
use anyhow::{Context, Result, anyhow};
use futures_channel::oneshot;
use gettextrs::gettext;
use gtk::{
    gdk, gio,
    glib::{self, clone},
};
use imgref::{ImgRef, ImgVec};
use rgb::RGBA8;

use crate::{application::Application, format, i18n::gettext_f};

/// Preview frames are scaled down to at most this many pixels to bound memory.
const MAX_PREVIEW_PIXELS: usize = 360 * 240;
/// Browsers treat GIF delays below 2 centiseconds as 10, so do the same.
const MIN_DELAY_CS: u16 = 2;
const FALLBACK_DELAY_CS: u16 = 10;

type TickFn = Rc<RefCell<Option<Box<dyn Fn()>>>>;

pub enum ReviewOutcome {
    /// The GIF is kept, possibly trimmed, with this duration.
    Saved { duration: gst::ClockTime },
    /// The GIF was moved to the trash.
    Discarded,
}

struct PreviewFrame {
    texture: gdk::Texture,
    delay_cs: u16,
}

/// Frame data decoded on a worker thread; converted to textures on the main thread.
struct DecodedPreview {
    frames: Vec<(glib::Bytes, usize, usize, u16)>,
}

/// Shows the review dialog for the GIF at `file` and waits for the user's choice.
pub async fn review(parent: &impl IsA<gtk::Widget>, file: &gio::File) -> Result<ReviewOutcome> {
    let path = file.path().context("GIF has no path")?;

    let decoded = {
        let path = path.clone();
        gio::spawn_blocking(move || decode_preview(&path))
            .await
            .map_err(|_| anyhow!("GIF decoder thread panicked"))??
    };
    let frames = Rc::new(
        decoded
            .frames
            .into_iter()
            .map(|(bytes, width, height, delay_cs)| PreviewFrame {
                texture: gdk::MemoryTexture::new(
                    width as i32,
                    height as i32,
                    gdk::MemoryFormat::R8g8b8a8,
                    &bytes,
                    width * 4,
                )
                .upcast(),
                delay_cs,
            })
            .collect::<Vec<_>>(),
    );

    let n_frames = frames.len();
    if n_frames == 0 {
        return Ok(ReviewOutcome::Saved {
            duration: gst::ClockTime::ZERO,
        });
    }
    let last_index = (n_frames - 1) as f64;

    // Widgets
    let picture = gtk::Picture::builder()
        .content_fit(gtk::ContentFit::Contain)
        .can_shrink(true)
        .width_request(360)
        .height_request(240)
        .vexpand(true)
        .build();
    picture.add_css_class("card");

    let play_button = gtk::Button::builder()
        .icon_name("media-playback-pause-symbolic")
        .tooltip_text(gettext("Play/Pause"))
        .valign(gtk::Align::Center)
        .build();
    play_button.add_css_class("circular");

    let range_label = gtk::Label::builder().hexpand(true).xalign(0.0).build();
    range_label.add_css_class("numeric");
    range_label.add_css_class("dim-label");

    let start_scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, last_index, 1.0);
    let end_scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, last_index, 1.0);
    for scale in [&start_scale, &end_scale] {
        scale.set_digits(0);
        scale.set_round_digits(0);
        scale.set_hexpand(true);
        scale.set_draw_value(false);
    }
    end_scale.set_value(last_index);

    let scales_grid = gtk::Grid::builder()
        .column_spacing(12)
        .row_spacing(6)
        .build();
    let start_label = gtk::Label::builder()
        .label(gettext("Start"))
        .xalign(0.0)
        .build();
    let end_label = gtk::Label::builder()
        .label(gettext("End"))
        .xalign(0.0)
        .build();
    scales_grid.attach(&start_label, 0, 0, 1, 1);
    scales_grid.attach(&start_scale, 1, 0, 1, 1);
    scales_grid.attach(&end_label, 0, 1, 1, 1);
    scales_grid.attach(&end_scale, 1, 1, 1, 1);

    let controls_box = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    controls_box.append(&play_button);
    controls_box.append(&range_label);

    let status_label = gtk::Label::builder()
        .visible(false)
        .wrap(true)
        .build();
    status_label.add_css_class("dim-label");

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_start(18)
        .margin_end(18)
        .margin_top(6)
        .margin_bottom(18)
        .build();
    content.append(&picture);
    content.append(&controls_box);
    content.append(&scales_grid);
    content.append(&status_label);

    let discard_button = gtk::Button::with_label(&gettext("Discard"));
    discard_button.add_css_class("destructive-action");
    let save_button = gtk::Button::with_label(&gettext("Save"));
    save_button.add_css_class("suggested-action");

    let header_bar = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();
    header_bar.pack_start(&discard_button);
    header_bar.pack_end(&save_button);

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header_bar);
    toolbar_view.set_content(Some(&content));

    let dialog = adw::Dialog::builder()
        .title(gettext("Review GIF"))
        .content_width(560)
        .content_height(520)
        .child(&toolbar_view)
        .build();

    // Playback state
    let current = Rc::new(Cell::new(0usize));
    let is_playing = Rc::new(Cell::new(true));
    let source_id: Rc<RefCell<Option<glib::SourceId>>> = Rc::default();

    let range = {
        let start_scale = start_scale.clone();
        let end_scale = end_scale.clone();
        move || {
            let start = start_scale.value().round() as usize;
            let end = (end_scale.value().round() as usize).max(start);
            (start, end.min(n_frames - 1))
        }
    };

    let show_frame = {
        let frames = Rc::clone(&frames);
        let picture = picture.clone();
        let current = Rc::clone(&current);
        move |index: usize| {
            current.set(index);
            picture.set_paintable(Some(&frames[index].texture));
        }
    };

    let update_range_label = {
        let frames = Rc::clone(&frames);
        let range_label = range_label.clone();
        let range = range.clone();
        move || {
            let (start, end) = range();
            let start_time = cs_to_clock_time(frames[..start].iter().map(|f| f.delay_cs));
            let kept = cs_to_clock_time(frames[start..=end].iter().map(|f| f.delay_cs));
            range_label.set_label(&gettext_f(
                // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
                "{start} – {end} ({length})",
                &[
                    ("start", &format::digital_clock(start_time)),
                    ("end", &format::digital_clock(start_time + kept)),
                    ("length", &format::duration(kept)),
                ],
            ));
        }
    };

    // Plays frames in the selected range, looping, using each frame's delay.
    let tick: TickFn = Rc::default();
    *tick.borrow_mut() = Some(Box::new({
        let frames = Rc::clone(&frames);
        let current = Rc::clone(&current);
        let is_playing = Rc::clone(&is_playing);
        let source_id = Rc::clone(&source_id);
        let show_frame = show_frame.clone();
        let range = range.clone();
        let tick = Rc::downgrade(&tick);
        move || {
            if !is_playing.get() {
                return;
            }
            let (start, end) = range();
            let index = current.get();
            let next = if index < start || index >= end {
                start
            } else {
                index + 1
            };
            show_frame(next);

            let delay = Duration::from_millis(frames[next].delay_cs as u64 * 10);
            let tick = tick.clone();
            source_id.replace(Some(glib::timeout_add_local_once(delay, move || {
                if let Some(tick) = tick.upgrade()
                    && let Some(tick) = tick.borrow().as_ref()
                {
                    tick();
                }
            })));
        }
    }));

    let stop_playback = {
        let source_id = Rc::clone(&source_id);
        move || {
            if let Some(source_id) = source_id.take() {
                source_id.remove();
            }
        }
    };

    let start_playback = {
        let tick = Rc::clone(&tick);
        let stop_playback = stop_playback.clone();
        move || {
            stop_playback();
            if let Some(tick) = tick.borrow().as_ref() {
                tick();
            }
        }
    };

    play_button.connect_clicked(clone!(
        #[strong]
        is_playing,
        #[strong]
        start_playback,
        #[strong]
        stop_playback,
        move |button| {
            let playing = !is_playing.get();
            is_playing.set(playing);
            if playing {
                button.set_icon_name("media-playback-pause-symbolic");
                start_playback();
            } else {
                button.set_icon_name("media-playback-start-symbolic");
                stop_playback();
            }
        }
    ));

    start_scale.connect_value_changed(clone!(
        #[weak]
        end_scale,
        #[strong]
        show_frame,
        #[strong]
        update_range_label,
        move |scale| {
            let start = scale.value().round();
            if end_scale.value() < start {
                end_scale.set_value(start);
            }
            show_frame(start as usize);
            update_range_label();
        }
    ));
    end_scale.connect_value_changed(clone!(
        #[weak]
        start_scale,
        #[strong]
        show_frame,
        #[strong]
        update_range_label,
        move |scale| {
            let end = scale.value().round();
            if start_scale.value() > end {
                start_scale.set_value(end);
            }
            show_frame(end as usize);
            update_range_label();
        }
    ));

    update_range_label();
    show_frame(0);

    // Responses
    let (response_tx, response_rx) = oneshot::channel::<Option<(usize, usize)>>();
    let response_tx = Rc::new(RefCell::new(Some(response_tx)));

    save_button.connect_clicked(clone!(
        #[strong]
        response_tx,
        #[strong]
        range,
        move |_| {
            if let Some(tx) = response_tx.take() {
                let _ = tx.send(Some(range()));
            }
        }
    ));
    discard_button.connect_clicked(clone!(
        #[strong]
        response_tx,
        move |_| {
            if let Some(tx) = response_tx.take() {
                let _ = tx.send(None);
            }
        }
    ));
    // Closing the dialog keeps the whole GIF.
    dialog.connect_closed(clone!(
        #[strong]
        response_tx,
        move |_| {
            if let Some(tx) = response_tx.take() {
                let _ = tx.send(Some((0, n_frames - 1)));
            }
        }
    ));

    dialog.present(Some(parent));
    start_playback();

    let response = response_rx.await.unwrap_or(Some((0, n_frames - 1)));
    stop_playback();
    is_playing.set(false);
    tick.take();

    let outcome = match response {
        None => {
            dialog.set_can_close(true);
            dialog.close();
            if let Err(err) = file.trash_future(glib::Priority::DEFAULT).await {
                tracing::warn!("Failed to trash discarded GIF: {:?}", err);
                file.delete_future(glib::Priority::DEFAULT)
                    .await
                    .context("Failed to delete discarded GIF")?;
            }
            ReviewOutcome::Discarded
        }
        Some((start, end)) => {
            let duration = cs_to_clock_time(frames[start..=end].iter().map(|f| f.delay_cs));

            if start == 0 && end == n_frames - 1 {
                dialog.close();
            } else {
                // Keep the dialog open, showing progress while trimming.
                dialog.set_can_close(false);
                for widget in [
                    save_button.upcast_ref::<gtk::Widget>(),
                    discard_button.upcast_ref(),
                    start_scale.upcast_ref(),
                    end_scale.upcast_ref(),
                    play_button.upcast_ref(),
                ] {
                    widget.set_sensitive(false);
                }
                status_label.set_visible(true);

                let res = trim(&path, start, end, &status_label).await;

                dialog.set_can_close(true);
                dialog.close();
                res?;
            }

            ReviewOutcome::Saved { duration }
        }
    };

    Ok(outcome)
}

/// Re-encodes frames `start..=end` of the GIF at `path`, replacing it.
async fn trim(path: &Path, start: usize, end: usize, status_label: &gtk::Label) -> Result<()> {
    let quality = Application::get().settings().gif_quality().clamp(1, 100) as u8;

    let written = Arc::new(AtomicUsize::new(0));
    let total = end - start + 1;

    let update_status = clone!(
        #[weak]
        status_label,
        #[strong]
        written,
        #[upgrade_or]
        glib::ControlFlow::Break,
        move || {
            let written = written.load(Ordering::Relaxed).min(total);
            status_label.set_label(&gettext_f(
                // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
                "Trimming… {written} / {total} frames",
                &[
                    ("written", &written.to_string()),
                    ("total", &total.to_string()),
                ],
            ));
            glib::ControlFlow::Continue
        }
    );
    update_status();
    let source_id = glib::timeout_add_local(Duration::from_millis(100), update_status);

    let res = {
        let path = path.to_path_buf();
        let written = Arc::clone(&written);
        gio::spawn_blocking(move || trim_blocking(&path, start, end, quality, &written))
            .await
            .map_err(|_| anyhow!("GIF trim thread panicked"))
            .and_then(|res| res)
    };

    source_id.remove();
    res
}

fn trim_blocking(
    path: &Path,
    start: usize,
    end: usize,
    quality: u8,
    written: &Arc<AtomicUsize>,
) -> Result<()> {
    let settings = gifski::Settings {
        quality,
        ..Default::default()
    };
    let (collector, writer) = gifski::new(settings).context("Failed to initialize GIF encoder")?;

    let tmp_path = tmp_path_for(path);
    let out_file = File::create(&tmp_path)
        .with_context(|| format!("Failed to create `{}`", tmp_path.display()))?;

    let written_for_writer = Arc::clone(written);
    let writer_thread = thread::Builder::new()
        .name("snapgif-gifski-trim".into())
        .spawn(move || -> Result<()> {
            let mut reporter = Reporter {
                written: written_for_writer,
            };
            let mut out = BufWriter::new(out_file);
            writer
                .write(&mut out, &mut reporter)
                .context("Failed to encode GIF")?;
            out.flush().context("Failed to write GIF")?;
            Ok(())
        })
        .context("Failed to spawn GIF writer thread")?;

    let feed_res = feed_frames(path, start, end, &collector);
    // Ends the input so the writer can finish.
    drop(collector);

    let write_res = writer_thread
        .join()
        .map_err(|_| anyhow!("GIF writer thread panicked"))?;

    if let Err(err) = feed_res.and(write_res) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    std::fs::rename(&tmp_path, path)
        .with_context(|| format!("Failed to replace `{}`", path.display()))?;

    Ok(())
}

/// Decodes the GIF at `path` and adds frames `start..=end` to `collector`.
fn feed_frames(
    path: &Path,
    start: usize,
    end: usize,
    collector: &gifski::Collector,
) -> Result<()> {
    let mut decoder = open_decoder(path)?;
    let mut screen = gif_dispose::Screen::new_decoder(&decoder);
    let mut index = 0;
    let mut pts_cs: u64 = 0;
    while let Some(frame) = decoder.read_next_frame().context("Failed to decode GIF")? {
        if index > end {
            break;
        }

        let delay_cs = normalize_delay(frame.delay);
        screen.blit_frame(frame).context("Failed to decode GIF frame")?;

        if index >= start {
            let (buf, width, height) = screen.pixels_rgba().to_contiguous_buf();
            collector
                .add_frame_rgba(
                    index - start,
                    ImgVec::new(buf.into_owned(), width, height),
                    pts_cs as f64 / 100.0,
                )
                .context("Failed to add frame to GIF encoder")?;
            pts_cs += delay_cs as u64;
        }
        index += 1;
    }
    Ok(())
}

struct Reporter {
    written: Arc<AtomicUsize>,
}

impl gifski::progress::ProgressReporter for Reporter {
    fn increase(&mut self) -> bool {
        self.written.fetch_add(1, Ordering::Relaxed);
        true
    }
}

fn decode_preview(path: &Path) -> Result<DecodedPreview> {
    let mut decoder = open_decoder(path)?;
    let mut screen = gif_dispose::Screen::new_decoder(&decoder);

    let mut frames = Vec::new();
    while let Some(frame) = decoder.read_next_frame().context("Failed to decode GIF")? {
        let delay_cs = normalize_delay(frame.delay);
        screen.blit_frame(frame).context("Failed to decode GIF frame")?;

        let (pixels, width, height) = downscale(screen.pixels_rgba(), MAX_PREVIEW_PIXELS);
        frames.push((glib::Bytes::from_owned(pixels), width, height, delay_cs));
    }

    Ok(DecodedPreview { frames })
}

fn open_decoder(path: &Path) -> Result<gif::Decoder<BufReader<File>>> {
    let file =
        File::open(path).with_context(|| format!("Failed to open `{}`", path.display()))?;
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::Indexed);
    options
        .read_info(BufReader::new(file))
        .context("Failed to read GIF")
}

/// Decodes only the first frame of the GIF at `path`, downscaled to at most
/// `max_pixels`, as RGBA bytes with its width and height.
pub fn decode_thumbnail(path: &Path, max_pixels: usize) -> Result<(glib::Bytes, usize, usize)> {
    let mut decoder = open_decoder(path)?;
    let mut screen = gif_dispose::Screen::new_decoder(&decoder);
    let frame = decoder
        .read_next_frame()
        .context("Failed to decode GIF")?
        .context("GIF has no frames")?;
    screen.blit_frame(frame).context("Failed to decode GIF frame")?;
    let (pixels, width, height) = downscale(screen.pixels_rgba(), max_pixels);
    Ok((glib::Bytes::from_owned(pixels), width, height))
}

/// Nearest-neighbor downscale to at most `max_pixels`, as RGBA bytes.
fn downscale(img: ImgRef<'_, RGBA8>, max_pixels: usize) -> (Vec<u8>, usize, usize) {
    let (width, height) = (img.width(), img.height());
    let scale = ((max_pixels as f64) / (width * height).max(1) as f64)
        .sqrt()
        .min(1.0);
    let out_width = ((width as f64 * scale).round() as usize).max(1);
    let out_height = ((height as f64 * scale).round() as usize).max(1);

    let buf = img.buf();
    let stride = img.stride();
    let mut out = Vec::with_capacity(out_width * out_height * 4);
    for y in 0..out_height {
        let src_y = y * height / out_height;
        for x in 0..out_width {
            let src_x = x * width / out_width;
            let px = buf[src_y * stride + src_x];
            out.extend_from_slice(&[px.r, px.g, px.b, px.a]);
        }
    }

    (out, out_width, out_height)
}

fn normalize_delay(delay_cs: u16) -> u16 {
    if delay_cs < MIN_DELAY_CS {
        FALLBACK_DELAY_CS
    } else {
        delay_cs
    }
}

fn cs_to_clock_time(delays_cs: impl Iterator<Item = u16>) -> gst::ClockTime {
    gst::ClockTime::from_mseconds(delays_cs.map(|d| d as u64 * 10).sum())
}

fn tmp_path_for(path: &Path) -> PathBuf {
    let mut file_name = path.file_name().unwrap_or_default().to_os_string();
    file_name.push(".trim");
    path.with_file_name(file_name)
}
