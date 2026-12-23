//! Dialog to preview and edit a GIF: cut frames, crop, change the speed and
//! limit the file size.

use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    pin::pin,
    rc::Rc,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use adw::prelude::*;
use anyhow::{Context, Result, anyhow};
use futures_channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use futures_util::{
    StreamExt,
    future::{Either, select},
};
use gettextrs::gettext;
use gtk::{
    gdk, gio,
    glib::{self, clone},
};

use crate::{
    application::Application,
    area_selector::{Selection, ViewPort},
    cancelled::Cancelled,
    format,
    gif_edit::{self, Crop, Edit, Progress, Rendered},
    i18n::gettext_f,
};

/// Preview frames are scaled down to at most this many pixels to bound memory.
const MAX_PREVIEW_PIXELS: usize = 360 * 240;
const SPEEDS: &[f64] = &[0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0];
const BYTES_PER_MB: u64 = 1_000_000;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorMode {
    /// Reviewing a new GIF, which can be discarded.
    Review,
    /// Editing an existing GIF, which can be saved as a copy.
    Edit,
}

#[derive(Debug)]
pub enum EditorOutcome {
    Saved {
        duration: gst::ClockTime,
        /// Whether the user chose the maximum file size in the editor.
        is_size_handled: bool,
    },
    /// The GIF was moved to the trash.
    Discarded,
    /// Nothing was changed.
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Response {
    Save,
    SaveCopy,
    /// Discard the GIF, or leave without saving, or stop saving.
    Dismiss,
    Closed,
}

struct Frame {
    texture: gdk::Texture,
    delay_cs: u16,
}

/// Shows the editor for the GIF at `file` until the user saves or leaves.
pub async fn edit(
    parent: &impl IsA<gtk::Widget>,
    file: &gio::File,
    mode: EditorMode,
) -> Result<EditorOutcome> {
    let path = file.path().context("GIF has no path")?;

    let preview = {
        let path = path.clone();
        gio::spawn_blocking(move || gif_edit::decode_preview(&path, MAX_PREVIEW_PIXELS))
            .await
            .map_err(|_| anyhow!("GIF decoder thread panicked"))??
    };
    if preview.frames.is_empty() {
        return Ok(EditorOutcome::Cancelled);
    }
    let size = (preview.width, preview.height);
    let frames = preview
        .frames
        .into_iter()
        .map(|frame| Frame {
            texture: gdk::MemoryTexture::new(
                frame.width as i32,
                frame.height as i32,
                gdk::MemoryFormat::R8g8b8a8,
                &frame.pixels,
                frame.width * 4,
            )
            .upcast(),
            delay_cs: frame.delay_cs,
        })
        .collect::<Vec<_>>();

    let (tx, rx) = mpsc::unbounded();
    let editor = Editor::new(frames, size, mode, &tx);
    editor.dialog.present(Some(parent));
    editor.show_frame(0);
    editor.update();
    editor.start_playback();

    let res = editor.run(&path, rx).await;

    editor.stop_playback();
    editor.dialog.force_close();

    if matches!(res, Ok(EditorOutcome::Discarded))
        && let Err(err) = file.trash_future(glib::Priority::DEFAULT).await
    {
        tracing::warn!("Failed to trash discarded GIF: {:?}", err);
        file.delete_future(glib::Priority::DEFAULT)
            .await
            .context("Failed to delete discarded GIF")?;
    }

    res
}

struct Editor {
    mode: EditorMode,
    frames: Vec<Frame>,
    /// Size of the GIF; the preview frames may be smaller.
    size: (usize, usize),

    dialog: adw::Dialog,
    view_port: ViewPort,
    timeline: gtk::DrawingArea,
    play_button: gtk::Button,
    info_label: gtk::Label,
    controls: gtk::Box,
    cut_button: gtk::Button,
    undo_button: gtk::Button,
    crop_button: gtk::ToggleButton,
    speed_drop_down: gtk::DropDown,
    max_size_button: gtk::SpinButton,
    status_label: gtk::Label,
    dismiss_button: gtk::Button,
    save_buttons: Vec<gtk::Button>,

