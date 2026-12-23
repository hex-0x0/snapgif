//! A window listing the GIFs and videos in the saving location, with actions
//! to open, copy, edit, rename and trash them.

use std::{
    cell::{Cell, RefCell},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, SystemTime},
};

use adw::prelude::*;
use anyhow::{Context, Result, ensure};
use gettextrs::gettext;
use gtk::{
    gdk, gio,
    glib::{self, clone},
};

use crate::{
    Application, convert,
    gif_edit::{self, PreviewFrame},
    gif_editor::{self, EditorMode, EditorOutcome},
    i18n::{gettext_f, ngettext_f},
};

/// How long the pointer has to stay on a GIF before it plays.
const HOVER_DELAY: Duration = Duration::from_millis(150);
const GIF_EXTENSIONS: &[&str] = &["gif"];
const VIDEO_EXTENSIONS: &[&str] = &["mp4", "webm", "mkv", "mov"];
const THUMBNAIL_WIDTH: i32 = 80;
const THUMBNAIL_HEIGHT: i32 = 56;
const THUMBNAIL_MAX_PIXELS: usize = 160 * 112;

thread_local! {
    static OPEN_HISTORY: RefCell<Option<History>> = const { RefCell::new(None) };
}

/// Shows the history window, creating it if needed.
pub fn present(parent: &impl IsA<gtk::Window>) {
    let existing = OPEN_HISTORY.with_borrow(|h| h.clone());
    let history = existing.unwrap_or_else(|| {
        let history = History::new(parent.upcast_ref());
        OPEN_HISTORY.set(Some(history.clone()));
        history
    });
    history.window.present();
    history.reload();
}

