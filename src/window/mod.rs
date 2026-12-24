mod progress_icon;
mod toggle_button;

use adw::{prelude::*, subclass::prelude::*};
use anyhow::{Error, Result};
use gettextrs::gettext;
use gtk::{
    gdk, gio,
    glib::{self, clone},
};

use std::cell::{Cell, RefCell};

use self::{progress_icon::ProgressIcon, toggle_button::ToggleButton};
use crate::{
    Application,
    cancelled::Cancelled,
    convert,
    config::PROFILE,
    format,
    gif_editor::{self, EditorMode, EditorOutcome},
    help::ContextWithHelp,
    history,
    i18n::gettext_f,
    preferences_dialog::PreferencesDialog,
    profile::Profile,
    recording::{NoProfileError, Recording, RecordingState},
    settings::{CaptureMode, Settings},
    video_trimmer::{self, TrimOutcome},
};

mod imp {
    use super::*;

    #[derive(Debug, Default, gtk::CompositeTemplate)]
    #[template(resource = "/io/github/hex_0x0/Snapgif/ui/window.ui")]
    pub struct Window {
        #[template_child]
        pub(super) title: TemplateChild<adw::WindowTitle>,
        #[template_child]
        pub(super) stack: TemplateChild<gtk::Stack>,
        #[template_child]
        pub(super) main_page: TemplateChild<adw::ToolbarView>,
        #[template_child]
        pub(super) forget_video_sources_revealer: TemplateChild<gtk::Revealer>,
        #[template_child]
        pub(super) recording_page: TemplateChild<gtk::Box>,
        #[template_child]
        pub(super) recording_label: TemplateChild<gtk::Label>,
        #[template_child]
        pub(super) recording_time_label: TemplateChild<gtk::Label>,
        #[template_child]
        pub(super) recording_size_label: TemplateChild<gtk::Label>,
        #[template_child]
        pub(super) pause_record_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub(super) delay_page: TemplateChild<gtk::Box>,
        #[template_child]
        pub(super) delay_label: TemplateChild<gtk::Label>,
        #[template_child]
        pub(super) flushing_page: TemplateChild<gtk::Box>,
        #[template_child]
        pub(super) flushing_title_label: TemplateChild<gtk::Label>,
        #[template_child]
        pub(super) flushing_detail_label: TemplateChild<gtk::Label>,
        #[template_child]
        pub(super) flushing_progress_icon: TemplateChild<ProgressIcon>,