    keep: RefCell<Vec<bool>>,
    undo_stack: RefCell<Vec<Vec<bool>>>,
    /// First frame of the section being cut.
    cut_start: Cell<Option<usize>>,
    current: Cell<usize>,
    is_playing: Cell<bool>,
    source_id: RefCell<Option<glib::SourceId>>,
}

impl Editor {
    fn new(
        frames: Vec<Frame>,
        size: (usize, usize),
        mode: EditorMode,
        tx: &UnboundedSender<Response>,
    ) -> Rc<Self> {
        let view_port = ViewPort::new();
        view_port.set_vexpand(true);
        view_port.set_height_request(220);
        view_port.set_upscales(true);
        view_port.set_selection_enabled(false);
        view_port.set_label_size(Some((size.0 as i32, size.1 as i32)));

        let icon_button = |icon_name: &str, tooltip_text: String| {
            gtk::Button::builder()
                .icon_name(icon_name)
                .tooltip_text(tooltip_text)
                .valign(gtk::Align::Center)
                .css_classes(["flat", "circular"])
                .build()
        };
        let play_button = icon_button("media-playback-pause-symbolic", gettext("Play/Pause"));
        let previous_button = icon_button("go-previous-symbolic", gettext("Previous Frame"));
        let next_button = icon_button("go-next-symbolic", gettext("Next Frame"));

        let timeline = gtk::DrawingArea::builder()
            .content_height(28)
            .hexpand(true)
            .valign(gtk::Align::Center)
            .tooltip_text(gettext("Click or drag to go to a frame"))
            .build();
        timeline.set_cursor_from_name(Some("pointer"));

        let timeline_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        timeline_box.append(&play_button);
        timeline_box.append(&previous_button);
        timeline_box.append(&timeline);
        timeline_box.append(&next_button);

        let info_label = gtk::Label::builder()
            .wrap(true)
            .css_classes(["dim-label", "numeric"])
            .build();

        let text_button = |label: String, tooltip_text: String| {
            gtk::Button::builder()
                .label(label)
                .tooltip_text(tooltip_text)
                .build()
        };
        let trim_start_button = text_button(
            gettext("Trim Before"),
            gettext("Delete everything before the shown frame"),
        );
        let trim_end_button = text_button(
            gettext("Trim After"),
            gettext("Delete everything after the shown frame"),
        );
        let delete_button = text_button(
            gettext("Delete Frame"),
            gettext("Delete the shown frame"),
        );
        let cut_button = text_button(String::new(), String::new());
        let undo_button = gtk::Button::builder()
            .icon_name("edit-undo-symbolic")
            .tooltip_text(gettext("Undo"))
            .build();
        let cut_box = adw::WrapBox::builder()
            .child_spacing(6)
            .line_spacing(6)
            .align(0.5)
            .build();
        for button in [
            &trim_start_button,
            &trim_end_button,
            &delete_button,
            &cut_button,
            &undo_button,
        ] {
            cut_box.append(button);
        }

        let crop_button = gtk::ToggleButton::builder()
            .label(gettext("Crop"))
            .tooltip_text(gettext("Drag on the picture to choose the area to keep"))
            .build();

        let speed_labels = SPEEDS
            .iter()
            .map(|speed| format!("{speed}×"))
            .collect::<Vec<_>>();
        let speed_drop_down = gtk::DropDown::from_strings(
            &speed_labels.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        speed_drop_down
            .set_selected(SPEEDS.iter().position(|speed| *speed == 1.0).unwrap() as u32);
        let speed_box = labeled(&gettext("Speed"), &speed_drop_down);

        let max_size_button = gtk::SpinButton::with_range(0.0, 1000.0, 1.0);
        max_size_button.set_value(Application::get().settings().gif_max_size() as f64);
        max_size_button.set_tooltip_text(Some(&gettext(
            "Quality, size and frame rate are lowered to fit; 0 for no limit",
        )));
        let max_size_box = labeled(&gettext("Max. MB"), &max_size_button);

        let options_box = adw::WrapBox::builder()
            .child_spacing(18)
            .line_spacing(6)
            .align(0.5)
            .build();
        options_box.append(&crop_button);
        options_box.append(&speed_box);
        options_box.append(&max_size_box);

        let controls = gtk::Box::new(gtk::Orientation::Vertical, 12);
        controls.append(&view_port);
        controls.append(&timeline_box);
        controls.append(&info_label);
        controls.append(&cut_box);
        controls.append(&options_box);

        let status_label = gtk::Label::builder()
            .visible(false)
            .wrap(true)
            .css_classes(["numeric"])
            .build();

        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_start(18)
            .margin_end(18)
            .margin_top(6)
            .margin_bottom(18)
            .build();
        content.append(&controls);
        content.append(&status_label);
        let scrolled_window = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&content)
            .build();

        let dismiss_button = gtk::Button::new();
        let save_button = gtk::Button::builder()
            .label(gettext("Save"))
            .css_classes(["suggested-action"])
            .build();
        let copy_button = gtk::Button::builder()
            .label(gettext("Save Copy"))
            .visible(mode == EditorMode::Edit)
            .build();
        let header_bar = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        header_bar.pack_start(&dismiss_button);
        header_bar.pack_end(&save_button);
        header_bar.pack_end(&copy_button);

        let toolbar_view = adw::ToolbarView::new();
        toolbar_view.add_top_bar(&header_bar);
        toolbar_view.set_content(Some(&scrolled_window));

        let dialog = adw::Dialog::builder()
            .title(match mode {
                EditorMode::Review => gettext("Review GIF"),
                EditorMode::Edit => gettext("Edit GIF"),
            })
            .content_width(640)
            .content_height(620)
            .child(&toolbar_view)
            .build();

        for (button, response) in [
            (&dismiss_button, Response::Dismiss),
            (&save_button, Response::Save),
            (&copy_button, Response::SaveCopy),
        ] {
            let tx = tx.clone();
            button.connect_clicked(move |_| {
                let _ = tx.unbounded_send(response);
            });
        }
        dialog.connect_closed({
            let tx = tx.clone();
            move |_| {
                let _ = tx.unbounded_send(Response::Closed);
            }
        });

        let n_frames = frames.len();
        let editor = Rc::new(Self {
            mode,
            frames,
            size,
            dialog,
            view_port,
            timeline,
            play_button,
            info_label,
            controls,
            cut_button,
            undo_button,
            crop_button,
            speed_drop_down,
            max_size_button,
            status_label,
            dismiss_button,
            save_buttons: vec![save_button, copy_button],
            keep: RefCell::new(vec![true; n_frames]),
            undo_stack: RefCell::default(),
            cut_start: Cell::new(None),
            current: Cell::new(0),
            is_playing: Cell::new(true),
            source_id: RefCell::default(),
        });
        editor.set_saving(false);

        let on_click = |button: &gtk::Button, f: fn(&Rc<Self>)| {
            button.connect_clicked(clone!(
                #[weak]
                editor,
                move |_| f(&editor)
            ));
        };
        on_click(&editor.play_button, |editor| {
            if editor.is_playing.get() {
                editor.pause_playback();
            } else {
                editor.is_playing.set(true);
                editor.start_playback();
                editor.update();
            }
        });
        on_click(&previous_button, |editor| editor.step(-1));
        on_click(&next_button, |editor| editor.step(1));
        on_click(&trim_start_button, |editor| {
            editor.delete(0..editor.current.get());
        });
        on_click(&trim_end_button, |editor| {
            editor.delete(editor.current.get() + 1..editor.frames.len());
        });
        on_click(&delete_button, |editor| {
            let current = editor.current.get();
            editor.delete(current..current + 1);
        });
        on_click(&editor.cut_button, |editor| {
            editor.pause_playback();
            let current = editor.current.get();
            match editor.cut_start.take() {
                Some(start) => editor.delete(start.min(current)..start.max(current) + 1),
                None => editor.cut_start.set(Some(current)),
            }
            editor.update();
        });
        on_click(&editor.undo_button, |editor| {
            if let Some(keep) = editor.undo_stack.borrow_mut().pop() {
                editor.keep.replace(keep);
            }
            editor.update();
        });

        editor.crop_button.connect_toggled(clone!(
            #[weak]
            editor,
            move |button| {
                let is_active = button.is_active();
                editor.view_port.set_selection_enabled(is_active);
                let selection = is_active
                    .then(|| editor.view_port.paintable_rect())
                    .flatten()
                    .map(|rect| {
                        Selection::from_rect(
                            rect.x() + rect.width() * 0.1,
                            rect.y() + rect.height() * 0.1,
                            rect.width() * 0.8,
                            rect.height() * 0.8,
                        )
                    });
                editor.view_port.set_selection(selection);
            }
        ));
        editor.view_port.connect_selection_notify(clone!(
            #[weak]
            editor,
            move |_| editor.update()
        ));
        editor.speed_drop_down.connect_selected_notify(clone!(
            #[weak]
            editor,
            move |_| editor.update()
        ));

        let drag = gtk::GestureDrag::new();
        drag.connect_drag_begin(clone!(
            #[weak]
            editor,
            move |_, x, _| editor.seek(x)
        ));
        drag.connect_drag_update(clone!(
            #[weak]
            editor,
            move |drag, dx, _| {
                if let Some((x, _)) = drag.start_point() {
                    editor.seek(x + dx);
                }
            }
        ));
        editor.timeline.add_controller(drag);
        editor.timeline.set_draw_func(clone!(
            #[weak]
            editor,
            move |_, cr, width, height| editor.draw_timeline(cr, width as f64, height as f64)
        ));

        editor
    }