/// Reloads the history window if it is open, e.g. after a new recording.
pub fn refresh_if_open() {
    if let Some(history) = OPEN_HISTORY.with_borrow(|h| h.clone()) {
        history.reload();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Gif,
    WebP,
    Video,
}

#[derive(Debug, Clone)]
struct Entry {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    kind: Kind,
}

impl Entry {
    fn file(&self) -> gio::File {
        gio::File::for_path(&self.path)
    }

    fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

struct Row {
    row: adw::ActionRow,
    picture: gtk::Picture,
    check_button: gtk::CheckButton,
    /// Hidden while selecting.
    buttons: gtk::Box,
    entry: Entry,
}

/// The GIF that is playing under the pointer.
struct HoverPlayback {
    picture: gtk::Picture,
    still: Option<gdk::Paintable>,
}

#[derive(Clone)]
struct History {
    window: adw::Window,
    title: adw::WindowTitle,
    toast_overlay: adw::ToastOverlay,
    stack: gtk::Stack,
    list_box: gtk::ListBox,
    search_entry: gtk::SearchEntry,
    kind_toggle: adw::ToggleGroup,
    select_button: gtk::ToggleButton,
    action_bar: gtk::ActionBar,
    selection_label: gtk::Label,
    trash_button: gtk::Button,
    rows: Rc<RefCell<Vec<Row>>>,
    generation: Rc<Cell<u32>>,
    hover_playback: Rc<RefCell<Option<HoverPlayback>>>,
    hover_generation: Rc<Cell<u32>>,
}

impl History {
    fn new(parent: &gtk::Window) -> Self {
        let title = adw::WindowTitle::new(&gettext("History"), "");

        let folder_button = gtk::Button::builder()
            .icon_name("folder-open-symbolic")
            .tooltip_text(gettext("Open Recordings Folder"))
            .build();
        let refresh_button = gtk::Button::builder()
            .icon_name("refresh-symbolic")
            .tooltip_text(gettext("Refresh"))
            .build();

        let header_bar = adw::HeaderBar::builder().title_widget(&title).build();
        header_bar.pack_start(&folder_button);
        header_bar.pack_end(&refresh_button);
        let select_button = gtk::ToggleButton::builder()
            .icon_name("checkmark-symbolic")
            .tooltip_text(gettext("Select Several"))
            .build();
        header_bar.pack_end(&select_button);

        let select_all_button = gtk::Button::with_label(&gettext("Select All"));
        let selection_label = gtk::Label::new(None);
        let trash_button = gtk::Button::builder()
            .label(gettext("Move to Trash"))
            .css_classes(["destructive-action"])
            .build();
        let action_bar = gtk::ActionBar::builder().revealed(false).build();
        action_bar.pack_start(&select_all_button);
        action_bar.set_center_widget(Some(&selection_label));
        action_bar.pack_end(&trash_button);

        let search_entry = gtk::SearchEntry::builder()
            .placeholder_text(gettext("Search recordings"))
            .hexpand(true)
            .build();
        let kind_toggle = adw::ToggleGroup::new();
        for (name, label) in [
            ("all", gettext("All")),
            ("gif", gettext("GIFs")),
            ("video", gettext("Videos")),
        ] {
            kind_toggle.add(adw::Toggle::builder().name(name).label(label).build());
        }
        kind_toggle.set_active_name(Some("all"));

        let filter_bar = gtk::Box::builder()
            .spacing(12)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(6)
            .build();
        filter_bar.append(&search_entry);
        filter_bar.append(&kind_toggle);

        let list_box = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .valign(gtk::Align::Start)
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(12)
            .build();
        list_box.add_css_class("boxed-list");
        let clamp = adw::Clamp::builder()
            .maximum_size(760)
            .child(&list_box)
            .build();
        let scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&clamp)
            .build();

        let empty_page = adw::StatusPage::builder()
            .icon_name("document-open-recent-symbolic")
            .title(gettext("No Recordings Yet"))
            .description(gettext(
                "GIFs and videos saved in the recordings folder will show up here",
            ))
            .build();
        let no_results_page = adw::StatusPage::builder()
            .icon_name("edit-find-symbolic")
            .title(gettext("No Results"))
            .build();
        let loading = adw::Spinner::builder()
            .width_request(32)
            .height_request(32)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();

        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        stack.add_named(&loading, Some("loading"));
        stack.add_named(&scrolled, Some("list"));
        stack.add_named(&empty_page, Some("empty"));
        stack.add_named(&no_results_page, Some("no-results"));

        let toast_overlay = adw::ToastOverlay::new();
        toast_overlay.set_child(Some(&stack));

        let toolbar_view = adw::ToolbarView::new();
        toolbar_view.add_top_bar(&header_bar);
        toolbar_view.add_top_bar(&filter_bar);
        toolbar_view.add_bottom_bar(&action_bar);
        toolbar_view.set_content(Some(&toast_overlay));

        let window = adw::Window::builder()
            .title(gettext("History"))
            .default_width(560)
            .default_height(600)
            .width_request(360)
            .height_request(320)
            .transient_for(parent)
            .content(&toolbar_view)
            .build();
        if parent.has_css_class("devel") {
            window.add_css_class("devel");
        }

        let close_shortcut = gtk::ShortcutController::new();
        close_shortcut.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("Escape|<Control>w"),
            Some(gtk::NamedAction::new("window.close")),
        ));
        window.add_controller(close_shortcut);

        let history = Self {
            window,
            title,
            toast_overlay,
            stack,
            list_box,
            search_entry,
            kind_toggle,
            select_button,
            action_bar,
            selection_label,
            trash_button,
            rows: Rc::default(),
            generation: Rc::default(),
            hover_playback: Rc::default(),
            hover_generation: Rc::default(),
        };

        history.window.connect_close_request(|_| {
            OPEN_HISTORY.set(None);
            glib::Propagation::Proceed
        });
        folder_button.connect_clicked(clone!(
            #[weak(rename_to = window)]
            history.window,
            move |_| {
                let dir = gio::File::for_path(Application::get().settings().saving_location());
                glib::spawn_future_local(async move {
                    if let Err(err) = gtk::FileLauncher::new(Some(&dir))
                        .launch_future(Some(&window))
                        .await
                    {
                        tracing::warn!("Failed to open recordings folder: {:?}", err);
                    }
                });
            }
        ));
        history.select_button.connect_toggled(clone!(
            #[strong]
            history,
            move |_| history.update_selection_mode()
        ));
        select_all_button.connect_clicked(clone!(
            #[strong]
            history,
            move |_| {
                let check_buttons = history
                    .rows
                    .borrow()
                    .iter()
                    .filter(|row| row.row.is_visible())
                    .map(|row| row.check_button.clone())
                    .collect::<Vec<_>>();
                let are_all_active = check_buttons.iter().all(|button| button.is_active());
                for button in check_buttons {
                    button.set_active(!are_all_active);
                }
            }
        ));
        history.trash_button.connect_clicked(clone!(
            #[strong]
            history,
            move |_| history.trash_all(history.selected())
        ));
        refresh_button.connect_clicked(clone!(
            #[strong]
            history,
            move |_| history.reload()
        ));
        history.search_entry.connect_search_changed(clone!(
            #[strong]
            history,
            move |_| history.apply_filter()
        ));
        history.kind_toggle.connect_active_name_notify(clone!(
            #[strong]
            history,
            move |_| history.apply_filter()
        ));
        history.list_box.connect_row_activated(clone!(
            #[strong]
            history,
            move |_, row| {
                let activated = history
                    .rows
                    .borrow()
                    .iter()
                    .find(|r| r.row.upcast_ref::<gtk::ListBoxRow>() == row)
                    .map(|r| (r.check_button.clone(), r.entry.clone()));
                let Some((check_button, entry)) = activated else {
                    return;
                };
                if history.select_button.is_active() {
                    check_button.set_active(!check_button.is_active());
                } else {
                    history.open(&entry);
                }
            }
        ));

        history
    }

    fn reload(&self) {
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);

        if self.rows.borrow().is_empty() {
            self.stack.set_visible_child_name("loading");
        }

        let dir = Application::get().settings().saving_location();
        let this = self.clone();
        glib::spawn_future_local(async move {
            let scanned = {
                let dir = dir.clone();
                gio::spawn_blocking(move || scan(&dir)).await
            };
            if this.generation.get() != generation {
                return;
            }
            let entries = match scanned {
                Ok(Ok(entries)) => entries,
                Ok(Err(err)) => {
                    tracing::warn!("Failed to read `{}`: {:?}", dir.display(), err);
                    Vec::new()
                }
                Err(_) => Vec::new(),
            };

            this.populate(entries.clone());
            this.load_thumbnails(entries, generation).await;
        });
    }

    fn populate(&self, entries: Vec<Entry>) {
        self.stop_hover_playback();
        let selected = self
            .selected()
            .into_iter()
            .map(|entry| entry.path)
            .collect::<Vec<_>>();

        self.list_box.remove_all();
        let rows = entries
            .into_iter()
            .map(|entry| self.build_row(entry))
            .collect::<Vec<_>>();
        for row in &rows {
            self.list_box.append(&row.row);
        }
        self.rows.replace(rows);

        let check_buttons = self
            .rows
            .borrow()
            .iter()
            .filter(|row| selected.contains(&row.entry.path))
            .map(|row| row.check_button.clone())
            .collect::<Vec<_>>();
        for button in check_buttons {
            button.set_active(true);
        }
        self.update_selection_mode();
        self.apply_filter();
    }

    async fn load_thumbnails(&self, entries: Vec<Entry>, generation: u32) {
        for entry in entries {
            let path = entry.path.clone();
            let decoded = gio::spawn_blocking(move || match entry.kind {
                Kind::Gif | Kind::WebP => gif_edit::decode_thumbnail(&path, THUMBNAIL_MAX_PIXELS),
                Kind::Video => convert::decode_video_thumbnail(&path, THUMBNAIL_MAX_PIXELS),
            })
            .await;
            if self.generation.get() != generation {
                return;
            }
            let (bytes, width, height) = match decoded {
                Ok(Ok(decoded)) => decoded,
                Ok(Err(err)) => {
                    tracing::debug!("No thumbnail for `{}`: {:?}", entry.path.display(), err);
                    continue;
                }
                Err(_) => continue,
            };
            let texture = texture_for(&bytes, width, height);
            let picture = self
                .rows
                .borrow()
                .iter()
                .find(|row| row.entry.path == entry.path)
                .map(|row| row.picture.clone());
            let Some(picture) = picture else { continue };
            match self.hover_playback.borrow_mut().as_mut() {
                Some(playback) if playback.picture == picture => {
                    playback.still = Some(texture.upcast());
                }
                _ => picture.set_paintable(Some(&texture)),
            }
        }
    }

    /// Plays the GIF at `path` in `picture` until `stop_hover_playback`.
    fn start_hover_playback(&self, path: &Path, picture: &gtk::Picture) {
        self.stop_hover_playback();
        let generation = self.hover_generation.get();
        self.hover_playback.replace(Some(HoverPlayback {
            picture: picture.clone(),
            still: picture.paintable(),
        }));

        let this = self.clone();
        let path = path.to_path_buf();
        let picture = picture.clone();
        glib::spawn_future_local(async move {
            let is_stopped = || this.hover_generation.get() != generation;
            glib::timeout_future(HOVER_DELAY).await;
            if is_stopped() {
                return;
            }
            let decoded = gio::spawn_blocking(move || {
                gif_edit::decode_preview(&path, THUMBNAIL_MAX_PIXELS)
            })
            .await;
            let Ok(Ok(preview)) = decoded else { return };
            if preview.frames.len() < 2 {
                return;
            }
            let frames = preview
                .frames
                .iter()
                .map(|frame: &PreviewFrame| {
                    let texture = texture_for(&frame.pixels, frame.width, frame.height);
                    (texture, frame.delay_cs)
                })
                .collect::<Vec<_>>();
            for (texture, delay_cs) in frames.iter().cycle() {
                if is_stopped() {
                    return;
                }
                picture.set_paintable(Some(texture));
                glib::timeout_future(Duration::from_millis((*delay_cs).max(2) as u64 * 10)).await;
            }
        });
    }

    fn stop_hover_playback(&self) {
        self.hover_generation
            .set(self.hover_generation.get().wrapping_add(1));
        if let Some(playback) = self.hover_playback.take() {
            playback.picture.set_paintable(playback.still.as_ref());
        }
    }

    fn build_row(&self, entry: Entry) -> Row {
        let row = adw::ActionRow::builder()
            .title(entry.name())
            .subtitle(entry_subtitle(&entry))
            .use_markup(false)
            .title_lines(1)
            .activatable(true)
            .tooltip_text(entry.path.display().to_string())
            .build();

        let thumbnail = gtk::Overlay::builder()
            .width_request(THUMBNAIL_WIDTH)
            .height_request(THUMBNAIL_HEIGHT)
            .valign(gtk::Align::Center)
            .overflow(gtk::Overflow::Hidden)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        thumbnail.add_css_class("card");
        let icon = gtk::Image::builder()
            .icon_name(if entry.kind == Kind::Video {
                "video-x-generic-symbolic"
            } else {
                "image-x-generic-symbolic"
            })
            .pixel_size(24)
            .build();
        icon.add_css_class("dim-label");
        thumbnail.set_child(Some(&icon));
        let picture = gtk::Picture::builder()
            .content_fit(gtk::ContentFit::Cover)
            .can_shrink(true)
            .build();
        thumbnail.add_overlay(&picture);
        row.add_prefix(&thumbnail);
        let check_button = gtk::CheckButton::builder()
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        check_button.connect_toggled(clone!(
            #[strong(rename_to = history)]
            self,
            move |_| history.update_selection_label()
        ));
        row.add_prefix(&check_button);

        if entry.kind != Kind::Video {
            let motion = gtk::EventControllerMotion::new();
            motion.connect_enter(clone!(
                #[strong(rename_to = history)]
                self,
                #[strong]
                entry,
                #[weak]
                picture,
                move |_, _, _| history.start_hover_playback(&entry.path, &picture)
            ));
            motion.connect_leave(clone!(
                #[strong(rename_to = history)]
                self,
                move |_| history.stop_hover_playback()
            ));
            row.add_controller(motion);
        }

        let buttons = gtk::Box::builder().spacing(6).build();
        row.add_suffix(&buttons);

        let copy_button = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text(gettext("Copy to Clipboard"))
            .valign(gtk::Align::Center)
            .action_name("item.copy")
            .build();
        copy_button.add_css_class("flat");
        buttons.append(&copy_button);

        let menu = gio::Menu::new();
        let main_section = gio::Menu::new();
        main_section.append(Some(&gettext("_Open")), Some("item.open"));
        main_section.append(Some(&gettext("Show in _Files")), Some("item.show-in-files"));
        if entry.kind == Kind::Gif {
            main_section.append(Some(&gettext("_Edit…")), Some("item.edit"));
        }
        main_section.append(Some(&gettext("_Rename…")), Some("item.rename"));
        menu.append_section(None, &main_section);
        let trash_section = gio::Menu::new();
        trash_section.append(Some(&gettext("Move to _Trash")), Some("item.trash"));
        menu.append_section(None, &trash_section);

        let menu_button = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text(gettext("More"))
            .valign(gtk::Align::Center)
            .menu_model(&menu)
            .build();
        menu_button.add_css_class("flat");
        buttons.append(&menu_button);

        let actions = gio::SimpleActionGroup::new();
        let add_action = |name: &str, f: fn(&History, &Entry)| {
            let action = gio::SimpleAction::new(name, None);
            let entry = entry.clone();
            action.connect_activate(clone!(
                #[strong(rename_to = history)]
                self,
                move |_, _| f(&history, &entry)
            ));
            actions.add_action(&action);
        };
        add_action("open", Self::open);
        add_action("show-in-files", Self::show_in_files);
        add_action("copy", Self::copy);
        add_action("edit", Self::edit);
        add_action("rename", Self::rename);
        add_action("trash", |history, entry| history.trash_all(vec![entry.clone()]));
        row.insert_action_group("item", Some(&actions));

        Row {
            row,
            picture,
            check_button,
            buttons,
            entry,
        }
    }

    /// The entries that are selected and not filtered out.
    fn selected(&self) -> Vec<Entry> {
        self.rows
            .borrow()
            .iter()
            .filter(|row| row.check_button.is_active() && row.row.is_visible())
            .map(|row| row.entry.clone())
            .collect()
    }

    fn update_selection_mode(&self) {
        let is_selecting = self.select_button.is_active();
        self.action_bar.set_revealed(is_selecting);

        let widgets = self
            .rows
            .borrow()
            .iter()
            .map(|row| (row.check_button.clone(), row.buttons.clone()))
            .collect::<Vec<_>>();
        for (check_button, buttons) in widgets {
            if !is_selecting {
                check_button.set_active(false);
            }
            check_button.set_visible(is_selecting);
            buttons.set_visible(!is_selecting);
        }
        self.update_selection_label();
    }

    fn update_selection_label(&self) {
        let selected = self.selected();
        self.trash_button.set_sensitive(!selected.is_empty());
        self.selection_label.set_label(&ngettext_f(
            "{n} selected · {size}",
            "{n} selected · {size}",
            selected.len() as u32,
            &[
                ("n", &selected.len().to_string()),
                (
                    "size",
                    &glib::format_size(selected.iter().map(|entry| entry.size).sum()),
                ),
            ],
        ));
    }

    fn apply_filter(&self) {
        let query = self.search_entry.text().to_lowercase();
        let kind = self.kind_toggle.active_name();
        let kind = kind.as_deref().unwrap_or("all");

        let rows = self.rows.borrow();
        let mut n_visible = 0;
        let mut total_size = 0;
        for Row { row, entry, .. } in rows.iter() {
            let kind_matches = match kind {
                "gif" => entry.kind != Kind::Video,
                "video" => entry.kind == Kind::Video,
                _ => true,
            };
            let visible = kind_matches && entry.name().to_lowercase().contains(&query);
            row.set_visible(visible);
            if visible {
                n_visible += 1;
                total_size += entry.size;
            }
        }

        let page = if rows.is_empty() {
            "empty"
        } else if n_visible == 0 {
            "no-results"
        } else {
            "list"
        };
        self.stack.set_visible_child_name(page);

        let subtitle = if n_visible == 0 {
            String::new()
        } else {
            ngettext_f(
                "{n} item · {size}",
                "{n} items · {size}",
                n_visible as u32,
                &[
                    ("n", &n_visible.to_string()),
                    ("size", &glib::format_size(total_size)),
                ],
            )
        };
        self.title.set_subtitle(&subtitle);
        drop(rows);
        self.update_selection_label();
    }

    fn toast(&self, title: &str) {
        // File names may look like markup.
        let toast = adw::Toast::builder().title(title).use_markup(false).build();
        self.toast_overlay.add_toast(toast);
    }

    fn open(&self, entry: &Entry) {
        let this = self.clone();
        let entry = entry.clone();
        glib::spawn_future_local(async move {
            if let Err(err) = gtk::FileLauncher::new(Some(&entry.file()))
                .launch_future(Some(&this.window))
                .await
            {
                tracing::warn!("Failed to open `{}`: {:?}", entry.path.display(), err);
                this.toast(&gettext("Failed to open file"));
            }
        });
    }

    fn show_in_files(&self, entry: &Entry) {
        let this = self.clone();
        let entry = entry.clone();
        glib::spawn_future_local(async move {
            if let Err(err) = gtk::FileLauncher::new(Some(&entry.file()))
                .open_containing_folder_future(Some(&this.window))
                .await
            {
                tracing::warn!("Failed to show `{}`: {:?}", entry.path.display(), err);
                this.toast(&gettext("Failed to show file"));
            }
        });
    }

    fn copy(&self, entry: &Entry) {
        let file_list = gdk::FileList::from_array(&[entry.file()]);
        let provider = gdk::ContentProvider::for_value(&file_list.to_value());
        match self.window.clipboard().set_content(Some(&provider)) {
            Ok(()) => self.toast(&gettext("Copied to clipboard")),
            Err(err) => {
                tracing::warn!("Failed to copy `{}`: {:?}", entry.path.display(), err);
                self.toast(&gettext("Failed to copy to clipboard"));
            }
        }
    }

    fn edit(&self, entry: &Entry) {
        let this = self.clone();
        let entry = entry.clone();
        glib::spawn_future_local(async move {
            match gif_editor::edit(&this.window, &entry.file(), EditorMode::Edit).await {
                Ok(EditorOutcome::Saved { .. }) => this.toast(&gettext("GIF saved")),
                Ok(EditorOutcome::Discarded | EditorOutcome::Cancelled) => return,
                Err(err) => {
                    tracing::error!("Failed to edit GIF: {:?}", err);
                    this.toast(&gettext("Failed to edit GIF"));
                }
            }
            this.reload();
        });
    }

    fn rename(&self, entry: &Entry) {
        let this = self.clone();
        let entry = entry.clone();
        glib::spawn_future_local(async move {
            let stem = entry
                .path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let name_entry = gtk::Entry::builder()
                .text(&stem)
                .activates_default(true)
                .build();
            let dialog = adw::AlertDialog::builder()
                .heading(gettext("Rename"))
                .extra_child(&name_entry)
                .close_response("cancel")
                .default_response("rename")
                .focus_widget(&name_entry)
                .build();
            dialog.add_responses(&[
                ("cancel", &gettext("_Cancel")),
                ("rename", &gettext("_Rename")),
            ]);
            dialog.set_response_appearance("rename", adw::ResponseAppearance::Suggested);
            if dialog.choose_future(Some(&this.window)).await != "rename" {
                return;
            }

            let name = name_entry.text().trim().to_string();
            if name == stem {
                return;
            }
            match rename_file(&entry.path, &name) {
                Ok(_) => this.reload(),
                Err(err) => {
                    tracing::warn!("Failed to rename `{}`: {:?}", entry.path.display(), err);
                    this.toast(&err.to_string());
                }
            }
        });
    }

    fn trash_all(&self, entries: Vec<Entry>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let mut n_trashed = 0;
            let mut failed = Vec::new();
            for entry in &entries {
                match entry.file().trash_future(glib::Priority::DEFAULT).await {
                    Ok(()) => {
                        n_trashed += 1;
                        this.remove_entry(entry);
                    }
                    Err(err) => {
                        // Folders picked outside the sandbox's own permissions
                        // are reached through the document portal, and the
                        // trash portal can't move files from there. Offer to
                        // delete them instead, as Files does when a location
                        // has no trash.
                        tracing::warn!("Failed to trash `{}`: {:?}", entry.path.display(), err);
                        failed.push(entry.clone());
                    }
                }
            }

            if let [entry] = entries.as_slice()
                && n_trashed == 1
            {
                this.toast(&gettext_f(
                    "“{name}” moved to Trash",
                    &[("name", &entry.name())],
                ));
            } else if n_trashed > 0 {
                this.toast(&ngettext_f(
                    "{n} item moved to Trash",
                    "{n} items moved to Trash",
                    n_trashed,
                    &[("n", &n_trashed.to_string())],
                ));
            }
            if !failed.is_empty() {
                this.delete_permanently(&failed).await;
            }
            this.select_button.set_active(false);
        });
    }

    async fn delete_permanently(&self, entries: &[Entry]) {
        let body = if let [entry] = entries {
            gettext_f(
                "“{name}” can't be moved to the Trash from this folder. If you delete it, it will be permanently lost.",
                &[("name", &entry.name())],
            )
        } else {
            ngettext_f(
                "{n} item can't be moved to the Trash from this folder. If you delete it, it will be permanently lost.",
                "{n} items can't be moved to the Trash from this folder. If you delete them, they will be permanently lost.",
                entries.len() as u32,
                &[("n", &entries.len().to_string())],
            )
        };
        let dialog = adw::AlertDialog::builder()
            .heading(gettext("Delete Permanently?"))
            .body(body)
            .close_response("cancel")
            .default_response("cancel")
            .build();
        dialog.add_responses(&[
            ("cancel", &gettext("_Cancel")),
            ("delete", &gettext("_Delete")),
        ]);
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);

        if dialog.choose_future(Some(&self.window)).await != "delete" {
            return;
        }

        let mut n_deleted = 0;
        for entry in entries {
            match entry.file().delete_future(glib::Priority::DEFAULT).await {
                Ok(()) => {
                    n_deleted += 1;
                    self.remove_entry(entry);
                }
                Err(err) => {
                    tracing::warn!("Failed to delete `{}`: {:?}", entry.path.display(), err);
                }
            }
        }
        if n_deleted < entries.len() {
            self.toast(&gettext("Failed to delete file"));
        } else {
            self.toast(&ngettext_f(
                "{n} item deleted",
                "{n} items deleted",
                n_deleted as u32,
                &[("n", &n_deleted.to_string())],
            ));
        }
    }

    fn remove_entry(&self, entry: &Entry) {
        let removed = {
            let mut rows = self.rows.borrow_mut();
            rows.iter()
                .position(|row| row.entry.path == entry.path)
                .map(|i| rows.remove(i).row)
        };
        if let Some(row) = removed {
            self.list_box.remove(&row);
        }
        self.apply_filter();
    }
}

