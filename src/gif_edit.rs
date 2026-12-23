//! Rendering edited GIFs, and fitting them into a maximum file size.
//!
//! Everything here blocks and must run on a worker thread.

use std::{
    fs::{self, File},
    io::{BufReader, BufWriter, Write},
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

/// How often to re-encode at most to get below the maximum size.
const MAX_ATTEMPTS: usize = 8;
/// Below this quality it looks better to shrink the picture instead.
const FITTED_QUALITY: u8 = 70;
/// Frame interval used when much has to be saved, i.e. 10 FPS.
const FITTED_INTERVAL_CS: f64 = 10.0;
const MIN_FITTED_WIDTH: f64 = 64.0;

/// A rectangle in pixels of the GIF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

#[derive(Debug, Clone)]
pub struct Edit {
    /// Whether to keep each frame. Frames past the end are kept.
    pub keep: Vec<bool>,
    pub crop: Option<Crop>,
    pub speed: f64,
}

impl Default for Edit {
    fn default() -> Self {
        Self {
            keep: Vec::new(),
            crop: None,
            speed: 1.0,
        }
    }
}

impl Edit {
    pub fn is_unchanged(&self) -> bool {
        self.keep.iter().all(|keep| *keep) && self.crop.is_none() && self.speed == 1.0
    }

    fn keeps(&self, index: usize) -> bool {
        self.keep.get(index).copied().unwrap_or(true)
    }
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
    quality: u8,
    max_size: Option<u64>,
    progress: &Arc<Progress>,
) -> Result<Rendered> {
    let src_size = fs::metadata(src)
        .with_context(|| format!("Failed to read `{}`", src.display()))?
        .len();
    let is_unchanged = edit.is_unchanged();

    if is_unchanged && max_size.is_none_or(|max_size| src_size <= max_size) {
        if src != dst {
            fs::copy(src, dst).with_context(|| format!("Failed to create `{}`", dst.display()))?;
        }
        return Ok(Rendered {
            size: src_size,
            is_fitting: true,
        });
    }

    let min_scale = (MIN_FITTED_WIDTH / source_width(src, edit)? as f64).min(1.0);
    let mut params = Params {
        quality,
        scale: 1.0,
        min_interval_cs: MIN_DELAY_CS as f64,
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
        encode(src, &attempt_path.0, edit, params, progress)?;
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
            best = Some(Rendered { size, is_fitting });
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

fn source_width(src: &Path, edit: &Edit) -> Result<usize> {
    Ok(match edit.crop {
        Some(crop) => crop.width,
        None => open_decoder(src)?.width() as usize,
    })
}

fn encode(
    src: &Path,
    dst: &Path,
    edit: &Edit,
    params: Params,
    progress: &Arc<Progress>,
) -> Result<()> {
    progress.written.store(0, Ordering::Relaxed);
    progress.added.store(0, Ordering::Relaxed);

    let width = (params.scale < 1.0)
        .then(|| -> Result<u32> {
            let width = source_width(src, edit)? as f64 * params.scale;
            Ok((width.round() as u32).max(1))
        })
        .transpose()?;
    let settings = gifski::Settings {
        quality: params.quality.clamp(1, 100),
        width,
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

    let feed_res = feed_frames(src, edit, params.min_interval_cs, &collector, progress);
    // Ends the input so the writer can finish.
    drop(collector);
    let write_res = writer_thread
        .join()
        .map_err(|_| anyhow!("GIF writer thread panicked"))?;

    if progress.is_cancelled.load(Ordering::Relaxed) {
        return Err(Cancelled::new("GIF rendering").into());
    }
    // If the writer fails, adding frames fails too, with a less useful error.
    write_res.and(feed_res)
}

/// Decodes the GIF at `src` and adds the edited frames to `collector`.
fn feed_frames(
    src: &Path,
    edit: &Edit,
    min_interval_cs: f64,
    collector: &gifski::Collector,
    progress: &Progress,
) -> Result<()> {
    let mut decoder = open_decoder(src)?;
    let mut screen = gif_dispose::Screen::new_decoder(&decoder);

    let mut index = 0;
    let mut n_added = 0;
    let mut pts_cs = 0.0;
    let mut last_added_cs = f64::NEG_INFINITY;
    while let Some(frame) = decoder.read_next_frame().context("Failed to decode GIF")? {
        if progress.is_cancelled.load(Ordering::Relaxed) {
            return Err(Cancelled::new("GIF rendering").into());
        }

        let delay_cs = normalize_delay(frame.delay);
        // Dropped frames are still needed to draw the following ones.
        screen.blit_frame(frame).context("Failed to decode GIF frame")?;

        if edit.keeps(index) {
            // Tolerate rounding, or every other frame could get dropped.
            if pts_cs - last_added_cs >= min_interval_cs - 0.01 {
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
                collector
                    .add_frame_rgba(
                        n_added,
                        ImgVec::new(buf.into_owned(), width, height),
                        pts_cs / 100.0,
                    )
                    .context("Failed to add frame to GIF encoder")?;
                n_added += 1;
                progress.added.store(n_added, Ordering::Relaxed);
                last_added_cs = pts_cs;
            }
            pts_cs += delay_cs as f64 / edit.speed;
        }
        index += 1;
    }
    ensure!(n_added > 0, "No frames left");
    Ok(())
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

/// Decodes all frames, each downscaled to at most `max_pixels`.
pub fn decode_preview(path: &Path, max_pixels: usize) -> Result<Preview> {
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

fn open_decoder(path: &Path) -> Result<gif::Decoder<BufReader<File>>> {
    let file =
        File::open(path).with_context(|| format!("Failed to open `{}`", path.display()))?;
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::Indexed);
    options
        .read_info(BufReader::new(file))
        .context("Failed to read GIF")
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

    fn run(name: &str, edit: &Edit, max_size: Option<u64>) -> (Rendered, Preview, u64) {
        let dir = TempDir::new(name);
        let src = dir.0.join("in.gif");
        let dst = dir.0.join("out.gif");
        write_gif(&src);
        let src_size = fs::metadata(&src).unwrap().len();

        let rendered = render(&src, &dst, edit, 90, max_size, &Arc::default()).unwrap();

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
        let err = render(&path, &path, &edit, 90, None, &progress).unwrap_err();
        assert!(err.is::<Cancelled>());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }
}
