use adw::{prelude::*, subclass::prelude::*};
use gettextrs::gettext;
use gtk::{
    gdk, gio,
    glib::{self, clone},
};

use crate::{
    about,
    area_selector::AreaSelector,
    config::{APP_ID, PKGDATADIR, PROFILE, VERSION},
    format,
    preferences_dialog::PreferencesDialog,
    settings::{CaptureMode, Settings},
    tray::{Tray, TrayCommand, TrayState},
    window::{self, Window},
};

mod imp {
    use std::cell::{Cell, OnceCell, RefCell};

    use super::*;

    #[derive(Debug, Default)]
    pub struct Application {
        pub(super) settings: OnceCell<Settings>,
        pub(super) tray: RefCell<Option<(Tray, gio::ApplicationHoldGuard)>>,
        pub(super) is_tray_spawning: Cell<bool>,
        pub(super) repeats_last_area: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Application {
        const NAME: &'static str = "SnapgifApplication";
        type Type = super::Application;
        type ParentType = adw::Application;
    }

    impl ObjectImpl for Application {}

    impl ApplicationImpl for Application {
        fn activate(&self) {
            self.parent_activate();

            let obj = self.obj();

            if AreaSelector::raise_open() {
                return;
            }
            if let Some(window) = obj.windows().first() {
                window.present();
                return;
            }

            let window = Window::new(&obj);
            window.present();
        }

        fn handle_local_options(
            &self,
            options: &glib::VariantDict,
        ) -> std::ops::ControlFlow<glib::ExitCode> {
            let action_name = ["record-area", "record-last-area"]
                .into_iter()
                .find(|name| options.contains(name));
            if let Some(action_name) = action_name {
                let obj = self.obj();
                if let Err(err) = obj.register(gio::Cancellable::NONE) {
                    tracing::error!("Failed to register application: {:?}", err);
                    return std::ops::ControlFlow::Break(glib::ExitCode::FAILURE);
                }
                gio::prelude::ActionGroupExt::activate_action(&*obj, action_name, None);
                if obj.is_remote() {
                    return std::ops::ControlFlow::Break(glib::ExitCode::SUCCESS);
                }
            }

            self.parent_handle_local_options(options)
        }

        fn startup(&self) {
            self.parent_startup();

            gtk::Window::set_default_icon_name(APP_ID);

            let obj = self.obj();

            obj.setup_gactions();
            obj.setup_accels();
            obj.setup_tray();
        }

        fn shutdown(&self) {
            if let Some((tray, _hold_guard)) = self.tray.take() {
                tray.shutdown();
            }

            self.parent_shutdown();
        }
    }

    impl GtkApplicationImpl for Application {}
    impl AdwApplicationImpl for Application {}
}

glib::wrapper! {
    pub struct Application(ObjectSubclass<imp::Application>)
        @extends gio::Application, gtk::Application, adw::Application,
        @implements gio::ActionMap, gio::ActionGroup;
}

impl Application {
    pub fn new() -> Self {
        let app: Self = glib::Object::builder()
            .property("application-id", APP_ID)
            .property("resource-base-path", "/io/github/hex_0x0/Snapgif/")
            .build();
        app.add_main_option(
            "record-area",
            glib::Char::from(b'a'),
            glib::OptionFlags::NONE,
            glib::OptionArg::None,
            "Select an area and start recording it, or stop the current recording",
            None,
        );
        app.add_main_option(
            "record-last-area",
            glib::Char::from(b'l'),
            glib::OptionFlags::NONE,
            glib::OptionArg::None,
            "Record the same area as last time, or stop the current recording",
            None,
        );
        app
    }

    /// Returns the global instance of `Application`.
    ///
    /// # Panics
    ///
    /// Panics if the app is not running or if this is called on a non-main thread.
    pub fn get() -> Self {
        debug_assert!(
            gtk::is_initialized_main_thread(),
            "application must only be accessed in the main thread"
        );

        gio::Application::default().unwrap().downcast().unwrap()
    }

    pub fn settings(&self) -> &Settings {
        self.imp().settings.get_or_init(|| {
            let settings = Settings::default();

            if tracing::enabled!(tracing::Level::TRACE) {
                settings.connect_changed(None, |settings, key| {
                    tracing::trace!("Settings `{}` changed to `{}`", key, settings.value(key));
                });
            }

            settings
        })
    }

    pub fn window(&self) -> Window {
        self.active_window()
            .map_or_else(|| Window::new(self), |w| w.downcast().unwrap())
    }

