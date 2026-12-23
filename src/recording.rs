use std::{
    cell::{Cell, OnceCell, RefCell},
    error,
    ffi::OsStr,
    fmt,
    os::fd::{IntoRawFd, OwnedFd},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::{Context, Error, Result, ensure};
use gettextrs::gettext;
use gst::prelude::*;
use gtk::{
    gio::{self, prelude::*},
    glib::{self, clone, closure_local, subclass::prelude::*},
};

use crate::{
    application::Application,
    area_selector::AreaSelector,
    cancelled::Cancelled,
    experimental::Feature,
    gif_encoder::GifEncoder,
    help::ContextWithHelp,
    pause::PauseControl,
    i18n::gettext_f,
    pipeline::PipelineBuilder,
    screencast_portal::{
        CursorMode, PersistMode, Proxy, Session, SourceType, Stream, WindowIdentifier,
    },
    settings::{CaptureMode, Settings},
    timer::Timer,
};

const DURATION_UPDATE_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Debug)]
pub struct NoProfileError;

impl fmt::Display for NoProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&gettext("No active profile"))
    }
}

impl error::Error for NoProfileError {}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, glib::Boxed)]
#[boxed_type(name = "SnapgifRecordingState")]
pub enum RecordingState {
    #[default]
    Init,
    Delayed {
        secs_left: u64,
    },
    Recording,
    Paused,
    Flushing {
        /// Progress in percentage with range 0..=100
        progress: u8,
    },
    Finished,
}

#[derive(Debug, Clone, glib::SharedBoxed)]
#[shared_boxed_type(name = "SnapgifRecordingResult")]
struct BoxedResult(Rc<Result<(gio::File, gst::ClockTime)>>);

mod imp {
    use std::sync::LazyLock;

    use glib::subclass::Signal;
    use gst::bus::BusWatchGuard;

    use super::*;

    #[derive(Debug, Default, glib::Properties)]
    #[properties(wrapper_type = super::Recording)]
    pub struct Recording {
        #[property(get)]
        pub(super) state: Cell<RecordingState>,
        #[property(get)]
        pub(super) duration: Cell<gst::ClockTime>,

        pub(super) file: OnceCell<gio::File>,

        pub(super) estimated_final_duration: Cell<Option<gst::ClockTime>>,

        pub(super) timer: RefCell<Option<Timer>>,
        pub(super) session: RefCell<Option<Session>>,
        pub(super) duration_source_id: RefCell<Option<glib::SourceId>>,
        pub(super) pipeline: OnceCell<gst::Pipeline>,
        pub(super) bus_watch_guard: RefCell<Option<BusWatchGuard>>,
        pub(super) gif_encoder: RefCell<Option<Rc<GifEncoder>>>,
        pub(super) pause_control: PauseControl,
        pub(super) auto_stop_after: Cell<Option<gst::ClockTime>>,
        /// When flushing started and how many GIF frames were written by then.
        pub(super) flushing_started: Cell<Option<(Instant, usize)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Recording {
        const NAME: &'static str = "SnapgifRecording";
        type Type = super::Recording;
    }

    #[glib::derived_properties]
    impl ObjectImpl for Recording {
        fn dispose(&self) {
            if let Some(timer) = self.timer.take() {
                timer.cancel();
            }

            if let Some(pipeline) = self.pipeline.get()
                && let Err(err) = pipeline.set_state(gst::State::Null)
            {
                tracing::warn!("Failed to stop pipeline on dispose: {:?}", err);
            }

            if let Some(gif_encoder) = self.gif_encoder.take() {
                gif_encoder.cancel();
            }

            self.obj().close_session();

            if let Some(source_id) = self.duration_source_id.take() {
                source_id.remove();
            }
        }

        fn signals() -> &'static [glib::subclass::Signal] {
            static SIGNALS: LazyLock<Vec<Signal>> = LazyLock::new(|| {
                vec![
                    Signal::builder("finished")
                        .param_types([BoxedResult::static_type()])
                        .build(),
                ]
            });

