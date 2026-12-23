//! Text captions drawn over a GIF, and the dialog to edit one.

use std::{f32, ops::Range};

use adw::prelude::*;
use anyhow::{Context, Result};
use gettextrs::gettext;
use gtk::{
    gdk,
    graphene::{Point, Rect},
    gsk, pango,
};
use imgref::ImgVec;
use rgb::FromSlice;

use crate::gif_edit::Overlay;

/// Font size relative to the shorter side of the picture.
const FONT_SCALES: [f64; 3] = [0.07, 0.11, 0.16];
const COLORS: [gdk::RGBA; 4] = [
    gdk::RGBA::WHITE,
    gdk::RGBA::BLACK,
    gdk::RGBA::new(1.0, 0.85, 0.1, 1.0),
    gdk::RGBA::new(0.93, 0.2, 0.23, 1.0),
];
/// Outline width relative to the font size.
const OUTLINE_SCALE: f64 = 0.16;
/// Distance to the edges relative to the shorter side of the picture.
const MARGIN_SCALE: f64 = 0.04;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position {
    Top,
    Middle,
    Bottom,
}

const POSITIONS: [Position; 3] = [Position::Top, Position::Middle, Position::Bottom];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caption {
    pub text: String,
    pub position: Position,
    /// Index into `FONT_SCALES`.
    pub size: usize,
    /// Index into `COLORS`.
    pub color: usize,
    pub frames: Range<usize>,
}

impl Caption {
    pub fn new(n_frames: usize) -> Self {
        Self {
            text: String::new(),
            position: Position::Bottom,
            size: 1,
            color: 0,
            frames: 0..n_frames,
        }
    }
}

/// Draws the captions shown in `frame` over a picture of `width` × `height`.
/// `widget` provides the font settings.
pub fn draw(
    captions: &[Caption],
    frame: usize,
    widget: &impl IsA<gtk::Widget>,
    snapshot: &gtk::Snapshot,
    width: f64,
    height: f64,
) {
    let short_side = width.min(height);
    let margin = short_side * MARGIN_SCALE;

    let mut top_y = margin;
    let mut bottom_y = height - margin;
    let mut middle_y = None;
    for caption in captions.iter().filter(|c| c.frames.contains(&frame)) {
        let font_size = (short_side * FONT_SCALES[caption.size]).max(6.0);
        let mut font = pango::FontDescription::from_string("Sans Bold");
        font.set_absolute_size(font_size * pango::SCALE as f64);

        // The picture is in GIF pixels, so the display scale and the text
        // scale from the accessibility settings must not matter.
        let layout = widget.create_pango_layout(Some(&caption.text));
        layout.set_font_description(Some(&font));
        layout.set_alignment(pango::Alignment::Center);
        layout.set_wrap(pango::WrapMode::WordChar);
        layout.set_width(((width - margin * 2.0).max(1.0) * pango::SCALE as f64) as i32);
        let text_height = layout.pixel_size().1 as f64;

        // Captions at the same position are stacked.
        let y = match caption.position {
            Position::Top => {
                let y = top_y;
                top_y += text_height;
                y
            }
            Position::Middle => {
                let y = middle_y.unwrap_or((height - text_height) / 2.0);
                middle_y = Some(y + text_height);
                y
            }
            Position::Bottom => {
                bottom_y -= text_height;
                bottom_y
            }
        };

        let color = COLORS[caption.color];
        let outline_color = if color == gdk::RGBA::BLACK {
            gdk::RGBA::WHITE
        } else {
            gdk::RGBA::BLACK
        };
        snapshot.save();
        snapshot.translate(&Point::new(margin as f32, y as f32));
        let path = gsk::PathBuilder::new();
        path.add_layout(&layout);
        snapshot.append_stroke(
            &path.to_path(),
            &gsk::Stroke::builder((font_size * OUTLINE_SCALE) as f32)
                .line_join(gsk::LineJoin::Round)
                .build(),
            &outline_color,
        );
        snapshot.append_layout(&layout, &color);
        snapshot.restore();
    }
}

/// Renders the captions to pictures that can be used on another thread.
pub fn to_overlays(
    captions: &[Caption],
    widget: &impl IsA<gtk::Widget>,
    n_frames: usize,
    (width, height): (usize, usize),
) -> Result<Vec<Overlay>> {
    let sections = sections(captions, n_frames);
    if sections.is_empty() {
        return Ok(Vec::new());
    }

    let renderer = gsk::CairoRenderer::new();
    renderer
        .realize(None::<&gdk::Surface>)
        .context("Failed to set up text rendering")?;
    let mut overlays = Vec::new();
    for frames in sections {
        let snapshot = gtk::Snapshot::new();
        draw(
            captions,
            frames.start,
            widget,
            &snapshot,
            width as f64,
            height as f64,
        );
        let Some(node) = snapshot.to_node() else {
            continue;
        };
        let Some(bounds) = node
            .bounds()
            .round_extents()
            .intersection(&Rect::new(0.0, 0.0, width as f32, height as f32))
        else {
            continue;
        };

        let texture = renderer.render_texture(&node, Some(&bounds));
        let mut downloader = gdk::TextureDownloader::new(&texture);
        downloader.set_format(gdk::MemoryFormat::R8g8b8a8);
        let (bytes, stride) = downloader.download_bytes();
        overlays.push(Overlay {
            img: ImgVec::new_stride(
                bytes.as_rgba().to_vec(),
                texture.width() as usize,
                texture.height() as usize,
                stride / 4,
            ),
            x: bounds.x() as usize,
            y: bounds.y() as usize,
            frames,
        });
    }
    renderer.unrealize();
    Ok(overlays)
}

