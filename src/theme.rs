//! The bar's shared visual language: one palette, one type scale, one key
//! shape, and text helpers that put every label on the same baseline.
//!
//! Widgets draw through these helpers instead of picking their own sizes and
//! colours, so the whole bar reads as one system.

use cairo::Context;

use crate::widgets::Region;

pub(crate) type Rgb = (f64, f64, f64);

pub(crate) const fn rgb(r: u8, g: u8, b: u8) -> Rgb {
    (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0)
}

/// Semantic colours (dark-mode system palette).
pub(crate) mod color {
    use super::{rgb, Rgb};
    /// Default key fill.
    pub(crate) const KEY: Rgb = rgb(0x33, 0x33, 0x36);
    /// A key while the finger is on it.
    pub(crate) const KEY_PRESSED: Rgb = rgb(0x73, 0x73, 0x79);
    /// A selected item (active tab, chosen connection).
    /// A toggle key that is on.
    pub(crate) const KEY_ON: Rgb = rgb(0x58, 0x58, 0x5d);
    /// Wells and tracks drawn inside or beside keys.
    pub(crate) const TRACK: Rgb = rgb(0x5c, 0x5c, 0x61);
    /// A recessed surface (the scrub overlay's track well).
    pub(crate) const WELL: Rgb = rgb(0x1c, 0x1c, 0x1e);
    pub(crate) const TEXT: Rgb = rgb(0xf5, 0xf5, 0xf7);
    /// Secondary text that must still read at a glance (inactive tabs).
    pub(crate) const TEXT_2: Rgb = rgb(0xc7, 0xc7, 0xcc);
    pub(crate) const TEXT_DIM: Rgb = rgb(0xa1, 0xa1, 0xa6);
    pub(crate) const TEXT_FAINT: Rgb = rgb(0x6e, 0x6e, 0x73);
    /// Primary / active / informational.
    pub(crate) const ACCENT: Rgb = rgb(0x0a, 0x84, 0xff);
    /// Go, success, allow.
    pub(crate) const GREEN: Rgb = rgb(0x30, 0xd1, 0x58);
    /// Destructive or stop only.
    pub(crate) const RED: Rgb = rgb(0xff, 0x45, 0x3a);
    /// Red for text on dark keys (higher contrast than RED).
    pub(crate) const RED_TEXT: Rgb = rgb(0xff, 0x8a, 0x80);
    /// Needs attention / elevated risk.
    pub(crate) const AMBER: Rgb = rgb(0xff, 0x9f, 0x0a);
    /// Planning modes.
    pub(crate) const PURPLE: Rgb = rgb(0xbf, 0x5a, 0xf2);
    pub(crate) const ACCENT_FILL: Rgb = rgb(0x0a, 0x52, 0xa8);
}

/// Type scale. Everything uses one of these.
pub(crate) mod size {
    /// Key labels.
    pub(crate) const LABEL: f64 = 28.0;
    /// Secondary text: values, metadata, captions beside icons.
    pub(crate) const SMALL: f64 = 23.0;
    /// Smallest legible text (gauge captions).
    pub(crate) const CAPTION: f64 = 20.0;
    /// Never shrink a label below this to make it fit; ellipsize instead.
    pub(crate) const MIN: f64 = 19.0;
}

pub(crate) const RADIUS: f64 = 8.0;
/// Inner horizontal padding for text inside a key.
pub(crate) const PAD: f64 = 12.0;

thread_local! {
    static MONO: Option<cairo::FontFace> = crate::config::load_font("JetBrains Mono:style=Medium")
        .inspect_err(|err| eprintln!("theme: no monospace font: {err:#}"))
        .ok();
}

/// Switch `c` to the monospace face, for code, commands and timecodes.
/// Restore with `c.restore()` (callers wrap in save/restore).
pub(crate) fn use_mono(c: &Context) {
    MONO.with(|face| {
        if let Some(face) = face {
            c.set_font_face(face);
        }
    });
}

pub(crate) fn set(c: &Context, color: Rgb) {
    c.set_source_rgb(color.0, color.1, color.2);
}