fn texture_for(pixels: &glib::Bytes, width: usize, height: usize) -> gdk::MemoryTexture {
    gdk::MemoryTexture::new(
        width as i32,
        height as i32,
        gdk::MemoryFormat::R8g8b8a8,
        pixels,
        width * 4,
    )
}

/// Renames the file at `path` to `stem`, keeping its extension. Never replaces
/// another file. The error is shown to the user.
fn rename_file(path: &Path, stem: &str) -> Result<PathBuf> {
    ensure!(
        !stem.is_empty() && !stem.starts_with('.') && !stem.contains(['/', '\0']),
        gettext("This name can't be used")
    );
    let mut file_name = std::ffi::OsString::from(stem);
    if let Some(extension) = path.extension() {
        file_name.push(".");
        file_name.push(extension);
    }
    let new_path = path.with_file_name(file_name);
    ensure!(
        !new_path.exists(),
        gettext("There is already a file with this name")
    );
    fs::rename(path, &new_path).with_context(|| gettext("Failed to rename the file"))?;
    Ok(new_path)
}

fn entry_subtitle(entry: &Entry) -> String {
    let size = glib::format_size(entry.size);
    match entry.modified.and_then(format_modified) {
        Some(date) => format!("{date} · {size}"),
        None => size.to_string(),
    }
}

