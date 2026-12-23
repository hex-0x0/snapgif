//! A window listing the GIFs and videos in the saving location, with actions
//! to open, copy, edit and trash them.

use std::{
    cell::{Cell, RefCell},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    time::SystemTime,
};

use adw::prelude::*;
use anyhow::{Context, Result};
use gettextrs::gettext;
use gtk::{
    gdk, gio,
    glib::{self, clone},
};

use crate::{
    Application, gif_edit,
    gif_editor::{self, EditorMode, EditorOutcome},
    i18n::{gettext_f, ngettext_f},
};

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

#[derive(Debug, Clone)]
struct Entry {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    is_gif: bool,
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

#[derive(Clone)]
struct History {
    window: adw::Window,
    title: adw::WindowTitle,
    toast_overlay: adw::ToastOverlay,
    stack: gtk::Stack,
    list_box: gtk::ListBox,
    search_entry: gtk::SearchEntry,
    kind_toggle: adw::ToggleGroup,
    rows: Rc<RefCell<Vec<(adw::ActionRow, Entry)>>>,
    generation: Rc<Cell<u32>>,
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
            rows: Rc::default(),
            generation: Rc::default(),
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
                let entry = history
                    .rows
                    .borrow()
                    .iter()
                    .find(|(r, _)| r.upcast_ref::<gtk::ListBoxRow>() == row)
                    .map(|(_, e)| e.clone());
                if let Some(entry) = entry {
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
        self.list_box.remove_all();
        let mut rows = self.rows.borrow_mut();
        rows.clear();
        for entry in entries {
            let row = self.build_row(&entry);
            self.list_box.append(&row);
            rows.push((row, entry));
        }
        drop(rows);
        self.apply_filter();
    }

    async fn load_thumbnails(&self, entries: Vec<Entry>, generation: u32) {
        for entry in entries.into_iter().filter(|e| e.is_gif) {
            let path = entry.path.clone();
            let decoded = gio::spawn_blocking(move || {
                gif_edit::decode_thumbnail(&path, THUMBNAIL_MAX_PIXELS)
            })
            .await;
            if self.generation.get() != generation {
                return;
            }
            let Ok(Ok((bytes, width, height))) = decoded else {
                tracing::debug!("No thumbnail for `{}`", entry.path.display());
                continue;
            };
            let texture = gdk::MemoryTexture::new(
                width as i32,
                height as i32,
                gdk::MemoryFormat::R8g8b8a8,
                &bytes,
                width * 4,
            );
            let row = self
                .rows
                .borrow()
                .iter()
                .find(|(_, e)| e.path == entry.path)
                .map(|(r, _)| r.clone());
            if let Some(picture) = row.and_then(|r| thumbnail_picture(&r)) {
                picture.set_paintable(Some(&texture));
            }
        }
    }

    fn build_row(&self, entry: &Entry) -> adw::ActionRow {
        let row = adw::ActionRow::builder()
            .title(entry.name())
            .subtitle(entry_subtitle(entry))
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
        thumbnail.set_widget_name("thumbnail");
        let icon = gtk::Image::builder()
            .icon_name(if entry.is_gif {
                "image-x-generic-symbolic"
            } else {
                "video-x-generic-symbolic"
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

        let copy_button = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text(gettext("Copy to Clipboard"))
            .valign(gtk::Align::Center)
            .action_name("item.copy")
            .build();
        copy_button.add_css_class("flat");
        row.add_suffix(&copy_button);

        let menu = gio::Menu::new();
        let main_section = gio::Menu::new();
        main_section.append(Some(&gettext("_Open")), Some("item.open"));
        main_section.append(Some(&gettext("Show in _Files")), Some("item.show-in-files"));
        if entry.is_gif {
            main_section.append(Some(&gettext("_Edit…")), Some("item.edit"));
        }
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
        row.add_suffix(&menu_button);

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
        add_action("trash", Self::trash);
        row.insert_action_group("item", Some(&actions));

        row
    }

    fn apply_filter(&self) {
        let query = self.search_entry.text().to_lowercase();
        let kind = self.kind_toggle.active_name();
        let kind = kind.as_deref().unwrap_or("all");

        let rows = self.rows.borrow();
        let mut n_visible = 0;
        let mut total_size = 0;
        for (row, entry) in rows.iter() {
            let kind_matches = match kind {
                "gif" => entry.is_gif,
                "video" => !entry.is_gif,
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
    }

    fn toast(&self, title: &str) {
        self.toast_overlay.add_toast(adw::Toast::new(title));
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

    fn trash(&self, entry: &Entry) {
        let this = self.clone();
        let entry = entry.clone();
        glib::spawn_future_local(async move {
            match entry.file().trash_future(glib::Priority::DEFAULT).await {
                Ok(()) => {
                    this.toast(&gettext_f(
                        "“{name}” moved to Trash",
                        &[("name", &entry.name())],
                    ));
                    this.remove_entry(&entry);
                }
                Err(err) => {
                    // Folders picked outside the sandbox's own permissions are
                    // reached through the document portal, and the trash
                    // portal can't move files from there. Offer to delete it
                    // instead, as Files does when a location has no trash.
                    tracing::warn!("Failed to trash `{}`: {:?}", entry.path.display(), err);
                    this.delete_permanently(&entry).await;
                }
            }
        });
    }

    async fn delete_permanently(&self, entry: &Entry) {
        let dialog = adw::AlertDialog::builder()
            .heading(gettext("Delete Permanently?"))
            .body(gettext_f(
                "“{name}” can't be moved to the Trash from this folder. If you delete it, it will be permanently lost.",
                &[("name", &entry.name())],
            ))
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

        match entry.file().delete_future(glib::Priority::DEFAULT).await {
            Ok(()) => {
                self.toast(&gettext_f("“{name}” deleted", &[("name", &entry.name())]));
                self.remove_entry(entry);
            }
            Err(err) => {
                tracing::warn!("Failed to delete `{}`: {:?}", entry.path.display(), err);
                self.toast(&gettext("Failed to delete file"));
            }
        }
    }

    fn remove_entry(&self, entry: &Entry) {
        let removed = {
            let mut rows = self.rows.borrow_mut();
            rows.iter()
                .position(|(_, e)| e.path == entry.path)
                .map(|i| rows.remove(i).0)
        };
        if let Some(row) = removed {
            self.list_box.remove(&row);
        }
        self.apply_filter();
    }
}

/// Finds the thumbnail picture of a row built by `History::build_row`.
fn thumbnail_picture(row: &adw::ActionRow) -> Option<gtk::Picture> {
    let mut stack = vec![row.clone().upcast::<gtk::Widget>()];
    while let Some(widget) = stack.pop() {
        if widget.widget_name() == "thumbnail" {
            let overlay = widget.downcast::<gtk::Overlay>().ok()?;
            let mut child = overlay.first_child();
            while let Some(c) = child {
                if let Ok(picture) = c.clone().downcast::<gtk::Picture>() {
                    return Some(picture);
                }
                child = c.next_sibling();
            }
            return None;
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            stack.push(c);
        }
    }
    None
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
        let is_gif = GIF_EXTENSIONS.contains(&ext.as_str());
        if !is_gif && !VIDEO_EXTENSIONS.contains(&ext.as_str()) {
            continue;
        }
        let Ok(metadata) = item.metadata() else { continue };
        if !metadata.is_file() {
            continue;
        }
        entries.push(Entry {
            path,
            size: metadata.len(),
            modified: metadata.modified().ok(),
            is_gif,
        });
    }
    entries.sort_by_key(|e| std::cmp::Reverse(e.modified));
    Ok(entries)
}
