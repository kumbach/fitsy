//! Tooltips that the mouse pointer does not cover, however large it is. Use these
//! instead of those of egui, which leave room for a small pointer at most. As in Scopsy.

use eframe::egui::{self, Response, Ui};

pub trait Tip {
    fn tip(self, text: impl Into<egui::WidgetText>) -> Self;
    /// While the widget is disabled.
    fn disabled_tip(self, text: impl Into<egui::WidgetText>) -> Self;
}

impl Tip for Response {
    fn tip(self, text: impl Into<egui::WidgetText>) -> Self {
        with_room(self, |r| r.on_hover_text(text))
    }

    fn disabled_tip(self, text: impl Into<egui::WidgetText>) -> Self {
        with_room(self, |r| r.on_disabled_hover_text(text))
    }
}

/// egui puts the tooltip next to the rectangle of the widget: let that include the pointer.
fn with_room(mut r: Response, show: impl FnOnce(Response) -> Response) -> Response {
    let Some(at) = r.ctx.pointer_hover_pos().filter(|_| r.contains_pointer()) else {
        return show(r);
    };
    let own = r.rect;
    // Only downwards, or a tooltip above would move along.
    r.rect.max.y = own.bottom().max(at.y + pointer_size(&r.ctx).y);
    let mut r = show(r);
    r.rect = own;
    r
}

/// A label on one line. If it is cut off, the tooltip has all of it.
pub fn short_label(ui: &mut Ui, text: egui::RichText) -> Response {
    let full = text.text().to_string();
    let wrap = Some(egui::TextWrapMode::Truncate);
    let galley = egui::WidgetText::from(text).into_galley(ui, wrap, ui.available_width(), egui::TextStyle::Body);
    let (rect, r) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
    let elided = galley.elided;
    ui.painter().galley(rect.min, galley, ui.visuals().text_color());
    if elided { r.tip(full) } else { r }
}

/// How far the arrow reaches from its tip.
fn pointer_size(ctx: &egui::Context) -> egui::Vec2 {
    let size = if cfg!(test) { 64.0 } else { picture_size() };
    // The arrow fills only a part of its picture.
    egui::vec2(12.0, 20.0) * (size / 32.0) / ctx.zoom_factor()
}

/// As chosen in the settings of Windows: 32 is the smallest, 256 the largest.
#[cfg(windows)]
fn picture_size() -> f32 {
    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            key: isize,
            path: *const u16,
            name: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut u32,
            size: *mut u32,
        ) -> i32;
    }
    const CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
    const ONLY_DWORD: u32 = 0x10;
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (path, name) = (wide("Control Panel\\Cursors"), wide("CursorBaseSize"));
    let (mut value, mut size) = (0_u32, 4_u32);
    // SAFETY: the texts end with a zero, and `size` is that of `value`.
    let result = unsafe {
        let kind = std::ptr::null_mut();
        RegGetValueW(
            CURRENT_USER,
            path.as_ptr(),
            name.as_ptr(),
            ONLY_DWORD,
            kind,
            &mut value,
            &mut size,
        )
    };
    if result == 0 {
        value.clamp(32, 256) as f32
    } else {
        32.0
    }
}

#[cfg(not(windows))]
fn picture_size() -> f32 {
    32.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{pos2, vec2, Event, Pos2, RawInput, Rect};

    /// Where the tooltip is with the pointer at `at`, over something at `widget`.
    fn shown(widget: Rect, at: Pos2, disabled: bool) -> Option<Rect> {
        let ctx = egui::Context::default();
        let mut found = None;
        for i in 0..8 {
            let events = if i == 0 { vec![Event::PointerMoved(at)] } else { vec![] };
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
                time: Some(i as f64),
                events,
                ..Default::default()
            };
            let out = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    if disabled {
                        ui.disable();
                    }
                    let r = ui.allocate_rect(widget, egui::Sense::click());
                    let r = if disabled { r.disabled_tip("a tip") } else { r.tip("a tip") };
                    assert_eq!(r.rect, widget);
                });
            });
            found = out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == "a tip" => Some(t.visual_bounding_rect()),
                _ => None,
            });
        }
        found
    }

    #[test]
    fn the_pointer_never_covers_a_tooltip() {
        for y in [100.0, 540.0, 575.0] {
            let widget = Rect::from_min_size(pos2(100.0, y), vec2(80.0, 20.0));
            for at in [widget.min + vec2(1.0, 1.0), widget.center(), widget.max - vec2(1.0, 1.0)] {
                for disabled in [false, true] {
                    let tip = shown(widget, at, disabled).expect("a tooltip");
                    let pointer = Rect::from_min_size(at, vec2(24.0, 40.0)); // twice the usual size
                    assert!(!tip.intersects(pointer), "{disabled} {tip:?} {pointer:?}");
                    assert!((tip.center().y - at.y).abs() < 70.0, "{disabled} {tip:?} {at:?}");
                }
            }
        }
        let widget = Rect::from_min_size(pos2(100.0, 100.0), vec2(80.0, 20.0));
        assert_eq!(shown(widget, pos2(110.0, 130.0), false), None, "beside it");
        assert!((32.0..=256.0).contains(&picture_size()));
    }
}
