use anyhow::{Context, Ok, Result, bail, ensure};
use gst::prelude::*;
use gtk::graphene::Rect;

use std::{
    os::unix::io::RawFd,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    area_selector::SelectAreaData,
    device::{self, DeviceClass},
    pause::PauseControl,
    profile::Profile,
    screencast_portal::Stream,
};

const AUDIO_SAMPLE_RATE: i32 = 48_000;

#[derive(Debug)]
#[must_use]
pub struct PipelineBuilder {
    file_path: PathBuf,
    framerate: gst::Fraction,
    profile: Profile,
    fd: RawFd,
    streams: Vec<Stream>,
    record_desktop_audio: bool,
    record_microphone: bool,
    select_area_data: Option<SelectAreaData>,
    sink: Option<gst::Element>,
    pause_control: Option<PauseControl>,
}

impl PipelineBuilder {
    pub fn new(
        file_path: PathBuf,
        framerate: gst::Fraction,
        profile: Profile,
        fd: RawFd,
        streams: Vec<Stream>,
    ) -> Self {
        Self {
            file_path,
            framerate,
            profile,
            fd,
            streams,
            record_desktop_audio: false,
            record_microphone: false,
            select_area_data: None,
            sink: None,
            pause_control: None,
        }
    }

    pub fn record_desktop_audio(&mut self, record_desktop_audio: bool) -> &mut Self {
        self.record_desktop_audio = record_desktop_audio;
        self
    }

    pub fn record_microphone(&mut self, record_microphone: bool) -> &mut Self {
        self.record_microphone = record_microphone;
        self
    }

    pub fn select_area_data(&mut self, data: SelectAreaData) -> &mut Self {
        self.select_area_data = Some(data);
        self
    }

    /// Lets `pause_control` pause the recording.
    pub fn pause_control(&mut self, pause_control: PauseControl) -> &mut Self {
        self.pause_control = Some(pause_control);
        self
    }

    /// Uses `sink` instead of a filesink writing to `file_path`.
    pub fn sink(&mut self, sink: gst::Element) -> &mut Self {
        self.sink = Some(sink);
        self
    }

    /// Builds the pipeline.
    ///
    ///                   (If has select_area_data, otherwise a size lock)
    ///                        |             |
    ///                        v             v
    /// pipewiresrc-bin -> videoscale -> videocrop -> queue -> |
    ///                                                        | -> profile.attach -> filesink
    ///                               pulsesrc-bin -> queue -> |
    pub fn build(&self) -> Result<gst::Pipeline> {
        tracing::debug!(
            file_path = %self.file_path.display(),
            framerate = ?self.framerate,
            profile = ?self.profile.id(),
            fd = self.fd,
            stream_len = self.streams.len(),
            streams = ?self.streams,
            record_desktop_audio = ?self.record_desktop_audio,
            record_microphone = ?self.record_microphone,
            select_area_data = ?self.select_area_data,
        );

        let pipeline = gst::Pipeline::new();

        let videosrc_bin = make_videosrc_bin(self.fd, &self.streams, self.framerate)
            .context("Failed to create videosrc bin")?;
        if let Some(pause_control) = &self.pause_control {
            pause_control.attach(&videosrc_bin.static_pad("src").unwrap());
        }
        let videoenc_queue = gst::ElementFactory::make("queue")
            .name("snapgif-videoenc-queue")
            .build()?;
        let filesink = if let Some(sink) = &self.sink {
            sink.clone()
        } else {
            gst::ElementFactory::make("filesink")
                .property(
                    "location",
                    self.file_path
                        .to_str()
                        .context("Could not convert file path to string")?,
                )
                .build()?
        };
        pipeline.add_many([videosrc_bin.upcast_ref(), &videoenc_queue, &filesink])?;

        if let Some(ref data) = self.select_area_data {
            let videoscale = gst::ElementFactory::make("videoscale").build()?;
            let videocrop = make_videocrop(data)?;
            pipeline.add_many([&videoscale, &videocrop])?;

            // x264enc requires even resolution.
            let (stream_width, stream_height) = data.stream_size;
            let videoscale_caps = gst::Caps::builder("video/x-raw")
                .field("width", round_to_even(stream_width))
                .field("height", round_to_even(stream_height))
                .build();

            videosrc_bin.link(&videoscale)?;
            videoscale.link_filtered(&videocrop, &videoscale_caps)?;
            videocrop.link(&videoenc_queue)?;
        } else {
            // Recorded windows can be resized, which encoders can't handle.
            let size_lock = make_size_lock(self.sink.is_none())?;
            pipeline.add(&size_lock)?;
            gst::Element::link_many([
                videosrc_bin.upcast_ref(),
                size_lock.upcast_ref(),
                &videoenc_queue,
            ])?;
        }

        let audioenc_queue = if self.record_desktop_audio || self.record_microphone {
            debug_assert!(self.profile.supports_audio());

            let pulsesrcs = [
                self.record_desktop_audio
                    .then(|| make_pulsesrc(DeviceClass::Sink, "snapgif-desktop-audio-src")),
                self.record_microphone
                    .then(|| make_pulsesrc(DeviceClass::Source, "snapgif-microphone-src")),
            ];
            let audiosrc_bin = make_audiosrc_bin(
                &pulsesrcs
                    .into_iter()
                    .flatten()
                    .collect::<Result<Vec<_>>>()?,
            )
            .context("Failed to create audiosrc bin")?;
            if let Some(pause_control) = &self.pause_control {
                pause_control.attach(&audiosrc_bin.static_pad("src").unwrap());
            }
            let audioenc_queue = gst::ElementFactory::make("queue")
                .name("snapgif-audioenc-queue")
                .build()?;

            pipeline.add_many([audiosrc_bin.upcast_ref(), &audioenc_queue])?;
            audiosrc_bin.link(&audioenc_queue)?;

            Some(audioenc_queue)
        } else {
            None
        };

        self.profile
            .attach(
                &pipeline,
                &videoenc_queue,
                audioenc_queue.as_ref(),
                &filesink,
            )
            .with_context(|| {
                format!(
                    "Failed to attach profile `{}` to pipeline",
                    self.profile.id()
                )
            })?;

        Ok(pipeline)
    }
}