            SIGNALS.as_ref()
        }
    }
}

glib::wrapper! {
     pub struct Recording(ObjectSubclass<imp::Recording>);
}

impl Recording {
    pub fn new() -> Self {
        glib::Object::new()
    }

    pub async fn start(&self, parent: Option<&impl IsA<gtk::Window>>, settings: &Settings) {
        if !matches!(self.state(), RecordingState::Init) {
            tracing::error!("Trying to start recording on a non-init state");
            return;
        }

        if let Err(err) = self.start_inner(parent, settings).await {
            self.close_session();
            self.set_finished(Err(err));
        }
    }

    async fn start_inner(
        &self,
        parent: Option<&impl IsA<gtk::Window>>,
        settings: &Settings,
    ) -> Result<()> {
        let imp = self.imp();
        let repeats_last_area = Application::get().take_repeats_last_area();
        let profile = settings.profile().context(NoProfileError)?;

        // Setup screencast session
        let restore_token = settings.screencast_restore_token();
        settings.reset_screencast_restore_token();
        let (screencast_session, streams, restore_token, fd) = new_screencast_session(
            if settings.show_pointer() {
                CursorMode::EMBEDDED
            } else {
                CursorMode::HIDDEN
            },
            SourceType::MONITOR | SourceType::WINDOW,
            Feature::MultipleVideoSources.is_enabled(),
            Some(&restore_token),
            PersistMode::Persistent,
            parent,
        )
        .await
        .with_context(|| {
            ContextWithHelp::new(
                gettext("Failed to start recording"),
                gettext_f(
                    // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
                    "Check out {link} for help.",
                    &[("link", r#"<a href="https://github.com/hex-0x0/snapgif#-it-doesnt-work">It Doesn't Work page</a>"#)],
                ),
            )
        })?;

        imp.session.replace(Some(screencast_session));
        settings.set_screencast_restore_token(&restore_token.unwrap_or_default());

        let file_path = new_recording_path(&settings.saving_location(), profile.file_extension());
        imp.file.set(gio::File::for_path(&file_path)).unwrap();

        let raw_fd = fd.into_raw_fd();

        let framerate = if profile.uses_gifski() {
            gst::Fraction::from_integer(settings.gif_framerate() as i32)
        } else {
            settings.framerate()
        };

        let auto_stop_seconds = settings.auto_stop_seconds();
        imp.auto_stop_after.set(
            (auto_stop_seconds > 0).then(|| gst::ClockTime::from_seconds(auto_stop_seconds as u64)),
        );

        let mut pipeline_builder = PipelineBuilder::new(
            file_path,
            framerate,
            profile.clone(),
            raw_fd,
            streams.clone(),
        );

        pipeline_builder.pause_control(imp.pause_control.clone());

        // Select area
        if settings.capture_mode() == CaptureMode::Selection {
            let data = AreaSelector::select(
                raw_fd,
                &streams,
                &Application::get().window(),
                repeats_last_area,
            )
            .await?;
            pipeline_builder.select_area_data(data);
        }

        if profile.supports_audio() {
            pipeline_builder.record_desktop_audio(settings.record_desktop_audio());
            pipeline_builder.record_microphone(settings.record_microphone());
        }

        if profile.uses_gifski() {
            let gif_encoder = GifEncoder::new(
                &self.file().path().unwrap(),
                settings.gif_quality(),
                settings.gif_max_width(),
            )?;
            pipeline_builder.sink(gif_encoder.make_sink()?);
            imp.gif_encoder.replace(Some(Rc::new(gif_encoder)));
        }

        // Build pipeline
        let pipeline = pipeline_builder.build().with_context(|| {
            ContextWithHelp::new(
                gettext("Failed to start recording"),
                gettext("A GStreamer plugin may not be installed."),
            )
        })?;
        imp.pipeline.set(pipeline.clone()).unwrap();

        // Setup and run timer
        let timer = Timer::new(
            settings.record_delay(),
            clone!(
                #[weak(rename_to = obj)]
                self,
                move |secs_left| {
                    obj.set_state(RecordingState::Delayed { secs_left });
                }
            ),
        );
        imp.timer.replace(Some(Timer::clone(&timer)));
        timer.await?;

        let bus_watch_guard = pipeline
            .bus()
            .unwrap()
            .add_watch_local(clone!(
                #[weak(rename_to = obj)]
                self,
                #[upgrade_or_panic]
                move |_, message| obj.handle_bus_message(message)
            ))
            .unwrap();
        imp.bus_watch_guard.replace(Some(bus_watch_guard));
        imp.duration_source_id.replace(Some(glib::timeout_add_local(
            DURATION_UPDATE_INTERVAL,
            clone!(
                #[weak(rename_to = obj)]
                self,
                #[upgrade_or_panic]
                move || {
                    obj.update_duration();
                    obj.update_flushing_progress();
                    glib::ControlFlow::Continue
                }
            ),
        )));

        if let Some(gif_encoder) = imp.gif_encoder.borrow().as_ref() {
            gif_encoder.start().with_context(|| {
                ContextWithHelp::new(
                    gettext("Failed to start recording"),
                    gettext("Make sure that the saving location exists and is accessible."),
                )
            })?;
        }

        pipeline
            .set_state(gst::State::Playing)
            .context("Failed to initialize pipeline state to playing")
            .with_context(|| {
                ContextWithHelp::new(
                    gettext("Failed to start recording"),
                    gettext("Make sure that the saving location exists and is accessible."),
                )
            })?;

        self.update_duration();

        Ok(())
    }

    pub fn pause(&self) -> Result<()> {
        ensure!(
            matches!(self.state(), RecordingState::Recording),
            "Recording can only be paused from recording state"
        );

        let now = self
            .pipeline()
            .current_running_time()
            .context("Pipeline has no running time")?;
        self.imp().pause_control.pause(now);
        self.set_state(RecordingState::Paused);
        self.update_duration();

        Ok(())
    }

    pub fn resume(&self) -> Result<()> {
        ensure!(
            matches!(self.state(), RecordingState::Paused),
            "Recording can only be resumed from paused state"
        );

        let now = self
            .pipeline()
            .current_running_time()
            .context("Pipeline has no running time")?;
        self.imp().pause_control.resume(now);
        self.set_state(RecordingState::Recording);

        Ok(())
    }

    pub fn stop(&self) {
        let imp = self.imp();

        let state = self.state();
        if matches!(
            state,
            RecordingState::Init | RecordingState::Flushing { .. } | RecordingState::Finished
        ) {
            tracing::error!("Trying to stop recording on a `{:?}` state", state);
            return;
        }

        let pipeline = self.pipeline();

        let frames_written = imp
            .gif_encoder
            .borrow()
            .as_ref()
            .map_or(0, |gif_encoder| gif_encoder.frames().0);
        imp.flushing_started
            .set(Some((Instant::now(), frames_written)));

        self.set_state(RecordingState::Flushing { progress: 0 });
        imp.estimated_final_duration
            .set(self.recorded_time());
        self.update_flushing_progress();

        tracing::debug!("Sending eos event to pipeline");
        // FIXME Maybe it is needed to verify if we received the same
        // eos event by checking its seqnum in the bus?
        pipeline.send_event(gst::event::Eos::new());
    }

    pub fn cancel(&self) {
        let imp = self.imp();

        tracing::debug!("Cancelling recording");

        if let Some(timer) = imp.timer.take() {
            timer.cancel();
        }

        if let Some(gif_encoder) = imp.gif_encoder.take() {
            gif_encoder.cancel();
        }

        if let Some(pipeline) = imp.pipeline.get()
            && let Err(err) = pipeline.set_state(gst::State::Null)
        {
            tracing::warn!("Failed to stop pipeline on cancel: {:?}", err);
        }

        let _ = imp.bus_watch_guard.take();

        self.close_session();

        if let Some(source_id) = imp.duration_source_id.take() {
            source_id.remove();
        }

        // HACK we need to return before calling this to avoid a `BorrowMutError` when
        // `Window` tried to take the `recording` on finished callback while `recording`
        // is borrowed to call `cancel`.
        glib::idle_add_local_once(clone!(
            #[weak(rename_to = obj)]
            self,
            move || {
                obj.set_finished(Err(Error::from(Cancelled::new("recording"))));
            }
        ));
    }

    pub fn connect_finished<F>(&self, f: F) -> glib::SignalHandlerId
    where
        F: Fn(&Self, &Result<(gio::File, gst::ClockTime)>) + 'static,
    {
        self.connect_closure(
            "finished",
            true,
            closure_local!(|obj: &Self, result: BoxedResult| {
                f(obj, &result.0);
            }),
        )
    }

    fn set_state(&self, state: RecordingState) {
        tracing::trace!("Recording state changed to {:?}", state);

        if state == self.state() {
            return;
        }

        self.imp().state.replace(state);
        self.notify_state();
    }

    fn file(&self) -> &gio::File {
        self.imp()
            .file
            .get()
            .expect("file not set, make sure to start recording first")
    }

    fn pipeline(&self) -> &gst::Pipeline {
        self.imp()
            .pipeline
            .get()
            .expect("pipeline not set, make sure to start recording first")
    }

    fn set_finished(&self, res: Result<(gio::File, gst::ClockTime)>) {
        self.set_state(RecordingState::Finished);

        let result = BoxedResult(Rc::new(res));
        self.emit_by_name::<()>("finished", &[&result]);
    }

    /// Closes session on the background
    fn close_session(&self) {
        if let Some(session) = self.imp().session.take() {
            glib::spawn_future_local(async move {
                if let Err(err) = session.close().await {
                    tracing::warn!("Failed to close screencast session: {:?}", err);
                }
            });
        }
    }

    /// Time recorded so far, not counting pauses.
    fn recorded_time(&self) -> Option<gst::ClockTime> {
        let imp = self.imp();
        let running_time = imp.pipeline.get()?.current_running_time()?;
        Some(imp.pause_control.recorded_time(running_time))
    }

    fn update_duration(&self) {
        let imp = self.imp();

        // The position while flushing tells how much was already encoded.
        let clock_time = if matches!(self.state(), RecordingState::Flushing { .. }) {
            imp.pipeline
                .get()
                .and_then(|pipeline| pipeline.query_position::<gst::ClockTime>())
        } else {
            self.recorded_time()
        }
        .unwrap_or(gst::ClockTime::ZERO);

        if clock_time == self.duration() {
            return;
        }

        imp.duration.set(clock_time);
        self.notify_duration();

        if let Some(auto_stop_after) = imp.auto_stop_after.get()
            && clock_time >= auto_stop_after
            && matches!(self.state(), RecordingState::Recording)
        {
            tracing::debug!("Auto-stopping recording after {}", auto_stop_after);
            self.stop();
        }
    }

    /// Whether the recording is encoded as a GIF.
    pub fn is_gif(&self) -> bool {
        self.imp().gif_encoder.borrow().is_some()
    }

    /// Size of the output file so far, in bytes.
    pub fn file_size(&self) -> Option<u64> {
        let path = self.imp().file.get()?.path()?;
        std::fs::metadata(path).ok().map(|metadata| metadata.len())
    }

    /// GIF frames `(written, total)` and the estimated time left while
    /// creating the GIF after recording stopped.
    pub fn gif_progress(&self) -> Option<(usize, usize, Option<Duration>)> {
        let imp = self.imp();

        let (written, total) = imp.gif_encoder.borrow().as_ref()?.frames();

        let eta = imp
            .flushing_started
            .get()
            .and_then(|(started, written_at_start)| {
                let elapsed = started.elapsed().as_secs_f64();
                let done = written.saturating_sub(written_at_start) as f64;
                if elapsed < 0.5 || done < 1.0 {
                    return None;
                }
                let remaining = total.saturating_sub(written) as f64;
                Some(Duration::from_secs_f64(remaining * elapsed / done))
            });

        Some((written, total, eta))
    }

    fn update_flushing_progress(&self) {
        let imp = self.imp();

        let RecordingState::Flushing {
            progress: prev_progress,
        } = self.state()
        else {
            return;
        };

        let gif_progress = imp
            .gif_encoder
            .borrow()
            .as_ref()
            .map(|gif_encoder| gif_encoder.progress().unwrap_or(0));
        let progress = gif_progress.unwrap_or_else(|| {
            imp.estimated_final_duration
                .get()
                .map_or(0, |estimated_final_duration| {
                    let progress_percent = self.duration().nseconds() as f64
                        / estimated_final_duration.nseconds() as f64
                        * 100.0;
                    (progress_percent.round() as u8).clamp(0, 100)
                })
        });

        if prev_progress == progress {
            return;
        }

        self.set_state(RecordingState::Flushing { progress });
    }

    /// Waits for gifski to write the remaining frames, then finishes the recording.
    fn finish_gif(&self, gif_encoder: Rc<GifEncoder>, duration: gst::ClockTime) {
        let imp = self.imp();

        // The pipeline is stopped, so only the encoding progress is updated.
        imp.duration_source_id
            .replace(Some(glib::timeout_add_local(
                DURATION_UPDATE_INTERVAL,
                clone!(
                    #[weak(rename_to = obj)]
                    self,
                    #[upgrade_or]
                    glib::ControlFlow::Break,
                    move || {
                        obj.update_flushing_progress();
                        glib::ControlFlow::Continue
                    }
                ),
            )));

        glib::spawn_future_local(clone!(
            #[weak(rename_to = obj)]
            self,
            async move {
                let res = gif_encoder.wait().await;

                // Cancelled while encoding; `cancel` already finished the recording.
                if obj.imp().gif_encoder.take().is_none() {
                    return;
                }

                if let Some(source_id) = obj.imp().duration_source_id.take() {
                    source_id.remove();
                }

                match res {
                    Ok(()) => {
                        obj.set_state(RecordingState::Flushing { progress: 100 });
                        obj.set_finished(Ok((obj.file().clone(), duration)));
                    }
                    Err(err) => {
                        obj.set_finished(Err(
                            err.context(gettext("An error occurred while recording"))
                        ));
                    }
                }
            }
        ));
    }

    fn handle_bus_message(&self, message: &gst::Message) -> glib::ControlFlow {
        use gst::MessageView;

        let imp = self.imp();

        match message.view() {
            MessageView::Error(e) => {
                tracing::debug!(state = ?self.state(), "Received error at bus");

                if let Err(err) = self.pipeline().set_state(gst::State::Null) {
                    tracing::warn!("Failed to stop pipeline on error: {:?}", err);
                }

                if let Some(gif_encoder) = imp.gif_encoder.take() {
                    gif_encoder.cancel();
                }

                self.close_session();

                if let Some(source_id) = imp.duration_source_id.take() {
                    source_id.remove();
                }

                // TODO print error quarks for all glib::Error

                let error = Error::from(e.error())
                    .context(e.debug().unwrap_or_else(|| "<no debug>".into()))
                    .context(gettext("An error occurred while recording"));

                let error = if e.error().matches(gst::ResourceError::OpenWrite) {
                    error.context(ContextWithHelp::new(
                        gettext_f(
                            // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
                            "Failed to open “{path}” for writing",
                            &[("path", &self.file().uri())],
                        ),
                        gettext("Make sure that the saving location exists and is accessible."),
                    ))
                } else {
                    error
                };

                self.set_finished(Err(error));

                glib::ControlFlow::Break
            }
            MessageView::Eos(..) => {
                tracing::debug!("Eos signal received from record bus");

                debug_assert!(
                    matches!(self.state(), RecordingState::Flushing { .. }),
                    "received eos signal on {:?}",
                    self.state()
                );

                self.update_duration();
                let duration = imp
                    .estimated_final_duration
                    .get()
                    .unwrap_or_else(|| self.duration());

                if let Err(err) = self.pipeline().set_state(gst::State::Null) {
                    tracing::error!("Failed to stop pipeline on eos: {:?}", err);
                }

                self.close_session();

                if let Some(source_id) = imp.duration_source_id.take() {
                    source_id.remove();
                }

                let gif_encoder = imp.gif_encoder.borrow().clone();
                if let Some(gif_encoder) = gif_encoder {
                    self.finish_gif(gif_encoder, duration);
                    return glib::ControlFlow::Break;
                }

                self.set_state(RecordingState::Flushing { progress: 100 });
                self.set_finished(Ok((self.file().clone(), duration)));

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

                // Pausing doesn't change the pipeline state; see `PauseControl`.
                if new_state == gst::State::Playing
                    && matches!(
                        self.state(),
                        RecordingState::Init | RecordingState::Delayed { .. }
                    )
                {
                    self.set_state(RecordingState::Recording);
                }

                glib::ControlFlow::Continue
            }
            MessageView::AsyncDone(ad) => {
                tracing::trace!("Received async-done message on bus: {:?}", ad);

                // This is enabled by setting `GST_DEBUG_DUMP_DOT_DIR` to a directory (e.g. `GST_DEBUG_DUMP_DOT_DIR=.`).
                self.pipeline().debug_to_dot_file_with_ts(
                    gst::DebugGraphDetails::VERBOSE,
                    "snapgif-recording-pipeline",
                );

                glib::ControlFlow::Continue
            }
            MessageView::Warning(w) => {
                tracing::warn!("Received warning message on bus: {:?}", w);
                glib::ControlFlow::Continue
            }
            MessageView::Info(i) => {
                tracing::debug!("Received info message on bus: {:?}", i);
                glib::ControlFlow::Continue
            }
            MessageView::Qos(q) => {
                tracing::warn!("Received qos message on bus: {:?}", q);
                glib::ControlFlow::Continue
            }
            other => {
                tracing::trace!("Received other message on bus: {:?}", other);
                glib::ControlFlow::Continue
            }
        }
    }
}

async fn new_screencast_session(
    cursor_mode: CursorMode,
    source_type: SourceType,
    is_multiple_sources: bool,
    restore_token: Option<&str>,
    persist_mode: PersistMode,
    parent_window: Option<&impl IsA<gtk::Window>>,
) -> Result<(Session, Vec<Stream>, Option<String>, OwnedFd)> {
    let proxy = Proxy::new()
        .await
        .context("Failed to create screencast proxy")?;

    tracing::debug!(
        version = ?proxy.version(),
        available_cursor_modes = ?proxy.available_cursor_modes(),
        available_source_types = ?proxy.available_source_types(),
        "Created screencast proxy"
    );

    let session = proxy
        .create_session()
        .await
        .context("Failed to create session")?;

    tracing::debug!(
        ?cursor_mode,
        ?source_type,
        is_multiple_sources,
        restore_token,
        ?persist_mode,
        "Selecting sources"
    );

    session
        .select_sources(
            source_type,
            is_multiple_sources,
            cursor_mode,
            restore_token,
            persist_mode,
        )
        .await
        .context("Failed to select sources")?;

    let window_identifier = if let Some(window) = parent_window {
        WindowIdentifier::new(window.as_ref()).await
    } else {
        WindowIdentifier::None
    };

    tracing::debug!(%window_identifier, "Starting session");

    let (streams, restore_token) = session
        .start(window_identifier)
        .await
        .context("Failed to start session")?;

    let fd = session
        .open_pipe_wire_remote()
        .await
        .context("Failed to open pipewire remote")?;

    Ok((session, streams, restore_token, fd))
}

fn new_recording_path(saving_location: &Path, extension: impl AsRef<OsStr>) -> PathBuf {
    let file_name = glib::DateTime::now_local()
        .expect("You are somehow on year 9999")
        .format("snapgif-%F-%H-%M-%S")
        .expect("Invalid format string");

    let mut path = saving_location.join(file_name);
    path.set_extension(extension);

    path
}