    pub async fn send_record_success_notification(
        &self,
        recording_file: &gio::File,
        duration: gst::ClockTime,
    ) {
        let mut body_fragments = vec![format::duration(duration)];

        match recording_file
            .query_info_future(
                gio::FILE_ATTRIBUTE_STANDARD_SIZE,
                gio::FileQueryInfoFlags::NONE,
                glib::Priority::DEFAULT_IDLE,
            )
            .await
        {
            Ok(file_info) => {
                let formatted_size = glib::format_size(file_info.size() as u64);
                body_fragments.push(formatted_size.to_string());
            }
            Err(err) => tracing::warn!("Failed to get file size: {:?}", err),
        }

        // Translators: This is a message that the user will see when the recording is finished.
        let notification = gio::Notification::new(&gettext("Screencast recorded"));
        notification.set_body(Some(&body_fragments.join(", ")));
        notification.set_default_action_and_target_value(
            "app.launch-uri",
            Some(&recording_file.uri().to_variant()),
        );
        notification.add_button_with_target_value(
            &gettext("Copy"),
            "app.copy-to-clipboard",
            Some(&recording_file.uri().to_variant()),
        );
        notification.add_button_with_target_value(
            &gettext("Show in Files"),
            "app.show-in-files",
            Some(&recording_file.uri().to_variant()),
        );

        self.send_notification(Some("record-success"), &notification);
    }

    /// Notification shown while the window is hidden during a recording.
    pub fn send_recording_notification(&self, is_paused: bool) {
        let notification = if is_paused {
            let notification = gio::Notification::new(&gettext("Paused"));
            notification.set_body(Some(&gettext("The recording is paused")));
            notification.add_button(&gettext("Resume"), "app.toggle-pause");
            notification
        } else {
            let notification = gio::Notification::new(&gettext("Recording"));
            notification.set_body(Some(&gettext("snapgif is recording your screen")));
            notification.add_button(&gettext("Pause"), "app.toggle-pause");
            notification
        };
        notification.set_default_action("app.show-window");
        notification.add_button(&gettext("Stop"), "app.stop-recording");

        self.send_notification(Some("recording"), &notification);
    }

    /// Starts or stops a recording. Used by the notification, the tray icon and
    /// keyboard shortcuts set up via `gapplication action`.
    pub fn toggle_record(&self) {
        if AreaSelector::raise_open() {
            return;
        }
        let window = self.window();
        if !window.is_visible() {
            window.present();
        }
        if let Err(err) = WidgetExt::activate_action(&window, "win.toggle-record", None) {
            tracing::warn!("Failed to toggle record: {:?}", err);
        }
    }

    /// Pauses or resumes the current recording.
    pub fn toggle_pause(&self) {
        let window = self.window();
        if !window.is_recording() {
            return;
        }
        if let Err(err) = WidgetExt::activate_action(&window, "win.toggle-pause", None) {
            tracing::warn!("Failed to toggle pause: {:?}", err);
        }
    }

    /// Opens the area selector and starts recording it, or stops the current
    /// recording. Meant for a global shortcut such as Ctrl+Print.
    ///
    /// If `repeats_last`, the area of the last recording is used without
    /// asking, if there is one.
    pub fn record_area(&self, repeats_last: bool) {
        // Bring back a selector that got lost behind other windows.
        if AreaSelector::raise_open() {
            return;
        }
        let window = self.window();
        if window.is_starting() {
            // The desktop is still asking what to share.
            return;
        }
        if window.is_recording() {
            self.toggle_record();
            return;
        }
        if window.is_busy() {
            window.present();
            return;
        }
        self.settings().set_capture_mode(CaptureMode::Selection);
        // Raise the window, invisibly, so it gets focus from the shortcut's
        // activation and can pass it on to the area selector. Otherwise the
        // selector opens behind a full-screen app. The window removes the
        // class itself when it shows again.
        window.add_css_class("concealed");
        window.present();
        self.imp().repeats_last_area.set(repeats_last);
        self.toggle_record();
    }

    /// Whether the recording that is starting uses the last area. Only applies
    /// to one recording.
    pub fn take_repeats_last_area(&self) -> bool {
        self.imp().repeats_last_area.take()
    }