/// Creates a bin that keeps the size of the first frame for the whole stream.
/// Later frames of other sizes are scaled to fit, with borders if needed.
///
/// Some encoders, e.g. x264enc, need an even size.
fn make_size_lock(is_even: bool) -> Result<gst::Bin> {
    let videoscale = gst::ElementFactory::make("videoscale")
        .property("add-borders", true)
        .build()?;
    let capsfilter = gst::ElementFactory::make("capsfilter").build()?;

    let bin = gst::Bin::builder().name("snapgif-size-lock-bin").build();
    bin.add_many([&videoscale, &capsfilter])?;
    videoscale.link(&capsfilter)?;

    let sink_pad = videoscale.static_pad("sink").unwrap();
    let is_locked = AtomicBool::new(false);
    let capsfilter_weak = capsfilter.downgrade();
    sink_pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let Some(event) = info.event()
            && let gst::EventView::Caps(caps) = event.view()
            && let Some(structure) = caps.caps().structure(0)
            && let (Result::Ok(width), Result::Ok(height)) =
                (structure.get::<i32>("width"), structure.get::<i32>("height"))
            && let Some(capsfilter) = capsfilter_weak.upgrade()
            && !is_locked.swap(true, Ordering::Relaxed)
        {
            let (width, height) = if is_even {
                (round_to_even(width).max(2), round_to_even(height).max(2))
            } else {
                (width, height)
            };
            capsfilter.set_property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", width)
                    .field("height", height)
                    .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                    .build(),
            );
        }
        gst::PadProbeReturn::Ok
    });

    bin.add_pad(&gst::GhostPad::with_target(&sink_pad)?)?;
    let src_pad = capsfilter.static_pad("src").unwrap();
    bin.add_pad(&gst::GhostPad::with_target(&src_pad)?)?;

    Ok(bin)
}

fn make_pipewiresrc(fd: RawFd, path: &str) -> Result<gst::Element> {
    let src = gst::ElementFactory::make("pipewiresrc")
        .property("fd", fd)
        .property("path", path)
        .property("do-timestamp", true)
        .property("provide-clock", false)
        .property("keepalive-time", 1000)
        .property("resend-last", true)
        .build()?;

    Ok(src)
}

