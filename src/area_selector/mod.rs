mod view_port;

use adw::{prelude::*, subclass::prelude::*};
use anyhow::{Context, Result};
use futures_channel::oneshot::{self, Sender};
use gst::prelude::*;
use gst_video::prelude::*;
use gtk::{
    gdk,
    glib::{self, clone},
    graphene::Rect,
};

use std::{
    cell::RefCell,
    os::unix::prelude::RawFd,
    sync::atomic::{AtomicBool, Ordering},
};

pub use self::view_port::Selection;
use self::view_port::ViewPort;
use crate::{application::Application, cancelled::Cancelled, pipeline, screencast_portal::Stream};

const PREVIEW_FRAMERATE: gst::Fraction = gst::Fraction::from_integer(60);
const FIRST_FRAME_MESSAGE_NAME: &str = "snapgif-area-selector-first-frame";
const WINDOW_TO_MONITOR_SCALE_FACTOR: f64 = 0.4;
/// How long to let the compositor repaint after hiding the main window (and,
/// on first use, after the portal's source picker closes) before grabbing the
/// still frame, so neither shows up in it.
const HIDE_SETTLE_DELAY: std::time::Duration = std::time::Duration::from_millis(350);

// We can't get header bar height before the window is presented, so we assume "46" as the default.
// It is not much of a problem if we get this wrong since the header bar height is not used for
// anything important aside from the window size calculation.
const ASSUMED_HEADER_BAR_HEIGHT: f64 = 46.0;

#[derive(Debug)]
pub struct SelectAreaData {
    /// Selection relative to `paintable_rect`
    pub selection: Selection,
    /// The geometry of paintable where the stream is displayed
    pub paintable_rect: Rect,
    /// Actual stream size
    pub stream_size: (i32, i32),
}

/// Context to identify if the selection is still valid.
#[derive(Debug, Clone, PartialEq, glib::Variant)]
pub struct SelectionContext {
    paintable_rect: (f64, f64, f64, f64),
    stream_size: (i32, i32),
}

impl SelectionContext {
    fn new(paintable_rect: Rect, stream_size: (i32, i32)) -> Self {
        Self {
            paintable_rect: (
                paintable_rect.x() as f64,
                paintable_rect.y() as f64,
                paintable_rect.width() as f64,
                paintable_rect.height() as f64,
            ),
            stream_size,
        }
    }
}

mod imp {
    use std::cell::OnceCell;

    use gst::bus::BusWatchGuard;

    use super::*;

    #[derive(Debug, Default, gtk::CompositeTemplate)]
    #[template(resource = "/io/github/hex_0x0/Snapgif/ui/area_selector.ui")]
    pub struct AreaSelector {
        #[template_child]
        pub(super) window_title: TemplateChild<adw::WindowTitle>,
        #[template_child]
        pub(super) done_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub(super) stack: TemplateChild<gtk::Stack>,
        #[template_child]
        pub(super) loading: TemplateChild<gtk::Box>,
        #[template_child]
        pub(super) view_port: TemplateChild<ViewPort>,