    async fn run(
        self: &Rc<Self>,
        path: &Path,
        mut rx: UnboundedReceiver<Response>,
    ) -> Result<EditorOutcome> {
        loop {
            let response = rx.next().await.unwrap_or(Response::Closed);
            let output = match (response, self.mode) {
                (Response::Save, _) => path.to_path_buf(),
                (Response::SaveCopy, _) => copy_path_for(path),
                (Response::Dismiss, EditorMode::Review) => return Ok(EditorOutcome::Discarded),
                // Closing the review keeps the GIF as it is.
                (Response::Closed, EditorMode::Review) => {
                    return Ok(EditorOutcome::Saved {
                        duration: self.total_duration(),
                        is_size_handled: false,
                    });
                }
                (Response::Dismiss | Response::Closed, EditorMode::Edit) => {
                    return Ok(EditorOutcome::Cancelled);
                }
            };

            let edit = self.edit();
            let max_size = max_size_bytes(self.max_size_button.value_as_int().max(0) as u32);

            self.pause_playback();
            self.set_saving(true);
            let progress = Arc::new(Progress::default());
            let source_id = show_progress(&progress, max_size, {
                let status_label = self.status_label.clone();
                move |text| status_label.set_label(text)
            });

            let mut render = pin!(render(path, &output, edit, max_size, &progress));
            let res = loop {
                match select(render.as_mut(), rx.next()).await {
                    Either::Left((res, _)) => break res,
                    // Only stopping is possible while saving.
                    Either::Right(_) => progress.is_cancelled.store(true, Ordering::Relaxed),
                }
            };
            source_id.remove();
            self.set_saving(false);

            match res {
                Ok(rendered) => {
                    if !rendered.is_fitting {
                        present_not_fitting_dialog(&self.dialog, rendered, max_size).await;
                    }
                    return Ok(EditorOutcome::Saved {
                        duration: self.kept_duration(),
                        is_size_handled: true,
                    });
                }
                // Stopped; back to editing.
                Err(err) if err.is::<Cancelled>() => {}
                Err(err) => return Err(err),
            }
        }
    }