fn make_videoflip() -> Result<gst::Element> {
    let videoflip = gst::ElementFactory::make("videoflip")
        .property_from_str("video-direction", "auto")
        .build()?;

    Ok(videoflip)
}

/// Create a videocrop element that computes the crop from the given coordinates
/// and size.
fn make_videocrop(data: &SelectAreaData) -> Result<gst::Element> {
    let SelectAreaData {
        selection,
        paintable_rect,
        stream_size,
    } = data;

    let (stream_width, stream_height) = stream_size;
    let scale_factor_h = *stream_width as f32 / paintable_rect.width();
    let scale_factor_v = *stream_height as f32 / paintable_rect.height();

    if scale_factor_h != scale_factor_v {
        tracing::warn!(
            scale_factor_h,
            scale_factor_v,
            "Scale factors of horizontal and vertical are unequal"
        );
    }

    // Both paintable and selection position are relative to the widget coordinates.
    // To get the absolute position and so correct crop values, subtract the paintable
    // rect's position from the selection rect.
    let old_selection_rect = selection.rect();
    let selection_rect_scaled = Rect::new(
        old_selection_rect.x() - paintable_rect.x(),
        old_selection_rect.y() - paintable_rect.y(),
        old_selection_rect.width(),
        old_selection_rect.height(),
    )
    .scale(scale_factor_h, scale_factor_v);

    let raw_top_crop = selection_rect_scaled.y();
    let raw_left_crop = selection_rect_scaled.x();
    let raw_right_crop =
        *stream_width as f32 - (selection_rect_scaled.width() + selection_rect_scaled.x());
    let raw_bottom_crop =
        *stream_height as f32 - (selection_rect_scaled.height() + selection_rect_scaled.y());

    tracing::debug!(raw_top_crop, raw_left_crop, raw_right_crop, raw_bottom_crop);

    // The frame is scaled to even dimensions before cropping (see `build`).
    let (left_crop, right_crop) = fit_crop(
        round_to_even_f32(raw_left_crop),
        round_to_even_f32(raw_right_crop),
        round_to_even(*stream_width),
    );
    let (top_crop, bottom_crop) = fit_crop(
        round_to_even_f32(raw_top_crop),
        round_to_even_f32(raw_bottom_crop),
        round_to_even(*stream_height),
    );

    tracing::debug!(top_crop, left_crop, right_crop, bottom_crop);

    // x264enc requires even resolution.
    let crop = gst::ElementFactory::make("videocrop")
        .property("top", top_crop)
        .property("left", left_crop)
        .property("right", right_crop)
        .property("bottom", bottom_crop)
        .build()?;
    Ok(crop)
}

/// Creates a bin with a src pad for multiple pipewire streams.
///
/// Single stream:
///
/// pipewiresrc -> videoflip -> videorate
///
/// Multiple streams:
///
/// pipewiresrc1 -> videoflip -> |
///                              |
/// pipewiresrc2 -> videoflip -> | -> compositor -> videorate
///                              |
/// pipewiresrcn -> videoflip -> |
pub fn make_videosrc_bin(
    fd: RawFd,
    streams: &[Stream],
    framerate: gst::Fraction,
) -> Result<gst::Bin> {
    // TODO Create a bin that hotswaps compositor depending whether gl is supported or not.

    let bin = gst::Bin::builder().name("snapgif-pipewiresrc-bin").build();

    let videorate = gst::ElementFactory::make("videorate")
        .property("skip-to-first", true)
        .build()?;
    let videorate_capsfilter = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("framerate", framerate)
                .build(),
        )
        .build()?;
    bin.add_many([&videorate, &videorate_capsfilter])?;
    videorate.link(&videorate_capsfilter)?;

    match streams {
        [] => bail!("No streams provided"),
        [stream] => {
            let pipewiresrc = make_pipewiresrc(fd, &stream.node_id().to_string())?;
            let videoflip = make_videoflip()?;
            bin.add_many([&pipewiresrc, &videoflip])?;
            gst::Element::link_many([&pipewiresrc, &videoflip, &videorate])?;
        }
        streams => {
            let compositor = gst::ElementFactory::make("compositor").build()?;
            bin.add(&compositor)?;
            compositor.link(&videorate)?;

            let mut last_pos = 0;
            for stream in streams {
                let pipewiresrc = make_pipewiresrc(fd, &stream.node_id().to_string())?;
                let videoflip = make_videoflip()?;
                bin.add_many([&pipewiresrc, &videoflip])?;
                pipewiresrc.link(&videoflip)?;

                let compositor_sink_pad = compositor
                    .request_pad_simple("sink_%u")
                    .context("Failed to request sink_%u pad from compositor")?;
                compositor_sink_pad.set_property("xpos", last_pos);
                videoflip
                    .static_pad("src")
                    .unwrap()
                    .link(&compositor_sink_pad)?;

                let (stream_width, _) = stream.size().unwrap();
                last_pos += stream_width;
            }
        }
    }

    let src_pad = videorate_capsfilter.static_pad("src").unwrap();
    bin.add_pad(&gst::GhostPad::with_target(&src_pad)?)?;

    Ok(bin)
}

