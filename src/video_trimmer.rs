//! Dialog to choose which part of a video to convert to a GIF.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use adw::prelude::*;
use anyhow::{Context, Result, anyhow};
use futures_channel::mpsc::{self, UnboundedSender};
use futures_util::StreamExt;
use gettextrs::gettext;
use gst::prelude::*;
use gtk::{
    gdk, gio,
    glib::{self, clone},
};

use crate::{convert::VideoRange, i18n::gettext_f};

const POSITION_INTERVAL: Duration = Duration::from_millis(50);
/// Distance in pixels within which a handle is grabbed.
const HANDLE_RADIUS: f64 = 12.0;
const MIN_LENGTH: gst::ClockTime = gst::ClockTime::from_mseconds(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimOutcome {
    /// The part to convert, or everything if `None`.
    Convert(Option<VideoRange>),
    Cancelled,
}

enum Event {
    /// The video can be shown now.
    Ready,
    Failed(anyhow::Error),
    Convert,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handle {
    Start,
    End,
    Position,
}

/// Shows the video at `input` until the user chose what to convert.
pub async fn choose_range(
    parent: &impl IsA<gtk::Widget>,
    input: &gio::File,
) -> Result<TrimOutcome> {
    let (tx, mut rx) = mpsc::unbounded();
    let trimmer = Trimmer::new(input, &tx)?;
    let _bus_watch_guard = trimmer.pipeline.bus().unwrap().add_watch_local(clone!(
        #[weak]
        trimmer,
        #[upgrade_or]
        glib::ControlFlow::Break,
        move |_, message| {
            trimmer.handle_bus_message(message, &tx);
            glib::ControlFlow::Continue
        }
    ))?;

    trimmer.dialog.present(Some(parent));
    let res = match trimmer.pipeline.set_state(gst::State::Paused) {
        Ok(_) => loop {
            match rx.next().await {
                Some(Event::Ready) => trimmer.start(),
                Some(Event::Failed(err)) => break Err(err),
                Some(Event::Convert) => break Ok(TrimOutcome::Convert(trimmer.range())),
                Some(Event::Cancel) | None => break Ok(TrimOutcome::Cancelled),
            }
        },
        Err(err) => Err(err).context("Failed to open video"),
    };

    if let Some(source_id) = trimmer.source_id.take() {
        source_id.remove();
    }
    let _ = trimmer.pipeline.set_state(gst::State::Null);
    trimmer.dialog.force_close();
    res
}

struct Trimmer {
    pipeline: gst::Element,

    dialog: adw::Dialog,
    controls: gtk::Box,
    convert_button: gtk::Button,
    play_button: gtk::Button,
    timeline: gtk::DrawingArea,
    info_label: gtk::Label,

    duration: Cell<gst::ClockTime>,
    start: Cell<gst::ClockTime>,
    end: Cell<gst::ClockTime>,
    position: Cell<gst::ClockTime>,
    is_playing: Cell<bool>,
    dragged: Cell<Handle>,

    /// Whether a seek is running; another one has to wait for it.
    is_seeking: Cell<bool>,
    next_seek: Cell<Option<gst::ClockTime>>,
    source_id: RefCell<Option<glib::SourceId>>,
}

impl Trimmer {
    fn new(input: &gio::File, tx: &UnboundedSender<Event>) -> Result<Rc<Self>> {
        let sink = gst::ElementFactory::make("gtk4paintablesink").build()?;
        let pipeline = gst::ElementFactory::make("playbin")
            .property("uri", input.uri().as_str())
            .property("video-sink", &sink)
            .build()?;
        // The GIF won't have sound either.
        pipeline.set_property_from_str("flags", "video");

        let picture = gtk::Picture::builder()
            .paintable(&sink.property::<gdk::Paintable>("paintable"))
            .vexpand(true)
            .height_request(220)
            .build();

        let play_button = gtk::Button::builder()
            .icon_name("media-playback-pause-symbolic")
            .tooltip_text(gettext("Play/Pause"))
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        let timeline = gtk::DrawingArea::builder()
            .content_height(32)
            .hexpand(true)
            .tooltip_text(gettext("Drag the ends to choose the part to convert"))
            .build();
        timeline.set_cursor_from_name(Some("pointer"));
        let timeline_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        timeline_box.append(&play_button);
        timeline_box.append(&timeline);

        let info_label = gtk::Label::builder()
            .css_classes(["dim-label", "numeric"])
            .build();

        let start_button = gtk::Button::builder()
            .label(gettext("Start Here"))
            .tooltip_text(gettext("Leave out everything before the shown position"))
            .build();
        let end_button = gtk::Button::builder()
            .label(gettext("End Here"))
            .tooltip_text(gettext("Leave out everything after the shown position"))
            .build();
        let reset_button = gtk::Button::builder()
            .label(gettext("Whole Video"))
            .build();
        let button_box = gtk::Box::builder()
            .spacing(6)
            .halign(gtk::Align::Center)
            .build();
        button_box.append(&start_button);
        button_box.append(&end_button);
        button_box.append(&reset_button);

        let controls = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_start(18)
            .margin_end(18)
            .margin_top(6)
            .margin_bottom(18)
            .sensitive(false)
            .build();
        controls.append(&picture);
        controls.append(&timeline_box);
        controls.append(&info_label);
        controls.append(&button_box);

        let cancel_button = gtk::Button::with_label(&gettext("Cancel"));
        let convert_button = gtk::Button::builder()
            .label(gettext("Convert"))
            .css_classes(["suggested-action"])
            .sensitive(false)
            .build();
        let header_bar = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        header_bar.pack_start(&cancel_button);
        header_bar.pack_end(&convert_button);
        let toolbar_view = adw::ToolbarView::new();
        toolbar_view.add_top_bar(&header_bar);
        toolbar_view.set_content(Some(&controls));

        let dialog = adw::Dialog::builder()
            .title(gettext("Convert to GIF"))
            .content_width(640)
            .content_height(540)
            .child(&toolbar_view)
            .build();

        let send = |event: fn() -> Event| {
            let tx = tx.clone();
            move || {
                let _ = tx.unbounded_send(event());
            }
        };
        let (cancel, convert, close) = (
            send(|| Event::Cancel),
            send(|| Event::Convert),
            send(|| Event::Cancel),
        );
        cancel_button.connect_clicked(move |_| cancel());
        convert_button.connect_clicked(move |_| convert());
        dialog.connect_closed(move |_| close());

        let trimmer = Rc::new(Self {
            pipeline,
            dialog,
            controls,
            convert_button,
            play_button,
            timeline,
            info_label,
            duration: Cell::default(),
            start: Cell::default(),
            end: Cell::default(),
            position: Cell::default(),
            is_playing: Cell::new(false),
            dragged: Cell::new(Handle::Position),
            is_seeking: Cell::new(false),
            next_seek: Cell::default(),
            source_id: RefCell::default(),
        });

        let on_click = |button: &gtk::Button, f: fn(&Self)| {
            button.connect_clicked(clone!(
                #[weak]
                trimmer,
                move |_| f(&trimmer)
            ));
        };
        on_click(&trimmer.play_button, |trimmer| {
            trimmer.set_playing(!trimmer.is_playing.get());
        });
        on_click(&start_button, |trimmer| {
            trimmer.move_handle(Handle::Start, trimmer.position.get());
        });
        on_click(&end_button, |trimmer| {
            trimmer.move_handle(Handle::End, trimmer.position.get());
        });
        on_click(&reset_button, |trimmer| {
            trimmer.start.set(gst::ClockTime::ZERO);
            trimmer.end.set(trimmer.duration.get());
            trimmer.update();
        });

        let drag = gtk::GestureDrag::new();
        drag.connect_drag_begin(clone!(
            #[weak]
            trimmer,
            move |_, x, _| {
                trimmer.set_playing(false);
                trimmer.dragged.set(trimmer.handle_at(x));
                trimmer.move_handle(trimmer.dragged.get(), trimmer.time_at(x));
            }
        ));
        drag.connect_drag_update(clone!(
            #[weak]
            trimmer,
            move |drag, dx, _| {
                if let Some((x, _)) = drag.start_point() {
                    trimmer.move_handle(trimmer.dragged.get(), trimmer.time_at(x + dx));
                }
            }
        ));
        trimmer.timeline.add_controller(drag);
        trimmer.timeline.set_draw_func(clone!(
            #[weak]
            trimmer,
            move |_, cr, width, height| trimmer.draw_timeline(cr, width as f64, height as f64)
        ));

        Ok(trimmer)
    }

    fn handle_bus_message(&self, message: &gst::Message, tx: &UnboundedSender<Event>) {
        use gst::MessageView;

        match message.view() {
            MessageView::AsyncDone(_) => {
                if self.duration.get().is_zero() {
                    let _ = tx.unbounded_send(Event::Ready);
                }
                self.is_seeking.set(false);
                if let Some(position) = self.next_seek.take() {
                    self.seek(position);
                }
            }
            MessageView::Eos(_) => self.seek(self.start.get()),
            MessageView::Error(e) => {
                let mut err = anyhow!(e.error());
                if let Some(debug) = e.debug() {
                    err = err.context(debug.to_string());
                }
                let _ = tx.unbounded_send(Event::Failed(err));
            }
            _ => {}
        }
    }

    /// Enables the controls once the video is loaded.
    fn start(self: &Rc<Self>) {
        self.convert_button.set_sensitive(true);

        // Without a duration the video can still be converted as a whole.
        let Some(duration) = self
            .pipeline
            .query_duration::<gst::ClockTime>()
            .filter(|duration| *duration > MIN_LENGTH)
        else {
            self.info_label
                .set_label(&gettext("This video can only be converted as a whole"));
            return;
        };
        if self.source_id.borrow().is_some() {
            return;
        }
        self.duration.set(duration);
        self.end.set(duration);
        self.controls.set_sensitive(true);
        self.source_id.replace(Some(glib::timeout_add_local(
            POSITION_INTERVAL,
            clone!(
                #[weak(rename_to = trimmer)]
                self,
                #[upgrade_or]
                glib::ControlFlow::Break,
                move || {
                    trimmer.update_position();
                    glib::ControlFlow::Continue
                }
            ),
        )));
        self.set_playing(true);
        self.update();
    }

    /// The chosen part, or `None` for the whole video.
    fn range(&self) -> Option<VideoRange> {
        let is_whole = self.start.get().is_zero() && self.end.get() == self.duration.get();
        (!is_whole).then(|| VideoRange {
            start: self.start.get(),
            end: self.end.get(),
        })
    }

    fn set_playing(&self, is_playing: bool) {
        self.is_playing.set(is_playing);
        if is_playing && !(self.start.get()..self.end.get()).contains(&self.position.get()) {
            self.seek(self.start.get());
        }
        let state = if is_playing {
            gst::State::Playing
        } else {
            gst::State::Paused
        };
        if let Err(err) = self.pipeline.set_state(state) {
            tracing::warn!("Failed to set video state: {:?}", err);
        }
        self.play_button.set_icon_name(if is_playing {
            "media-playback-pause-symbolic"
        } else {
            "media-playback-start-symbolic"
        });
    }

    fn update_position(&self) {
        if !self.is_playing.get() || self.is_seeking.get() {
            return;
        }
        if let Some(position) = self.pipeline.query_position::<gst::ClockTime>() {
            self.position.set(position);
            if position >= self.end.get() {
                // Only play the chosen part.
                self.seek(self.start.get());
            }
            self.timeline.queue_draw();
        }
    }

    fn seek(&self, position: gst::ClockTime) {
        self.position.set(position);
        if self.is_seeking.get() {
            self.next_seek.set(Some(position));
            return;
        }
        let flags = gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE;
        match self.pipeline.seek_simple(flags, position) {
            Ok(()) => self.is_seeking.set(true),
            Err(err) => tracing::warn!("Failed to seek: {:?}", err),
        }
    }

    /// Moves a handle and shows the video there.
    fn move_handle(&self, handle: Handle, time: gst::ClockTime) {
        let (start, end) = (self.start.get(), self.end.get());
        let time = match handle {
            Handle::Start => {
                let time = time.min(end.saturating_sub(MIN_LENGTH));
                self.start.set(time);
                time
            }
            Handle::End => {
                let time = time.max(start + MIN_LENGTH).min(self.duration.get());
                self.end.set(time);
                time
            }
            Handle::Position => time.clamp(start, end),
        };
        if !self.is_playing.get() {
            self.seek(time);
        }
        self.update();
    }

    fn time_at(&self, x: f64) -> gst::ClockTime {
        let fraction = (x / self.timeline.width().max(1) as f64).clamp(0.0, 1.0);
        gst::ClockTime::from_nseconds(
            (self.duration.get().nseconds() as f64 * fraction).round() as u64
        )
    }

    fn x_of(&self, time: gst::ClockTime, width: f64) -> f64 {
        time.nseconds() as f64 / self.duration.get().nseconds().max(1) as f64 * width
    }

    fn handle_at(&self, x: f64) -> Handle {
        let width = self.timeline.width() as f64;
        let distance = |time| (self.x_of(time, width) - x).abs();
        let (to_start, to_end) = (distance(self.start.get()), distance(self.end.get()));
        if to_start.min(to_end) > HANDLE_RADIUS {
            Handle::Position
        } else if to_start < to_end {
            Handle::Start
        } else {
            Handle::End
        }
    }

    fn update(&self) {
        let (start, end) = (self.start.get(), self.end.get());
        self.info_label.set_label(&gettext_f(
            // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
            "{start} – {end} · {length} seconds",
            &[
                ("start", &format_time(start)),
                ("end", &format_time(end)),
                (
                    "length",
                    &format!("{:.1}", end.saturating_sub(start).seconds_f64()),
                ),
            ],
        ));
        self.timeline.queue_draw();
    }

    fn draw_timeline(&self, cr: &gtk::cairo::Context, width: f64, height: f64) {
        if self.duration.get().is_zero() {
            return;
        }
        let accent = adw::StyleManager::default().accent_color_rgba();
        let foreground = self.timeline.color();
        let fill = |color: &gdk::RGBA, alpha: f64, x: f64, y: f64, width: f64, height: f64| {
            cr.set_source_rgba(
                color.red() as f64,
                color.green() as f64,
                color.blue() as f64,
                alpha,
            );
            cr.rectangle(x, y, width, height);
            let _ = cr.fill();
        };

        let start_x = self.x_of(self.start.get(), width);
        let end_x = self.x_of(self.end.get(), width);
        fill(&foreground, 0.25, 0.0, height / 2.0 - 2.0, width, 4.0);
        fill(&accent, 0.5, start_x, 4.0, end_x - start_x, height - 8.0);
        let bar_x = |x: f64, bar_width: f64| (x - bar_width / 2.0).clamp(0.0, width - bar_width);
        for x in [start_x, end_x] {
            fill(&accent, 1.0, bar_x(x, 8.0), 0.0, 8.0, height);
        }
        let position_x = self.x_of(self.position.get(), width);
        fill(&foreground, 1.0, bar_x(position_x, 3.0), 0.0, 3.0, height);
    }
}

/// Formats as minutes, seconds and tenths, such as 1:05.3.
fn format_time(time: gst::ClockTime) -> String {
    let tenths = time.mseconds() / 100;
    format!("{}:{:02}.{}", tenths / 600, tenths / 10 % 60, tenths % 10)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_time() {
        let format = |ms| format_time(gst::ClockTime::from_mseconds(ms));
        assert_eq!(format(0), "0:00.0");
        assert_eq!(format(65_349), "1:05.3");
        assert_eq!(format(600_000), "10:00.0");
    }
}