/// The sections of frames during which the same captions are shown, without
/// those that have none.
fn sections(captions: &[Caption], n_frames: usize) -> Vec<Range<usize>> {
    let mut bounds = captions
        .iter()
        .flat_map(|c| [c.frames.start, c.frames.end])
        .map(|index| index.min(n_frames))
        .collect::<Vec<_>>();
    bounds.sort_unstable();
    bounds.dedup();
    bounds
        .windows(2)
        .map(|pair| pair[0]..pair[1])
        .filter(|section| captions.iter().any(|c| c.frames.contains(&section.start)))
        .collect()
}

pub enum CaptionResponse {
    Apply(Caption),
    Remove,
    Cancel,
}

/// Lets the user edit `caption`, which `is_new` or already part of the GIF.
pub async fn edit(
    parent: &impl IsA<gtk::Widget>,
    caption: &Caption,
    n_frames: usize,
    is_new: bool,
) -> CaptionResponse {
    let combo_row = |title: String, items: &[String], selected: usize| {
        adw::ComboRow::builder()
            .title(title)
            .model(&gtk::StringList::new(
                &items.iter().map(String::as_str).collect::<Vec<_>>(),
            ))
            .selected(selected as u32)
            .build()
    };
    let text_row = adw::EntryRow::builder()
        .title(gettext("Text"))
        .text(&caption.text)
        .activates_default(true)
        .build();
    let position_row = combo_row(
        gettext("Position"),
        &[gettext("Top"), gettext("Middle"), gettext("Bottom")],
        POSITIONS
            .iter()
            .position(|p| *p == caption.position)
            .unwrap_or(0),
    );
    let size_row = combo_row(
        gettext("Size"),
        &[gettext("Small"), gettext("Medium"), gettext("Large")],
        caption.size,
    );
    let color_row = combo_row(
        gettext("Color"),
        &[
            gettext("White"),
            gettext("Black"),
            gettext("Yellow"),
            gettext("Red"),
        ],
        caption.color,
    );
    let first_row = adw::SpinRow::with_range(1.0, n_frames as f64, 1.0);
    first_row.set_title(&gettext("First Frame"));
    first_row.set_value(caption.frames.start as f64 + 1.0);
    let last_row = adw::SpinRow::with_range(1.0, n_frames as f64, 1.0);
    last_row.set_title(&gettext("Last Frame"));
    last_row.set_value(caption.frames.end as f64);

    let group = adw::PreferencesGroup::new();
    group.add(&text_row);
    group.add(&position_row);
    group.add(&size_row);
    group.add(&color_row);
    group.add(&first_row);
    group.add(&last_row);

    let dialog = adw::AlertDialog::builder()
        .heading(if is_new {
            gettext("Add Text")
        } else {
            gettext("Edit Text")
        })
        .extra_child(&group)
        .close_response("cancel")
        .default_response("apply")
        .focus_widget(&text_row)
        .build();
    dialog.add_response("cancel", &gettext("_Cancel"));
    if !is_new {
        dialog.add_response("remove", &gettext("_Remove"));
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
    }
    dialog.add_response(
        "apply",
        &if is_new {
            gettext("_Add")
        } else {
            gettext("_Apply")
        },
    );
    dialog.set_response_appearance("apply", adw::ResponseAppearance::Suggested);

    let has_text = |row: &adw::EntryRow| !row.text().trim().is_empty();
    dialog.set_response_enabled("apply", has_text(&text_row));
    text_row.connect_changed({
        let dialog = dialog.downgrade();
        move |row| {
            if let Some(dialog) = dialog.upgrade() {
                dialog.set_response_enabled("apply", has_text(row));
            }
        }
    });

    match dialog.choose_future(Some(parent)).await.as_str() {
        "apply" => {
            let first = first_row.value() as usize;
            let last = last_row.value() as usize;
            CaptionResponse::Apply(Caption {
                text: text_row.text().trim().to_string(),
                position: POSITIONS[position_row.selected() as usize],
                size: size_row.selected() as usize,
                color: color_row.selected() as usize,
                frames: first.min(last) - 1..first.max(last),
            })
        }
        "remove" => CaptionResponse::Remove,
        _ => CaptionResponse::Cancel,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_split_where_captions_change() {
        let caption = |frames| Caption {
            frames,
            ..Caption::new(10)
        };
        assert!(sections(&[], 10).is_empty());
        assert_eq!(sections(&[caption(0..10)], 10), [0..10]);
        assert_eq!(
            sections(&[caption(0..4), caption(2..6), caption(8..10)], 10),
            [0..2, 2..4, 4..6, 8..10]
        );
    }
}
