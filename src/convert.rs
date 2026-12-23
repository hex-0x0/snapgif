//! Converting existing video files into GIFs with gifski.

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use adw::prelude::*;
use anyhow::{Context, Result, anyhow};
use futures_channel::oneshot;
use gettextrs::gettext;
use gst::prelude::*;
use gtk::{gio, glib};

use crate::{
    cancelled::Cancelled, gif_edit, gif_encoder::GifEncoder, i18n::gettext_f, settings::Settings,
};

const CANCEL_RESPONSE_ID: &str = "cancel";

const THUMBNAIL_TIMEOUT: gst::ClockTime = gst::ClockTime::from_seconds(5);

/// A part of a video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoRange {
    pub start: gst::ClockTime,
    pub end: gst::ClockTime,
}

impl VideoRange {
    fn length(self) -> gst::ClockTime {
        self.end.saturating_sub(self.start)
    }
}

/// Returns a path in `dir` named after `input` with a `.gif` extension that
/// doesn't exist yet.
pub fn output_path_for(input: &gio::File, dir: &Path) -> PathBuf {
    let stem = input
        .path()
        .and_then(|path| path.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "snapgif".to_string());

    let mut path = dir.join(format!("{stem}.gif"));
    let mut n = 1;
    while path.exists() {
        n += 1;
        path = dir.join(format!("{stem}-{n}.gif"));
    }
    path
}

/// Converts `input`, or only a `range` of it, to a GIF at `output`, showing a
/// progress dialog on `parent`. Returns the duration of the GIF. The numbers are
/// which one of how many videos this is.
///
/// Fails with [`Cancelled`] if the user cancels.
pub async fn convert(
    parent: &impl IsA<gtk::Widget>,
    input: &gio::File,
    output: &Path,
    range: Option<VideoRange>,
    (index, total): (usize, usize),
    settings: &Settings,
) -> Result<gst::ClockTime> {
    let encoder = Rc::new(GifEncoder::new(
        output,
        settings.gif_quality(),
        settings.gif_max_width(),
    )?);
    let pipeline = build_pipeline(input, &encoder, settings.gif_framerate())?;

    let progress_bar = gtk::ProgressBar::builder().show_text(true).build();
    let detail_label = gtk::Label::builder()
        .css_classes(["dim-label", "numeric"])
        .build();
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .build();
    content.append(&progress_bar);
    content.append(&detail_label);

    let dialog = adw::AlertDialog::builder()
        .heading(if total > 1 {
            gettext_f(
                // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
                "Converting {index} of {total}…",
                &[
                    ("index", &(index + 1).to_string()),
                    ("total", &total.to_string()),
                ],
            )
        } else {
            gettext("Converting to GIF…")
        })
        .body(
            input
                .basename()
                .map(|name| name.display().to_string())
                .unwrap_or_default(),
        )
        .extra_child(&content)
        .can_close(false)
        .build();
    dialog.add_response(CANCEL_RESPONSE_ID, &gettext("Cancel"));
    dialog.set_close_response(CANCEL_RESPONSE_ID);

    let (done_tx, done_rx) = oneshot::channel::<Result<()>>();
    let done_tx = Rc::new(RefCell::new(Some(done_tx)));
    let finish = {
        let done_tx = Rc::clone(&done_tx);
        move |res: Result<()>| {
            if let Some(tx) = done_tx.borrow_mut().take() {
                let _ = tx.send(res);
            }
        }
    };

    dialog.connect_response(None, {
        let finish = finish.clone();
        move |_, _| finish(Err(Cancelled::new("conversion").into()))
    });

    let bus_watch_guard = pipeline.bus().unwrap().add_watch_local({
        let finish = finish.clone();
        let pipeline = pipeline.downgrade();
        let pending_range = std::cell::Cell::new(range);
        move |_, message| {
            use gst::MessageView;
            match message.view() {
                MessageView::AsyncDone(_) => {
                    // Seeking only works once the video is loaded.
                    if let Some(range) = pending_range.take()
                        && let Some(pipeline) = pipeline.upgrade()
                        && let Err(err) = play_range(&pipeline, range)
                    {
                        finish(Err(err));
                    }
                }
                MessageView::Eos(_) => finish(Ok(())),
                MessageView::Error(e) => {
                    let mut err = anyhow!(e.error());
                    if let Some(debug) = e.debug() {
                        err = err.context(debug.to_string());
                    }
                    finish(Err(err.context(gettext("Failed to read video"))));
                }
                _ => {}
            }
            glib::ControlFlow::Continue
        }
    })?;

    let decoding_done = Rc::new(std::cell::Cell::new(false));
    let progress_source = glib::timeout_add_local(Duration::from_millis(200), {
        let pipeline = pipeline.downgrade();
        let encoder = Rc::clone(&encoder);
        let progress_bar = progress_bar.clone();
        let detail_label = detail_label.clone();
        let decoding_done = Rc::clone(&decoding_done);
        move || {
            let Some(pipeline) = pipeline.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let (written, added) = encoder.frames();
            let fraction = if decoding_done.get() {
                // Only the encoder is still working at this point.
                if added == 0 { 1.0 } else { written as f64 / added as f64 }
            } else {
                match (
                    pipeline.query_position::<gst::ClockTime>(),
                    pipeline.query_duration::<gst::ClockTime>(),
                ) {
                    (Some(pos), Some(dur)) if !dur.is_zero() => {
                        // The writer lags behind decoding; weight both.
                        let (pos, dur) = match range {
                            Some(range) => (pos.saturating_sub(range.start), range.length()),
                            None => (pos, dur),
                        };
                        let decoded = pos.nseconds() as f64 / dur.nseconds().max(1) as f64;
                        let encoded = if added == 0 { 0.0 } else { written as f64 / added as f64 };
                        decoded * encoded
                    }
                    _ => {
                        progress_bar.pulse();
                        return glib::ControlFlow::Continue;
                    }
                }
            };
            progress_bar.set_fraction(fraction.clamp(0.0, 1.0));
            detail_label.set_label(&gettext_frames(written, added));
            glib::ControlFlow::Continue
        }
    });

    dialog.present(Some(parent));

    let res = async {
        encoder.start()?;
        pipeline
            .set_state(if range.is_some() {
                gst::State::Paused
            } else {
                gst::State::Playing
            })
            .context("Failed to start reading video")?;

        done_rx.await.unwrap_or_else(|_| Err(anyhow!("Conversion aborted")))?;
        decoding_done.set(true);

        let duration = range
            .map(VideoRange::length)
            .or_else(|| pipeline.query_position::<gst::ClockTime>())
            .or_else(|| pipeline.query_duration::<gst::ClockTime>())
            .unwrap_or(gst::ClockTime::ZERO);
        let _ = pipeline.set_state(gst::State::Null);

        // Still allow cancelling while gifski finishes writing.
        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        done_tx.borrow_mut().take();
        let cancel_tx = RefCell::new(Some(cancel_tx));
        let handler = dialog.connect_response(None, move |_, _| {
            if let Some(tx) = cancel_tx.borrow_mut().take() {
                let _ = tx.send(());
            }
        });
        let wait = std::pin::pin!(encoder.wait());
        let cancel = std::pin::pin!(cancel_rx);
        let res = match futures_util::future::select(wait, cancel).await {
            futures_util::future::Either::Left((res, _)) => res.map(|()| duration),
            futures_util::future::Either::Right(_) => {
                Err(Cancelled::new("conversion").into())
            }
        };
        dialog.disconnect(handler);
        res
    }
    .await;

    progress_source.remove();
    drop(bus_watch_guard);
    let _ = pipeline.set_state(gst::State::Null);

    if res.is_err() {
        encoder.cancel();
        let _ = std::fs::remove_file(output);
    }

    dialog.set_can_close(true);
    dialog.force_close();

    res
}

