//! Rendering edited GIFs as GIF or WebP, estimating their size, and fitting them
//! into a maximum file size.
//!
//! Everything here blocks and must run on a worker thread.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufReader, BufWriter, Write},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

use anyhow::{Context, Result, anyhow, ensure};
use gtk::glib;
use imgref::{ImgRef, ImgVec};
use rgb::RGBA8;

use crate::cancelled::Cancelled;

/// Browsers treat GIF delays below 2 centiseconds as 10, so do the same.
const MIN_DELAY_CS: u16 = 2;
const FALLBACK_DELAY_CS: u16 = 10;

/// Tolerates rounding, or every other frame could get dropped.
const TOLERANCE_CS: f64 = 0.01;

/// How often to re-encode at most to get below the maximum size.
const MAX_ATTEMPTS: usize = 8;
/// Below this quality it looks better to shrink the picture instead.
const FITTED_QUALITY: u8 = 70;
/// Frame interval used when much has to be saved, i.e. 10 FPS.
const FITTED_INTERVAL_CS: f64 = 10.0;
const MIN_FITTED_WIDTH: f64 = 64.0;

/// Memory for full frames kept while playing backwards.
const MAX_BUFFERED_BYTES: usize = 256 * 1024 * 1024;

/// GIFs with more frames are estimated from this many runs of frames.
const ESTIMATE_RUNS: usize = 4;
const ESTIMATE_RUN_LEN: usize = 6;
/// Keeps the temporary files of simultaneous estimates apart.
static ESTIMATE_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A rectangle in pixels of the GIF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Order {
    #[default]
    Forward,
    Reverse,
    /// Forward, then backward.
    Boomerang,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutputFormat {
    #[default]
    Gif,
    WebP,
}

impl OutputFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Gif => "gif",
            Self::WebP => "webp",
        }
    }
}

/// A picture drawn over some frames, at a position in the cropped GIF.
#[derive(Debug, Clone)]
pub struct Overlay {
    pub img: ImgVec<RGBA8>,
    pub x: usize,
    pub y: usize,
    /// Frames of the original GIF.
    pub frames: Range<usize>,
}

#[derive(Debug, Clone)]
pub struct Edit {
    /// Encode again even if nothing else changes, for another quality.
    pub is_reencoded: bool,
    /// Whether to keep each frame. Frames past the end are kept.
    pub keep: Vec<bool>,
    pub crop: Option<Crop>,
    pub speed: f64,
    pub order: Order,
    /// Scales down to this width.
    pub width: Option<usize>,
    pub max_framerate: Option<f64>,
    /// How often to play, or forever if `None`.
    pub plays: Option<u16>,
    pub overlays: Vec<Overlay>,
}

impl Default for Edit {
    fn default() -> Self {
        Self {
            is_reencoded: false,
            keep: Vec::new(),
            crop: None,
            speed: 1.0,
            order: Order::Forward,
            width: None,
            max_framerate: None,
            plays: None,
            overlays: Vec::new(),
        }
    }
}

impl Edit {
    pub fn is_unchanged(&self) -> bool {
        self.keep.iter().all(|keep| *keep)
            && self.crop.is_none()
            && self.speed == 1.0
            && self.order == Order::Forward
            && self.width.is_none()
            && self.max_framerate.is_none()
            && self.plays.is_none()
            && self.overlays.is_empty()
            && !self.is_reencoded
    }

    fn keeps(&self, index: usize) -> bool {
        self.keep.get(index).copied().unwrap_or(true)
    }

    fn min_interval_cs(&self) -> f64 {
        self.max_framerate
            .map_or(0.0, |framerate| 100.0 / framerate)
            .max(MIN_DELAY_CS as f64)
    }
}

/// How to encode the result.
#[derive(Debug, Clone, Copy)]
pub struct Output {
    pub format: OutputFormat,
    pub quality: u8,
    /// In bytes.
    pub max_size: Option<u64>,
}

/// Shared with the main thread to show progress and to cancel.
#[derive(Debug, Default)]
pub struct Progress {
    pub written: AtomicUsize,
    pub added: AtomicUsize,
    pub attempt: AtomicUsize,
    pub is_cancelled: AtomicBool,
}

#[derive(Debug, Clone, Copy)]
pub struct Rendered {
    pub size: u64,
    /// Whether the GIF is within the maximum size.
    pub is_fitting: bool,
    pub duration_cs: f64,
}

#[derive(Debug, Clone, Copy)]
struct Params {
    quality: u8,
    scale: f64,
    /// Frames closer together than this are dropped.
    min_interval_cs: f64,
}

impl Params {
    /// Lowers the settings after they gave `size` bytes instead of `max_size`.
    /// Never scales below `min_scale`.
    fn shrink(&mut self, size: u64, max_size: u64, min_scale: f64) {
        let mut need = max_size as f64 * 0.95 / size as f64;

        if self.quality > FITTED_QUALITY {
            self.quality = FITTED_QUALITY;
            // Assume a small gain, the next attempt measures the real one.
            need /= 0.8;
        }
        if need < 0.35 && self.min_interval_cs < FITTED_INTERVAL_CS {
            self.min_interval_cs = FITTED_INTERVAL_CS;
            need /= 0.75;
        }
        if need < 1.0 {
            // The size roughly follows the number of pixels.
            self.scale = (self.scale * need.sqrt().min(0.95)).max(min_scale);
        }
    }
}

