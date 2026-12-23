// Based on gnome-shell's screenshot ui (GPLv2).
// Source: https://gitlab.gnome.org/GNOME/gnome-shell/-/blob/a3c84ca7463ed92b5be6f013a12bce927223f7c5/js/ui/screenshot.js

use gtk::{
    gdk,
    glib::{self, clone},
    pango,
    graphene::{Point, Rect},
    gsk::{self, RoundedRect},
    prelude::*,
    subclass::prelude::*,
};

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    fmt,
};

// TODO
// * Add animation when entering/leaving selection mode.
// * Add undo and redo.
// * Add minimum selection size.

const SIZE: f64 = 100.0;

const DEFAULT_SELECTION_SIZE: f32 = 40.0;

const SHADE_COLOR: gdk::RGBA = gdk::RGBA::BLACK.with_alpha(0.5);

const SELECTION_LINE_WIDTH: f32 = 2.0;
const SELECTION_LINE_COLOR: gdk::RGBA = gdk::RGBA::WHITE.with_alpha(0.6);

const SELECTION_HANDLE_COLOR: gdk::RGBA = gdk::RGBA::WHITE;
const SELECTION_HANDLE_SHADOW_COLOR: gdk::RGBA = gdk::RGBA::BLACK.with_alpha(0.2);
const SELECTION_HANDLE_RADIUS: f32 = 12.0;

const SIZE_LABEL_COLOR: gdk::RGBA = gdk::RGBA::WHITE;
const SIZE_LABEL_BG_COLOR: gdk::RGBA = gdk::RGBA::BLACK.with_alpha(0.7);
const SIZE_LABEL_PADDING: f32 = 6.0;
const SIZE_LABEL_MARGIN: f32 = 8.0;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum CursorType {
    #[default]
    Default,
    Crosshair,
    Move,
    NorthResize,
    SouthResize,
    EastResize,
    WestResize,
    NorthEastResize,
    NorthWestResize,
    SouthEastResize,
    SouthWestResize,
}

impl CursorType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Crosshair => "crosshair",
            Self::Move => "move",
            Self::NorthResize => "n-resize",
            Self::SouthResize => "s-resize",
            Self::EastResize => "e-resize",
            Self::WestResize => "w-resize",
            Self::NorthEastResize => "ne-resize",
            Self::NorthWestResize => "nw-resize",
            Self::SouthEastResize => "se-resize",
            Self::SouthWestResize => "sw-resize",
        }
    }
}

#[derive(Clone, Copy, PartialEq, glib::Boxed)]
#[boxed_type(name = "SnapgifSelection", nullable)]
pub struct Selection {
    start_x: f32,
    start_y: f32,
    end_x: f32,
    end_y: f32,
}

impl fmt::Debug for Selection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let rect = self.rect();
        f.debug_struct("Selection")
            .field("x", &rect.x())
            .field("y", &rect.y())
            .field("width", &rect.width())
            .field("height", &rect.height())
            .finish()
    }
}

impl Selection {
    pub fn from_rect(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            start_x: x,
            start_y: y,
            end_x: x + width,
            end_y: y + height,
        }
    }

    pub fn left_x(&self) -> f32 {
        self.start_x.min(self.end_x)
    }

    pub fn right_x(&self) -> f32 {
        self.start_x.max(self.end_x)
    }

    pub fn top_y(&self) -> f32 {
        self.start_y.min(self.end_y)
    }

    pub fn bottom_y(&self) -> f32 {
        self.start_y.max(self.end_y)
    }

    pub fn rect(&self) -> Rect {
        Rect::new(
            self.left_x(),
            self.top_y(),
            (self.start_x - self.end_x).abs(),
            (self.start_y - self.end_y).abs(),
        )
    }
}

impl StaticVariantType for Selection {
    fn static_variant_type() -> Cow<'static, glib::VariantTy> {
        <(f64, f64, f64, f64)>::static_variant_type()
    }
}

impl FromVariant for Selection {
    fn from_variant(variant: &glib::Variant) -> Option<Self> {
        let (start_x, start_y, end_x, end_y) = variant.get::<(f64, f64, f64, f64)>()?;

        Some(Self {
            start_x: start_x as f32,
            start_y: start_y as f32,
            end_x: end_x as f32,
            end_y: end_y as f32,
        })
    }
}

impl ToVariant for Selection {
    fn to_variant(&self) -> glib::Variant {
        (
            self.start_x as f64,
            self.start_y as f64,
            self.end_x as f64,
            self.end_y as f64,
        )
            .to_variant()
    }
}

