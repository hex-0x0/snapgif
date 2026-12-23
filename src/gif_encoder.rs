//! GIF encoding with gifski.
//!
//! Frames are pulled from an `appsink` at the end of the recording pipeline and
//! handed to gifski's collector. gifski's writer runs on its own thread and
//! uses all CPU cores, diffs consecutive frames and merges identical ones, so
//! the output is much smaller than encoding every frame independently.

use std::{
    cell::RefCell,
    fmt,
    fs::File,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

use anyhow::{Context, Result};
use futures_channel::oneshot;
use gifski::progress::ProgressReporter;
use gst::prelude::*;
use gst_video::prelude::*;
use imgref::ImgVec;
use rgb::RGBA8;

/// State shared between the main thread, the streaming thread (appsink
/// callbacks) and the gifski writer thread.
struct Shared {
    collector: Mutex<Option<gifski::Collector>>,
    first_pts: Mutex<Option<gst::ClockTime>>,
    frames_added: AtomicUsize,
    frames_written: AtomicUsize,
    aborted: AtomicBool,
}

impl Shared {
    fn end_input(&self) {
        // Dropping the collector tells the writer that no more frames will come.
        drop(self.collector.lock().unwrap().take());
    }
}

pub struct GifEncoder {
    path: PathBuf,
    shared: Arc<Shared>,
    writer: RefCell<Option<gifski::Writer>>,
    done_rx: RefCell<Option<oneshot::Receiver<Result<()>>>>,
}

impl fmt::Debug for GifEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GifEncoder")
            .field("path", &self.path)
            .field("frames_added", &self.shared.frames_added.load(Ordering::Relaxed))
            .field(
                "frames_written",
                &self.shared.frames_written.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl GifEncoder {
    /// `quality` is 1..=100. `max_width` of 0 means no limit.
    pub fn new(path: &Path, quality: u32, max_width: u32) -> Result<Self> {
        let settings = gifski::Settings {
            quality: quality.clamp(1, 100) as u8,
            // Without a width, gifski halves large GIFs.
            width: Some(if max_width > 0 { max_width } else { u16::MAX.into() }),
            ..Default::default()
        };

        let (collector, writer) =
            gifski::new(settings).context("Failed to initialize GIF encoder")?;

        Ok(Self {
            path: path.to_path_buf(),
            shared: Arc::new(Shared {
                collector: Mutex::new(Some(collector)),
                first_pts: Mutex::new(None),
                frames_added: AtomicUsize::new(0),
                frames_written: AtomicUsize::new(0),
                aborted: AtomicBool::new(false),
            }),
            writer: RefCell::new(Some(writer)),
            done_rx: RefCell::new(None),
        })
    }

    /// Creates the sink element that feeds frames into this encoder.
    pub fn make_sink(&self) -> Result<gst::Element> {
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "RGBA")
            .build();
        let appsink = gst::ElementFactory::make("appsink")
            .name("snapgif-gifski-sink")
            .property("caps", &caps)
            // Don't drop frames to keep up with the clock; gifski gets all of them.
            .property("sync", false)
            .build()?
            .downcast::<gst_app::AppSink>()
            .unwrap();

        let shared = Arc::clone(&self.shared);
        let eos_shared = Arc::clone(&self.shared);
        appsink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |appsink| {
                    let sample = appsink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    handle_sample(&shared, &sample)
                })
                .eos(move |_| {
                    tracing::debug!("GIF encoder received eos");
                    eos_shared.end_input();
                })
                .build(),
        );

        // Screen streams usually arrive as BGRx, so convert to the RGBA the
        // appsink accepts; without this the source fails with not-negotiated.
        let videoconvert = gst::ElementFactory::make("videoconvert").build()?;
        let bin = gst::Bin::builder().name("snapgif-gifski-bin").build();
        bin.add_many([&videoconvert, appsink.upcast_ref()])?;
        videoconvert.link(&appsink)?;
        let sink_pad = videoconvert.static_pad("sink").unwrap();
        bin.add_pad(&gst::GhostPad::with_target(&sink_pad)?)?;

        Ok(bin.upcast())
    }

    /// Opens the output file and starts the writer thread. Must be called
    /// before the pipeline starts producing frames, otherwise the streaming
    /// thread blocks forever.
    pub fn start(&self) -> Result<()> {
        let writer = self
            .writer
            .take()
            .context("GIF encoder was already started")?;
        let file = File::create(&self.path)
            .with_context(|| format!("Failed to create `{}`", self.path.display()))?;

        let (done_tx, done_rx) = oneshot::channel();
        self.done_rx.replace(Some(done_rx));

        let shared = Arc::clone(&self.shared);
        thread::Builder::new()
            .name("snapgif-gifski".into())
            .spawn(move || {
                let mut reporter = Reporter { shared };
                let mut out = BufWriter::new(file);
                let res = writer
                    .write(&mut out, &mut reporter)
                    .context("Failed to encode GIF")
                    .and_then(|()| out.flush().context("Failed to write GIF"));
                if let Err(err) = &res {
                    tracing::debug!("GIF writer finished with error: {:?}", err);
                }
                let _ = done_tx.send(res);
            })
            .context("Failed to spawn GIF writer thread")?;

        Ok(())
    }

    /// Frames `(written, received)` so far.
    pub fn frames(&self) -> (usize, usize) {
        (
            self.shared.frames_written.load(Ordering::Relaxed),
            self.shared.frames_added.load(Ordering::Relaxed),
        )
    }

    /// Encoding progress in percent, if any frame was received yet. Never
    /// reports 100 as the last frames are still being written until `wait`
    /// resolves.
    pub fn progress(&self) -> Option<u8> {
        let added = self.shared.frames_added.load(Ordering::Relaxed);
        if added == 0 {
            return None;
        }
        let written = self.shared.frames_written.load(Ordering::Relaxed);
        Some(((written * 100 / added) as u8).min(99))
    }

    /// Waits until the GIF is completely written. The pipeline must have
    /// reached eos (or `cancel` must have been called) for this to resolve.
    pub async fn wait(&self) -> Result<()> {
        let done_rx = self
            .done_rx
            .take()
            .context("GIF encoder was not started or already awaited")?;
        done_rx
            .await
            .context("GIF writer thread exited unexpectedly")?
    }

    /// Aborts encoding. Never blocks the calling thread.
    pub fn cancel(&self) {
        self.shared.aborted.store(true, Ordering::Relaxed);

        // If the streaming thread holds the lock, it is blocked in
        // `add_frame_rgba` because the writer is busy. The writer then sees the
        // abort flag on its next frame and exits, which unblocks the streaming
        // thread; dropping the collector isn't needed in that case.
        if let Ok(mut collector) = self.shared.collector.try_lock() {
            drop(collector.take());
        }
    }
}