    fn edit(&self) -> Edit {
        Edit {
            keep: self.keep.borrow().clone(),
            crop: self.crop(),
            speed: self.speed(),
        }
    }

    fn speed(&self) -> f64 {
        SPEEDS
            .get(self.speed_drop_down.selected() as usize)
            .copied()
            .unwrap_or(1.0)
    }

    /// The selected area in pixels of the GIF.
    fn crop(&self) -> Option<Crop> {
        let selection = self.view_port.selection()?.rect();
        let paintable_rect = self.view_port.paintable_rect()?;
        crop_for(
            (
                ((selection.x() - paintable_rect.x()) / paintable_rect.width()) as f64,
                ((selection.y() - paintable_rect.y()) / paintable_rect.height()) as f64,
                (selection.width() / paintable_rect.width()) as f64,
                (selection.height() / paintable_rect.height()) as f64,
            ),
            self.size,
        )
    }

    fn total_duration(&self) -> gst::ClockTime {
        cs_to_clock_time(self.frames.iter().map(|f| f.delay_cs as f64).sum())
    }

    fn kept_duration(&self) -> gst::ClockTime {
        let kept_cs = self
            .frames
            .iter()
            .zip(self.keep.borrow().iter())
            .filter(|(_, keep)| **keep)
            .map(|(frame, _)| frame.delay_cs as f64)
            .sum::<f64>();
        cs_to_clock_time(kept_cs / self.speed())
    }

    fn delete(&self, range: std::ops::Range<usize>) {
        let mut keep = self.keep.borrow().clone();
        keep[range].fill(false);
        if keep == *self.keep.borrow() {
            return;
        }
        if !keep.contains(&true) {
            // A GIF needs at least one frame.
            self.dialog.error_bell();
            return;
        }
        let previous = self.keep.replace(keep);
        self.undo_stack.borrow_mut().push(previous);
        self.cut_start.set(None);
        self.update();
    }