        /// Whether the window was minimized because a recording started.
        pub(super) is_hidden_for_recording: Cell<bool>,
        /// Whether the recording was paused when the view was last updated.
        pub(super) was_paused: Cell<bool>,
        /// Whether a video is being converted to GIF.
        pub(super) is_converting: Cell<bool>,
        pub(super) inhibit_cookie: RefCell<Option<u32>>,
        pub(super) recording: RefCell<Option<(Recording, Vec<glib::SignalHandlerId>)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Window {
        const NAME: &'static str = "SnapgifWindow";
        type Type = super::Window;
        type ParentType = adw::ApplicationWindow;

        fn class_init(klass: &mut Self::Class) {
            ToggleButton::ensure_type();

            klass.bind_template();

            klass.install_action_async("win.toggle-record", None, |obj, _, _| async move {
                obj.toggle_record().await;
            });

            klass.install_action_async("win.convert-video", None, |obj, _, _| async move {
                obj.convert_video().await;
            });

            klass.install_action("win.show-history", None, move |obj, _, _| {
                history::present(obj);
            });

            klass.install_action("win.toggle-pause", None, move |obj, _, _| {
                if let Err(err) = obj.toggle_pause() {
                    let err = err.context(gettext("Failed to toggle pause"));
                    tracing::error!("{:?}", err);
                    obj.present_recording_error_dialog(&err);
                }
            });

            klass.install_action("win.cancel-record", None, move |obj, _, _| {
                obj.cancel_record();
            });

            klass.install_action("win.forget-video-sources", None, move |_obj, _, _| {
                Application::get()
                    .settings()
                    .reset_screencast_restore_token();
            });
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for Window {
        fn constructed(&self) {
            self.parent_constructed();

            let obj = self.obj();

            if PROFILE == "Devel" {
                obj.add_css_class("devel");
            }

            obj.setup_settings();
            obj.setup_drop_target();

            obj.update_view();
            obj.update_title_label();
            obj.update_subtitle_label();
            obj.update_forget_video_sources_action();
        }
    }

    impl WidgetImpl for Window {
        fn map(&self) {
            self.parent_map();

            let obj = self.obj();

            obj.update_audio_actions();
        }
    }

    impl WindowImpl for Window {
        fn close_request(&self) -> glib::Propagation {
            let obj = self.obj();

            if obj.is_busy() {
                glib::spawn_future_local(clone!(
                    #[weak]
                    obj,
                    async move {
                        if obj.run_quit_confirmation_dialog().await.is_proceed() {
                            obj.destroy();
                        }
                    }
                ));
                return glib::Propagation::Stop;
            }

            self.parent_close_request()
        }
    }

    impl ApplicationWindowImpl for Window {}
    impl AdwApplicationWindowImpl for Window {}
}

glib::wrapper! {
    pub struct Window(ObjectSubclass<imp::Window>)
        @extends gtk::Widget, gtk::Window, gtk::ApplicationWindow, adw::ApplicationWindow,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gio::ActionMap, gtk::ShortcutManager, gio::ActionGroup, gtk::Native, gtk::Root;
}

impl Window {
    pub fn new(app: &Application) -> Self {
        glib::Object::builder().property("application", app).build()
    }

    pub fn is_paused(&self) -> bool {
        self.imp()
            .recording
            .borrow()
            .as_ref()
            .is_some_and(|(recording, _)| matches!(recording.state(), RecordingState::Paused))
    }

    /// Returns `true` if a recording is running or paused.
    pub fn is_recording(&self) -> bool {
        self.imp()
            .recording
            .borrow()
            .as_ref()
            .is_some_and(|(recording, _)| {
                matches!(
                    recording.state(),
                    RecordingState::Recording | RecordingState::Paused
                )
            })
    }

    /// Returns `true` if a recording is being set up, such as while the area is
    /// being selected.
    pub fn is_starting(&self) -> bool {
        self.imp()
            .recording
            .borrow()
            .as_ref()
            .is_some_and(|(recording, _)| matches!(recording.state(), RecordingState::Init))
    }

    /// Returns `true` if the window is busy with a recording.
    pub fn is_busy(&self) -> bool {
        self.imp().is_converting.get()
            || self
                .imp()
            .recording
            .borrow()
            .as_ref()
            .is_some_and(|(recording, _)| {
                matches!(
                    recording.state(),
                    RecordingState::Recording
                        | RecordingState::Paused
                        | RecordingState::Flushing { .. }
                )
            })
    }

    /// Returns `Proceed` if the user wants to proceed with the quit operation.
    pub async fn run_quit_confirmation_dialog(&self) -> glib::Propagation {
        const CANCEL_RESPONSE_ID: &str = "cancel";
        const QUIT_RESPONSE_ID: &str = "quit";

        debug_assert!(
            self.is_busy(),
            "quit confirmation dialog must only be presented when busy"
        );

        let body_text = match self
            .imp()
            .recording
            .borrow()
            .as_ref()
            .map(|(recording, _)| recording.state())
        {
            Some(RecordingState::Recording) | Some(RecordingState::Paused) => gettext(
                "A recording is currently in progress. Quitting immediately may cause the recording to be unplayable. Please stop the recording before quitting.",
            ),
            Some(RecordingState::Flushing { .. }) => gettext(
                "Quitting will cancel the processing and may cause the recording to be unplayable.",
            ),
            _ => gettext("A video is currently being converted. Quitting will cancel it."),
        };

        let dialog = adw::AlertDialog::builder()
            .heading(gettext("Quit the Application?"))
            .body(body_text)
            .close_response(CANCEL_RESPONSE_ID)
            .default_response(CANCEL_RESPONSE_ID)
            .build();
        dialog.add_response(CANCEL_RESPONSE_ID, &gettext("Cancel"));

        dialog.add_response(QUIT_RESPONSE_ID, &gettext("Quit"));
        dialog.set_response_appearance(QUIT_RESPONSE_ID, adw::ResponseAppearance::Destructive);

        match dialog.choose_future(Some(self)).await.as_str() {
            CANCEL_RESPONSE_ID => glib::Propagation::Stop,
            QUIT_RESPONSE_ID => glib::Propagation::Proceed,
            _ => unreachable!(),
        }
    }

    fn present_recording_error_dialog(&self, err: &Error) {
        const OK_RESPONSE_ID: &str = "ok";

        let err_text = format!("{:?}", err);

        let err_view = gtk::TextView::builder()
            .buffer(&gtk::TextBuffer::builder().text(&err_text).build())
            .editable(false)
            .monospace(true)
            .top_margin(6)
            .bottom_margin(6)
            .left_margin(6)
            .right_margin(6)
            .build();

        let scrolled_window = gtk::ScrolledWindow::builder()
            .min_content_width(360)
            .min_content_height(120)
            .child(&err_view)
            .build();

        let scrolled_window_row = gtk::ListBoxRow::builder()
            .overflow(gtk::Overflow::Hidden)
            .activatable(false)
            .selectable(false)
            .child(&scrolled_window)
            .build();
        scrolled_window_row.add_css_class("error-view");

        let copy_button = gtk::Button::builder()
            .valign(gtk::Align::Center)
            .tooltip_text(gettext("Copy to clipboard"))
            .icon_name("edit-copy-symbolic")
            .build();
        copy_button.connect_clicked(move |button| {
            button.clipboard().set_text(&err_text);
            button.set_tooltip_text(Some(&gettext("Copied to clipboard")));
            button.set_icon_name("checkmark-symbolic");
            button.add_css_class("copy-done");
        });

        let expander = adw::ExpanderRow::builder()
            .title(gettext("Show detailed error"))
            .activatable(false)
            .build();
        expander.add_row(&scrolled_window_row);
        expander.add_suffix(&copy_button);

        let list_box = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .build();
        list_box.add_css_class("boxed-list");
        list_box.append(&expander);

        let dialog = adw::AlertDialog::builder()
            .heading(err.to_string())
            .body_use_markup(true)
            .default_response(OK_RESPONSE_ID)
            .extra_child(&list_box)
            .build();

        if let Some(context) = err.downcast_ref::<ContextWithHelp>() {
            dialog.set_body(&format!(
                "<b>{}</b>: {}",
                gettext("Help"),
                context.help_message()
            ));
        }

        dialog.add_response(OK_RESPONSE_ID, &gettext("Ok, Got It"));
        dialog.present(Some(self));
    }

    fn present_no_profile_error_dialog(&self) {
        const OPEN_RESPONSE_ID: &str = "open";
        const LATER_RESPONSE_ID: &str = "later";

        let dialog = adw::AlertDialog::builder()
            .heading(gettext("Open Preferences?"))
            .body(gettext("The previously selected format may have been unavailable. Open preferences and select a format to continue recording."))
            .default_response(OPEN_RESPONSE_ID)
            .build();

        dialog.add_response(LATER_RESPONSE_ID, &gettext("Later"));

        dialog.add_response(OPEN_RESPONSE_ID, &gettext("Open"));
        dialog.set_response_appearance(OPEN_RESPONSE_ID, adw::ResponseAppearance::Suggested);

        dialog.connect_response(
            Some(OPEN_RESPONSE_ID),
            clone!(
                #[weak(rename_to = obj)]
                self,
                move |dialog, _| {
                    dialog.close();

                    let app = Application::get();
                    let preferences_dialog = PreferencesDialog::new(app.settings());
                    preferences_dialog.present(Some(&obj));

                    let was_focused = preferences_dialog.profile_row_grab_focus();
                    debug_assert!(was_focused);
                }
            ),
        );

        dialog.present(Some(self));
    }

    async fn toggle_record(&self) {
        let imp = self.imp();

        if let Some((ref recording, _)) = *imp.recording.borrow() {
            recording.stop();
            return;
        }

        let recording = Recording::new();
        let handler_ids = vec![
            recording.connect_state_notify(clone!(
                #[weak(rename_to = obj)]
                self,
                move |_| {
                    obj.update_view();
                    obj.update_inhibit();
                }
            )),
            recording.connect_duration_notify(clone!(
                #[weak(rename_to = obj)]
                self,
                move |recording| {
                    let imp = obj.imp();
                    let formatted_time = format::digital_clock(recording.duration());
                    imp.recording_time_label.set_label(&formatted_time);
                    let formatted_size = recording
                        .file_size()
                        .map(|size| glib::format_size(size).to_string())
                        .unwrap_or_default();
                    imp.recording_size_label.set_label(&formatted_size);
                }
            )),
            recording.connect_finished(clone!(
                #[weak(rename_to = obj)]
                self,
                move |recording, res| {
                    obj.handle_recording_finished(recording, res);
                }
            )),
        ];
        imp.recording
            .replace(Some((recording.clone(), handler_ids)));

        self.update_inhibit();

        recording
            .start(Some(self), Application::get().settings())
            .await;
    }

    /// Lets the user review the GIF if `review`, then notifies about the file.
    async fn finish_output(&self, file: &gio::File, duration: gst::ClockTime, review: bool) {
        let mut file = file.clone();
        let mut duration = duration;
        let mut needs_fitting = file
            .path()
            .is_some_and(|path| path.extension().is_some_and(|ext| ext == "gif"));

        if review {
            match gif_editor::edit(self, &file, EditorMode::Review).await {
                Ok(EditorOutcome::Saved {
                    file: new_file,
                    duration: new_duration,
                    is_size_handled,
                }) => {
                    file = new_file;
                    duration = new_duration;
                    needs_fitting = !is_size_handled;
                }
                Ok(EditorOutcome::Discarded) => return,
                Ok(EditorOutcome::Cancelled) => {}
                Err(err) => {
                    tracing::error!("Failed to review GIF: {:?}", err);
                    self.present_recording_error_dialog(
                        &err.context(gettext("Failed to edit GIF")),
                    );
                }
            }
        }

        if needs_fitting && let Err(err) = gif_editor::fit_to_max_size(self, &file).await {
            tracing::error!("Failed to fit GIF: {:?}", err);
            self.present_recording_error_dialog(
                &err.context(gettext("Failed to reduce the file size")),
            );
        }

        let app = Application::get();
        if app.settings().copy_after_recording() {
            app.copy_to_clipboard(&file.uri());
        }
        app.send_record_success_notification(&file, duration).await;

        let recent_manager = gtk::RecentManager::default();
        recent_manager.add_item(&file.uri());

        history::refresh_if_open();
    }

    async fn convert_video(&self) {
        if self.is_busy() {
            return;
        }

        let filter = gtk::FileFilter::new();
        filter.set_name(Some(&gettext("Videos")));
        filter.add_mime_type("video/*");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);

        let file_dialog = gtk::FileDialog::builder()
            .title(gettext("Select Videos to Convert"))
            .modal(true)
            .filters(&filters)
            .default_filter(&filter)
            .build();
        match file_dialog.open_multiple_future(Some(self)).await {
            Ok(files) => {
                let inputs = files
                    .iter::<gio::File>()
                    .filter_map(|file| file.ok())
                    .collect::<Vec<_>>();
                self.convert_videos(&inputs).await;
            }
            Err(err) => tracing::debug!("No video selected: {:?}", err),
        }
    }

    /// Converts videos to GIFs. The user can trim and review a single one.
    async fn convert_videos(&self, inputs: &[gio::File]) {
        if inputs.is_empty() || self.is_busy() {
            return;
        }

        self.set_converting(true);

        let mut range = None;
        if let [input] = inputs {
            match video_trimmer::choose_range(self, input).await {
                Ok(TrimOutcome::Convert(chosen_range)) => range = chosen_range,
                Ok(TrimOutcome::Cancelled) => {
                    self.set_converting(false);
                    return;
                }
                // Converting shows a proper error if the video is broken.
                Err(err) => tracing::warn!("Failed to preview video: {:?}", err),
            }
        }

        let app = Application::get();
        let settings = app.settings();
        let mut converted = Vec::new();
        let mut last_err = None;
        for (index, input) in inputs.iter().enumerate() {
            let output = convert::output_path_for(input, &settings.saving_location());
            let number = (index, inputs.len());
            match convert::convert(self, input, &output, range, number, settings).await {
                Ok(duration) => converted.push((gio::File::for_path(&output), duration)),
                Err(err) if err.is::<Cancelled>() => {
                    tracing::debug!("{:?}", err);
                    break;
                }
                Err(err) => {
                    tracing::error!("{:?}", err);
                    let name = input.basename().unwrap_or_default();
                    last_err = Some(err.context(gettext_f(
                        // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
                        "Failed to convert “{name}” to GIF",
                        &[("name", &name.display().to_string())],
                    )));
                }
            }
        }

        self.set_converting(false);
        if let Some(err) = last_err {
            self.present_recording_error_dialog(&err);
        }

        if inputs.len() == 1 {
            if let Some((file, duration)) = converted.first() {
                self.finish_output(file, *duration, settings.review_gif_before_saving())
                    .await;
            }
        } else if !converted.is_empty() {
            for (file, _) in &converted {
                if let Err(err) = gif_editor::fit_to_max_size(self, file).await {
                    tracing::error!("Failed to fit GIF: {:?}", err);
                }
            }
            history::present(self);
        }
    }

    fn set_converting(&self, is_converting: bool) {
        self.imp().is_converting.set(is_converting);
        self.update_view();
    }

    /// Converts videos that are dropped on the window.
    fn setup_drop_target(&self) {
        let drop_target =
            gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        drop_target.connect_drop(clone!(
            #[weak(rename_to = obj)]
            self,
            #[upgrade_or]
            false,
            move |_, value, _, _| {
                let Ok(file_list) = value.get::<gdk::FileList>() else {
                    return false;
                };
                let videos = file_list
                    .files()
                    .into_iter()
                    .filter(is_video)
                    .collect::<Vec<_>>();
                if videos.is_empty() || obj.is_busy() {
                    return false;
                }
                glib::spawn_future_local(async move { obj.convert_videos(&videos).await });
                true
            }
        ));
        self.add_controller(drop_target);
    }

    fn toggle_pause(&self) -> Result<()> {
        let imp = self.imp();

        if let Some((ref recording, _)) = *imp.recording.borrow() {
            if matches!(recording.state(), RecordingState::Paused) {
                recording.resume()?;
            } else {
                recording.pause()?;
            };
        }

        Ok(())
    }

    fn cancel_record(&self) {
        let imp = self.imp();

        if let Some((ref recording, _)) = *imp.recording.borrow() {
            recording.cancel();
        }
    }

    fn handle_recording_finished(
        &self,
        recording: &Recording,
        res: &Result<(gio::File, gst::ClockTime)>,
    ) {
        debug_assert_eq!(recording.state(), RecordingState::Finished);

        // Dialogs below attach to this window, which the area selector may
        // have hidden.
        self.remove_css_class("concealed");
        if !self.is_visible() {
            self.present();
        }

        match res {
            Ok((recording_file, duration)) => {
                let duration = *duration;
                let is_gif = recording_file
                    .path()
                    .is_some_and(|path| path.extension().is_some_and(|ext| ext == "gif"));
                let review = is_gif && Application::get().settings().review_gif_before_saving();
                glib::spawn_future_local(clone!(
                    #[weak(rename_to = obj)]
                    self,
                    #[strong]
                    recording_file,
                    async move {
                        obj.finish_output(&recording_file, duration, review).await;
                    }
                ));
            }
            Err(err) => {
                if err.is::<Cancelled>() {
                    tracing::debug!("{:?}", err);
                } else if err.is::<NoProfileError>() {
                    self.present_no_profile_error_dialog();
                } else {
                    tracing::error!("{:?}", err);

                    self.present_recording_error_dialog(err);

                    if let Some(surface) = self.surface() {
                        surface.beep();
                    }
                }
            }
        }

        if let Some((recording, handler_ids)) = self.imp().recording.take() {
            for handler_id in handler_ids {
                recording.disconnect(handler_id);
            }

            self.update_inhibit();
        } else {
            tracing::warn!("Recording finished but no stored recording");
        }
    }

    fn update_inhibit(&self) {
        let imp = self.imp();

        let app = Application::get();
        let is_busy = self.is_busy();

        if is_busy && imp.inhibit_cookie.borrow().is_none() {
            let inhibit_cookie = app.inhibit(
                Some(self),
                gtk::ApplicationInhibitFlags::LOGOUT | gtk::ApplicationInhibitFlags::IDLE,
                Some(&gettext("A recording is in progress")),
            );
            imp.inhibit_cookie.replace(Some(inhibit_cookie));

            tracing::debug!("Inhibited logout and idle");
        } else if !is_busy && let Some(inhibit_cookie) = imp.inhibit_cookie.take() {
            app.uninhibit(inhibit_cookie);

            tracing::debug!("Uninhibited logout and idle");
        }
    }

    fn update_view(&self) {
        let imp = self.imp();

        // TODO disregard ms granularity recording state change

        let state = imp
            .recording
            .borrow()
            .as_ref()
            .map_or(RecordingState::Init, |(recording, _)| recording.state());

        match state {
            RecordingState::Init | RecordingState::Finished => {
                self.unhide_after_recording();
                // The area selector hides the window; bring it back if the
                // recording never got going.
                self.remove_css_class("concealed");
                if !self.is_visible() {
                    self.present();
                }

                imp.stack.set_visible_child(&*imp.main_page);

                imp.recording_time_label
                    .set_label(&format::digital_clock(gst::ClockTime::ZERO));
                imp.recording_size_label.set_label("");
            }
            RecordingState::Delayed { secs_left } => {
                // Show the countdown even if the area selector hid the window.
                self.remove_css_class("concealed");
                if !self.is_visible() {
                    self.present();
                }
                imp.delay_label.set_label(&secs_left.to_string());

                imp.stack.set_visible_child(&*imp.delay_page);
            }
            RecordingState::Recording => {
                if imp.was_paused.take() {
                    // The window may have been opened to resume; hide it again.
                    imp.is_hidden_for_recording.set(false);
                }
                self.hide_for_recording();

                imp.pause_record_button
                    .set_icon_name("media-playback-pause-symbolic");
                imp.pause_record_button
                    .set_tooltip_text(Some(&gettext("Pause Recording")));
                imp.recording_label.set_label(&gettext("Recording"));
                imp.recording_time_label.remove_css_class("paused");

                imp.stack.set_visible_child(&*imp.recording_page);
            }
            RecordingState::Paused => {
                if !imp.was_paused.replace(true) && imp.is_hidden_for_recording.get() {
                    Application::get().send_recording_notification(true);
                }

                imp.pause_record_button
                    .set_icon_name("media-playback-start-symbolic");
                imp.pause_record_button
                    .set_tooltip_text(Some(&gettext("Resume Recording")));
                imp.recording_label.set_label(&gettext("Paused"));
                imp.recording_time_label.add_css_class("paused");

                imp.stack.set_visible_child(&*imp.recording_page);
            }
            RecordingState::Flushing { progress } => {
                // Show the progress of creating the GIF.
                self.unhide_after_recording();

                imp.flushing_progress_icon
                    .set_progress(progress as f64 / 100.0);

                let gif_progress = imp
                    .recording
                    .borrow()
                    .as_ref()
                    .and_then(|(recording, _)| recording.gif_progress());
                if let Some((written, total, eta)) = gif_progress {
                    imp.flushing_title_label.set_label(&gettext("Creating GIF…"));

                    let mut detail = gettext_f(
                        // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
                        "{written} / {total} frames",
                        &[
                            ("written", &written.min(total).to_string()),
                            ("total", &total.to_string()),
                        ],
                    );
                    if let Some(eta) = eta {
                        detail.push_str(" · ");
                        detail.push_str(&gettext_f(
                            // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
                            "about {time} left",
                            &[("time", &format::duration(gst::ClockTime::from_seconds(
                                eta.as_secs().max(1),
                            )))],
                        ));
                    }
                    imp.flushing_detail_label.set_label(&detail);
                    imp.flushing_detail_label.set_visible(true);
                } else {
                    imp.flushing_title_label.set_label(&gettext("Finishing…"));
                    imp.flushing_detail_label.set_visible(false);
                }

                imp.stack.set_visible_child(&*imp.flushing_page);
            }
        }

        Application::get().update_tray_state();

        let is_converting = imp.is_converting.get();
        self.action_set_enabled(
            "win.toggle-record",
            !is_converting
                && !matches!(
                    state,
                    RecordingState::Delayed { .. } | RecordingState::Flushing { .. }
                ),
        );
        self.action_set_enabled(
            "win.convert-video",
            !is_converting && matches!(state, RecordingState::Init | RecordingState::Finished),
        );
        self.action_set_enabled(
            "win.toggle-pause",
            matches!(state, RecordingState::Recording | RecordingState::Paused),
        );
        self.action_set_enabled(
            "win.cancel-record",
            matches!(
                state,
                RecordingState::Delayed { .. } | RecordingState::Flushing { .. }
            ),
        );
    }

    /// Minimizes the window so it doesn't appear in the recording, and shows a
    /// notification to stop the recording instead.
    fn hide_for_recording(&self) {
        let imp = self.imp();

        if imp.is_hidden_for_recording.get() {
            return;
        }

        if !Application::get().settings().hide_window_while_recording() {
            // The area selector may have hidden the window.
            if !self.is_visible() {
                self.present();
            }
            return;
        }

        imp.is_hidden_for_recording.set(true);
        // If the area selector already hid the window, keep it hidden rather
        // than flashing it on screen just to minimize it.
        if self.is_visible() {
            self.minimize();
        }
        Application::get().send_recording_notification(false);
    }

    fn unhide_after_recording(&self) {
        let imp = self.imp();

        imp.was_paused.set(false);

        if !imp.is_hidden_for_recording.replace(false) {
            return;
        }

        Application::get().withdraw_notification("recording");
        self.present();
    }

    fn update_title_label(&self) {
        let imp = self.imp();

        match Application::get().settings().capture_mode() {
            CaptureMode::MonitorWindow => imp.title.set_title(&gettext("Normal")),
            CaptureMode::Selection => imp.title.set_title(&gettext("Selection")),
        }
    }

    fn update_subtitle_label(&self) {
        let imp = self.imp();

        let app = Application::get();
        let settings = app.settings();

        let profile = settings.profile();
        let profile_text = profile.map_or_else(|| gettext("None"), |profile| profile.name().to_string());
        let framerate = if profile.is_some_and(|profile| profile.uses_gifski()) {
            gst::Fraction::from_integer(settings.gif_framerate() as i32)
        } else {
            settings.framerate()
        };
        let framerate_text = format::framerate(framerate);

        imp.title
            .set_subtitle(&format!("{} • {} FPS", profile_text, framerate_text));
    }

    fn update_audio_actions(&self) {
        let is_enabled = Application::get()
            .settings()
            .profile()
            .is_none_or(|profile| profile.supports_audio());

        self.action_set_enabled("win.record-desktop-audio", is_enabled);
        self.action_set_enabled("win.record-microphone", is_enabled);
    }

    fn update_forget_video_sources_action(&self) {
        let has_restore_token = !Application::get()
            .settings()
            .screencast_restore_token()
            .is_empty();

        self.imp()
            .forget_video_sources_revealer
            .set_reveal_child(has_restore_token);

        self.action_set_enabled("win.forget-video-sources", has_restore_token);
    }

    fn setup_settings(&self) {
        let app = Application::get();
        let settings = app.settings();

        settings.connect_capture_mode_changed(clone!(
            #[weak(rename_to = obj)]
            self,
            move |_| {
                obj.update_title_label();
            }
        ));

        settings.connect_profile_changed(clone!(
            #[weak(rename_to = obj)]
            self,
            move |_| {
                obj.update_audio_actions();
                obj.update_subtitle_label();
            }
        ));

        settings.connect_framerate_changed(clone!(
            #[weak(rename_to = obj)]
            self,
            move |_| {
                obj.update_subtitle_label();
            }
        ));
        settings.connect_gif_framerate_changed(clone!(
            #[weak(rename_to = obj)]
            self,
            move |_| {
                obj.update_subtitle_label();
            }
        ));

        let output_kind_action = gio::SimpleAction::new_stateful(
            "output-kind",
            Some(glib::VariantTy::STRING),
            &output_kind(settings).to_variant(),
        );
        output_kind_action.connect_change_state(|_, value| {
            if let Some(kind) = value.and_then(|value| value.get::<String>()) {
                set_output_kind(Application::get().settings(), &kind);
            }
        });
        settings.connect_profile_changed(clone!(
            #[weak]
            output_kind_action,
            move |settings| {
                output_kind_action.set_state(&output_kind(settings).to_variant());
            }
        ));
        self.add_action(&output_kind_action);

        settings.connect_screencast_restore_token_changed(clone!(
            #[weak(rename_to = obj)]
            self,
            move |_| {
                obj.update_forget_video_sources_action();
            }
        ));

        self.add_action(&settings.create_record_desktop_audio_action());
        self.add_action(&settings.create_record_microphone_action());
        self.add_action(&settings.create_show_pointer_action());
        self.add_action(&settings.create_capture_mode_action());
    }
}

fn is_video(file: &gio::File) -> bool {
    let (content_type, _) = gio::content_type_guess(file.basename(), None::<&[u8]>);
    gio::content_type_get_mime_type(&content_type).is_some_and(|mime| mime.starts_with("video/"))
}

pub fn output_kind(settings: &Settings) -> &'static str {
    if settings.profile().is_some_and(|profile| profile.uses_gifski()) {
        "gif"
    } else {
        "video"
    }
}

/// Switches between the GIF profile and the last used video profile.
pub fn set_output_kind(settings: &Settings, kind: &str) {
    let current = settings.profile();
    let is_gif = current.is_some_and(|profile| profile.uses_gifski());

    match kind {
        "gif" if !is_gif => {
            if let Some(current) = current {
                settings.set_previous_video_profile_id(current.id());
            }
            let gif_profile = Profile::all().ok().and_then(|profiles| {
                profiles
                    .iter()
                    .find(|profile| profile.uses_gifski() && profile.is_available())
            });
            settings.set_profile(gif_profile);
        }
        "video" if is_gif => {
            let previous_id = settings.previous_video_profile_id();
            let video_profile = Profile::from_id(&previous_id)
                .ok()
                .filter(|profile| profile.is_available() && !profile.uses_gifski())
                .or_else(|| {
                    Profile::all().ok().and_then(|profiles| {
                        profiles.iter().find(|profile| {
                            !profile.uses_gifski()
                                && !profile.is_experimental()
                                && profile.is_available()
                        })
                    })
                });
            settings.set_profile(video_profile);
        }
        _ => {}
    }
}