/// Mix `a` toward `b` by `t` (0 = a, 1 = b).
pub(crate) fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    (
        a.0 + (b.0 - a.0) * t,
        a.1 + (b.1 - a.1) * t,
        a.2 + (b.2 - a.2) * t,
    )
}

pub(crate) fn rounded_rect(c: &Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    c.new_sub_path();
    c.arc(x + w - r, y + r, r, -90f64.to_radians(), 0.0);
    c.arc(x + w - r, y + h - r, r, 0.0, 90f64.to_radians());
    c.arc(x + r, y + h - r, r, 90f64.to_radians(), 180f64.to_radians());
    c.arc(x + r, y + r, r, 180f64.to_radians(), 270f64.to_radians());
    c.close_path();
}

/// The key shape for a region: full cell width, nearly full bar height.
pub(crate) fn key_bounds(r: &Region) -> (f64, f64, f64, f64) {
    (r.left, r.y_shift + 1.0, r.width.ceil(), r.height as f64 - 2.0)
}

thread_local! {
    /// While drawing a segment of a segmented control: which sides are
    /// fused to a neighbour (drawn square, not rounded).
    static SEGMENT: std::cell::Cell<(bool, bool)> = const { std::cell::Cell::new((false, false)) };
}

/// Marks the key being drawn as a segment, until dropped.
pub(crate) struct Segment;

impl Segment {
    pub(crate) fn enter(joined: (bool, bool)) -> Segment {
        SEGMENT.with(|s| s.set(joined));
        Segment
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        SEGMENT.with(|s| s.set((false, false)));
    }
}

pub(crate) fn fill_key(c: &Context, r: &Region, fill: Rgb) {
    let (x, y, w, h) = key_bounds(r);
    set(c, fill);
    let (left_joined, right_joined) = SEGMENT.with(|s| s.get());
    let (lr, rr) = (
        if left_joined { 0.0 } else { RADIUS },
        if right_joined { 0.0 } else { RADIUS },
    );
    c.new_sub_path();
    c.arc(x + w - rr, y + rr, rr, -90f64.to_radians(), 0.0);
    c.arc(x + w - rr, y + h - rr, rr, 0.0, 90f64.to_radians());
    c.arc(x + lr, y + h - lr, lr, 90f64.to_radians(), 180f64.to_radians());
    c.arc(x + lr, y + lr, lr, 180f64.to_radians(), 270f64.to_radians());
    c.close_path();
    c.fill().unwrap();
    // Segments meet edge to edge; each draws its half of the inset hairline
    // divider (as the media transport does), inside its own region.
    set(c, (0.0, 0.0, 0.0));
    if left_joined {
        c.rectangle(x, y + 12.0, 1.0, h - 24.0);
    }
    if right_joined {
        c.rectangle(x + w - 1.0, y + 12.0, 1.0, h - 24.0);
    }
    c.fill().unwrap();
}

/// Baseline that vertically centres capital letters of the current font in a
/// band `[top, top + height)`. Centring on the font (not each string's ink)
/// keeps every label in a row on one baseline.
pub(crate) fn baseline(c: &Context, top: f64, height: f64) -> f64 {
    let cap = c.text_extents("H").map(|e| e.height()).unwrap_or(0.0);
    (top + height / 2.0 + cap / 2.0).round()
}

pub(crate) fn text_width(c: &Context, text: &str) -> f64 {
    c.text_extents(text).map(|e| e.x_advance()).unwrap_or(0.0)
}

/// Set the font size so `text` fits `max_w`: try `size`, shrink no further
/// than `size::MIN`, then ellipsize. Returns the text to draw.
pub(crate) fn fit(c: &Context, text: &str, max_w: f64, size: f64) -> String {
    c.set_font_size(size);
    let w = text_width(c, text);
    if w <= max_w {
        return text.to_string();
    }
    let shrunk = (size * max_w / w).floor().max(size::MIN).min(size);
    c.set_font_size(shrunk);
    ellipsize(c, text, max_w)
}