fn gettext_frames(written: usize, added: usize) -> String {
    if added == 0 {
        gettext("Reading video…")
    } else {
        crate::i18n::gettext_f(
            "{written} of {total} frames encoded",
            &[
                ("written", &written.to_string()),
                ("total", &added.to_string()),
            ],
        )
    }
}

/// Plays only `range`, then ends. The pipeline must be paused.
fn play_range(pipeline: &gst::Pipeline, range: VideoRange) -> Result<()> {
    pipeline
        .seek(
            1.0,
            gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
            gst::SeekType::Set,
            range.start,
            gst::SeekType::Set,
            range.end,
        )
        .context("Failed to go to the start of the chosen part")?;
    pipeline
        .set_state(gst::State::Playing)
        .context("Failed to start reading video")?;
    Ok(())
}

/// Decodes a frame from near the start of the video at `path`, downscaled to at
/// most `max_pixels`, as RGBA bytes with its width and height. Blocks.
pub fn decode_video_thumbnail(
    path: &Path,
    max_pixels: usize,
) -> Result<(glib::Bytes, usize, usize)> {
    use gst_video::prelude::*;

    let appsink = gst_app::AppSink::builder()
        .caps(
            &gst::Caps::builder("video/x-raw")
                .field("format", "RGBA")
                .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                .build(),
        )
        .build();
    let playbin = gst::ElementFactory::make("playbin")
        .property("uri", glib::filename_to_uri(path, None)?.as_str())
        .property("video-sink", &appsink)
        .build()?;
    playbin.set_property_from_str("flags", "video");

    let res = (|| {
        playbin
            .set_state(gst::State::Paused)
            .context("Failed to open video")?;
        let mut sample = appsink
            .try_pull_preroll(THUMBNAIL_TIMEOUT)
            .context("Video has no frames")?;

        // Videos often start with an empty picture.
        if let Some(duration) = playbin.query_duration::<gst::ClockTime>()
            && playbin
                .seek_simple(
                    gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
                    duration / 10,
                )
                .is_ok()
            && let Some(later_sample) = appsink.try_pull_preroll(THUMBNAIL_TIMEOUT)
        {
            sample = later_sample;
        }

        let buffer = sample.buffer().context("Sample has no buffer")?;
        let info = gst_video::VideoInfo::from_caps(sample.caps().context("Sample has no caps")?)?;
        let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)?;
        let img = {
            use rgb::FromSlice;
            imgref::ImgRef::new_stride(
                frame.plane_data(0)?.as_rgba(),
                frame.width() as usize,
                frame.height() as usize,
                frame.plane_stride()[0] as usize / 4,
            )
        };
        let (pixels, width, height) = gif_edit::downscale(img, max_pixels);
        Ok((glib::Bytes::from_owned(pixels), width, height))
    })();
    let _ = playbin.set_state(gst::State::Null);
    res
}