        pub(super) pipeline: OnceCell<gst::Pipeline>,
        pub(super) stream_size: OnceCell<(i32, i32)>,
        pub(super) result_tx: RefCell<Option<Sender<Result<(), Cancelled>>>>,
        pub(super) first_frame_tx: RefCell<Option<Sender<Result<gst::Sample>>>>,
        pub(super) bus_watch_guard: OnceCell<BusWatchGuard>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for AreaSelector {
        const NAME: &'static str = "SnapgifAreaSelector";
        type Type = super::AreaSelector;
        type ParentType = adw::Window;

        fn class_init(klass: &mut Self::Class) {
            klass.bind_template();

            klass.install_action("area-selector.cancel", None, move |obj, _, _| {
                if let Some(tx) = obj.imp().first_frame_tx.take() {
                    let _ = tx.send(Err(Cancelled::new("area select loading").into()));
                }

                if let Some(tx) = obj.imp().result_tx.take() {
                    let _ = tx.send(Err(Cancelled::new("area select")));
                    obj.close();
                } else {
                    tracing::error!("Sent result twice");
                }
            });

            klass.install_action("area-selector.done", None, move |obj, _, _| {
                if let Some(tx) = obj.imp().result_tx.take() {
                    let _ = tx.send(Ok(()));
                    obj.close();
                } else {
                    tracing::error!("Sent response twice");
                }
            });

            klass.install_action("area-selector.reset", None, move |obj, _, _| {
                obj.imp().view_port.set_selection(None::<Selection>);
            });

            klass.add_binding_action(
                gdk::Key::Escape,
                gdk::ModifierType::empty(),
                "area-selector.cancel",
            );
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for AreaSelector {
        fn constructed(&self) {
            self.parent_constructed();

            let obj = self.obj();

            self.view_port.connect_selection_notify(clone!(
                #[weak]
                obj,
                move |_| {
                    obj.update_selection_ui();
                }
            ));

            self.view_port.connect_paintable_rect_notify(clone!(
                #[weak]
                obj,
                move |_| {
                    obj.update_selection_ui();
                }
            ));

            obj.update_selection_ui();
        }

        fn dispose(&self) {
            if let Some(pipeline) = self.pipeline.get()
                && let Err(err) = pipeline.set_state(gst::State::Null)
            {
                tracing::warn!("Failed to set pipeline to Null: {}", err);
            }
        }
    }

    impl WidgetImpl for AreaSelector {}

    impl WindowImpl for AreaSelector {
        fn close_request(&self) -> glib::Propagation {
            let obj = self.obj();

            obj.save_selection();

            self.parent_close_request()
        }
    }

    impl AdwWindowImpl for AreaSelector {}
}

glib::wrapper! {
    pub struct AreaSelector(ObjectSubclass<imp::AreaSelector>)
        @extends gtk::Widget, gtk::Window, adw::Window,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Native, gtk::Root, gtk::ShortcutManager;
}

impl AreaSelector {
    pub async fn select(
        fd: RawFd,
        streams: &[Stream],
        parent: &impl IsA<gtk::Window>,
    ) -> Result<SelectAreaData> {
        let this: Self = glib::Object::builder()
            .property("transient-for", parent)
            .property("modal", true)
            .build();
        let imp = this.imp();

        // Setup window size
        let parent = parent.as_ref();
        let surface = parent.surface().context("Parent has no surface")?;
        let monitor_geometry = RootExt::display(parent)
            .monitor_at_surface(&surface)
            .context("No monitor found")?
            .geometry();
        this.set_default_width(
            (monitor_geometry.width() as f64 * WINDOW_TO_MONITOR_SCALE_FACTOR) as i32,
        );
        this.set_default_height(
            (monitor_geometry.height() as f64 * WINDOW_TO_MONITOR_SCALE_FACTOR
                + ASSUMED_HEADER_BAR_HEIGHT) as i32,
        );

        imp.stack.set_visible_child(&imp.loading.get());

        // Keep the main window out of the still frame. Make it invisible
        // rather than hiding it, so it keeps focus and the selector can take
        // it over; GNOME won't focus (or raise) a new window over a
        // full-screen app otherwise. The main window shows itself again when
        // the recording starts, is cancelled or fails.
        let _concealed = ConcealGuard::new(parent);
        glib::timeout_future(HIDE_SETTLE_DELAY).await;

        let (result_tx, result_rx) = oneshot::channel();
        imp.result_tx.replace(Some(result_tx));

        // Setup pipeline
        //
        // The preview is a single still frame captured before the selector is
        // presented. A live preview would capture the selector window itself,
        // producing an infinite mirror effect.
        let pipeline = gst::Pipeline::new();
        imp.pipeline.set(pipeline.clone()).unwrap();

        let videosrc_bin = pipeline::make_videosrc_bin(fd, streams, PREVIEW_FRAMERATE)?;
        let videoconvert = gst::ElementFactory::make("videoconvert").build()?;
        let appsink = gst::ElementFactory::make("appsink")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("format", "BGRA")
                    .build(),
            )
            .property("sync", false)
            .property("max-buffers", 1u32)
            .property("drop", true)
            .build()?
            .downcast::<gst_app::AppSink>()
            .unwrap();
        pipeline.add_many([videosrc_bin.upcast_ref(), &videoconvert, appsink.upcast_ref()])?;
        gst::Element::link_many([videosrc_bin.upcast_ref(), &videoconvert, appsink.upcast_ref()])?;

        let has_posted_first_frame = AtomicBool::new(false);
        appsink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |appsink| {
                    let sample = appsink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if !has_posted_first_frame.swap(true, Ordering::Relaxed) {
                        let structure = gst::Structure::builder(FIRST_FRAME_MESSAGE_NAME)
                            .field("sample", sample)
                            .build();
                        let _ = appsink.post_message(gst::message::Application::new(structure));
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );

        let (first_frame_tx, first_frame_rx) = oneshot::channel();
        imp.first_frame_tx.replace(Some(first_frame_tx));

        // Setup bus to receive the first frame
        let bus_watch_guard = pipeline
            .bus()
            .unwrap()
            .add_watch_local(clone!(
                #[weak]
                this,
                #[upgrade_or_panic]
                move |_, message| this.handle_bus_message(message)
            ))
            .unwrap();
        imp.bus_watch_guard.set(bus_watch_guard).unwrap();

        pipeline.set_state(gst::State::Playing)?;

        let sample = first_frame_rx.await.unwrap()?;

        // This is enabled by setting `GST_DEBUG_DUMP_DOT_DIR` to a directory (e.g. `GST_DEBUG_DUMP_DOT_DIR=.`).
        pipeline.debug_to_dot_file_with_ts(
            gst::DebugGraphDetails::VERBOSE,
            "snapgif-area-selector-pipeline",
        );

        // The stream is no longer needed once we have the still frame.
        if let Err(err) = pipeline.set_state(gst::State::Null) {
            tracing::warn!("Failed to set pipeline to Null: {}", err);
        }

        let texture = texture_from_sample(&sample).context("Failed to capture preview frame")?;
        let (stream_width, stream_height) = (texture.width(), texture.height());
        imp.view_port.set_paintable(Some(texture.upcast::<gdk::Paintable>()));
        imp.stream_size.set((stream_width, stream_height)).unwrap();
        this.update_selection_ui();

        this.present();
        // The selector has focus now, so the main window can go away for real.
        parent.set_visible(false);

        let (paintable_rect_set_tx, paintable_rect_set_rx) = oneshot::channel();
        let paintable_rect_set_tx = RefCell::new(Some(paintable_rect_set_tx));

        let handler_id = imp
            .view_port
            .connect_paintable_rect_notify(move |view_port| {
                if view_port.paintable_rect().is_some()
                    && let Some(selection_context_set_tx) = paintable_rect_set_tx.take()
                {
                    let _ = selection_context_set_tx.send(());
                }
            });

        imp.stack.set_visible_child(&imp.view_port.get());

        // Wait for view port size to be allocated and paintable_rect to be set
        paintable_rect_set_rx.await.unwrap();
        imp.view_port.disconnect(handler_id);

        // At this point, the paintable rect and stream size and, thus, the selection context is now set.
        this.restore_selection();

        // Wait for user response
        result_rx.await.unwrap()?;

        Ok(SelectAreaData {
            selection: imp.view_port.selection().unwrap(),
            paintable_rect: imp.view_port.paintable_rect().unwrap(),
            stream_size: (stream_width, stream_height),
        })
    }

    fn selection_context(&self) -> Option<SelectionContext> {
        let imp = self.imp();

        if let (Some(stream_size), Some(paintable_rect)) =
            (imp.stream_size.get(), imp.view_port.paintable_rect())
        {
            let selection_context = SelectionContext::new(paintable_rect, *stream_size);

            debug_assert_ne!(
                selection_context,
                Application::get()
                    .settings()
                    .selection_context_default_value()
            );

            Some(selection_context)
        } else {
            None
        }
    }

    fn restore_selection(&self) {
        let imp = self.imp();

        let app = Application::get();
        let settings = app.settings();

        let selection = settings.selection();
        if selection != settings.selection_default_value()
            && self
                .selection_context()
                .is_some_and(|selection_context| selection_context == settings.selection_context())
        {
            imp.view_port.set_selection(Some(selection));
        }
    }

    fn save_selection(&self) {
        let imp = self.imp();

        let app = Application::get();
        let settings = app.settings();

        if let Some(selection) = imp.view_port.selection() {
            settings.set_selection(selection);
            settings.set_selection_context(
                self.selection_context()
                    .unwrap_or_else(|| settings.selection_context_default_value()),
            );
        } else {
            settings.reset_selection();
            settings.reset_selection_context();
        }
    }

    fn handle_bus_message(&self, message: &gst::Message) -> glib::ControlFlow {
        use gst::MessageView;

        let imp = self.imp();

        match message.view() {
            MessageView::Application(app)
                if app
                    .structure()
                    .is_some_and(|s| s.has_name(FIRST_FRAME_MESSAGE_NAME)) =>
            {
                let sample = app
                    .structure()
                    .unwrap()
                    .get::<gst::Sample>("sample")
                    .context("First frame message has no sample");

                if let Some(first_frame_tx) = imp.first_frame_tx.take() {
                    let _ = first_frame_tx.send(sample);
                }

                glib::ControlFlow::Continue
            }
            MessageView::Eos(_) => {
                tracing::debug!("Eos signal received from record bus");

                glib::ControlFlow::Break
            }
            MessageView::StateChanged(sc) => {
                let new_state = sc.current();

                if message.src()
                    != imp
                        .pipeline
                        .get()
                        .map(|pipeline| pipeline.upcast_ref::<gst::Object>())
                {
                    tracing::trace!(
                        "`{}` changed state from `{:?}` -> `{:?}`",
                        message
                            .src()
                            .map_or_else(|| "<unknown source>".into(), |e| e.name()),
                        sc.old(),
                        new_state,
                    );
                    return glib::ControlFlow::Continue;
                }

                tracing::debug!(
                    "Pipeline changed state from `{:?}` -> `{:?}`",
                    sc.old(),
                    new_state,
                );

                glib::ControlFlow::Continue
            }
            MessageView::Error(e) => {
                tracing::error!("Received error message on bus: {:?}", e);

                if let Some(first_frame_tx) = imp.first_frame_tx.take() {
                    let _ = first_frame_tx.send(Err(e.error().into()));
                }

                glib::ControlFlow::Break
            }
            MessageView::Warning(w) => {
                tracing::warn!("Received warning message on bus: {:?}", w);
                glib::ControlFlow::Continue
            }
            MessageView::Info(i) => {
                tracing::debug!("Received info message on bus: {:?}", i);
                glib::ControlFlow::Continue
            }
            other => {
                tracing::trace!("Received other message on bus: {:?}", other);
                glib::ControlFlow::Continue
            }
        }
    }

    fn update_selection_ui(&self) {
        let imp = self.imp();
        let view_port = imp.view_port.get();

        let selection = view_port.selection();

        self.action_set_enabled("area-selector.reset", selection.is_some());
        self.action_set_enabled("area-selector.done", selection.is_some());

        if selection.is_some() {
            imp.done_button.grab_focus();
        }

        let (Some(stream_size), Some(selection)) = (imp.stream_size.get(), selection) else {
            imp.window_title.set_subtitle("");
            return;
        };

        let Some(paintable_rect) = view_port.paintable_rect() else {
            imp.window_title.set_subtitle("");
            return;
        };

        let (stream_width, stream_height) = stream_size;
        let scale_factor_h = *stream_width as f32 / paintable_rect.width();
        let scale_factor_v = *stream_height as f32 / paintable_rect.height();

        let selection_rect_scaled = selection.rect().scale(scale_factor_h, scale_factor_v);
        imp.window_title.set_subtitle(&format!(
            "{}×{} px",
            selection_rect_scaled.width().round() as i32,
            selection_rect_scaled.height().round() as i32,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_context_variant() {
        assert_eq!(
            SelectionContext::static_variant_type().as_str(),
            "((dddd)(ii))"
        );

        let original = SelectionContext::new(Rect::new(1.0, 2.0, 3.0, 4.0), (5, 6));
        let converted = original.to_variant().get::<SelectionContext>().unwrap();
        assert_eq!(original, converted);
    }
}

/// Copies the frame in `sample` (BGRA) into a texture.
fn texture_from_sample(sample: &gst::Sample) -> Result<gdk::Texture> {
    let buffer = sample.buffer().context("Sample has no buffer")?;
    let caps = sample.caps().context("Sample has no caps")?;
    let info = gst_video::VideoInfo::from_caps(caps)?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)?;

    let bytes = glib::Bytes::from(frame.plane_data(0)?);
    let texture = gdk::MemoryTexture::new(
        frame.width() as i32,
        frame.height() as i32,
        gdk::MemoryFormat::B8g8r8a8,
        &bytes,
        frame.plane_stride()[0] as usize,
    );

    Ok(texture.upcast())
}

/// Makes a window invisible while keeping it mapped, until dropped.
struct ConcealGuard(gtk::Window);

impl ConcealGuard {
    fn new(window: &gtk::Window) -> Self {
        window.add_css_class("concealed");
        Self(window.clone())
    }
}

impl Drop for ConcealGuard {
    fn drop(&mut self) {
        self.0.remove_css_class("concealed");
    }
}