/// Creates a new audio src element with the given name.
///
/// If the class is already a source, it will return the device name as is,
/// otherwise, if it is a sink, it will append `.monitor` to the device name.
fn make_pulsesrc(class: DeviceClass, element_name: &str) -> Result<gst::Element> {
    let device = device::find_default(class)?;

    let pulsesrc = gst::ElementFactory::make("pulsesrc")
        .name(element_name)
        .property("provide-clock", false)
        .property("do-timestamp", true)
        .build()?;

    match class {
        DeviceClass::Sink => {
            let pulsesink = device.create_element(None)?;
            let device_name = pulsesink
                .property::<Option<String>>("device")
                .context("No device name")?;
            ensure!(!device_name.is_empty(), "Empty device name");

            let monitor_name = format!("{}.monitor", device_name);
            pulsesrc.set_property("device", &monitor_name);

            tracing::debug!("Found desktop audio with name `{}`", monitor_name);
        }
        DeviceClass::Source => {
            device.reconfigure_element(&pulsesrc)?;

            let device_name = pulsesrc
                .property::<Option<String>>("device")
                .context("No device name")?;
            ensure!(!device_name.is_empty(), "Empty device name");

            tracing::debug!("Found microphone with name `{}`", device_name);
        }
    }

    Ok(pulsesrc)
}

/// Creates a bin with a src pad for a pulse audio device
///
/// pulsesrc1 -> audiorate -> |
///                           |
/// pulsesrc2 -> audiorate -> | -> audiomixer
///                           |
/// pulsesrcn -> audiorate -> |
fn make_audiosrc_bin<'a>(
    pulsesrcs: impl IntoIterator<Item = &'a gst::Element>,
) -> Result<gst::Bin> {
    let bin = gst::Bin::builder().name("snapgif-pulsesrc-bin").build();

    let caps = gst::Caps::builder_full()
        .structure(
            gst::Structure::builder("audio/x-raw")
                .field("rate", AUDIO_SAMPLE_RATE)
                .field("channels", 2)
                .build(),
        )
        .structure(
            gst::Structure::builder("audio/x-raw")
                .field("rate", AUDIO_SAMPLE_RATE)
                .field("channels", 1)
                .build(),
        )
        .build();

    let audiomixer = gst::ElementFactory::make("audiomixer")
        .property("latency", gst::ClockTime::from_seconds(2))
        .build()?;
    let audiomixer_capsfilter = gst::ElementFactory::make("capsfilter")
        .property("caps", &caps)
        .build()?;
    bin.add_many([&audiomixer, &audiomixer_capsfilter])?;
    audiomixer.link(&audiomixer_capsfilter)?;

    let src_pad = audiomixer_capsfilter.static_pad("src").unwrap();
    bin.add_pad(&gst::GhostPad::with_target(&src_pad)?)?;

    for pulsesrc in pulsesrcs {
        let audiorate = gst::ElementFactory::make("audiorate")
            .property("skip-to-first", true)
            .build()?;

        bin.add_many([pulsesrc, &audiorate])?;
        pulsesrc.link_filtered(&audiorate, &caps)?;
        audiorate.link_pads(None, &audiomixer, Some("sink_%u"))?;
    }

    Ok(bin)
}

fn round_to_even(number: i32) -> i32 {
    number / 2 * 2
}

fn round_to_even_f32(number: f32) -> i32 {
    (number / 2.0).round() as i32 * 2
}

