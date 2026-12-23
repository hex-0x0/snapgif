//! Dialog to preview and edit a GIF: cut frames, crop, add text, change how it
//! plays and how it is saved.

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
    graphene::{Point, Rect, Size},
};

use crate::{
    application::Application,
    area_selector::{Selection, ViewPort},
    cancelled::Cancelled,
    captions::{self, Caption, CaptionResponse},
    format,
    gif_edit::{self, Crop, Edit, Order, Output, OutputFormat, Progress, Rendered},
    i18n::gettext_f,
};

/// Preview frames are scaled down to at most this many pixels to bound memory.
const MAX_PREVIEW_PIXELS: usize = 360 * 240;
const SPEEDS: &[f64] = &[0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0];
const ORDERS: &[Order] = &[Order::Forward, Order::Reverse, Order::Boomerang];
/// `None` plays forever.
const PLAYS: &[Option<u16>] = &[None, Some(1), Some(2), Some(3), Some(5), Some(10)];
/// `None` keeps the frame rate.
const FRAMERATES: &[Option<u32>] = &[
    None,
    Some(25),
    Some(20),
    Some(15),
    Some(12),
    Some(10),
    Some(8),
    Some(5),
];
const FORMATS: &[OutputFormat] = &[OutputFormat::Gif, OutputFormat::WebP];
const MIN_WIDTH: usize = 16;
/// How long to wait for further changes before estimating the size.
const ESTIMATE_DELAY: Duration = Duration::from_millis(700);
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
        /// Where it was saved, which may differ from the edited file.
        file: gio::File,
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

/// Everything that can be changed, except for the maximum size.
#[derive(Debug, Clone, PartialEq)]
struct Changes {
    keep: Vec<bool>,
    crop: Option<Crop>,
    speed: f64,
    order: Order,
    width: Option<usize>,
    framerate: Option<u32>,
    plays: Option<u16>,
    captions: Vec<Caption>,
    format: OutputFormat,
    quality: u8,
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
    let editor = Editor::new(path.clone(), frames, size, mode, &tx);
    editor.dialog.present(Some(parent));
    editor.show_frame(0);
    editor.update();
    editor.start_playback();

    let res = editor.run(&path, rx).await;

    editor.stop_playback();
    editor.stop_estimate();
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
    path: PathBuf,
    mode: EditorMode,
    frames: Vec<Frame>,
    /// Size of the GIF; the preview frames may be smaller.
    size: (usize, usize),

    dialog: adw::Dialog,
    toast_overlay: adw::ToastOverlay,
    view_port: ViewPort,
    timeline: gtk::DrawingArea,
    play_button: gtk::Button,
    info_label: gtk::Label,
    estimate_label: gtk::Label,
    captions_box: adw::WrapBox,
    controls: gtk::Box,
    cut_button: gtk::Button,
    undo_button: gtk::Button,
    crop_button: gtk::ToggleButton,
    speed_drop_down: gtk::DropDown,
    order_drop_down: gtk::DropDown,
    plays_drop_down: gtk::DropDown,
    framerate_drop_down: gtk::DropDown,
    format_drop_down: gtk::DropDown,
    width_button: gtk::SpinButton,
    quality_button: gtk::SpinButton,
    initial_quality: u8,
    max_size_button: gtk::SpinButton,
    status_label: gtk::Label,
    dismiss_button: gtk::Button,
    save_button: gtk::Button,
    copy_button: gtk::Button,

    captions: RefCell<Vec<Caption>>,
    /// Whether the user chose a width, instead of keeping the size.
    is_resized: Cell<bool>,
    is_updating_width: Cell<bool>,
    is_saving: Cell<bool>,

    estimated_changes: RefCell<Option<Changes>>,
    estimate_source_id: RefCell<Option<glib::SourceId>>,
    estimate_progress: RefCell<Option<Arc<Progress>>>,

    keep: RefCell<Vec<bool>>,
    undo_stack: RefCell<Vec<Vec<bool>>>,
    /// First frame of the section being cut.
    cut_start: Cell<Option<usize>>,
    current: Cell<usize>,
    is_playing: Cell<bool>,
    /// Whether playback is on the way back.
    is_backward: Cell<bool>,
    source_id: RefCell<Option<glib::SourceId>>,
}

