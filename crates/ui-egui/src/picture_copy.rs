//! Copy as Picture: puts the selected cells on the system clipboard as an image, so they can be
//! pasted into a mail, a chat or an image editor that takes no table.
//!
//! The picture is what the grid shows: `edit.copyAsPicture` hides the selection outline for a
//! couple of frames, takes a screenshot of the window and crops it to the selected range, grown
//! just enough to keep borders on the range's outside edges whole (they are stroked centered on
//! the edge, so a bare range crop would halve them). Only
//! cells on screen can be copied this way; a selection that runs off screen, crosses a frozen
//! pane that is scrolled, or sits in Page Layout view is refused with a message saying so, never
//! copied in part.
//!
//! The host writes the image through [`crate::Services::copy_image`]; with no such service (the
//! headless CLI and MCP server) the command reports that it isn't available.

use egui::{Rect, ViewportId};
use gridcraft_engine::core::RangeRef;
use serde_json::{Value as Json, json};

use crate::SheetApp;
use crate::capture::CaptureSlot;

/// Frames painted with the selection hidden before the screenshot is taken, so the context menu
/// that started the command and the selection outline are both gone from the picture.
const SETTLE_FRAMES: u32 = 2;
/// A capture that hasn't finished by then is abandoned and reported.
const TIMEOUT_MS: f64 = 3_000.0;

pub(crate) const NOT_ON_SCREEN: &str =
    "Only cells on screen can be copied as a picture. Scroll or zoom out so the whole selection shows, then try again.";
const COPIED: &str = "Copied as a picture.";

/// A Copy as Picture in progress.
pub(crate) struct PictureCopy {
    doc: u64,
    sheet: usize,
    range: RangeRef,
    started: f64,
    frames: u32,
    /// Set once the screenshot is requested: the crop rectangle and the window rectangle, both in
    /// points, as laid out in the frame the screenshot was taken of.
    issued: Option<Issued>,
}

struct Issued {
    slot: CaptureSlot,
    crop: Rect,
    screen: Rect,
}

/// `edit.copyAsPicture`: checks the selection can be copied and starts the capture. The picture
/// reaches the clipboard a few frames later; the toast says when it did, or why it didn't.
pub(crate) fn start(app: &mut SheetApp) -> Result<Json, String> {
    if app.services.copy_image.is_none() {
        return Err("Copy as Picture isn't available here.".into());
    }
    if app.editor.is_some() || app.text_box_editor.is_some() {
        return Err("Finish editing the cell before copying it as a picture.".into());
    }
    if app.picture_copy.is_some() {
        return Err("A picture is already being copied.".into());
    }
    let (doc, sheet, range) = selected_range(app)?;
    // Refuse now what the capture would refuse, so the reply says why.
    crop_rect(app, sheet, range)?;
    app.picture_copy = Some(PictureCopy { doc, sheet, range, started: crate::now_ms(), frames: 0, issued: None });
    app.grid.context_menu = None;
    // An old toast over the grid would end up in the picture.
    app.toast = None;
    Ok(json!({"range": range.a1(), "pending": true}))
}

/// The selection to copy: one area, whole rows or columns trimmed to the used range as Copy does.
fn selected_range(app: &SheetApp) -> Result<(u64, usize, RangeRef), String> {
    let d = app.session.active().ok_or("Open a workbook first.")?;
    if d.selection.ranges.len() > 1 {
        return Err("This action won't work on multiple selections.".into());
    }
    let sheet = d.wb.active_sheet();
    let sh = d.wb.active().ok_or("Open a workbook first.")?;
    let mut range = d.selection.current();
    if range.is_full_cols() || range.is_full_rows() {
        let used = sh.used_range().unwrap_or(RangeRef::cell(range.start));
        range = range.intersection(&used.union(&RangeRef::cell(range.start))).unwrap_or(range);
    }
    Ok((d.uid, sheet, range))
}