impl From<Selection> for glib::Variant {
    fn from(selection: Selection) -> glib::Variant {
        selection.to_variant()
    }
}

/// Gives `selection` the aspect ratio `ratio`, keeping its start and staying
/// inside of `bounds`. `cursor` tells which sides are being dragged.
fn constrain(selection: Selection, ratio: f32, bounds: &Rect, cursor: CursorType) -> Selection {
    let Selection {
        start_x,
        start_y,
        end_x,
        end_y,
    } = selection;
    let available = |start: f32, end: f32, min: f32, length: f32| {
        if end >= start {
            min + length - start
        } else {
            start - min
        }
    };
    let available_width = available(start_x, end_x, bounds.x(), bounds.width());
    let available_height = available(start_y, end_y, bounds.y(), bounds.height());

    let width = (end_x - start_x).abs();
    let height = (end_y - start_y).abs();
    let width = match cursor {
        CursorType::NorthResize | CursorType::SouthResize => height * ratio,
        CursorType::EastResize | CursorType::WestResize => width,
        _ => width.max(height * ratio),
    }
    .min(available_width)
    .min(available_height * ratio)
    .max(0.0);

    let toward = |start: f32, end: f32, length: f32| {
        if end >= start {
            start + length
        } else {
            start - length
        }
    };
    Selection {
        start_x,
        start_y,
        end_x: toward(start_x, end_x, width),
        end_y: toward(start_y, end_y, width / ratio),
    }
}

mod imp {
    use super::*;

    #[derive(Debug, Default, glib::Properties, gtk::CompositeTemplate)]
    #[template(resource = "/io/github/hex_0x0/Snapgif/ui/view_port.ui")]
    #[properties(wrapper_type = super::ViewPort)]
    pub struct ViewPort {
        #[property(get, set = Self::set_paintable, explicit_notify, nullable)]
        pub(super) paintable: RefCell<Option<gdk::Paintable>>,
        #[property(get, set = Self::set_selection, explicit_notify, nullable)]
        pub(super) selection: Cell<Option<Selection>>,
        #[property(get, nullable)]
        pub(super) paintable_rect: Cell<Option<Rect>>,

        pub(super) is_selection_disabled: Cell<bool>,
        pub(super) upscales: Cell<bool>,
        pub(super) aspect_ratio: Cell<Option<f32>>,
        pub(super) label_size: Cell<Option<(i32, i32)>>,

        pub(super) selection_handles: Cell<Option<[Rect; 4]>>, // [top-left, top-right, bottom-right, bottom-left]

        pub(super) drag_start: Cell<Option<Point>>,
        pub(super) drag_cursor: Cell<CursorType>,

        pub(super) pointer_position: Cell<Option<Point>>,

        pub(super) handler_ids: RefCell<Vec<glib::SignalHandlerId>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ViewPort {
        const NAME: &'static str = "SnapgifViewPort";
        type Type = super::ViewPort;
        type ParentType = gtk::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.bind_template();
            klass.bind_template_instance_callbacks();
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    #[glib::derived_properties]
    impl ObjectImpl for ViewPort {}

    impl WidgetImpl for ViewPort {
        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }

        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            if for_size == 0 {
                return (0, 0, -1, -1);
            }

            let Some(paintable) = self.obj().paintable() else {
                return (0, 0, -1, -1);
            };

            if orientation == gtk::Orientation::Horizontal {
                let (natural_width, _) = paintable.compute_concrete_size(
                    0.0,
                    if for_size < 0 { 0.0 } else { for_size as f64 },
                    SIZE,
                    SIZE,
                );
                (0, natural_width.ceil() as i32, -1, -1)
            } else {
                let (_, natural_height) = paintable.compute_concrete_size(
                    if for_size < 0 { 0.0 } else { for_size as f64 },
                    0.0,
                    SIZE,
                    SIZE,
                );
                (0, natural_height.ceil() as i32, -1, -1)
            }
        }