    fn step(&self, delta: isize) {
        self.pause_playback();
        let n_frames = self.frames.len() as isize;
        self.show_frame((self.current.get() as isize + delta).rem_euclid(n_frames) as usize);
    }

    fn seek(&self, x: f64) {
        self.pause_playback();
        let position = x / self.timeline.width().max(1) as f64;
        let index = (position * self.frames.len() as f64).floor().max(0.0) as usize;
        self.show_frame(index.min(self.frames.len() - 1));
    }

    fn show_frame(&self, index: usize) {
        self.current.set(index);
        self.view_port
            .set_paintable(Some(self.frames[index].texture.upcast_ref::<gdk::Paintable>()));
        self.update_info();
        self.timeline.queue_draw();
    }

    fn update(&self) {
        self.undo_button
            .set_sensitive(!self.undo_stack.borrow().is_empty());

        let (label, tooltip_text) = if self.cut_start.get().is_some() {
            (
                gettext("Cut to Here"),
                gettext("Delete from the marked frame to the shown one"),
            )
        } else {
            (
                gettext("Cut Section…"),
                gettext("Mark the shown frame, then go to the last frame to delete"),
            )
        };
        self.cut_button.set_label(&label);
        self.cut_button.set_tooltip_text(Some(&tooltip_text));

        self.play_button.set_icon_name(if self.is_playing.get() {
            "media-playback-pause-symbolic"
        } else {
            "media-playback-start-symbolic"
        });

        self.update_info();
        self.timeline.queue_draw();
    }

    fn update_info(&self) {
        let (width, height) = self
            .crop()
            .map_or(self.size, |crop| (crop.width, crop.height));
        let mut text = gettext_f(
            // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
            "Frame {frame} of {total} · {duration} · {width} × {height}",
            &[
                ("frame", &(self.current.get() + 1).to_string()),
                ("total", &self.frames.len().to_string()),
                ("duration", &format::duration(self.kept_duration())),
                ("width", &width.to_string()),
                ("height", &height.to_string()),
            ],
        );
        if !self.keep.borrow()[self.current.get()] {
            text.push_str(" · ");
            text.push_str(&gettext("deleted"));
        }
        self.info_label.set_label(&text);
    }

    fn draw_timeline(&self, cr: &gtk::cairo::Context, width: f64, height: f64) {
        let keep = self.keep.borrow();
        let frame_width = width / keep.len() as f64;
        let accent = adw::StyleManager::default().accent_color_rgba();
        let foreground = self.timeline.color();
        let set_color = |color: &gdk::RGBA, alpha: f64| {
            cr.set_source_rgba(
                color.red() as f64,
                color.green() as f64,
                color.blue() as f64,
                alpha,
            );
        };

        let fill = |start: usize, end: usize, y: f64, height: f64| {
            cr.rectangle(
                start as f64 * frame_width,
                y,
                (end - start) as f64 * frame_width,
                height,
            );
            let _ = cr.fill();
        };

        // Kept sections are tall and colored, deleted ones are thin and gray.
        let mut start = 0;
        for section in keep.chunk_by(|a, b| a == b) {
            let end = start + section.len();
            if section[0] {
                set_color(&accent, 0.7);
                fill(start, end, 4.0, height - 8.0);
            } else {
                set_color(&foreground, 0.25);
                fill(start, end, height / 2.0 - 2.0, 4.0);
            }
            start = end;
        }

        let current = self.current.get();
        if let Some(cut_start) = self.cut_start.get() {
            cr.set_source_rgba(0.88, 0.11, 0.14, 0.6);
            fill(
                cut_start.min(current),
                cut_start.max(current) + 1,
                4.0,
                height - 8.0,
            );
        }

        set_color(&foreground, 1.0);
        let x = (current as f64 + 0.5) * frame_width;
        cr.rectangle((x - 1.5).clamp(0.0, (width - 3.0).max(0.0)), 0.0, 3.0, height);
        let _ = cr.fill();
    }