fn format_modified(time: SystemTime) -> Option<String> {
    let secs = time.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs();
    let date = glib::DateTime::from_unix_local(secs as i64).ok()?;
    let now = glib::DateTime::now_local().ok()?;

    let same_day = |a: &glib::DateTime, b: &glib::DateTime| {
        a.year() == b.year() && a.day_of_year() == b.day_of_year()
    };
    let time = date.format("%H:%M").ok()?;
    if same_day(&date, &now) {
        return Some(gettext_f("Today, {time}", &[("time", &time)]));
    }
    if now.add_days(-1).is_ok_and(|y| same_day(&date, &y)) {
        return Some(gettext_f("Yesterday, {time}", &[("time", &time)]));
    }
    date.format("%x, %H:%M").ok().map(|s| s.to_string())
}

/// Lists the GIFs and videos directly in `dir`, newest first.
fn scan(dir: &Path) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(dir).with_context(|| format!("Failed to read `{}`", dir.display()))? {
        let Ok(item) = item else { continue };
        let path = item.path();
        let Some(ext) = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
        else {
            continue;
        };
        let kind = match ext.as_str() {
            ext if GIF_EXTENSIONS.contains(&ext) => Kind::Gif,
            "webp" => Kind::WebP,
            ext if VIDEO_EXTENSIONS.contains(&ext) => Kind::Video,
            _ => continue,
        };
        let Ok(metadata) = item.metadata() else { continue };
        if !metadata.is_file() {
            continue;
        }
        entries.push(Entry {
            path,
            size: metadata.len(),
            modified: metadata.modified().ok(),
            kind,
        });
    }
    entries.sort_by_key(|e| std::cmp::Reverse(e.modified));
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renaming_is_safe() {
        let dir = std::env::temp_dir().join(format!("snapgif-rename-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.b.gif");
        fs::write(&path, "a").unwrap();
        fs::write(dir.join("taken.gif"), "taken").unwrap();

        for name in ["", ".hidden", "../outside", "taken"] {
            assert!(rename_file(&path, name).is_err(), "{name}");
        }
        assert_eq!(fs::read(dir.join("taken.gif")).unwrap(), b"taken");

        let new_path = rename_file(&path, "v1.2 new").unwrap();
        assert_eq!(new_path, dir.join("v1.2 new.gif"));
        assert_eq!(fs::read(&new_path).unwrap(), b"a");
        assert!(!path.exists());

        fs::remove_dir_all(&dir).unwrap();
    }
}