fn build_pipeline(
    input: &gio::File,
    encoder: &GifEncoder,
    framerate: u32,
) -> Result<gst::Pipeline> {
    let pipeline = gst::Pipeline::new();

    let decodebin = gst::ElementFactory::make("uridecodebin")
        .property("uri", input.uri().as_str())
        .build()?;
    let convert = gst::ElementFactory::make("videoconvert").build()?;
    let scale = gst::ElementFactory::make("videoscale").build()?;
    let rate = gst::ElementFactory::make("videorate").build()?;
    let capsfilter = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("framerate", gst::Fraction::new(framerate.max(1) as i32, 1))
                .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                .build(),
        )
        .build()?;
    let sink = encoder.make_sink()?;

    pipeline.add_many([&decodebin, &convert, &scale, &rate, &capsfilter, &sink])?;
    gst::Element::link_many([&convert, &scale, &rate, &capsfilter, &sink])?;

    let video_sink_pad = convert.static_pad("sink").unwrap();
    decodebin.connect_pad_added(move |decodebin, pad| {
        let is_video = pad
            .current_caps()
            .or_else(|| Some(pad.query_caps(None)))
            .and_then(|caps| {
                caps.structure(0)
                    .map(|s| s.name().starts_with("video/"))
            })
            .unwrap_or(false);

        if is_video && !video_sink_pad.is_linked() {
            if let Err(err) = pad.link(&video_sink_pad) {
                tracing::error!("Failed to link video pad: {:?}", err);
            }
            return;
        }

        // Drain other streams (audio, extra video tracks) so they don't stall.
        let Some(pipeline) = decodebin
            .parent()
            .and_then(|p| p.downcast::<gst::Pipeline>().ok())
        else {
            return;
        };
        let Ok(fakesink) = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
        else {
            return;
        };
        if pipeline.add(&fakesink).is_ok() {
            let _ = fakesink.sync_state_with_parent();
            let _ = pad.link(&fakesink.static_pad("sink").unwrap());
        }
    });

    Ok(pipeline)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes a 4 seconds long video with 20 FPS.
    fn write_video(path: &Path) {
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers=80 pattern=ball \
             ! video/x-raw,width=64,height=48,framerate=20/1 \
             ! vp8enc deadline=1 keyframe-max-dist=40 ! webmmux ! filesink location={}",
            path.display()
        ))
        .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        wait_for(&pipeline, gst::MessageType::Eos);
        pipeline.set_state(gst::State::Null).unwrap();
    }

    fn wait_for(pipeline: &gst::Element, message_type: gst::MessageType) {
        let message = pipeline
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(20),
                &[message_type, gst::MessageType::Error],
            )
            .expect("pipeline should finish");
        assert_eq!(message.type_(), message_type, "{message:?}");
    }

    #[test]
    fn converts_range_and_makes_thumbnail() {
        gst::init().unwrap();
        let dir = std::env::temp_dir().join(format!("snapgif-convert-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (video, gif) = (dir.join("in.webm"), dir.join("out.gif"));
        write_video(&video);

        let encoder = GifEncoder::new(&gif, 80, 0).unwrap();
        let pipeline = build_pipeline(&gio::File::for_path(&video), &encoder, 10).unwrap();
        encoder.start().unwrap();
        pipeline.set_state(gst::State::Paused).unwrap();
        wait_for(pipeline.upcast_ref(), gst::MessageType::AsyncDone);
        play_range(
            &pipeline,
            VideoRange {
                start: gst::ClockTime::from_mseconds(1500),
                end: gst::ClockTime::from_mseconds(2500),
            },
        )
        .unwrap();
        wait_for(pipeline.upcast_ref(), gst::MessageType::Eos);
        glib::MainContext::new().block_on(encoder.wait()).unwrap();
        pipeline.set_state(gst::State::Null).unwrap();

        let preview = gif_edit::decode_preview(&gif, usize::MAX).unwrap();
        let duration_cs = preview.frames.iter().map(|f| f.delay_cs as u32).sum::<u32>();
        assert!(duration_cs.abs_diff(100) <= 15, "{duration_cs}");

        let (_, width, height) = decode_video_thumbnail(&video, 1000).unwrap();
        assert!(width * height <= 1050 && width > height);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