        fn size_allocate(&self, width: i32, height: i32, _baseline: i32) {
            let obj = self.obj();

            let Some(paintable) = obj.paintable() else {
                self.paintable_rect.set(None);
                obj.notify_paintable_rect();
                return;
            };

            let width = width as f64;
            let height = height as f64;
            let ratio = width / height;

            let paintable_width = paintable.intrinsic_width() as f64;
            let paintable_height = paintable.intrinsic_height() as f64;
            let paintable_ratio = paintable.intrinsic_aspect_ratio();

            let (rel_paintable_width, rel_paintable_height) =
                if !self.upscales.get()
                    && width >= paintable_width
                    && height >= paintable_height
                {
                    (paintable_width, paintable_height)
                } else if paintable_ratio > ratio {
                    (width, width / paintable_ratio)
                } else {
                    (height * paintable_ratio, height)
                };

            let new_paintable_rect = Rect::new(
                ((width - rel_paintable_width) / 2.0).floor() as f32,
                ((height - rel_paintable_height) / 2.0).floor() as f32,
                rel_paintable_width.ceil() as f32,
                rel_paintable_height.ceil() as f32,
            );
            let prev_paintable_rect = self.paintable_rect.replace(Some(new_paintable_rect));
            obj.notify_paintable_rect();

            // Update selection if paintable rect changed.
            if let Some(prev_paintable_rect) = prev_paintable_rect
                && let Some(selection) = obj.selection()
            {
                let selection_rect = selection.rect();

                let scale_x = new_paintable_rect.width() / prev_paintable_rect.width();
                let scale_y = new_paintable_rect.height() / prev_paintable_rect.height();

                let rel_x = selection_rect.x() - prev_paintable_rect.x();
                let rel_y = selection_rect.y() - prev_paintable_rect.y();

                obj.set_selection(Some(Selection::from_rect(
                    new_paintable_rect.x() + rel_x * scale_x,
                    new_paintable_rect.y() + rel_y * scale_y,
                    selection_rect.width() * scale_x,
                    selection_rect.height() * scale_y,
                )));
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();

            if let Some(paintable_rect) = obj.paintable_rect() {
                snapshot.save();

                snapshot.translate(&Point::new(paintable_rect.x(), paintable_rect.y()));

                let paintable = obj.paintable().unwrap();
                paintable.snapshot(
                    snapshot,
                    paintable_rect.width() as f64,
                    paintable_rect.height() as f64,
                );

                snapshot.restore();
            }

            if let Some(selection) = obj.selection() {
                let selection_rect = selection.rect().round_extents();

                // Shades the area outside the selection.
                if let Some(paintable_rect) = obj.paintable_rect() {
                    snapshot.push_mask(gsk::MaskMode::InvertedAlpha);

                    snapshot.append_color(&gdk::RGBA::BLACK, &selection_rect);
                    snapshot.pop();

                    snapshot.append_color(&SHADE_COLOR, &paintable_rect);
                    snapshot.pop();
                }

                let path_builder = gsk::PathBuilder::new();
                path_builder.add_rect(&selection_rect);
                snapshot.append_stroke(
                    &path_builder.to_path(),
                    &gsk::Stroke::builder(SELECTION_LINE_WIDTH)
                        .dash(&[10.0, 6.0])
                        .build(),
                    &SELECTION_LINE_COLOR,
                );

                for handle in self.selection_handles.get().unwrap() {
                    let bounds = RoundedRect::from_rect(handle, SELECTION_HANDLE_RADIUS);
                    snapshot.append_outset_shadow(
                        &bounds,
                        &SELECTION_HANDLE_SHADOW_COLOR,
                        0.0,
                        1.0,
                        2.0,
                        3.0,
                    );

                    snapshot.push_rounded_clip(&bounds);
                    snapshot.append_color(&SELECTION_HANDLE_COLOR, &handle);
                    snapshot.pop();
                }

                self.snapshot_size_label(snapshot, &selection_rect, &selection.rect());
            }
        }
    }

