//! Converting an existing video file into a GIF with gifski.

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

use crate::{cancelled::Cancelled, gif_encoder::GifEncoder, settings::Settings};

const CANCEL_RESPONSE_ID: &str = "cancel";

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

/// Converts `input` to a GIF at `output`, showing a progress dialog on
/// `parent`. Returns the duration of the GIF.
///
/// Fails with [`Cancelled`] if the user cancels.
pub async fn convert(
    parent: &impl IsA<gtk::Widget>,
    input: &gio::File,
    output: &Path,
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
        .heading(gettext("Converting to GIF…"))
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
        move |_, message| {
            use gst::MessageView;
            match message.view() {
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
                        let decoded = pos.nseconds() as f64 / dur.nseconds() as f64;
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
            .set_state(gst::State::Playing)
            .context("Failed to start reading video")?;

        done_rx.await.unwrap_or_else(|_| Err(anyhow!("Conversion aborted")))?;
        decoding_done.set(true);

        let duration = pipeline
            .query_position::<gst::ClockTime>()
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
    let convert2 = gst::ElementFactory::make("videoconvert").build()?;
    let sink = encoder.make_sink()?;

    pipeline.add_many([&decodebin, &convert, &scale, &rate, &capsfilter, &convert2, &sink])?;
    gst::Element::link_many([&convert, &scale, &rate, &capsfilter, &convert2, &sink])?;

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