/// Where `range` is on screen, in points, from the grid's last frame; an error when any of it
/// isn't showing.
fn crop_rect(app: &SheetApp, sheet: usize, range: RangeRef) -> Result<Rect, String> {
    let geo = app.grid.geo.as_ref().ok_or(NOT_ON_SCREEN)?;
    if geo.paper.is_some() {
        return Err("Switch to Normal view to copy cells as a picture.".into());
    }
    let d = app.session.active().ok_or("Open a workbook first.")?;
    let sh = d.wb.sheet(sheet).ok_or("Open a workbook first.")?;
    // A range across a freeze line skips the rows or columns scrolled under the frozen ones.
    let crosses_rows = range.start.row < geo.fr && range.end.row >= geo.fr && geo.scroll.y > 0.0;
    let crosses_cols = range.start.col < geo.fc && range.end.col >= geo.fc && geo.scroll.x > 0.0;
    if crosses_rows || crosses_cols {
        return Err(NOT_ON_SCREEN.into());
    }
    let logical = geo.range_rect(sh, range);
    let rect = geo.mirror_rect(logical);
    let cells = geo.mirror_rect(geo.cells);
    // Half a point of slack: edges land on fractional positions at some zoom levels.
    if rect.width() < 1.0 || rect.height() < 1.0 || !cells.expand(0.5).contains_rect(rect) {
        return Err(NOT_ON_SCREEN.into());
    }
    // Borders on the selection's outside edges are stroked centered on them, so the crop grows by
    // their overhang (clipped to the grid) instead of cutting every outline's outer half away.
    let o = crate::grid::outer_border_overhang(&d.wb, sheet, sh, range);
    let grown = Rect::from_min_max(logical.min - egui::vec2(o.left, o.top), logical.max + egui::vec2(o.right, o.bottom));
    Ok(geo.mirror_rect(grown).intersect(cells))
}

/// True while the grid should paint without the selection, active-row highlight and copy marquee.
pub(crate) fn hides_selection(app: &SheetApp) -> bool {
    app.picture_copy.is_some()
}

/// Called at the end of the root window's UI pass: once the grid has been painted without the
/// selection for [`SETTLE_FRAMES`] frames, requests the screenshot.
pub(crate) fn issue(app: &mut SheetApp, ctx: &egui::Context) {
    let Some(pending) = app.picture_copy.as_mut() else { return };
    if pending.issued.is_some() {
        ctx.request_repaint();
        return;
    }
    pending.frames += 1;
    if pending.frames <= SETTLE_FRAMES {
        ctx.request_repaint();
        return;
    }
    let (doc, sheet, range) = (pending.doc, pending.sheet, pending.range);
    if app.session.active().map(|d| (d.uid, d.wb.active_sheet())) != Some((doc, sheet)) {
        finish(app, Err("The sheet changed before the picture was copied.".into()));
        return;
    }
    // The layout may have moved since the command ran (a scroll, a resize): crop what is there now.
    let crop = match crop_rect(app, sheet, range) {
        Ok(crop) => crop,
        Err(e) => {
            finish(app, Err(e));
            return;
        }
    };
    let screen = ctx.content_rect();
    let ppp = ctx.pixels_per_point();
    // The whole window comes back; bound the retained image by its size, with room for rounding.
    let bytes = ((screen.width() * ppp).ceil() as usize + 2).saturating_mul((screen.height() * ppp).ceil() as usize + 2).saturating_mul(4);
    let (slot, callback) = CaptureSlot::new(ctx, ViewportId::ROOT, bytes);
    ctx.send_viewport_cmd_to(ViewportId::ROOT, egui::ViewportCommand::Screenshot(callback));
    if let Some(pending) = app.picture_copy.as_mut() {
        pending.issued = Some(Issued { slot, crop, screen });
    }
    ctx.request_repaint();
}

/// Called from `logic`: takes a finished screenshot, crops it and hands it to the host clipboard.
pub(crate) fn drain(app: &mut SheetApp) {
    let Some(pending) = app.picture_copy.as_ref() else { return };
    if crate::now_ms() - pending.started > TIMEOUT_MS {
        finish(app, Err("The picture couldn't be copied: the window didn't respond in time.".into()));
        return;
    }
    let Some(issued) = &pending.issued else { return };
    let Some(result) = issued.slot.take() else { return };
    let outcome = result.map_err(|e| format!("The picture couldn't be copied: {e}")).and_then(|shot| {
        let picture = crop(&shot, issued.crop, issued.screen)?;
        let png = encode(&picture)?;
        let copy = app.services.copy_image.as_mut().ok_or("Copy as Picture isn't available here.")?;
        copy(&picture, &png).map_err(|e| format!("The picture couldn't be put on the clipboard: {e}"))
    });
    finish(app, outcome);
}