    impl ViewPort {
        /// Draws the selection size in stream pixels below the selection, or
        /// inside it if there is no room below. `selection_rect` is where the
        /// selection is drawn, rounded from `exact_rect`.
        fn snapshot_size_label(
            &self,
            snapshot: &gtk::Snapshot,
            selection_rect: &Rect,
            exact_rect: &Rect,
        ) {
            let obj = self.obj();

            let (Some(paintable), Some(paintable_rect)) = (obj.paintable(), obj.paintable_rect())
            else {
                return;
            };
            if paintable_rect.width() <= 0.0 || paintable_rect.height() <= 0.0 {
                return;
            }

            let (full_width, full_height) = self
                .label_size
                .get()
                .unwrap_or_else(|| (paintable.intrinsic_width(), paintable.intrinsic_height()));
            let scale_x = full_width as f32 / paintable_rect.width();
            let scale_y = full_height as f32 / paintable_rect.height();
            let (width, height) = if self.label_size.get().is_some() {
                // Round the edges like the editor's crop, so both agree.
                let x = exact_rect.x() - paintable_rect.x();
                let y = exact_rect.y() - paintable_rect.y();
                (
                    ((x + exact_rect.width()) * scale_x).round() - (x * scale_x).round(),
                    ((y + exact_rect.height()) * scale_y).round() - (y * scale_y).round(),
                )
            } else {
                (
                    (exact_rect.width() * scale_x).round(),
                    (exact_rect.height() * scale_y).round(),
                )
            };
            let text = format!("{} × {}", width as i32, height as i32);

            let layout = obj.create_pango_layout(Some(&text));
            layout.set_alignment(pango::Alignment::Center);
            let (text_width, text_height) = layout.pixel_size();
            let label_width = text_width as f32 + SIZE_LABEL_PADDING * 2.0;
            let label_height = text_height as f32 + SIZE_LABEL_PADDING * 2.0;

            let x = (selection_rect.x() + (selection_rect.width() - label_width) / 2.0)
                .clamp(0.0, (obj.width() as f32 - label_width).max(0.0));
            let below_y = selection_rect.y() + selection_rect.height() + SIZE_LABEL_MARGIN;
            let y = if below_y + label_height <= obj.height() as f32 {
                below_y
            } else {
                (selection_rect.y() + selection_rect.height() - label_height - SIZE_LABEL_MARGIN)
                    .max(0.0)
            };

            let bounds = RoundedRect::from_rect(
                Rect::new(x, y, label_width, label_height),
                label_height / 2.0,
            );
            snapshot.push_rounded_clip(&bounds);
            snapshot.append_color(&SIZE_LABEL_BG_COLOR, bounds.bounds());
            snapshot.pop();

            snapshot.save();
            snapshot.translate(&Point::new(x + SIZE_LABEL_PADDING, y + SIZE_LABEL_PADDING));
            snapshot.append_layout(&layout, &SIZE_LABEL_COLOR);
            snapshot.restore();
        }

        fn set_paintable(&self, paintable: Option<gdk::Paintable>) {
            let obj = self.obj();

            if paintable == obj.paintable() {
                return;
            }

            let size = |paintable: Option<&gdk::Paintable>| {
                paintable.map(|p| (p.intrinsic_width(), p.intrinsic_height()))
            };
            let is_same_size = size(paintable.as_ref()) == size(self.paintable.borrow().as_ref());

            let mut handler_ids = self.handler_ids.borrow_mut();

            if let Some(previous_paintable) = self.paintable.replace(paintable.clone()) {
                for handler_id in handler_ids.drain(..) {
                    previous_paintable.disconnect(handler_id);
                }
            }

            if let Some(paintable) = paintable {
                handler_ids.push(paintable.connect_invalidate_contents(clone!(
                    #[weak]
                    obj,
                    move |_| {
                        obj.queue_draw();
                    }
                )));
                handler_ids.push(paintable.connect_invalidate_size(clone!(
                    #[weak]
                    obj,
                    move |_| {
                        obj.queue_resize();
                    }
                )));
            }

            if is_same_size {
                // Keep the layout and selection, e.g. between video frames.
                obj.queue_draw();
            } else {
                self.paintable_rect.set(None);
                obj.notify_paintable_rect();
                obj.queue_resize();
            }
            obj.notify_paintable();
        }