fn handle_sample(shared: &Shared, sample: &gst::Sample) -> Result<gst::FlowSuccess, gst::FlowError> {
    if shared.aborted.load(Ordering::Relaxed) {
        return Err(gst::FlowError::Flushing);
    }

    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
    let caps = sample.caps().ok_or(gst::FlowError::NotNegotiated)?;
    let info = gst_video::VideoInfo::from_caps(caps).map_err(|_| gst::FlowError::NotNegotiated)?;

    let Some(pts) = buffer.pts() else {
        tracing::warn!("Dropping GIF frame without timestamp");
        return Ok(gst::FlowSuccess::Ok);
    };
    let first_pts = *shared.first_pts.lock().unwrap().get_or_insert(pts);
    let pts_secs = pts.saturating_sub(first_pts).nseconds() as f64 / 1e9;

    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
        .map_err(|_| gst::FlowError::Error)?;
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    let stride = frame.plane_stride()[0] as usize;
    let data = frame.plane_data(0).map_err(|_| gst::FlowError::Error)?;

    let mut pixels = Vec::with_capacity(width * height);
    for row in data.chunks(stride).take(height) {
        pixels.extend(
            row[..width * 4]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&[r, g, b, a]| RGBA8::new(r, g, b, a)),
        );
    }
    drop(frame);

    let index = shared.frames_added.fetch_add(1, Ordering::Relaxed);

    // This blocks while gifski's internal queue is full, which applies
    // backpressure to the pipeline instead of buffering unbounded raw frames.
    let collector = shared.collector.lock().unwrap();
    let Some(collector) = collector.as_ref() else {
        return Err(gst::FlowError::Eos);
    };
    collector
        .add_frame_rgba(index, ImgVec::new(pixels, width, height), pts_secs)
        .map_err(|err| {
            if shared.aborted.load(Ordering::Relaxed) {
                gst::FlowError::Flushing
            } else {
                tracing::error!("Failed to add frame to GIF encoder: {:?}", err);
                gst::FlowError::Error
            }
        })?;

    Ok(gst::FlowSuccess::Ok)
}

struct Reporter {
    shared: Arc<Shared>,
}

impl ProgressReporter for Reporter {
    fn increase(&mut self) -> bool {
        self.shared.frames_written.fetch_add(1, Ordering::Relaxed);
        !self.shared.aborted.load(Ordering::Relaxed)
    }
}