/// Smallest width or height left after cropping. Must be even.
const MIN_CROPPED_SIZE: i32 = 2;

/// Clamps the crops from both ends of a `size`-long side (all even) so at least
/// `MIN_CROPPED_SIZE` remains. Cropping everything makes videocrop fail to
/// negotiate, which stops the recording with a `not-negotiated` error.
fn fit_crop(start: i32, end: i32, size: i32) -> (i32, i32) {
    let max_total = (size - MIN_CROPPED_SIZE).max(0);
    let start = start.clamp(0, max_total);
    let end = end.clamp(0, max_total - start);
    (start, end)
}

#[cfg(test)]
mod test {
    use super::*;

    macro_rules! assert_even {
        ($number:expr) => {
            assert_eq!($number % 2, 0)
        };
    }

    #[test]
    fn odd_round_to_even() {
        assert_even!(round_to_even(5));
        assert_even!(round_to_even(101));
    }

    #[test]
    fn odd_round_to_even_f32() {
        assert_even!(round_to_even_f32(3.0));
        assert_even!(round_to_even_f32(99.0));
    }

    #[test]
    fn even_round_to_even() {
        assert_even!(round_to_even(50));
        assert_even!(round_to_even(4));
    }

    #[test]
    fn even_round_to_even_f32() {
        assert_even!(round_to_even_f32(300.0));
        assert_even!(round_to_even_f32(6.0));
    }

    #[test]
    fn size_lock_keeps_first_size() {
        gst::init().unwrap();

        let caps = |width: i32, height: i32| {
            gst::Caps::builder("video/x-raw")
                .field("format", "RGBA")
                .field("width", width)
                .field("height", height)
                .field("framerate", gst::Fraction::new(10, 1))
                .build()
        };
        let appsrc = gst_app::AppSrc::builder()
            .format(gst::Format::Time)
            .caps(&caps(101, 60))
            .build();
        let size_lock = make_size_lock(true).unwrap();
        let appsink = gst_app::AppSink::builder().sync(false).build();
        let pipeline = gst::Pipeline::new();
        pipeline
            .add_many([
                appsrc.upcast_ref::<gst::Element>(),
                size_lock.upcast_ref(),
                appsink.upcast_ref(),
            ])
            .unwrap();
        gst::Element::link_many([
            appsrc.upcast_ref::<gst::Element>(),
            size_lock.upcast_ref(),
            appsink.upcast_ref(),
        ])
        .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        for (index, (width, height)) in [(101, 60), (40, 90), (300, 200)].into_iter().enumerate() {
            appsrc.set_caps(Some(&caps(width, height)));
            let mut buffer = gst::Buffer::with_size((width * height * 4) as usize).unwrap();
            buffer
                .get_mut()
                .unwrap()
                .set_pts(gst::ClockTime::from_mseconds(index as u64 * 100));
            appsrc.push_buffer(buffer).unwrap();
        }
        appsrc.end_of_stream().unwrap();

        for _ in 0..3 {
            let sample = appsink
                .try_pull_sample(gst::ClockTime::from_seconds(10))
                .expect("frame should pass the size lock");
            let structure = sample.caps().unwrap().structure(0).unwrap();
            assert_eq!(structure.get::<i32>("width").unwrap(), 100);
            assert_eq!(structure.get::<i32>("height").unwrap(), 60);
        }
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn fit_crop_leaves_area() {
        // Untouched when the crop fits.
        assert_eq!(fit_crop(100, 200, 1920), (100, 200));
        // A zero-width selection keeps the minimum size.
        assert_eq!(fit_crop(960, 960, 1920), (960, 958));
        // Crops past the frame are clamped.
        assert_eq!(fit_crop(2000, 500, 1920), (1918, 0));
        assert_eq!(fit_crop(-4, -6, 1920), (0, 0));
        for (start, end, size) in [(960, 960, 1920), (1000, 1000, 1366), (0, 4000, 768)] {
            let (start, end) = fit_crop(start, end, size);
            assert!(size - start - end >= MIN_CROPPED_SIZE);
            assert_even!(start);
            assert_even!(end);
        }
    }

    #[test]
    fn float_round_to_even_f32() {
        assert_even!(round_to_even_f32(5.3));
        assert_even!(round_to_even_f32(2.9));
    }
}
