//! Optional tray icon (`StatusNotifierItem`) for quick access from the top bar.
//!
//! Works on desktops with a `StatusNotifierItem` host, e.g. KDE, or GNOME with
//! the `AppIndicator` extension.

use futures_channel::mpsc::{self, UnboundedSender};
use futures_util::StreamExt;
use gettextrs::gettext;
use gtk::glib;
use ksni::{
    TrayMethods,
    menu::{CheckmarkItem, MenuItem, StandardItem},
};

use crate::config::APP_ID;

#[derive(Debug, Clone, Copy)]
pub enum TrayCommand {
    ToggleRecord,
    RecordLastArea,
    TogglePause,
    ShowWindow,
    SetOutputKind(&'static str),
    ShowPreferences,
    Quit,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrayState {
    pub is_recording: bool,
    pub is_paused: bool,
    pub is_gif: bool,
}

#[derive(Debug)]
struct SnapgifTray {
    tx: UnboundedSender<TrayCommand>,
    state: TrayState,
}

impl SnapgifTray {
    fn send(&self, command: TrayCommand) {
        let _ = self.tx.unbounded_send(command);
    }
}

impl ksni::Tray for SnapgifTray {
    fn id(&self) -> String {
        APP_ID.to_string()
    }

    fn title(&self) -> String {
        "snapgif".to_string()
    }

    fn icon_name(&self) -> String {
        if self.state.is_recording {
            "media-record".to_string()
        } else {
            APP_ID.to_string()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(TrayCommand::ShowWindow);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let record_label = if self.state.is_recording {
            gettext("Stop Recording")
        } else {
            gettext("Start Recording")
        };

        vec![
            StandardItem {
                label: record_label,
                activate: Box::new(|tray: &mut Self| tray.send(TrayCommand::ToggleRecord)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: gettext("Record Last Area"),
                visible: !self.state.is_recording,
                activate: Box::new(|tray: &mut Self| tray.send(TrayCommand::RecordLastArea)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: if self.state.is_paused {
                    gettext("Resume Recording")
                } else {
                    gettext("Pause Recording")
                },
                visible: self.state.is_recording,
                activate: Box::new(|tray: &mut Self| tray.send(TrayCommand::TogglePause)),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            CheckmarkItem {
                label: gettext("Record as GIF"),
                checked: self.state.is_gif,
                enabled: !self.state.is_recording,
                activate: Box::new(|tray: &mut Self| {
                    let kind = if tray.state.is_gif { "video" } else { "gif" };
                    tray.send(TrayCommand::SetOutputKind(kind));
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: gettext("Show snapgif"),
                activate: Box::new(|tray: &mut Self| tray.send(TrayCommand::ShowWindow)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: gettext("Preferences"),
                activate: Box::new(|tray: &mut Self| tray.send(TrayCommand::ShowPreferences)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: gettext("Quit"),
                activate: Box::new(|tray: &mut Self| tray.send(TrayCommand::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

pub struct Tray {
    handle: ksni::Handle<SnapgifTray>,
}

impl std::fmt::Debug for Tray {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tray").finish_non_exhaustive()
    }
}

impl Tray {
    /// Shows the tray icon. `on_command` is called on the main thread.
    pub async fn spawn(
        state: TrayState,
        on_command: impl Fn(TrayCommand) + 'static,
    ) -> anyhow::Result<Self> {
        let (tx, mut rx) = mpsc::unbounded();

        let tray = SnapgifTray { tx, state };
        // A sandboxed app may not own the default `org.kde.StatusNotifierItem-*` name.
        let is_sandboxed = std::path::Path::new("/.flatpak-info").exists();
        let handle = tray.disable_dbus_name(is_sandboxed).spawn().await?;

        glib::spawn_future_local(async move {
            while let Some(command) = rx.next().await {
                on_command(command);
            }
        });

        Ok(Self { handle })
    }

    pub fn set_state(&self, state: TrayState) {
        let handle = self.handle.clone();
        glib::spawn_future_local(async move {
            handle
                .update(|tray| {
                    tray.state = state;
                })
                .await;
        });
    }

    pub fn shutdown(&self) {
        let shutdown = self.handle.shutdown();
        glib::spawn_future_local(async move {
            shutdown.await;
        });
    }
}