    fn set_saving(&self, is_saving: bool) {
        self.controls.set_sensitive(!is_saving);
        self.status_label.set_visible(is_saving);
        self.dialog.set_can_close(!is_saving);
        for button in &self.save_buttons {
            button.set_sensitive(!is_saving);
        }

        let label = match (is_saving, self.mode) {
            (true, _) => gettext("Stop"),
            (false, EditorMode::Review) => gettext("Discard"),
            (false, EditorMode::Edit) => gettext("Cancel"),
        };
        self.dismiss_button.set_label(&label);
        if !is_saving && self.mode == EditorMode::Review {
            self.dismiss_button.add_css_class("destructive-action");
        } else {
            self.dismiss_button.remove_css_class("destructive-action");
        }
    }

    fn pause_playback(&self) {
        self.is_playing.set(false);
        self.stop_playback();
        self.update();
    }

    fn stop_playback(&self) {
        if let Some(source_id) = self.source_id.take() {
            source_id.remove();
        }
    }

    /// Plays the kept frames in a loop.
    fn start_playback(self: &Rc<Self>) {
        self.stop_playback();
        self.schedule_next_frame();
    }

    fn schedule_next_frame(self: &Rc<Self>) {
        let delay_cs = self.frames[self.current.get()].delay_cs as f64 / self.speed();
        let source_id = glib::timeout_add_local_once(
            Duration::from_secs_f64((delay_cs / 100.0).max(0.01)),
            clone!(
                #[weak(rename_to = editor)]
                self,
                move || {
                    editor.source_id.take();
                    if !editor.is_playing.get() {
                        return;
                    }
                    let next = next_kept(&editor.keep.borrow(), editor.current.get());
                    editor.show_frame(next);
                    editor.schedule_next_frame();
                }
            ),
        );
        self.source_id.replace(Some(source_id));
    }
}

/// Fits the GIF at `file` into the maximum size from the preferences, showing
/// the progress. Keeps the GIF as it is if the user cancels.
pub async fn fit_to_max_size(parent: &impl IsA<gtk::Widget>, file: &gio::File) -> Result<()> {
    let path = file.path().context("GIF has no path")?;
    let max_size = max_size_bytes(Application::get().settings().gif_max_size());
    if max_size.is_none_or(|max_size| {
        std::fs::metadata(&path).is_ok_and(|metadata| metadata.len() <= max_size)
    }) {
        return Ok(());
    }

    let status_label = gtk::Label::builder()
        .wrap(true)
        .css_classes(["numeric"])
        .build();
    let dialog = adw::AlertDialog::builder()
        .heading(gettext("Reducing File Size…"))
        .extra_child(&status_label)
        .close_response("cancel")
        .build();
    dialog.add_response("cancel", &gettext("_Keep Original"));

    let progress = Arc::new(Progress::default());
    dialog.connect_response(None, {
        let progress = Arc::clone(&progress);
        move |_, _| progress.is_cancelled.store(true, Ordering::Relaxed)
    });
    dialog.present(Some(parent));
    let source_id = show_progress(&progress, max_size, move |text| {
        status_label.set_label(text);
    });

    let res = render(&path, &path, Edit::default(), max_size, &progress).await;

    source_id.remove();
    dialog.force_close();

    match res {
        Ok(rendered) => {
            if !rendered.is_fitting {
                present_not_fitting_dialog(parent, rendered, max_size).await;
            }
            Ok(())
        }
        Err(err) if err.is::<Cancelled>() => Ok(()),
        Err(err) => Err(err),
    }
}

async fn render(
    input: &Path,
    output: &Path,
    edit: Edit,
    max_size: Option<u64>,
    progress: &Arc<Progress>,
) -> Result<Rendered> {
    let quality = Application::get().settings().gif_quality().clamp(1, 100) as u8;
    let input = input.to_path_buf();
    let output = output.to_path_buf();
    let progress = Arc::clone(progress);
    gio::spawn_blocking(move || {
        gif_edit::render(&input, &output, &edit, quality, max_size, &progress)
    })
    .await
    .map_err(|_| anyhow!("GIF rendering thread panicked"))?
}

/// Calls `set_text` regularly until the returned source is removed.
fn show_progress(
    progress: &Arc<Progress>,
    max_size: Option<u64>,
    set_text: impl Fn(&str) + 'static,
) -> glib::SourceId {
    let progress = Arc::clone(progress);
    let update = move || {
        let written = progress.written.load(Ordering::Relaxed);
        let added = progress.added.load(Ordering::Relaxed);
        let attempt = progress.attempt.load(Ordering::Relaxed);
        let text = match max_size {
            Some(max_size) if attempt > 1 => gettext_f(
                // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
                "Fitting into {size}, attempt {attempt}: {written} / {total} frames",
                &[
                    ("size", &glib::format_size(max_size)),
                    ("attempt", &attempt.to_string()),
                    ("written", &written.to_string()),
                    ("total", &added.to_string()),
                ],
            ),
            _ => gettext_f(
                // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
                "Saving… {written} / {total} frames",
                &[
                    ("written", &written.to_string()),
                    ("total", &added.to_string()),
                ],
            ),
        };
        set_text(&text);
    };
    update();
    glib::timeout_add_local(PROGRESS_INTERVAL, move || {
        update();
        glib::ControlFlow::Continue
    })
}

async fn present_not_fitting_dialog(
    parent: &impl IsA<gtk::Widget>,
    rendered: Rendered,
    max_size: Option<u64>,
) {
    let dialog = adw::AlertDialog::builder()
        .heading(gettext("GIF Is Still Too Large"))
        .body(gettext_f(
            // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
            "The GIF couldn't be reduced to {max_size}. The smallest version has {size}. Try cutting or cropping it.",
            &[
                ("max_size", &glib::format_size(max_size.unwrap_or(0))),
                ("size", &glib::format_size(rendered.size)),
            ],
        ))
        .close_response("ok")
        .build();
    dialog.add_response("ok", &gettext("_OK"));
    dialog.choose_future(Some(parent)).await;
}

fn labeled(label: &str, widget: &impl IsA<gtk::Widget>) -> gtk::Box {
    let label = gtk::Label::builder()
        .label(label)
        .mnemonic_widget(widget)
        .build();
    let labeled = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    labeled.append(&label);
    labeled.append(widget);
    labeled
}

fn max_size_bytes(max_size_mb: u32) -> Option<u64> {
    (max_size_mb > 0).then(|| max_size_mb as u64 * BYTES_PER_MB)
}

/// Converts a rectangle in fractions of the picture to pixels of a picture of
/// `size`. Returns `None` if it is empty or covers everything.
fn crop_for((x, y, width, height): (f64, f64, f64, f64), size: (usize, usize)) -> Option<Crop> {
    let to_pixels = |start: f64, length: f64, size: usize| {
        let start_px = (start * size as f64).round().clamp(0.0, size as f64) as usize;
        let end_px = ((start + length) * size as f64).round().clamp(0.0, size as f64) as usize;
        (start_px, end_px.saturating_sub(start_px))
    };
    let (x, width) = to_pixels(x, width, size.0);
    let (y, height) = to_pixels(y, height, size.1);

    (width > 0 && height > 0 && (width, height) != size).then_some(Crop {
        x,
        y,
        width,
        height,
    })
}

/// The next kept frame after `current`, starting over at the end.
fn next_kept(keep: &[bool], current: usize) -> usize {
    (1..=keep.len())
        .map(|offset| (current + offset) % keep.len())
        .find(|index| keep[*index])
        .unwrap_or(current)
}

fn copy_path_for(path: &Path) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let mut copy_path = path.with_file_name(format!("{stem}-edited.gif"));
    let mut n = 1;
    while copy_path.exists() {
        n += 1;
        copy_path = path.with_file_name(format!("{stem}-edited-{n}.gif"));
    }
    copy_path
}

fn cs_to_clock_time(cs: f64) -> gst::ClockTime {
    gst::ClockTime::from_mseconds((cs * 10.0).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_kept_skips_and_wraps() {
        let keep = [false, true, false, true, false];
        assert_eq!(next_kept(&keep, 0), 1);
        assert_eq!(next_kept(&keep, 1), 3);
        assert_eq!(next_kept(&keep, 3), 1);
        assert_eq!(next_kept(&[true], 0), 0);
    }

    #[test]
    fn crop_stays_inside() {
        assert_eq!(
            crop_for((0.25, 0.5, 0.5, 0.5), (200, 100)),
            Some(Crop {
                x: 50,
                y: 50,
                width: 100,
                height: 50
            })
        );
        assert_eq!(crop_for((0.0, 0.0, 1.0, 1.0), (200, 100)), None);
        assert_eq!(crop_for((0.5, 0.5, 0.0, 0.0), (200, 100)), None);
        let crop = crop_for((0.9, -0.1, 0.2, 0.5), (200, 100)).unwrap();
        assert_eq!((crop.x + crop.width, crop.y), (200, 0));
    }
}