/// Like [`fit`] but never changes the size: only ellipsizes.
pub(crate) fn clamp(c: &Context, text: &str, max_w: f64, size: f64) -> String {
    c.set_font_size(size);
    ellipsize(c, text, max_w)
}

pub(crate) fn ellipsize(c: &Context, text: &str, max_w: f64) -> String {
    if text_width(c, text) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let tidy = |end: usize| {
        let cut: String = chars[..end].iter().collect();
        let cut = cut.trim_end_matches(|ch: char| {
            ch.is_whitespace() || matches!(ch, '.' | ',' | ':' | ';' | '-' | '—' | '–' | '·' | '(' | '/')
        });
        format!("{cut}…")
    };
    let mut best = None;
    for end in (1..chars.len()).rev() {
        let candidate = tidy(end);
        if text_width(c, &candidate) <= max_w {
            best = Some(end);
            break;
        }
    }
    let Some(end) = best else {
        return "…".to_string();
    };
    // Prefer ending on a word boundary if one is close.
    if let Some(space) = chars[..end].iter().rposition(|ch| ch.is_whitespace()) {
        if end - space <= 6 && space >= end / 2 {
            return tidy(space);
        }
    }
    tidy(end)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Align {
    Left,
    Center,
    Right,
}

/// Draw `text` (already fitted, font size already set) in `color` inside the
/// horizontal span `[x, x + w)` of region `r`, on the shared baseline.
pub(crate) fn draw_text(c: &Context, r: &Region, x: f64, w: f64, text: &str, color: Rgb, align: Align) {
    let tw = text_width(c, text);
    let left = match align {
        Align::Left => x,
        Align::Center => x + (w - tw) / 2.0,
        Align::Right => x + w - tw,
    };
    set(c, color);
    c.move_to(left.round(), baseline(c, r.y_shift, r.height as f64));
    c.show_text(text).unwrap();
}

/// A centred key label: fitted to the region with standard padding.
pub(crate) fn label(c: &Context, r: &Region, text: &str, color: Rgb, size: f64) {
    c.save().unwrap();
    let text = fit(c, text, r.width - PAD * 2.0, size);
    draw_text(c, r, r.left + PAD, r.width - PAD * 2.0, &text, color, Align::Center);
    c.restore().unwrap();
}

/// A small filled (on) or hollow (off) dot, the bar's toggle indicator.
pub(crate) fn toggle_dot(c: &Context, cx: f64, cy: f64, on: bool, color: Rgb) {
    let radius = 6.0;
    c.new_sub_path();
    c.arc(cx, cy, radius, 0.0, std::f64::consts::TAU);
    if on {
        set(c, color);
        c.fill().unwrap();
    } else {
        set(c, color::TEXT_DIM);
        c.set_line_width(2.0);
        c.stroke().unwrap();
    }
}

/// A key's chrome, chosen by its backend each draw.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Chrome {
    /// The standard key.
    Key,
    /// A toggle that is on: a clearly lighter key (state lives in the
    /// background, not in colour or glyphs).
    On,
    /// A key filled with a tint (primary or destructive action).
    Filled(Rgb),
    /// No key shape: readouts and plain icons.
    Plain,
}

/// Paint the chrome for a key; `pressed` brightens it under the finger.
pub(crate) fn chrome(c: &Context, r: &Region, chrome: Chrome, pressed: bool, outlines: bool) {
    let fill = match chrome {
        Chrome::Key if !outlines => None,
        Chrome::Key => Some(color::KEY),
        Chrome::On => Some(color::KEY_ON),
        Chrome::Filled(tint) => Some(tint),
        Chrome::Plain => None,
    };
    match (fill, pressed) {
        // Pressed is clearly brighter than selected (KEY_ON), never confused.
        (Some(fill), true) if fill == color::KEY => fill_key(c, r, color::KEY_PRESSED),
        (Some(fill), true) => fill_key(c, r, mix(fill, color::TEXT, 0.25)),
        (Some(fill), false) => fill_key(c, r, fill),
        (None, true) => fill_key(c, r, color::KEY_PRESSED),
        (None, false) => {}
    }
}