        fn set_selection(&self, selection: Option<Selection>) {
            let obj = self.obj();

            if selection == obj.selection() {
                return;
            }

            self.selection.set(selection);
            obj.update_selection_handles();
            obj.queue_draw();
            obj.notify_selection();
        }
    }
}

glib::wrapper! {
     pub struct ViewPort(ObjectSubclass<imp::ViewPort>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl ViewPort {
    pub fn new() -> Self {
        glib::Object::new()
    }

    /// Whether the user can select an area. Enabled by default.
    pub fn set_selection_enabled(&self, is_enabled: bool) {
        self.imp().is_selection_disabled.set(!is_enabled);
        self.set_cursor(CursorType::Default);
    }

    /// Keeps selections at this width divided by height, including the current
    /// one.
    pub fn set_aspect_ratio(&self, aspect_ratio: Option<f32>) {
        self.imp().aspect_ratio.set(aspect_ratio);
        if let Some(selection) = self.selection() {
            let rect = selection.rect();
            self.set_selection(Some(self.constrained(
                Selection::from_rect(rect.x(), rect.y(), rect.width(), rect.height()),
                CursorType::EastResize,
            )));
        }
    }

    fn constrained(&self, selection: Selection, cursor: CursorType) -> Selection {
        let (Some(ratio), Some(bounds), Some(paintable)) = (
            self.imp().aspect_ratio.get(),
            self.paintable_rect(),
            self.paintable(),
        ) else {
            return selection;
        };
        // The picture is shown in whole pixels, which slightly distorts it.
        // The ratio has to be exact in pixels of the picture.
        let scale_x = bounds.width() / paintable.intrinsic_width().max(1) as f32;
        let scale_y = bounds.height() / paintable.intrinsic_height().max(1) as f32;
        constrain(selection, ratio * scale_x / scale_y, &bounds, cursor)
    }

    /// Whether to fill the available space with small pictures.
    pub fn set_upscales(&self, upscales: bool) {
        self.imp().upscales.set(upscales);
        self.queue_resize();
    }

    /// The size the picture stands for in the selection size label, if it isn't
    /// its own size.
    pub fn set_label_size(&self, size: Option<(i32, i32)>) {
        self.imp().label_size.set(size);
        self.queue_draw();
    }

    fn set_cursor(&self, cursor_type: CursorType) {
        if self
            .cursor()
            .and_then(|cursor| cursor.name())
            .is_some_and(|name| name == cursor_type.as_str())
        {
            return;
        }

        self.set_cursor_from_name(Some(cursor_type.as_str()));
    }

    fn compute_cursor_type(&self, position: Point) -> CursorType {
        let imp = self.imp();

        if self.paintable().is_none() || imp.is_selection_disabled.get() {
            return CursorType::Default;
        };

        let Some(selection) = self.selection() else {
            return CursorType::Crosshair;
        };

        let [
            top_left_handle,
            top_right_handle,
            bottom_right_handle,
            bottom_left_handle,
        ] = imp.selection_handles.get().unwrap();

        if top_left_handle.contains_point(&position) {
            CursorType::NorthWestResize
        } else if top_right_handle.contains_point(&position) {
            CursorType::NorthEastResize
        } else if bottom_right_handle.contains_point(&position) {
            CursorType::SouthEastResize
        } else if bottom_left_handle.contains_point(&position) {
            CursorType::SouthWestResize
        } else if selection.rect().contains_point(&position) {
            CursorType::Move
        } else if top_left_handle
            .union(&top_right_handle)
            .contains_point(&position)
        {
            CursorType::NorthResize
        } else if top_right_handle
            .union(&bottom_right_handle)
            .contains_point(&position)
        {
            CursorType::EastResize
        } else if bottom_right_handle
            .union(&bottom_left_handle)
            .contains_point(&position)
        {
            CursorType::SouthResize
        } else if bottom_left_handle
            .union(&top_left_handle)
            .contains_point(&position)
        {
            CursorType::WestResize
        } else {
            CursorType::Crosshair
        }
    }

    fn update_selection_handles(&self) {
        let imp = self.imp();

        let Some(selection) = self.selection() else {
            imp.selection_handles.set(None);
            return;
        };

        let selection_handle_diameter = SELECTION_HANDLE_RADIUS * 2.0;
        let top_left = Rect::new(
            selection.left_x() - SELECTION_HANDLE_RADIUS,
            selection.top_y() - SELECTION_HANDLE_RADIUS,
            selection_handle_diameter,
            selection_handle_diameter,
        );
        let top_right = Rect::new(
            selection.right_x() - SELECTION_HANDLE_RADIUS,
            selection.top_y() - SELECTION_HANDLE_RADIUS,
            selection_handle_diameter,
            selection_handle_diameter,
        );
        let bottom_right = Rect::new(
            selection.right_x() - SELECTION_HANDLE_RADIUS,
            selection.bottom_y() - SELECTION_HANDLE_RADIUS,
            selection_handle_diameter,
            selection_handle_diameter,
        );
        let bottom_left = Rect::new(
            selection.left_x() - SELECTION_HANDLE_RADIUS,
            selection.bottom_y() - SELECTION_HANDLE_RADIUS,
            selection_handle_diameter,
            selection_handle_diameter,
        );

        imp.selection_handles.set(Some([
            top_left.round_extents(),
            top_right.round_extents(),
            bottom_right.round_extents(),
            bottom_left.round_extents(),
        ]));
    }
}

#[gtk::template_callbacks]
impl ViewPort {
    #[template_callback]
    fn enter(&self, x: f64, y: f64) {
        let imp = self.imp();

        imp.pointer_position
            .set(Some(Point::new(x as f32, y as f32)));
    }

    #[template_callback]
    fn motion(&self, x: f64, y: f64) {
        let imp = self.imp();

        imp.pointer_position
            .set(Some(Point::new(x as f32, y as f32)));

        if imp.drag_start.get().is_none() {
            let cursor_type = self.compute_cursor_type(Point::new(x as f32, y as f32));
            self.set_cursor(cursor_type);
        }
    }

    #[template_callback]
    fn leave(&self) {
        let imp = self.imp();

        imp.pointer_position.set(None);

        self.set_cursor(CursorType::Default);
    }

    #[template_callback]
    fn drag_begin(&self, x: f64, y: f64) {
        if self.imp().is_selection_disabled.get() {
            return;
        }

        tracing::trace!("Drag begin at ({}, {})", x, y);

        let Some(paintable_rect) = self.paintable_rect() else {
            return;
        };

        let imp = self.imp();
        let cursor_type = self.compute_cursor_type(Point::new(x as f32, y as f32));

        if cursor_type == CursorType::Crosshair {
            imp.drag_cursor.set(CursorType::Crosshair);
            self.set_cursor(CursorType::Crosshair);

            let x = (x as f32).clamp(
                paintable_rect.x(),
                paintable_rect.x() + paintable_rect.width(),
            );
            let y = (y as f32).clamp(
                paintable_rect.y(),
                paintable_rect.y() + paintable_rect.height(),
            );
            self.set_selection(Some(Selection {
                start_x: x,
                start_y: y,
                end_x: x,
                end_y: y,
            }));
        } else {
            imp.drag_cursor.set(cursor_type);
            imp.drag_start.set(Some(Point::new(x as f32, y as f32)));

            let selection = self.selection().unwrap();
            let mut new_selection = selection;

            if cursor_type == CursorType::Move {
                new_selection.start_x = selection.left_x();
                new_selection.start_y = selection.top_y();
                new_selection.end_x = selection.right_x();
                new_selection.end_y = selection.bottom_y();
            }
            if matches!(
                cursor_type,
                CursorType::NorthWestResize | CursorType::WestResize | CursorType::SouthWestResize
            ) {
                new_selection.start_x = selection.right_x();
                new_selection.end_x = selection.left_x();
            }
            if matches!(
                cursor_type,
                CursorType::NorthEastResize | CursorType::EastResize | CursorType::SouthEastResize
            ) {
                new_selection.start_x = selection.left_x();
                new_selection.end_x = selection.right_x();
            }
            if matches!(
                cursor_type,
                CursorType::NorthWestResize | CursorType::NorthResize | CursorType::NorthEastResize
            ) {
                new_selection.start_y = selection.bottom_y();
                new_selection.end_y = selection.top_y();
            }
            if matches!(
                cursor_type,
                CursorType::SouthWestResize | CursorType::SouthResize | CursorType::SouthEastResize
            ) {
                new_selection.start_y = selection.top_y();
                new_selection.end_y = selection.bottom_y();
            }

            self.set_selection(Some(new_selection));
        }
    }

    #[template_callback]
    fn drag_update(&self, _dx: f64, _dy: f64) {
        if self.imp().is_selection_disabled.get() {
            return;
        }

        let Some(paintable_rect) = self.paintable_rect() else {
            return;
        };

        let imp = self.imp();

        let pointer_position = imp.pointer_position.get().unwrap();

        let drag_cursor = imp.drag_cursor.get();

        if drag_cursor == CursorType::Crosshair {
            let Selection {
                start_x, start_y, ..
            } = self.selection().unwrap();
            let selection = Selection {
                start_x,
                start_y,
                end_x: pointer_position.x().clamp(
                    paintable_rect.x(),
                    paintable_rect.width() + paintable_rect.x(),
                ),
                end_y: pointer_position.y().clamp(
                    paintable_rect.y(),
                    paintable_rect.height() + paintable_rect.y(),
                ),
            };
            self.set_selection(Some(self.constrained(selection, drag_cursor)));
        } else {
            let drag_start = imp.drag_start.get().unwrap();
            let mut dx = pointer_position.x() - drag_start.x();
            let mut dy = pointer_position.y() - drag_start.y();

            if drag_cursor == CursorType::Move {
                let Selection {
                    start_x,
                    start_y,
                    end_x,
                    end_y,
                } = self.selection().unwrap();
                let mut new_start_x = start_x + dx;
                let mut new_start_y = start_y + dy;
                let mut new_end_x = end_x + dx;
                let mut new_end_y = end_y + dy;

                let mut overshoot_x = 0.0;
                let mut overshoot_y = 0.0;

                let selection_rect = self.selection().unwrap().rect();

                // Keep the size intact if we bumped to the paintable rect.
                if new_start_x < paintable_rect.x() {
                    overshoot_x = paintable_rect.x() - new_start_x;
                    new_start_x = paintable_rect.x();
                    new_end_x = new_start_x + selection_rect.width();
                } else if new_end_x > paintable_rect.width() + paintable_rect.x() {
                    overshoot_x = paintable_rect.width() + paintable_rect.x() - new_end_x;
                    new_end_x = paintable_rect.width() + paintable_rect.x();
                    new_start_x = new_end_x - selection_rect.width();
                }
                if new_start_y < paintable_rect.y() {
                    overshoot_y = paintable_rect.y() - new_start_y;
                    new_start_y = paintable_rect.y();
                    new_end_y = new_start_y + selection_rect.height();
                } else if new_end_y > paintable_rect.height() + paintable_rect.y() {
                    overshoot_y = paintable_rect.height() + paintable_rect.y() - new_end_y;
                    new_end_y = paintable_rect.height() + paintable_rect.y();
                    new_start_y = new_end_y - selection_rect.height();
                }

                dx += overshoot_x;
                dy += overshoot_y;

                self.set_selection(Some(Selection {
                    start_x: new_start_x,
                    start_y: new_start_y,
                    end_x: new_end_x,
                    end_y: new_end_y,
                }));
            } else {
                if matches!(drag_cursor, CursorType::WestResize | CursorType::EastResize) {
                    dy = 0.0;
                }
                if matches!(
                    drag_cursor,
                    CursorType::NorthResize | CursorType::SouthResize
                ) {
                    dx = 0.0;
                }

                let mut new_selection = self.selection().unwrap();

                if imp.aspect_ratio.get().is_some() {
                    // The size doesn't follow the pointer exactly then, so go
                    // by where the pointer is instead of how far it moved.
                    if dx != 0.0 {
                        new_selection.end_x = pointer_position.x() - dx;
                    }
                    if dy != 0.0 {
                        new_selection.end_y = pointer_position.y() - dy;
                    }
                }

                new_selection.end_x += dx;
                if new_selection.end_x >= paintable_rect.width() + paintable_rect.x() {
                    dx -= new_selection.end_x - (paintable_rect.width() + paintable_rect.x());
                    new_selection.end_x = paintable_rect.width() + paintable_rect.x();
                } else if new_selection.end_x < paintable_rect.x() {
                    dx -= new_selection.end_x - paintable_rect.x();
                    new_selection.end_x = paintable_rect.x();
                }

                new_selection.end_y += dy;
                if new_selection.end_y >= paintable_rect.height() + paintable_rect.y() {
                    dy -= new_selection.end_y - (paintable_rect.height() + paintable_rect.y());
                    new_selection.end_y = paintable_rect.height() + paintable_rect.y();
                } else if new_selection.end_y < paintable_rect.y() {
                    dy -= new_selection.end_y - paintable_rect.y();
                    new_selection.end_y = paintable_rect.y();
                }

                let selection = self.constrained(new_selection, drag_cursor);
                self.set_selection(Some(selection));

                // If we drag the handle past a selection side, update which
                // handles are which.
                if selection.end_x > selection.start_x {
                    if drag_cursor == CursorType::NorthWestResize {
                        imp.drag_cursor.set(CursorType::NorthEastResize);
                    } else if drag_cursor == CursorType::SouthWestResize {
                        imp.drag_cursor.set(CursorType::SouthEastResize);
                    } else if drag_cursor == CursorType::WestResize {
                        imp.drag_cursor.set(CursorType::EastResize);
                    }
                } else if drag_cursor == CursorType::NorthEastResize {
                    imp.drag_cursor.set(CursorType::NorthWestResize);
                } else if drag_cursor == CursorType::SouthEastResize {
                    imp.drag_cursor.set(CursorType::SouthWestResize);
                } else if drag_cursor == CursorType::EastResize {
                    imp.drag_cursor.set(CursorType::WestResize);
                }

                if selection.end_y > selection.start_y {
                    if drag_cursor == CursorType::NorthWestResize {
                        imp.drag_cursor.set(CursorType::SouthWestResize);
                    } else if drag_cursor == CursorType::NorthEastResize {
                        imp.drag_cursor.set(CursorType::SouthEastResize);
                    } else if drag_cursor == CursorType::NorthResize {
                        imp.drag_cursor.set(CursorType::SouthResize);
                    }
                } else if drag_cursor == CursorType::SouthWestResize {
                    imp.drag_cursor.set(CursorType::NorthWestResize);
                } else if drag_cursor == CursorType::SouthEastResize {
                    imp.drag_cursor.set(CursorType::NorthEastResize);
                } else if drag_cursor == CursorType::SouthResize {
                    imp.drag_cursor.set(CursorType::NorthResize);
                }

                self.set_cursor(imp.drag_cursor.get());
            }

            imp.drag_start
                .set(Some(Point::new(drag_start.x() + dx, drag_start.y() + dy)));
        }
    }

    #[template_callback]
    fn drag_end(&self, dx: f64, dy: f64) {
        if self.imp().is_selection_disabled.get() {
            return;
        }

        tracing::trace!("Drag end offset ({}, {})", dx, dy);

        let Some(paintable_rect) = self.paintable_rect() else {
            return;
        };

        let imp = self.imp();
        imp.drag_start.set(None);

        // The user clicked without dragging. Make up a larger selection
        // to reduce confusion.
        if let Some(mut selection) = self.selection()
            && imp.drag_cursor.get() == CursorType::Crosshair
            && selection.end_x == selection.start_x
            && selection.end_y == selection.start_y
        {
            let offset = DEFAULT_SELECTION_SIZE / 2.0;
            selection.start_x -= offset;
            selection.start_y -= offset;
            selection.end_x += offset;
            selection.end_y += offset;

            let selection_rect = selection.rect();

            // Keep the coordinates inside the paintable rect.
            if selection.start_x < paintable_rect.x() {
                selection.start_x = paintable_rect.x();
                selection.end_x = selection.start_x + selection_rect.width();
            } else if selection.end_x > paintable_rect.width() + paintable_rect.x() {
                selection.end_x = paintable_rect.width() + paintable_rect.x();
                selection.start_x = selection.end_x - selection_rect.width();
            }
            if selection.start_y < paintable_rect.y() {
                selection.start_y = paintable_rect.y();
                selection.end_y = selection.start_y + selection_rect.height();
            } else if selection.end_y > paintable_rect.height() + paintable_rect.y() {
                selection.end_y = paintable_rect.height() + paintable_rect.y();
                selection.start_y = selection.end_y - selection_rect.height();
            }

            self.set_selection(Some(self.constrained(selection, CursorType::EastResize)));
        }

        if let Some(pointer_position) = imp.pointer_position.get() {
            let cursor_type = self.compute_cursor_type(pointer_position);
            self.set_cursor(cursor_type);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_variant() {
        let original = Selection::from_rect(1.0, 2.0, 3.0, 4.0);
        let converted = original.to_variant().get::<Selection>().unwrap();
        assert_eq!(original, converted);
    }

    #[test]
    fn constrains_ratio() {
        let bounds = Rect::new(10.0, 10.0, 200.0, 100.0);
        let run = |start: (f32, f32), end: (f32, f32), ratio, cursor| {
            let selection = Selection {
                start_x: start.0,
                start_y: start.1,
                end_x: end.0,
                end_y: end.1,
            };
            let rect = constrain(selection, ratio, &bounds, cursor).rect();
            (rect.x(), rect.y(), rect.width(), rect.height())
        };
        let corner = CursorType::SouthEastResize;
        // The longer side wins.
        assert_eq!(
            run((20.0, 20.0), (60.0, 30.0), 2.0, corner),
            (20.0, 20.0, 40.0, 20.0)
        );
        // Dragging to the top left keeps the bottom right corner.
        assert_eq!(
            run((60.0, 60.0), (40.0, 55.0), 1.0, corner),
            (40.0, 40.0, 20.0, 20.0)
        );
        // Stays inside.
        assert_eq!(
            run((10.0, 10.0), (210.0, 20.0), 1.0, corner),
            (10.0, 10.0, 100.0, 100.0)
        );
        // Dragging the bottom changes the width.
        assert_eq!(
            run((20.0, 20.0), (100.0, 40.0), 1.0, CursorType::SouthResize),
            (20.0, 20.0, 20.0, 20.0)
        );
    }
}