impl Editor {
    fn new(
        path: PathBuf,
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
        let estimate_label = gtk::Label::builder()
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

        let text_box_button = text_button(gettext("Add Text…"), gettext("Write on the GIF"));
        let frame_button = text_button(
            gettext("Save Frame"),
            gettext("Save the shown frame as a PNG picture"),
        );
        let captions_box = adw::WrapBox::builder()
            .child_spacing(6)
            .line_spacing(6)
            .align(0.5)
            .visible(false)
            .build();
        let picture_box = wrap_box(6);
        picture_box.append(&crop_button);
        picture_box.append(&text_box_button);
        picture_box.append(&frame_button);

        let drop_down = |labels: &[String]| {
            gtk::DropDown::from_strings(&labels.iter().map(String::as_str).collect::<Vec<_>>())
        };
        let order_drop_down = drop_down(&[
            gettext("Forward"),
            gettext("Reverse"),
            // Translators: Plays forward, then backward.
            gettext("Boomerang"),
        ]);
        let plays_drop_down = drop_down(
            &PLAYS
                .iter()
                .map(|plays| plays.map_or_else(|| gettext("Forever"), |n| format!("{n}×")))
                .collect::<Vec<_>>(),
        );
        let framerate_drop_down = drop_down(
            &FRAMERATES
                .iter()
                .map(|fps| fps.map_or_else(|| gettext("Keep"), |fps| format!("{fps} FPS")))
                .collect::<Vec<_>>(),
        );
        framerate_drop_down.set_tooltip_text(Some(&gettext(
            "Drops frames if there are more per second",
        )));
        let format_drop_down = drop_down(&["GIF".to_string(), "WebP".to_string()]);
        format_drop_down.set_tooltip_text(Some(&gettext(
            "WebP files are smaller, but some apps can't show them",
        )));

        let width_button =
            gtk::SpinButton::with_range(MIN_WIDTH.min(size.0) as f64, size.0 as f64, 10.0);
        width_button.set_value(size.0 as f64);
        width_button.set_tooltip_text(Some(&gettext("The height follows")));
        let quality_button = gtk::SpinButton::with_range(1.0, 100.0, 5.0);
        let initial_quality = Application::get().settings().gif_quality().clamp(1, 100) as u8;
        quality_button.set_value(initial_quality.into());
        quality_button.set_tooltip_text(Some(&gettext("Lower values make smaller files")));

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

        let play_box = wrap_box(18);
        play_box.append(&speed_box);
        play_box.append(&labeled(&gettext("Direction"), &order_drop_down));
        play_box.append(&labeled(&gettext("Plays"), &plays_drop_down));

        let save_box = wrap_box(18);
        save_box.append(&labeled(&gettext("Format"), &format_drop_down));
        save_box.append(&labeled(&gettext("Frame Rate"), &framerate_drop_down));
        save_box.append(&labeled(&gettext("Width"), &width_button));
        save_box.append(&labeled(&gettext("Quality"), &quality_button));
        save_box.append(&max_size_box);

        let controls = gtk::Box::new(gtk::Orientation::Vertical, 12);
        controls.append(&view_port);
        controls.append(&timeline_box);
        controls.append(&info_label);
        controls.append(&estimate_label);
        controls.append(&cut_box);
        controls.append(&picture_box);
        controls.append(&captions_box);
        controls.append(&play_box);
        controls.append(&save_box);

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
        let toast_overlay = adw::ToastOverlay::new();
        toast_overlay.set_child(Some(&scrolled_window));
        toolbar_view.set_content(Some(&toast_overlay));

        let dialog = adw::Dialog::builder()
            .title(match mode {
                EditorMode::Review => gettext("Review GIF"),
                EditorMode::Edit => gettext("Edit GIF"),
            })
            .content_width(640)
            .content_height(760)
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
            path,
            mode,
            frames,
            size,
            dialog,
            toast_overlay,
            view_port,
            timeline,
            play_button,
            info_label,
            estimate_label,
            captions_box,
            controls,
            cut_button,
            undo_button,
            crop_button,
            speed_drop_down,
            order_drop_down,
            plays_drop_down,
            framerate_drop_down,
            format_drop_down,
            width_button,
            quality_button,
            initial_quality,
            max_size_button,
            status_label,
            dismiss_button,
            save_button,
            copy_button,
            captions: RefCell::default(),
            is_resized: Cell::new(false),
            is_updating_width: Cell::new(false),
            is_saving: Cell::new(false),
            estimated_changes: RefCell::default(),
            estimate_source_id: RefCell::default(),
            estimate_progress: RefCell::default(),
            keep: RefCell::new(vec![true; n_frames]),
            undo_stack: RefCell::default(),
            cut_start: Cell::new(None),
            current: Cell::new(0),
            is_playing: Cell::new(true),
            is_backward: Cell::new(false),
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
        on_click(&text_box_button, |editor| editor.edit_caption(None));
        on_click(&frame_button, |editor| editor.save_frame());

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
            move |_| {
                editor.update();
                // Captions are placed inside of the crop.
                if !editor.captions.borrow().is_empty() {
                    editor.show_frame(editor.current.get());
                }
            }
        ));
        for drop_down in [
            &editor.speed_drop_down,
            &editor.order_drop_down,
            &editor.plays_drop_down,
            &editor.framerate_drop_down,
            &editor.format_drop_down,
        ] {
            drop_down.connect_selected_notify(clone!(
                #[weak]
                editor,
                move |_| editor.update()
            ));
        }
        for spin_button in [&editor.quality_button, &editor.max_size_button] {
            spin_button.connect_value_changed(clone!(
                #[weak]
                editor,
                move |_| editor.update()
            ));
        }
        editor.width_button.connect_value_changed(clone!(
            #[weak]
            editor,
            move |button| {
                if !editor.is_updating_width.get() {
                    let is_resized = button.value() < button.adjustment().upper();
                    editor.is_resized.set(is_resized);
                    editor.update();
                }
            }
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
                (Response::Save, _) => match self.format() {
                    OutputFormat::Gif => path.to_path_buf(),
                    format @ OutputFormat::WebP => free_path(path, "", format.extension()),
                },
                (Response::SaveCopy, _) => {
                    free_path(path, "-edited", self.format().extension())
                }
                (Response::Dismiss, EditorMode::Review) => return Ok(EditorOutcome::Discarded),
                // Closing the review keeps the GIF as it is.
                (Response::Closed, EditorMode::Review) => {
                    return Ok(EditorOutcome::Saved {
                        file: gio::File::for_path(path),
                        duration: self.total_duration(),
                        is_size_handled: false,
                    });
                }
                (Response::Dismiss | Response::Closed, EditorMode::Edit) => {
                    return Ok(EditorOutcome::Cancelled);
                }
            };

            self.pause_playback();
            self.stop_estimate();
            // Take over a number that is still being typed.
            for button in [&self.width_button, &self.quality_button, &self.max_size_button] {
                button.update();
            }
            let edit = self.edit(&self.changes())?;
            let max_size = self.max_size();
            let render_output = Output {
                format: self.format(),
                quality: self.quality(),
                max_size,
            };

            self.set_saving(true);
            let progress = Arc::new(Progress::default());
            let source_id = show_progress(&progress, max_size, {
                let status_label = self.status_label.clone();
                move |text| status_label.set_label(text)
            });

            let mut render = pin!(render(path, &output, edit, render_output, &progress));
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
                    if response == Response::Save && output != path {
                        // The new GIF was saved in another format instead.
                        if let Err(err) = std::fs::remove_file(path) {
                            tracing::warn!("Failed to remove `{}`: {:?}", path.display(), err);
                        }
                    }
                    return Ok(EditorOutcome::Saved {
                        file: gio::File::for_path(&output),
                        duration: cs_to_clock_time(rendered.duration_cs),
                        is_size_handled: true,
                    });
                }
                // Stopped; back to editing.
                Err(err) if err.is::<Cancelled>() => self.update(),
                Err(err) => return Err(err),
            }
        }
    }

    fn changes(&self) -> Changes {
        Changes {
            keep: self.keep.borrow().clone(),
            crop: self.crop(),
            speed: self.speed(),
            order: self.order(),
            width: self
                .is_resized
                .get()
                .then(|| self.width_button.value_as_int().max(1) as usize),
            framerate: FRAMERATES[self.framerate_drop_down.selected() as usize],
            plays: PLAYS[self.plays_drop_down.selected() as usize],
            captions: self.captions.borrow().clone(),
            format: self.format(),
            quality: self.quality(),
        }
    }

    fn edit(&self, changes: &Changes) -> Result<Edit> {
        let size = changes
            .crop
            .map_or(self.size, |crop| (crop.width, crop.height));
        Ok(Edit {
            is_reencoded: changes.quality != self.initial_quality,
            keep: changes.keep.clone(),
            crop: changes.crop,
            speed: changes.speed,
            order: changes.order,
            width: changes.width,
            max_framerate: changes.framerate.map(f64::from),
            plays: changes.plays,
            overlays: captions::to_overlays(
                &changes.captions,
                &self.dialog,
                self.frames.len(),
                size,
            )?,
        })
    }

    fn order(&self) -> Order {
        ORDERS[self.order_drop_down.selected() as usize]
    }

    fn format(&self) -> OutputFormat {
        FORMATS[self.format_drop_down.selected() as usize]
    }

    fn quality(&self) -> u8 {
        self.quality_button.value_as_int().clamp(1, 100) as u8
    }

    fn max_size(&self) -> Option<u64> {
        max_size_bytes(self.max_size_button.value_as_int().max(0) as u32)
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

    fn output_duration(&self) -> gst::ClockTime {
        let mut delays = self
            .frames
            .iter()
            .zip(self.keep.borrow().iter())
            .filter(|(_, keep)| **keep)
            .map(|(frame, _)| frame.delay_cs as f64)
            .collect::<Vec<_>>();
        if self.order() == Order::Boomerang && delays.len() > 2 {
            // The first and last frame aren't repeated on the way back.
            delays.extend_from_within(1..delays.len() - 1);
        }
        cs_to_clock_time(delays.iter().sum::<f64>() / self.speed())
    }

    /// Adds a caption, or edits the one at `index`.
    fn edit_caption(self: &Rc<Self>, index: Option<usize>) {
        self.pause_playback();
        let editor = Rc::clone(self);
        glib::spawn_future_local(async move {
            let n_frames = editor.frames.len();
            let caption = index
                .and_then(|index| editor.captions.borrow().get(index).cloned())
                .unwrap_or_else(|| Caption::new(n_frames));
            let response =
                captions::edit(&editor.dialog, &caption, n_frames, index.is_none()).await;
            {
                let mut captions = editor.captions.borrow_mut();
                match (response, index) {
                    (CaptionResponse::Apply(caption), Some(index)) => captions[index] = caption,
                    (CaptionResponse::Apply(caption), None) => captions.push(caption),
                    (CaptionResponse::Remove, Some(index)) => {
                        captions.remove(index);
                    }
                    (CaptionResponse::Remove, None) | (CaptionResponse::Cancel, _) => return,
                }
            }
            editor.update_captions_box();
            editor.show_frame(editor.current.get());
            editor.update();
        });
    }

    /// Lists the captions as buttons to edit them.
    fn update_captions_box(self: &Rc<Self>) {
        self.captions_box.remove_all();
        for (index, caption) in self.captions.borrow().iter().enumerate() {
            let label = gtk::Label::builder()
                .label(format!("“{}”", caption.text))
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(20)
                .build();
            let button = gtk::Button::builder()
                .child(&label)
                .tooltip_text(gettext("Edit Text"))
                .build();
            button.connect_clicked(clone!(
                #[weak(rename_to = editor)]
                self,
                move |_| editor.edit_caption(Some(index))
            ));
            self.captions_box.append(&button);
        }
        self.captions_box
            .set_visible(!self.captions.borrow().is_empty());
    }

    /// Saves the shown frame as a PNG next to the GIF.
    fn save_frame(self: &Rc<Self>) {
        self.pause_playback();
        let editor = Rc::clone(self);
        glib::spawn_future_local(async move {
            let index = editor.current.get();
            let output = free_path(&editor.path, &format!("-frame-{}", index + 1), "png");
            let res = async {
                let edit = editor.edit(&editor.changes())?;
                let path = editor.path.clone();
                let output = output.clone();
                gio::spawn_blocking(move || -> Result<()> {
                    let img = gif_edit::decode_frame(&path, &edit, index)?;
                    let bytes = {
                        use rgb::ComponentBytes;
                        glib::Bytes::from(img.buf().as_bytes())
                    };
                    gdk::MemoryTexture::new(
                        img.width() as i32,
                        img.height() as i32,
                        gdk::MemoryFormat::R8g8b8a8,
                        &bytes,
                        img.width() * 4,
                    )
                    .save_to_png(&output)
                    .with_context(|| format!("Failed to create `{}`", output.display()))
                })
                .await
                .map_err(|_| anyhow!("Frame decoder thread panicked"))?
            }
            .await;
            let title = match res {
                Ok(()) => gettext_f(
                    // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
                    "Saved as “{name}”",
                    &[(
                        "name",
                        &output
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy(),
                    )],
                ),
                Err(err) => {
                    tracing::error!("Failed to save frame: {:?}", err);
                    gettext("Failed to save the frame")
                }
            };
            let toast = adw::Toast::new(&title);
            toast.set_use_markup(false);
            editor.toast_overlay.add_toast(toast);
        });
    }

    /// Estimates the size once nothing was changed for a moment.
    fn queue_estimate(self: &Rc<Self>) {
        let changes = self.changes();
        if self.is_saving.get() || self.estimated_changes.borrow().as_ref() == Some(&changes) {
            return;
        }
        self.stop_estimate();
        self.estimated_changes.replace(Some(changes.clone()));
        self.estimate_label
            .set_label(&gettext("Estimating the file size…"));

        let source_id = glib::timeout_add_local_once(
            ESTIMATE_DELAY,
            clone!(
                #[weak(rename_to = editor)]
                self,
                move || {
                    editor.estimate_source_id.take();
                    glib::spawn_future_local(async move { editor.estimate(changes).await });
                }
            ),
        );
        self.estimate_source_id.replace(Some(source_id));
    }

    async fn estimate(&self, changes: Changes) {
        let progress = Arc::new(Progress::default());
        self.estimate_progress.replace(Some(Arc::clone(&progress)));

        let res = async {
            let edit = self.edit(&changes)?;
            let output = Output {
                format: changes.format,
                quality: changes.quality,
                max_size: None,
            };
            let path = self.path.clone();
            let progress = Arc::clone(&progress);
            gio::spawn_blocking(move || gif_edit::estimate_size(&path, &edit, output, &progress))
                .await
                .map_err(|_| anyhow!("Size estimation thread panicked"))?
        }
        .await;
        if progress.is_cancelled.load(Ordering::Relaxed) {
            return;
        }

        let label = match res {
            Ok(size) => gettext_f(
                // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
                "File size: about {size}",
                &[("size", &glib::format_size(size))],
            ),
            Err(err) => {
                tracing::warn!("Failed to estimate size: {:?}", err);
                String::new()
            }
        };
        self.estimate_label.set_label(&label);
    }

    fn stop_estimate(&self) {
        if let Some(source_id) = self.estimate_source_id.take() {
            source_id.remove();
        }
        if let Some(progress) = self.estimate_progress.take() {
            progress.is_cancelled.store(true, Ordering::Relaxed);
        }
        self.estimated_changes.take();
    }

    fn delete(self: &Rc<Self>, range: std::ops::Range<usize>) {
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

    fn step(self: &Rc<Self>, delta: isize) {
        self.pause_playback();
        let n_frames = self.frames.len() as isize;
        self.show_frame((self.current.get() as isize + delta).rem_euclid(n_frames) as usize);
    }

    fn seek(self: &Rc<Self>, x: f64) {
        self.pause_playback();
        let position = x / self.timeline.width().max(1) as f64;
        let index = (position * self.frames.len() as f64).floor().max(0.0) as usize;
        self.show_frame(index.min(self.frames.len() - 1));
    }

    fn show_frame(&self, index: usize) {
        self.current.set(index);
        self.view_port.set_paintable(self.draw_frame(index));
        self.update_info();
        self.timeline.queue_draw();
    }

    /// The preview of a frame with its captions, in the size of the GIF.
    fn draw_frame(&self, index: usize) -> Option<gdk::Paintable> {
        let (width, height) = (self.size.0 as f32, self.size.1 as f32);
        let snapshot = gtk::Snapshot::new();
        let bounds = Rect::new(0.0, 0.0, width, height);
        snapshot.append_texture(&self.frames[index].texture, &bounds);

        let captions = self.captions.borrow();
        if !captions.is_empty() {
            let crop = self.crop().unwrap_or(Crop {
                x: 0,
                y: 0,
                width: self.size.0,
                height: self.size.1,
            });
            snapshot.push_clip(&bounds);
            snapshot.translate(&Point::new(crop.x as f32, crop.y as f32));
            captions::draw(
                &captions,
                index,
                &self.dialog,
                &snapshot,
                crop.width as f64,
                crop.height as f64,
            );
            snapshot.pop();
        }
        snapshot.to_paintable(Some(&Size::new(width, height)))
    }

    /// Limits the width to the crop, following it unless the user changed it.
    fn update_width(&self) {
        let width = self.crop().map_or(self.size.0, |crop| crop.width) as f64;
        if self.width_button.adjustment().upper() == width {
            return;
        }
        self.is_updating_width.set(true);
        let previous = self.width_button.value();
        self.width_button
            .set_range(width.min(MIN_WIDTH as f64), width);
        if self.is_resized.get() && previous < width {
            self.width_button.set_value(previous);
        } else {
            self.is_resized.set(false);
            self.width_button.set_value(width);
        }
        self.is_updating_width.set(false);
    }

    fn update(self: &Rc<Self>) {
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

        self.update_width();
        self.update_save_buttons();
        self.update_info();
        self.timeline.queue_draw();
        self.queue_estimate();
    }

    fn update_info(&self) {
        let (mut width, mut height) = self
            .crop()
            .map_or(self.size, |crop| (crop.width, crop.height));
        if self.is_resized.get() {
            let new_width = (self.width_button.value_as_int().max(1) as usize).min(width);
            height = (height * new_width / width.max(1)).max(1);
            width = new_width;
        }
        let mut text = gettext_f(
            // Translators: Do NOT translate the contents between '{' and '}', this is a variable name.
            "Frame {frame} of {total} · {duration} · {width} × {height}",
            &[
                ("frame", &(self.current.get() + 1).to_string()),
                ("total", &self.frames.len().to_string()),
                ("duration", &format::duration(self.output_duration())),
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

    fn update_save_buttons(&self) {
        let is_saving = self.is_saving.get();
        self.copy_button.set_sensitive(!is_saving);
        // Existing GIFs can only be replaced by GIFs.
        self.save_button.set_sensitive(
            !is_saving && (self.mode == EditorMode::Review || self.format() == OutputFormat::Gif),
        );
    }

    fn set_saving(&self, is_saving: bool) {
        self.is_saving.set(is_saving);
        self.update_save_buttons();
        self.controls.set_sensitive(!is_saving);
        self.status_label.set_visible(is_saving);
        self.dialog.set_can_close(!is_saving);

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

    fn pause_playback(self: &Rc<Self>) {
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
                    let (next, is_backward) = next_shown(
                        &editor.keep.borrow(),
                        editor.current.get(),
                        editor.order(),
                        editor.is_backward.get(),
                    );
                    editor.is_backward.set(is_backward);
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

    let output = Output {
        format: OutputFormat::Gif,
        quality: Application::get().settings().gif_quality().clamp(1, 100) as u8,
        max_size,
    };
    let res = render(&path, &path, Edit::default(), output, &progress).await;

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
    render_output: Output,
    progress: &Arc<Progress>,
) -> Result<Rendered> {
    let input = input.to_path_buf();
    let output = output.to_path_buf();
    let progress = Arc::clone(progress);
    gio::spawn_blocking(move || {
        gif_edit::render(&input, &output, &edit, render_output, &progress)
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

fn wrap_box(child_spacing: i32) -> adw::WrapBox {
    adw::WrapBox::builder()
        .child_spacing(child_spacing)
        .line_spacing(6)
        .align(0.5)
        .build()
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

/// The previous kept frame before `current`, starting over at the start.
fn previous_kept(keep: &[bool], current: usize) -> usize {
    (1..=keep.len())
        .map(|offset| (current + keep.len() - offset) % keep.len())
        .find(|index| keep[*index])
        .unwrap_or(current)
}

/// The frame shown after `current`, and whether playback now goes backward.
fn next_shown(keep: &[bool], current: usize, order: Order, is_backward: bool) -> (usize, bool) {
    match order {
        Order::Forward => (next_kept(keep, current), false),
        Order::Reverse => (previous_kept(keep, current), true),
        Order::Boomerang => {
            let next = next_kept(keep, current);
            let previous = previous_kept(keep, current);
            // Turn around where it would start over.
            if is_backward && previous < current {
                (previous, true)
            } else if next > current {
                (next, false)
            } else {
                (previous, true)
            }
        }
    }
}

/// A path next to `path` that doesn't exist yet, with `suffix` after the name.
fn free_path(path: &Path, suffix: &str, extension: &str) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let mut free_path = path.with_file_name(format!("{stem}{suffix}.{extension}"));
    let mut n = 1;
    while free_path.exists() {
        n += 1;
        free_path = path.with_file_name(format!("{stem}{suffix}-{n}.{extension}"));
    }
    free_path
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
    fn plays_in_order() {
        let keep = [false, true, true, false, true];
        let play = |order, n: usize| {
            let (mut current, mut is_backward) = (1, false);
            (0..n)
                .map(|_| {
                    (current, is_backward) = next_shown(&keep, current, order, is_backward);
                    current
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(play(Order::Forward, 4), [2, 4, 1, 2]);
        assert_eq!(play(Order::Reverse, 4), [4, 2, 1, 4]);
        assert_eq!(play(Order::Boomerang, 6), [2, 4, 2, 1, 2, 4]);
        assert_eq!(next_shown(&[true], 0, Order::Boomerang, true).0, 0);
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