    /// Copies the file at `uri` to the clipboard, so it can be pasted in other apps.
    pub fn copy_to_clipboard(&self, uri: &str) {
        let window = self.window();
        // A Wayland client needs focus to set the clipboard.
        window.present();

        let file_list = gdk::FileList::from_array(&[gio::File::for_uri(uri)]);
        let provider = gdk::ContentProvider::for_value(&file_list.to_value());
        if let Err(err) = window.clipboard().set_content(Some(&provider)) {
            tracing::warn!("Failed to copy `{}` to clipboard: {:?}", uri, err);
        }
    }

    fn tray_state(&self) -> TrayState {
        let window = self
            .active_window()
            .and_then(|window| window.downcast::<Window>().ok());
        let is_recording = window.as_ref().is_some_and(|window| window.is_recording());
        let is_paused = window.is_some_and(|window| window.is_paused());
        let is_gif = self
            .settings()
            .profile()
            .is_some_and(|profile| profile.uses_gifski());
        TrayState {
            is_recording,
            is_paused,
            is_gif,
        }
    }

    /// Updates the tray menu and icon to the current recording state.
    pub fn update_tray_state(&self) {
        if let Some((tray, _)) = self.imp().tray.borrow().as_ref() {
            tray.set_state(self.tray_state());
        }
    }

    fn setup_tray(&self) {
        let settings = self.settings();
        settings.connect_show_tray_icon_changed(clone!(
            #[weak(rename_to = obj)]
            self,
            move |_| {
                obj.update_tray_visibility();
            }
        ));
        settings.connect_profile_changed(clone!(
            #[weak(rename_to = obj)]
            self,
            move |_| {
                obj.update_tray_state();
            }
        ));
        self.update_tray_visibility();
    }

    fn update_tray_visibility(&self) {
        let imp = self.imp();

        if !self.settings().show_tray_icon() {
            if let Some((tray, _hold_guard)) = imp.tray.take() {
                tray.shutdown();
            }
            return;
        }

        if imp.tray.borrow().is_some() || imp.is_tray_spawning.get() {
            return;
        }

        imp.is_tray_spawning.set(true);
        glib::spawn_future_local(clone!(
            #[weak(rename_to = obj)]
            self,
            async move {
                let res = Tray::spawn(
                    obj.tray_state(),
                    clone!(
                        #[weak]
                        obj,
                        move |command| obj.handle_tray_command(command)
                    ),
                )
                .await;
                obj.imp().is_tray_spawning.set(false);

                match res {
                    Ok(tray) => {
                        if obj.settings().show_tray_icon() {
                            // Keep running in the tray when the window is closed.
                            let hold_guard = obj.hold();
                            obj.imp().tray.replace(Some((tray, hold_guard)));
                            obj.update_tray_state();
                        } else {
                            tray.shutdown();
                        }
                    }
                    Err(err) => {
                        tracing::warn!("Failed to show tray icon: {:?}", err);
                    }
                }
            }
        ));
    }

    fn handle_tray_command(&self, command: TrayCommand) {
        match command {
            TrayCommand::ToggleRecord => self.toggle_record(),
            TrayCommand::RecordLastArea => self.record_area(true),
            TrayCommand::TogglePause => self.toggle_pause(),
            TrayCommand::ShowWindow => {
                if !AreaSelector::raise_open() {
                    self.window().present();
                }
            }
            TrayCommand::SetOutputKind(kind) => window::set_output_kind(self.settings(), kind),
            TrayCommand::ShowPreferences => {
                let window = self.window();
                window.present();
                let dialog = PreferencesDialog::new(self.settings());
                dialog.present(Some(&window));
            }
            TrayCommand::Quit => self.quit(),
        }
    }

    pub fn run(&self) -> glib::ExitCode {
        tracing::info!("snapgif ({})", APP_ID);
        tracing::info!("Version: {} ({})", VERSION, PROFILE);
        tracing::info!("Datadir: {}", PKGDATADIR);

        ApplicationExtManual::run(self)
    }

    pub fn quit(&self) {
        glib::spawn_future_local(clone!(
            #[weak(rename_to = obj)]
            self,
            async move {
                if obj.quit_request().await.is_proceed() {
                    ApplicationExt::quit(&obj);
                }
            }
        ));
    }

    async fn quit_request(&self) -> glib::Propagation {
        if let Some(window) = self.active_window() {
            let window = window.downcast::<Window>().unwrap();

            if window.is_busy() {
                return window.run_quit_confirmation_dialog().await;
            }
        }

        glib::Propagation::Proceed
    }