fn finish(app: &mut SheetApp, outcome: Result<(), String>) {
    if let Some(PictureCopy { issued: Some(issued), .. }) = app.picture_copy.take() {
        issued.slot.cancel();
    }
    let text = match outcome {
        Ok(()) => COPIED.to_string(),
        Err(e) => e,
    };
    app.toast = Some((text, crate::now_ms()));
}

/// The part of `shot` (the whole window) under `crop`. `screen` is the window in points; the
/// screenshot's pixel size gives the scale, so a DPI change between layout and capture still
/// crops the right cells.
pub(crate) fn crop(shot: &egui::ColorImage, crop: Rect, screen: Rect) -> Result<image::RgbaImage, String> {
    let [w, h] = shot.size;
    if w == 0 || h == 0 || screen.width() <= 0.0 || screen.height() <= 0.0 {
        return Err("The picture couldn't be copied: the window was empty.".into());
    }
    let sx = w as f32 / screen.width();
    let sy = h as f32 / screen.height();
    let x0 = (((crop.left() - screen.left()) * sx).round().max(0.0) as usize).min(w);
    let y0 = (((crop.top() - screen.top()) * sy).round().max(0.0) as usize).min(h);
    let x1 = (((crop.right() - screen.left()) * sx).round().max(0.0) as usize).min(w);
    let y1 = (((crop.bottom() - screen.top()) * sy).round().max(0.0) as usize).min(h);
    if x1 <= x0 || y1 <= y0 {
        return Err(NOT_ON_SCREEN.into());
    }
    let (cw, ch) = (x1 - x0, y1 - y0);
    let mut out = image::RgbaImage::new(u32::try_from(cw).map_err(|e| e.to_string())?, u32::try_from(ch).map_err(|e| e.to_string())?);
    for (y, row) in out.rows_mut().enumerate() {
        let src = &shot.pixels[(y0 + y) * w + x0..(y0 + y) * w + x1];
        for (dst, px) in row.zip(src) {
            // Screenshots are opaque; drop any alpha so the picture pastes the same everywhere.
            let [r, g, b, _] = px.to_srgba_unmultiplied();
            *dst = image::Rgba([r, g, b, 255]);
        }
    }
    Ok(out)
}

fn encode(picture: &image::RgbaImage) -> Result<Vec<u8>, String> {
    let mut png = Vec::new();
    picture.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).map_err(|e| format!("The picture couldn't be copied: {e}"))?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::crop;
    use egui::{Color32, ColorImage, Rect, pos2};

    /// A 2× window of 10×10 points, white with a red 3×2-point block at (4, 5).
    fn window() -> ColorImage {
        let mut img = ColorImage::filled([20, 20], Color32::WHITE);
        for y in 10..14 {
            for x in 8..14 {
                img.pixels[y * 20 + x] = Color32::RED;
            }
        }
        img
    }

    #[test]
    fn crop_scales_points_to_pixels() {
        let screen = Rect::from_min_max(pos2(0.0, 0.0), pos2(10.0, 10.0));
        let out = crop(&window(), Rect::from_min_max(pos2(4.0, 5.0), pos2(7.0, 7.0)), screen).expect("crop");
        // The crop covers exactly the red block: nothing white from around it.
        assert_eq!(out.dimensions(), (6, 4));
        assert!(out.pixels().all(|p| p.0 == [255, 0, 0, 255]));
    }

    #[test]
    fn crop_outside_the_window_is_refused() {
        let screen = Rect::from_min_max(pos2(0.0, 0.0), pos2(10.0, 10.0));
        assert!(crop(&window(), Rect::from_min_max(pos2(12.0, 12.0), pos2(15.0, 15.0)), screen).is_err());
    }

    #[test]
    fn crop_past_the_edge_is_clamped() {
        let screen = Rect::from_min_max(pos2(0.0, 0.0), pos2(10.0, 10.0));
        let out = crop(&window(), Rect::from_min_max(pos2(8.0, 8.0), pos2(12.0, 12.0)), screen).expect("crop");
        assert!(out.width() <= 4 && out.height() <= 4);
    }
}