/// Applies `edit` to the GIF at `src` and writes the result to `dst`, which may
/// be the same file. `dst` is only touched on success.
///
/// If the result is larger than `max_size` bytes, it is encoded again with a
/// lower quality, frame rate and size until it fits.
pub fn render(
    src: &Path,
    dst: &Path,
    edit: &Edit,
    output: Output,
    progress: &Arc<Progress>,
) -> Result<Rendered> {
    let max_size = output.max_size;
    let delays = read_delays(src)?;
    let src_size = fs::metadata(src)
        .with_context(|| format!("Failed to read `{}`", src.display()))?
        .len();
    let is_unchanged = edit.is_unchanged() && output.format == OutputFormat::Gif;

    if is_unchanged && max_size.is_none_or(|max_size| src_size <= max_size) {
        if src != dst {
            fs::copy(src, dst).with_context(|| format!("Failed to create `{}`", dst.display()))?;
        }
        return Ok(Rendered {
            size: src_size,
            is_fitting: true,
            duration_cs: delays.iter().map(|delay| *delay as f64).sum(),
        });
    }

    let base_width = output_width(src, edit)?;
    let min_scale = (MIN_FITTED_WIDTH / base_width as f64).min(1.0);
    let mut params = Params {
        quality: output.quality,
        scale: 1.0,
        min_interval_cs: edit.min_interval_cs(),
    };
    if is_unchanged && let Some(max_size) = max_size {
        // Already known to be too large as is.
        params.shrink(src_size, max_size, min_scale);
    }

    let best_path = TempFile::new(dst, "best");
    let attempt_path = TempFile::new(dst, "tmp");

    let mut best: Option<Rendered> = None;
    let mut has_grown = false;
    for attempt in 1..=MAX_ATTEMPTS {
        progress.attempt.store(attempt, Ordering::Relaxed);
        progress.written.store(0, Ordering::Relaxed);
        progress.added.store(0, Ordering::Relaxed);
        let (steps, duration_cs) = schedule(&delays, edit, params.min_interval_cs);
        ensure!(!steps.is_empty(), "No frames left");
        let encoding = Encoding {
            format: output.format,
            quality: params.quality,
            width: ((base_width as f64 * params.scale).round() as usize).max(1),
            plays: edit.plays,
            duration_cs,
        };
        encode(&attempt_path.0, encoding, progress, |add_frame| {
            for_each_frame(src, edit, &steps, progress, add_frame)
        })?;
        let size = fs::metadata(&attempt_path.0)
            .context("Failed to read encoded GIF")?
            .len();
        let is_fitting = max_size.is_none_or(|max_size| size <= max_size);
        tracing::debug!(attempt, ?params, size, ?max_size, "Encoded GIF");

        // Prefer what fits, then the best quality, or else the smallest.
        let is_better = best.is_none_or(|best| {
            if is_fitting && best.is_fitting {
                size > best.size
            } else {
                is_fitting || (!best.is_fitting && size < best.size)
            }
        });
        if is_better {
            fs::rename(&attempt_path.0, &best_path.0).context("Failed to keep encoded GIF")?;
            best = Some(Rendered {
                size,
                is_fitting,
                duration_cs,
            });
        }

        let Some(max_size) = max_size else { break };
        if is_fitting {
            // Use the room left if the settings were lowered too much.
            if has_grown || params.scale >= 1.0 || size as f64 > max_size as f64 * 0.7 {
                break;
            }
            has_grown = true;
            params.scale =
                (params.scale * (max_size as f64 * 0.9 / size as f64).sqrt()).min(1.0);
        } else {
            if has_grown || (attempt > 1 && params.scale <= min_scale) {
                break;
            }
            params.shrink(size, max_size, min_scale);
        }
    }

    let best = best.context("No GIF was encoded")?;
    fs::rename(&best_path.0, dst)
        .with_context(|| format!("Failed to replace `{}`", dst.display()))?;
    Ok(best)
}

/// Removed when dropped, if it still exists.
struct TempFile(PathBuf);