    fn setup_gactions(&self) {
        let launch_uri_action = gio::ActionEntry::builder("launch-uri")
            .parameter_type(Some(&String::static_variant_type()))
            .activate(|obj: &Self, _, param| {
                let uri = param.unwrap().get::<String>().unwrap();
                glib::spawn_future_local(clone!(
                    #[strong]
                    obj,
                    async move {
                        if let Err(err) = gtk::FileLauncher::new(Some(&gio::File::for_uri(&uri)))
                            .launch_future(obj.active_window().as_ref())
                            .await
                        {
                            tracing::error!("Failed to launch uri `{}`: {:?}", uri, err);
                        }
                    }
                ));
            })
            .build();
        let show_in_files_action = gio::ActionEntry::builder("show-in-files")
            .parameter_type(Some(&String::static_variant_type()))
            .activate(|obj: &Self, _, param| {
                let uri = param.unwrap().get::<String>().unwrap();
                glib::spawn_future_local(clone!(
                    #[strong]
                    obj,
                    async move {
                        if let Err(err) = gtk::FileLauncher::new(Some(&gio::File::for_uri(&uri)))
                            .open_containing_folder_future(obj.active_window().as_ref())
                            .await
                        {
                            tracing::warn!("Failed to show `{}` in files: {:?}", uri, err);
                        }
                    }
                ));
            })
            .build();
        let copy_to_clipboard_action = gio::ActionEntry::builder("copy-to-clipboard")
            .parameter_type(Some(&String::static_variant_type()))
            .activate(|obj: &Self, _, param| {
                let uri = param.unwrap().get::<String>().unwrap();
                obj.copy_to_clipboard(&uri);
            })
            .build();
        let show_window_action = gio::ActionEntry::builder("show-window")
            .activate(|obj: &Self, _, _| {
                if !AreaSelector::raise_open() {
                    obj.window().present();
                }
            })
            .build();
        let toggle_record_action = gio::ActionEntry::builder("toggle-record")
            .activate(|obj: &Self, _, _| {
                obj.toggle_record();
            })
            .build();
        let record_area_action = gio::ActionEntry::builder("record-area")
            .activate(|obj: &Self, _, _| {
                obj.record_area(false);
            })
            .build();
        let record_last_area_action = gio::ActionEntry::builder("record-last-area")
            .activate(|obj: &Self, _, _| {
                obj.record_area(true);
            })
            .build();
        let toggle_pause_action = gio::ActionEntry::builder("toggle-pause")
            .activate(|obj: &Self, _, _| {
                obj.toggle_pause();
            })
            .build();
        let stop_recording_action = gio::ActionEntry::builder("stop-recording")
            .activate(|obj: &Self, _, _| {
                if obj.window().is_recording() {
                    obj.toggle_record();
                }
            })
            .build();
        let quit_action = gio::ActionEntry::builder("quit")
            .activate(|obj: &Self, _, _| {
                obj.quit();
            })
            .build();
        let show_preferences_action = gio::ActionEntry::builder("show-preferences")
            .activate(|obj: &Self, _, _| {
                let dialog = PreferencesDialog::new(obj.settings());
                dialog.present(Some(&obj.window()));
            })
            .build();
        let show_about_action = gio::ActionEntry::builder("show-about")
            .activate(|obj: &Self, _, _| {
                about::present_dialog(&obj.window());
            })
            .build();
        self.add_action_entries([
            launch_uri_action,
            show_in_files_action,
            copy_to_clipboard_action,
            show_window_action,
            toggle_record_action,
            record_area_action,
            record_last_area_action,
            toggle_pause_action,
            stop_recording_action,
            quit_action,
            show_preferences_action,
            show_about_action,
        ]);
    }

    fn setup_accels(&self) {
        self.set_accels_for_action("app.show-preferences", &["<Control>comma"]);
        self.set_accels_for_action("app.quit", &["<Control>q"]);
        self.set_accels_for_action("window.close", &["<Control>w"]);
        self.set_accels_for_action("win.record-desktop-audio", &["<Control>a"]);
        self.set_accels_for_action("win.record-microphone", &["<Control>m"]);
        self.set_accels_for_action("win.show-pointer", &["<Control>p"]);
        self.set_accels_for_action("win.toggle-record", &["<Control>r"]);
        self.set_accels_for_action("app.record-last-area", &["<Control>l"]);
        self.set_accels_for_action("win.show-history", &["<Control>h"]);
        self.set_accels_for_action("win.toggle-pause", &["<Control>k"]);
        self.set_accels_for_action("win.cancel-record", &["<Control>c"]);
    }
}