impl TempFile {
    fn new(path: &Path, extension: &str) -> Self {
        let mut file_name = path.file_name().unwrap_or_default().to_os_string();
        file_name.push(".");
        file_name.push(extension);
        Self(path.with_file_name(file_name))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Estimates the size in bytes of what `render` would write without a maximum
/// size, by encoding only some of the frames.
pub fn estimate_size(
    src: &Path,
    edit: &Edit,
    output: Output,
    progress: &Arc<Progress>,
) -> Result<u64> {
    if edit.is_unchanged() && output.format == OutputFormat::Gif {
        return Ok(fs::metadata(src)?.len());
    }

    let (steps, duration_cs) = schedule(&read_delays(src)?, edit, edit.min_interval_cs());
    ensure!(!steps.is_empty(), "No frames left");

    let run_starts = if steps.len() <= ESTIMATE_RUNS * ESTIMATE_RUN_LEN {
        None
    } else {
        let last_start = steps.len() - ESTIMATE_RUN_LEN;
        Some((0..ESTIMATE_RUNS).map(move |run| run * last_start / (ESTIMATE_RUNS - 1)))
    };
    let sampled = match run_starts.clone() {
        Some(starts) => starts
            .flat_map(|start| steps[start..start + ESTIMATE_RUN_LEN].iter().copied())
            .collect::<Vec<_>>(),
        None => steps.clone(),
    };

    let mut frames = Vec::with_capacity(sampled.len());
    for_each_frame(src, edit, &sampled, progress, &mut |img, pts_cs| {
        frames.push((img, pts_cs));
        Ok(())
    })?;

    let encoding = Encoding {
        format: output.format,
        quality: output.quality,
        width: output_width(src, edit)?,
        plays: edit.plays,
        duration_cs,
    };
    let path = TempFile(std::env::temp_dir().join(format!(
        "snapgif-estimate-{}-{}",
        std::process::id(),
        ESTIMATE_COUNTER.fetch_add(1, Ordering::Relaxed)
    )));
    let measure = |frames: &[(ImgVec<RGBA8>, f64)]| -> Result<u64> {
        let first_pts_cs = frames[0].1;
        let encoding = Encoding {
            duration_cs: frames[frames.len() - 1].1 - first_pts_cs + FALLBACK_DELAY_CS as f64,
            ..encoding
        };
        encode(&path.0, encoding, progress, |add_frame| {
            for (img, pts_cs) in frames {
                add_frame(img.clone(), pts_cs - first_pts_cs)?;
            }
            Ok(())
        })?;
        Ok(fs::metadata(&path.0)?.len())
    };

    if run_starts.is_none() {
        return measure(&frames);
    }

    // The first frame is stored completely, the others only as changes.
    let mut first_size = 0;
    let mut changes_size = 0;
    for run in frames.chunks(ESTIMATE_RUN_LEN) {
        let run_first_size = measure(&run[..1])?;
        first_size += run_first_size;
        changes_size += measure(run)?.saturating_sub(run_first_size);
    }
    let n_changes = ESTIMATE_RUNS * (ESTIMATE_RUN_LEN - 1);
    Ok(first_size / ESTIMATE_RUNS as u64
        + (changes_size as f64 / n_changes as f64 * (steps.len() - 1) as f64) as u64)
}

/// Decodes a single frame with the crop and overlays of `edit` applied, but in
/// full size.
pub fn decode_frame(src: &Path, edit: &Edit, index: usize) -> Result<ImgVec<RGBA8>> {
    let mut frame = None;
    for_each_frame(
        src,
        edit,
        &[Step { index, pts_cs: 0.0 }],
        &Progress::default(),
        &mut |img, _| {
            frame = Some(img);
            Ok(())
        },
    )?;
    frame.context("GIF has no such frame")
}

/// Width of the result before fitting it into a maximum size.
fn output_width(src: &Path, edit: &Edit) -> Result<usize> {
    let width = match edit.crop {
        Some(crop) => crop.width,
        None => open_decoder(src)?.width() as usize,
    };
    Ok(edit.width.map_or(width, |w| w.min(width)).max(1))
}

/// The delay of each frame of the GIF at `path`.
fn read_delays(path: &Path) -> Result<Vec<u16>> {
    let mut decoder = open_decoder_with(path, true)?;
    let mut delays = Vec::new();
    while let Some(frame) = decoder.next_frame_info().context("Failed to read GIF")? {
        delays.push(normalize_delay(frame.delay));
    }
    Ok(delays)
}

/// Shows frame `index` of the source at `pts_cs`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Step {
    index: usize,
    pts_cs: f64,
}

/// Lists the frames to show, and the duration. Frames are dropped evenly to
/// stay `min_interval_cs` apart on average.
fn schedule(delays: &[u16], edit: &Edit, min_interval_cs: f64) -> (Vec<Step>, f64) {
    let kept = (0..delays.len())
        .filter(|index| edit.keeps(*index))
        .collect::<Vec<_>>();
    let order = match edit.order {
        Order::Forward => kept,
        Order::Reverse => kept.into_iter().rev().collect(),
        Order::Boomerang => {
            // Don't show the first and the last frame twice in a row.
            let back = kept.iter().rev().skip(1).copied();
            let back = back.take(kept.len().saturating_sub(2)).collect::<Vec<_>>();
            [kept, back].concat()
        }
    };

    let mut steps = Vec::<Step>::new();
    let mut pts_cs = 0.0;
    let mut due_cs = 0.0;
    for index in order {
        let is_apart = steps
            .last()
            .is_none_or(|last| pts_cs - last.pts_cs >= MIN_DELAY_CS as f64 - TOLERANCE_CS);
        if is_apart && pts_cs >= due_cs - TOLERANCE_CS {
            steps.push(Step { index, pts_cs });
            while due_cs <= pts_cs + TOLERANCE_CS {
                due_cs += min_interval_cs;
            }
        }
        pts_cs += delays[index] as f64 / edit.speed;
    }
    (steps, pts_cs)
}

/// Receives a picture and when to show it in centiseconds.
type AddFrame<'a> = dyn FnMut(ImgVec<RGBA8>, f64) -> Result<()> + 'a;

/// Decodes the GIF at `src` and passes the frames of `steps`, cropped and with
/// overlays, to `add_frame`.
fn for_each_frame(
    src: &Path,
    edit: &Edit,
    steps: &[Step],
    progress: &Progress,
    add_frame: &mut AddFrame<'_>,
) -> Result<()> {
    let mut rest = steps;
    while !rest.is_empty() {
        let is_forward = rest.len() < 2 || rest[1].index > rest[0].index;
        let mut run_len = rest
            .windows(2)
            .take_while(|pair| (pair[1].index > pair[0].index) == is_forward)
            .count()
            + 1;

        if is_forward {
            let (run, remaining) = rest.split_at(run_len);
            let mut run = run.iter().peekable();
            decode_until(src, run_end(run.clone().copied()), progress, |index, screen| {
                if let Some(step) = run.next_if(|step| step.index == index) {
                    add_frame(draw_frame(screen, edit, index)?, step.pts_cs)?;
                }
                Ok(())
            })?;
            ensure!(run.next().is_none(), "GIF has fewer frames than expected");
            rest = remaining;
        } else {
            // GIFs can only be decoded forward, so buffer as many frames as
            // reasonable, and start over for the ones before.
            let decoder = open_decoder(src)?;
            let (width, height) = edit.crop.map_or(
                (decoder.width() as usize, decoder.height() as usize),
                |crop| (crop.width, crop.height),
            );
            run_len = run_len.min((MAX_BUFFERED_BYTES / (width * height * 4).max(1)).max(1));

            let (run, remaining) = rest.split_at(run_len);
            let mut frames = HashMap::with_capacity(run.len());
            decode_until(src, run_end(run.iter().copied()), progress, |index, screen| {
                if run.iter().any(|step| step.index == index) {
                    frames.insert(index, draw_frame(screen, edit, index)?);
                }
                Ok(())
            })?;
            for step in run {
                let frame = frames
                    .remove(&step.index)
                    .context("GIF has fewer frames than expected")?;
                add_frame(frame, step.pts_cs)?;
            }
            rest = remaining;
        }
    }
    Ok(())
}

fn run_end(run: impl Iterator<Item = Step>) -> usize {
    run.map(|step| step.index + 1).max().unwrap_or(0)
}

/// Decodes the first `end` frames, calling `f` with each index and the picture.
fn decode_until(
    src: &Path,
    end: usize,
    progress: &Progress,
    mut f: impl FnMut(usize, &mut gif_dispose::Screen) -> Result<()>,
) -> Result<()> {
    let mut decoder = open_decoder(src)?;
    let mut screen = gif_dispose::Screen::new_decoder(&decoder);
    for index in 0..end {
        if progress.is_cancelled.load(Ordering::Relaxed) {
            return Err(Cancelled::new("GIF rendering").into());
        }
        let Some(frame) = decoder.read_next_frame().context("Failed to decode GIF")? else {
            break;
        };
        // Unused frames are still needed to draw the following ones.
        screen.blit_frame(frame).context("Failed to decode GIF frame")?;
        f(index, &mut screen)?;
    }
    Ok(())
}

fn draw_frame(
    screen: &mut gif_dispose::Screen,
    edit: &Edit,
    index: usize,
) -> Result<ImgVec<RGBA8>> {
    let img = screen.pixels_rgba();
    let img = match edit.crop {
        Some(crop) => {
            ensure!(
                crop.width > 0
                    && crop.height > 0
                    && crop.x + crop.width <= img.width()
                    && crop.y + crop.height <= img.height(),
                "Crop is outside of the GIF"
            );
            img.sub_image(crop.x, crop.y, crop.width, crop.height)
        }
        None => img,
    };
    let (buf, width, height) = img.to_contiguous_buf();
    let mut img = ImgVec::new(buf.into_owned(), width, height);
    for overlay in &edit.overlays {
        if overlay.frames.contains(&index) {
            blend(&mut img, overlay);
        }
    }
    Ok(img)
}

fn blend(img: &mut ImgVec<RGBA8>, overlay: &Overlay) {
    let width = img.width();
    let rows = img.buf_mut().chunks_exact_mut(width).skip(overlay.y);
    for (row, overlay_row) in rows.zip(overlay.img.rows()) {
        for (dst, src) in row.iter_mut().skip(overlay.x).zip(overlay_row) {
            let alpha = src.a as u32;
            if alpha == 0 {
                continue;
            }
            // GIF pixels are either opaque or transparent.
            let dst_alpha = dst.a as u32 * (255 - alpha) / 255;
            let out_alpha = alpha + dst_alpha;
            let mix = |src: u8, dst: u8| {
                ((src as u32 * alpha + dst as u32 * dst_alpha) / out_alpha) as u8
            };
            *dst = RGBA8::new(
                mix(src.r, dst.r),
                mix(src.g, dst.g),
                mix(src.b, dst.b),
                out_alpha as u8,
            );
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Encoding {
    format: OutputFormat,
    quality: u8,
    /// Larger frames are scaled down to this.
    width: usize,
    plays: Option<u16>,
    duration_cs: f64,
}

/// Encodes the frames that `feed` passes to its argument into a file at `dst`.
fn encode(
    dst: &Path,
    encoding: Encoding,
    progress: &Arc<Progress>,
    feed: impl FnOnce(&mut AddFrame<'_>) -> Result<()>,
) -> Result<()> {
    let res = match encoding.format {
        OutputFormat::Gif => encode_gif(dst, encoding, progress, feed),
        OutputFormat::WebP => encode_webp(dst, encoding, progress, feed),
    };
    if progress.is_cancelled.load(Ordering::Relaxed) {
        return Err(Cancelled::new("GIF rendering").into());
    }
    res
}

fn encode_gif(
    dst: &Path,
    encoding: Encoding,
    progress: &Arc<Progress>,
    feed: impl FnOnce(&mut AddFrame<'_>) -> Result<()>,
) -> Result<()> {
    let settings = gifski::Settings {
        quality: encoding.quality.clamp(1, 100),
        // Always set, since gifski halves large GIFs otherwise.
        width: Some(encoding.width as u32),
        repeat: match encoding.plays {
            // GIFs store how often to repeat after playing once.
            Some(plays) => gifski::Repeat::Finite(plays.saturating_sub(1)),
            None => gifski::Repeat::Infinite,
        },
        ..Default::default()
    };
    let (collector, writer) = gifski::new(settings).context("Failed to initialize GIF encoder")?;

    let out_file =
        File::create(dst).with_context(|| format!("Failed to create `{}`", dst.display()))?;
    let mut reporter = Reporter(Arc::clone(progress));
    let writer_thread = thread::Builder::new()
        .name("snapgif-gifski-edit".into())
        .spawn(move || -> Result<()> {
            let mut out = BufWriter::new(out_file);
            writer
                .write(&mut out, &mut reporter)
                .context("Failed to encode GIF")?;
            out.flush().context("Failed to write GIF")
        })
        .context("Failed to spawn GIF writer thread")?;

    let mut n_added = 0;
    let feed_res = feed(&mut |img, pts_cs| {
        collector
            .add_frame_rgba(n_added, img, pts_cs / 100.0)
            .context("Failed to add frame to GIF encoder")?;
        n_added += 1;
        progress.added.store(n_added, Ordering::Relaxed);
        Ok(())
    });
    // Ends the input so the writer can finish.
    drop(collector);
    let write_res = writer_thread
        .join()
        .map_err(|_| anyhow!("GIF writer thread panicked"))?;

    // If the writer fails, adding frames fails too, with a less useful error.
    write_res.and(feed_res)
}

fn encode_webp(
    dst: &Path,
    encoding: Encoding,
    progress: &Arc<Progress>,
    feed: impl FnOnce(&mut AddFrame<'_>) -> Result<()>,
) -> Result<()> {
    use webp_animation::{AnimParams, Encoder, EncoderOptions, EncodingConfig};

    let mut encoder = None;
    feed(&mut |img, pts_cs| {
        progress.added.fetch_add(1, Ordering::Relaxed);
        let img = scale_down(img, encoding.width);
        let encoder = match &mut encoder {
            Some(encoder) => encoder,
            None => {
                let options = EncoderOptions {
                    anim_params: AnimParams {
                        // 0 plays forever.
                        loop_count: encoding.plays.unwrap_or(0) as i32,
                    },
                    encoding_config: Some(EncodingConfig::new_lossy(encoding.quality as f32)),
                    ..Default::default()
                };
                let size = (img.width() as u32, img.height() as u32);
                encoder.insert(
                    Encoder::new_with_options(size, options)
                        .map_err(|err| anyhow!("Failed to initialize WebP encoder: {err:?}"))?,
                )
            }
        };
        encoder
            .add_frame(rgba_bytes(&img), cs_to_ms(pts_cs))
            .map_err(|err| anyhow!("Failed to encode WebP: {err:?}"))?;
        progress.written.fetch_add(1, Ordering::Relaxed);
        Ok(())
    })?;

    let data = encoder
        .context("No frames left")?
        .finalize(cs_to_ms(encoding.duration_cs))
        .map_err(|err| anyhow!("Failed to encode WebP: {err:?}"))?;
    fs::write(dst, &*data).with_context(|| format!("Failed to create `{}`", dst.display()))
}

fn cs_to_ms(cs: f64) -> i32 {
    (cs * 10.0).round() as i32
}

fn rgba_bytes(img: &ImgVec<RGBA8>) -> &[u8] {
    use rgb::ComponentBytes;
    img.buf().as_bytes()
}

/// Scales `img` down to `width` by averaging pixels.
fn scale_down(img: ImgVec<RGBA8>, width: usize) -> ImgVec<RGBA8> {
    if width >= img.width() {
        return img;
    }
    let height = (img.height() * width / img.width()).max(1);

    // First and one past the last source pixel for each pixel.
    let ranges = |out_len: usize, in_len: usize| {
        (0..out_len)
            .map(|i| {
                let start = i * in_len / out_len;
                start..((i + 1) * in_len).div_ceil(out_len).max(start + 1)
            })
            .collect::<Vec<_>>()
    };
    let columns = ranges(width, img.width());
    let mut out = Vec::with_capacity(width * height);
    for rows in ranges(height, img.height()) {
        for columns in &columns {
            let mut sum = [0u32; 4];
            for y in rows.clone() {
                let start = y * img.stride();
                for px in &img.buf()[start + columns.start..start + columns.end] {
                    let alpha = px.a as u32;
                    sum[0] += px.r as u32 * alpha;
                    sum[1] += px.g as u32 * alpha;
                    sum[2] += px.b as u32 * alpha;
                    sum[3] += alpha;
                }
            }
            let color = |sum_color: u32| (sum_color / sum[3].max(1)) as u8;
            out.push(RGBA8::new(
                color(sum[0]),
                color(sum[1]),
                color(sum[2]),
                (sum[3] / (rows.len() * columns.len()) as u32) as u8,
            ));
        }
    }
    ImgVec::new(out, width, height)
}

struct Reporter(Arc<Progress>);

impl gifski::progress::ProgressReporter for Reporter {
    fn increase(&mut self) -> bool {
        self.0.written.fetch_add(1, Ordering::Relaxed);
        !self.0.is_cancelled.load(Ordering::Relaxed)
    }
}

pub struct PreviewFrame {
    pub pixels: glib::Bytes,
    pub width: usize,
    pub height: usize,
    pub delay_cs: u16,
}

pub struct Preview {
    pub frames: Vec<PreviewFrame>,
    /// Size of the GIF; the frames may be smaller.
    pub width: usize,
    pub height: usize,
}

/// Decodes all frames of a GIF or WebP, each downscaled to at most `max_pixels`.
pub fn decode_preview(path: &Path, max_pixels: usize) -> Result<Preview> {
    if is_webp(path) {
        return decode_webp(path, max_pixels, usize::MAX);
    }

    let mut decoder = open_decoder(path)?;
    let mut screen = gif_dispose::Screen::new_decoder(&decoder);
    let (gif_width, gif_height) = (decoder.width() as usize, decoder.height() as usize);

    let mut frames = Vec::new();
    while let Some(frame) = decoder.read_next_frame().context("Failed to decode GIF")? {
        let delay_cs = normalize_delay(frame.delay);
        screen.blit_frame(frame).context("Failed to decode GIF frame")?;

        let (pixels, width, height) = downscale(screen.pixels_rgba(), max_pixels);
        frames.push(PreviewFrame {
            pixels: glib::Bytes::from_owned(pixels),
            width,
            height,
            delay_cs,
        });
    }

    Ok(Preview {
        frames,
        width: gif_width,
        height: gif_height,
    })
}

fn is_webp(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("webp"))
}

fn decode_webp(path: &Path, max_pixels: usize, max_frames: usize) -> Result<Preview> {
    let data = fs::read(path).with_context(|| format!("Failed to open `{}`", path.display()))?;
    let decoder = webp_animation::Decoder::new(&data)
        .map_err(|err| anyhow!("Failed to read WebP: {err:?}"))?;
    let (width, height) = decoder.dimensions();
    let (width, height) = (width as usize, height as usize);

    let mut frames = Vec::new();
    // Timestamps are when a frame ends.
    let mut start_ms = 0;
    for frame in decoder.into_iter().take(max_frames) {
        use rgb::FromSlice;
        let img = ImgRef::new(frame.data().as_rgba(), width, height);
        let (pixels, frame_width, frame_height) = downscale(img, max_pixels);
        let end_ms = frame.timestamp();
        frames.push(PreviewFrame {
            pixels: glib::Bytes::from_owned(pixels),
            width: frame_width,
            height: frame_height,
            delay_cs: ((end_ms - start_ms).max(0) / 10).min(u16::MAX as i32) as u16,
        });
        start_ms = end_ms;
    }
    Ok(Preview {
        frames,
        width,
        height,
    })
}

/// Decodes only the first frame of the GIF or WebP at `path`, downscaled to at most
/// `max_pixels`, as RGBA bytes with its width and height.
pub fn decode_thumbnail(path: &Path, max_pixels: usize) -> Result<(glib::Bytes, usize, usize)> {
    if is_webp(path) {
        let frame = decode_webp(path, max_pixels, 1)?
            .frames
            .pop()
            .context("WebP has no frames")?;
        return Ok((frame.pixels, frame.width, frame.height));
    }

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

fn open_decoder(path: &Path) -> Result<gif::Decoder<BufReader<File>>> {
    open_decoder_with(path, false)
}

fn open_decoder_with(
    path: &Path,
    skip_frame_decoding: bool,
) -> Result<gif::Decoder<BufReader<File>>> {
    let file =
        File::open(path).with_context(|| format!("Failed to open `{}`", path.display()))?;
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::Indexed);
    options.skip_frame_decoding(skip_frame_decoding);
    options
        .read_info(BufReader::new(file))
        .context("Failed to read GIF")
}

/// Nearest-neighbor downscale to at most `max_pixels`, as RGBA bytes.
pub fn downscale(img: ImgRef<'_, RGBA8>, max_pixels: usize) -> (Vec<u8>, usize, usize) {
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

#[cfg(test)]
mod tests {
    use super::*;

    const WIDTH: u16 = 160;
    const HEIGHT: u16 = 120;
    const N_FRAMES: usize = 12;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("snapgif-{name}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Writes a GIF of noise, which compresses badly, at 10 FPS.
    fn write_gif(path: &Path) {
        let palette = (0..=255u8).flat_map(|i| [i, i, i]).collect::<Vec<_>>();
        let mut encoder =
            gif::Encoder::new(File::create(path).unwrap(), WIDTH, HEIGHT, &palette).unwrap();
        let mut seed = 1u32;
        for _ in 0..N_FRAMES {
            let pixels = (0..WIDTH as usize * HEIGHT as usize)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 24) as u8
                })
                .collect::<Vec<_>>();
            let mut frame = gif::Frame::from_indexed_pixels(WIDTH, HEIGHT, pixels, None);
            frame.delay = 10;
            encoder.write_frame(&frame).unwrap();
        }
    }

    fn output(max_size: Option<u64>) -> Output {
        Output {
            format: OutputFormat::Gif,
            quality: 90,
            max_size,
        }
    }

    fn run(name: &str, edit: &Edit, max_size: Option<u64>) -> (Rendered, Preview, u64) {
        let dir = TempDir::new(name);
        let src = dir.0.join("in.gif");
        let dst = dir.0.join("out.gif");
        write_gif(&src);
        let src_size = fs::metadata(&src).unwrap().len();

        let rendered = render(&src, &dst, edit, output(max_size), &Arc::default()).unwrap();

        assert_eq!(fs::metadata(&dst).unwrap().len(), rendered.size);
        // No temporary files are left behind.
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
        (rendered, decode_preview(&dst, usize::MAX).unwrap(), src_size)
    }

    fn duration_cs(preview: &Preview) -> u32 {
        preview.frames.iter().map(|f| f.delay_cs as u32).sum()
    }

    #[test]
    fn unchanged_is_copied() {
        let (rendered, preview, src_size) = run("copy", &Edit::default(), None);
        assert_eq!(rendered.size, src_size);
        assert_eq!(preview.frames.len(), N_FRAMES);
    }

    #[test]
    fn quality_alone_is_applied() {
        let dir = TempDir::new("quality");
        let (src, dst) = (dir.0.join("in.gif"), dir.0.join("out.gif"));
        write_gif(&src);
        let edit = Edit {
            is_reencoded: true,
            ..Default::default()
        };
        let low_quality = Output {
            quality: 10,
            ..output(None)
        };
        let rendered = render(&src, &dst, &edit, low_quality, &Arc::default()).unwrap();
        assert!(rendered.size < fs::metadata(&src).unwrap().len());
        let preview = decode_preview(&dst, usize::MAX).unwrap();
        assert_eq!(preview.frames.len(), N_FRAMES);
    }

    #[test]
    fn crops() {
        let edit = Edit {
            crop: Some(Crop {
                x: 100,
                y: 20,
                width: 60,
                height: 50,
            }),
            ..Default::default()
        };
        let (_, preview, _) = run("crop", &edit, None);
        assert_eq!((preview.width, preview.height), (60, 50));
        assert_eq!(preview.frames.len(), N_FRAMES);
    }

    #[test]
    fn deletes_frames() {
        let mut keep = vec![true; N_FRAMES];
        keep[0] = false;
        keep[4..8].fill(false);
        let edit = Edit {
            keep,
            ..Default::default()
        };
        let (_, preview, _) = run("delete", &edit, None);
        assert_eq!(preview.frames.len(), N_FRAMES - 5);
        assert!(duration_cs(&preview).abs_diff(70) <= 5);
    }

    #[test]
    fn changes_speed() {
        for (speed, expected_cs) in [(2.0, 60), (0.5, 240)] {
            let edit = Edit {
                speed,
                ..Default::default()
            };
            let (_, preview, _) = run(&format!("speed-{speed}"), &edit, None);
            assert_eq!(preview.frames.len(), N_FRAMES);
            assert!(duration_cs(&preview).abs_diff(expected_cs) <= 5);
        }
    }

    #[test]
    fn fits_max_size() {
        for divisor in [2, 6] {
            let (_, _, src_size) = run("size", &Edit::default(), None);
            let max_size = src_size / divisor;
            let (rendered, _, _) = run(
                &format!("fit-{divisor}"),
                &Edit::default(),
                Some(max_size),
            );
            assert!(rendered.is_fitting);
            assert!(rendered.size <= max_size);
            // Shouldn't lower the quality far more than needed.
            assert!(rendered.size > max_size / 4, "{rendered:?} {max_size}");
        }
    }

    #[test]
    fn impossible_max_size_gives_smallest() {
        let (rendered, _, src_size) = run("impossible", &Edit::default(), Some(10));
        assert!(!rendered.is_fitting);
        assert!(rendered.size < src_size);
    }

    #[test]
    fn cancelling_keeps_the_original() {
        let dir = TempDir::new("cancel");
        let path = dir.0.join("in.gif");
        write_gif(&path);
        let original = fs::read(&path).unwrap();

        let progress = Arc::new(Progress::default());
        progress.is_cancelled.store(true, Ordering::Relaxed);
        let edit = Edit {
            speed: 2.0,
            ..Default::default()
        };
        let err = render(&path, &path, &edit, output(None), &progress).unwrap_err();
        assert!(err.is::<Cancelled>());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    /// Writes a GIF where each frame has a different gray, dark to bright.
    fn write_gradient_gif(path: &Path, width: u16, height: u16, n_frames: usize) {
        let palette = (0..=255u8).flat_map(|i| [i, i, i]).collect::<Vec<_>>();
        let mut encoder =
            gif::Encoder::new(File::create(path).unwrap(), width, height, &palette).unwrap();
        for i in 0..n_frames {
            let gray = (i * 255 / (n_frames - 1)) as u8;
            let pixels = vec![gray; width as usize * height as usize];
            let mut frame = gif::Frame::from_indexed_pixels(width, height, pixels, None);
            frame.delay = 10;
            encoder.write_frame(&frame).unwrap();
        }
    }

    fn grays(preview: &Preview) -> Vec<i32> {
        preview.frames.iter().map(|f| f.pixels[0] as i32).collect()
    }

    fn indexes(steps: &[Step]) -> Vec<usize> {
        steps.iter().map(|step| step.index).collect()
    }

    #[test]
    fn schedules_orders() {
        let with_order = |order| Edit {
            order,
            keep: vec![true, false, true, true, true],
            ..Default::default()
        };
        let run = |order| schedule(&[10; 5], &with_order(order), 2.0);
        assert_eq!(indexes(&run(Order::Forward).0), [0, 2, 3, 4]);
        assert_eq!(indexes(&run(Order::Reverse).0), [4, 3, 2, 0]);
        let (steps, duration) = run(Order::Boomerang);
        assert_eq!(indexes(&steps), [0, 2, 3, 4, 3, 2]);
        assert_eq!(duration, 60.0);

        // Short ones don't break.
        for n in 0..3 {
            let edit = Edit {
                order: Order::Boomerang,
                ..Default::default()
            };
            assert_eq!(schedule(&vec![10; n], &edit, 2.0).0.len(), n);
        }
    }

    #[test]
    fn schedule_drops_frames_evenly() {
        // 20 FPS to 15 FPS.
        let (steps, duration) = schedule(&[5; 40], &Edit::default(), 100.0 / 15.0);
        assert_eq!(steps.len(), 30);
        assert_eq!(duration, 200.0);
        // Never closer together than GIFs can show.
        let edit = Edit {
            speed: 4.0,
            ..Default::default()
        };
        let (steps, _) = schedule(&[2; 40], &edit, 2.0);
        assert!(steps.windows(2).all(|p| p[1].pts_cs - p[0].pts_cs > 1.98));
    }

    #[test]
    fn plays_backwards() {
        let dir = TempDir::new("order");
        let src = dir.0.join("in.gif");
        write_gradient_gif(&src, 64, 48, 8);
        for order in [Order::Reverse, Order::Boomerang] {
            let dst = dir.0.join("out.gif");
            let edit = Edit {
                order,
                ..Default::default()
            };
            render(&src, &dst, &edit, output(None), &Arc::default()).unwrap();
            let grays = grays(&decode_preview(&dst, usize::MAX).unwrap());
            let expected = match order {
                Order::Boomerang => vec![0, 1, 2, 3, 4, 5, 6, 7, 6, 5, 4, 3, 2, 1],
                _ => vec![7, 6, 5, 4, 3, 2, 1, 0],
            };
            assert_eq!(grays.len(), expected.len());
            for (gray, step) in grays.iter().zip(expected) {
                assert!((gray - step * 255 / 7).abs() < 20, "{grays:?}");
            }
        }
    }

    #[test]
    fn resizes_and_loops() {
        let edit = Edit {
            width: Some(80),
            plays: Some(3),
            ..Default::default()
        };
        let dir = TempDir::new("resize");
        let (src, dst) = (dir.0.join("in.gif"), dir.0.join("out.gif"));
        write_gif(&src);
        render(&src, &dst, &edit, output(None), &Arc::default()).unwrap();
        let mut decoder = open_decoder(&dst).unwrap();
        assert_eq!((decoder.width(), decoder.height()), (80, 60));
        decoder.next_frame_info().unwrap();
        assert_eq!(decoder.repeat(), gif::Repeat::Finite(2));
    }

    #[test]
    fn large_gifs_keep_their_size() {
        let dir = TempDir::new("large");
        let (src, dst) = (dir.0.join("in.gif"), dir.0.join("out.gif"));
        write_gradient_gif(&src, 1280, 720, 3);
        let edit = Edit {
            speed: 2.0,
            ..Default::default()
        };
        render(&src, &dst, &edit, output(None), &Arc::default()).unwrap();
        let decoder = open_decoder(&dst).unwrap();
        assert_eq!((decoder.width(), decoder.height()), (1280, 720));
    }

    #[test]
    fn draws_overlays() {
        let dir = TempDir::new("overlay");
        let src = dir.0.join("in.gif");
        write_gradient_gif(&src, 64, 48, 4);
        let edit = Edit {
            overlays: vec![Overlay {
                img: ImgVec::new(vec![RGBA8::new(255, 0, 0, 255); 100], 10, 10),
                x: 60,
                y: 4,
                frames: 0..2,
            }],
            ..Default::default()
        };
        let red = RGBA8::new(255, 0, 0, 255);
        let frame = decode_frame(&src, &edit, 1).unwrap();
        assert_eq!(frame[(63u32, 4u32)], red);
        assert_ne!(frame[(59u32, 4u32)], red);
        assert_ne!(frame[(63u32, 14u32)], red);
        let frame = decode_frame(&src, &edit, 2).unwrap();
        assert_ne!(frame[(63u32, 4u32)], red);
    }

    #[test]
    fn writes_webp() {
        let dir = TempDir::new("webp");
        let (src, dst) = (dir.0.join("in.gif"), dir.0.join("out.webp"));
        write_gradient_gif(&src, 64, 48, 6);
        let edit = Edit {
            order: Order::Reverse,
            width: Some(32),
            ..Default::default()
        };
        let output = Output {
            format: OutputFormat::WebP,
            ..output(None)
        };
        render(&src, &dst, &edit, output, &Arc::default()).unwrap();
        let preview = decode_preview(&dst, usize::MAX).unwrap();
        assert_eq!((preview.width, preview.height), (32, 24));
        assert_eq!(duration_cs(&preview), 60);
        let grays = grays(&preview);
        assert_eq!(grays.len(), 6);
        assert!(grays.is_sorted_by(|a, b| a > b), "{grays:?}");
        decode_thumbnail(&dst, 100).unwrap();
    }

    #[test]
    fn estimates_size() {
        let dir = TempDir::new("estimate");
        let (src, dst) = (dir.0.join("in.gif"), dir.0.join("out.gif"));
        // A noisy square moving over a flat background, like a small animation.
        let palette = (0..=255u8).flat_map(|i| [i, i, i]).collect::<Vec<_>>();
        let mut encoder =
            gif::Encoder::new(File::create(&src).unwrap(), 160, 120, &palette).unwrap();
        for i in 0..60usize {
            let pixels = (0..160 * 120usize)
                .map(|p| {
                    let (x, y) = (p % 160, p / 160);
                    let is_inside = (i * 2..i * 2 + 30).contains(&x) && (40..70).contains(&y);
                    if is_inside { (p * 7919 % 251) as u8 } else { 200 }
                })
                .collect::<Vec<_>>();
            let mut frame = gif::Frame::from_indexed_pixels(160, 120, pixels, None);
            frame.delay = 10;
            encoder.write_frame(&frame).unwrap();
        }
        drop(encoder);

        let edit = Edit {
            speed: 1.5,
            ..Default::default()
        };
        let estimate = estimate_size(&src, &edit, output(None), &Arc::default()).unwrap();
        let actual = render(&src, &dst, &edit, output(None), &Arc::default())
            .unwrap()
            .size;
        let ratio = estimate as f64 / actual as f64;
        assert!((0.6..1.6).contains(&ratio), "{estimate} {actual}");
    }
}
