//! Passive status readouts that give a layer its context: Neovim's mode and
//! file, the debugger's state, the database connection.
use cairo::Context;
use serde::Deserialize;

use crate::store::{key, Store};
use crate::theme::{self, color, size, Align, Rgb};
use crate::widgets::{IndicatorBackend, Region};

/// The nvim bridge's extras: diagnostics, git, debugger frame, test counts.
fn extras(store: &Store) -> serde_json::Value {
    serde_json::from_str(store.text(key::NVIM_EXTRAS_JSON).unwrap_or("")).unwrap_or_default()
}

fn count(v: &serde_json::Value, path: &str) -> u64 {
    v.pointer(path).and_then(serde_json::Value::as_u64).unwrap_or(0)
}

/// Draw coloured text runs from `x`; returns the x after the last run.
fn runs(c: &Context, r: &Region, mut x: f64, parts: &[(String, Rgb)]) -> f64 {
    for (text, tint) in parts {
        let w = theme::text_width(c, text);
        theme::draw_text(c, r, x, w, text, *tint, Align::Left);
        x += w;
    }
    x
}

fn dirty(store: &Store, keys: &[&str]) -> bool {
    keys.iter().any(|k| store.is_dirty(k).unwrap_or(false))
}

/// A rounded pill with dark text, sized to `text`, left edge at `x`.
/// Returns its width.
fn pill(c: &Context, r: &Region, x: f64, text: &str, fill: Rgb) -> f64 {
    c.save().unwrap();
    c.set_font_size(size::CAPTION + 2.0);
    let w = theme::text_width(c, text) + 24.0;
    let h = 32.0;
    let y = r.y_shift + (r.height as f64 - h) / 2.0;
    // A tinted, not saturated, capsule: the mode is readable without
    // outshouting the file name beside it.
    theme::set(c, theme::mix(color::WELL, fill, 0.22));
    theme::rounded_rect(c, x, y, w, h, h / 2.0);
    c.fill().unwrap();
    theme::draw_text(c, r, x + 12.0, w, text, theme::mix(fill, color::TEXT, 0.6), Align::Left);
    c.restore().unwrap();
    w
}

/// Neovim's mode as a coloured pill, then the current file (name bright,
/// directory dim). `show_mode: false` shows only the file.
pub(crate) struct NvimStatus {
    show_mode: bool,
}

impl NvimStatus {
    pub(crate) fn new() -> NvimStatus {
        NvimStatus { show_mode: true }
    }
}

fn mode_presentation(mode: &str) -> (&'static str, Rgb) {
    match mode.chars().next().unwrap_or('n') {
        'i' => ("INSERT", color::GREEN),
        'v' | 'V' | '\u{16}' => ("VISUAL", color::PURPLE),
        'R' => ("REPLACE", color::RED),
        'c' => ("COMMAND", color::AMBER),
        't' => ("TERMINAL", color::TEXT_DIM),
        _ => ("NORMAL", color::ACCENT),
    }
}

impl IndicatorBackend for NvimStatus {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let mut x = r.left + 4.0;
        if self.show_mode {
            let (label, fill) = mode_presentation(store.text(key::NVIM_MODE).unwrap_or("n"));
            x += pill(c, r, x, label, fill) + 14.0;
        }
        let file = store.text(key::NVIM_FILE).unwrap_or("");
        let mut right = r.left + r.width - 4.0;
        if file.is_empty() {
            c.set_font_size(size::SMALL);
            theme::draw_text(c, r, x, right - x, "No file", color::TEXT_FAINT, Align::Left);
            return;
        }
        let (dir, name) = match file.rfind('/') {
            Some(i) => (&file[..=i], &file[i + 1..]),
            None => ("", file),
        };
        c.save().unwrap();
        let name = theme::fit(c, name, right - x, size::LABEL - 2.0);
        let name_w = theme::text_width(c, &name);
        theme::draw_text(c, r, x, name_w, &name, color::TEXT, Align::Left);
        let after_name = x + name_w + 14.0;
        // Git branch and change counts, right-aligned; they outrank the
        // directory, which only fills what's left.
        let ex = extras(store);
        if let Some(branch) = ex.pointer("/git/branch").and_then(serde_json::Value::as_str) {
            c.set_font_size(size::SMALL);
            let (a, m, d) = (count(&ex, "/git/added"), count(&ex, "/git/changed"), count(&ex, "/git/removed"));
            let mut counts = Vec::new();
            if a > 0 {
                counts.push((format!("  +{a}"), color::GREEN));
            }
            if m > 0 {
                counts.push((format!("  ~{m}"), color::AMBER));
            }
            if d > 0 {
                counts.push((format!("  −{d}"), color::RED));
            }
            let width = |parts: &[(String, Rgb)]| -> f64 {
                parts.iter().map(|(t, _)| theme::text_width(c, t)).sum()
            };
            let mut parts = vec![(branch.to_string(), color::TEXT_2)];
            parts.extend(counts.iter().cloned());
            // Drop the branch name before the counts when space is short.
            if width(&parts) > right - after_name {
                parts = counts.clone();
                if let Some(first) = parts.first_mut() {
                    first.0 = first.0.trim_start().to_string();
                }
            }
            let w = width(&parts);
            if !parts.is_empty() && w <= right - after_name {
                runs(c, r, right - w, &parts);
                right -= w + 18.0;
            }
        }
        if !dir.is_empty() && right - after_name > 40.0 {
            c.set_font_size(size::SMALL);
            let dir = theme::ellipsize(c, &format!("·  {}", dir.trim_end_matches('/')), right - after_name);
            theme::draw_text(c, r, after_name, right - after_name, &dir, color::TEXT_DIM, Align::Left);
        }
        c.restore().unwrap();
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        dirty(store, &[key::NVIM_MODE, key::NVIM_FILE, key::NVIM_EXTRAS_JSON])
    }
}

/// The debug session: a state dot and label, then the adapter.
pub(crate) struct DapStatus;

impl IndicatorBackend for DapStatus {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let (label, tone) = match store.text(key::NVIM_DAP_STATE).unwrap_or("") {
            "running" => ("Running", color::GREEN),
            "stopped" | "paused" => ("Paused", color::AMBER),
            "" => ("Debugger", color::TEXT_FAINT),
            _ => ("Debugging", color::ACCENT),
        };
        // Where it stopped beats which adapter it is.
        let ex = extras(store);
        let frame = ex.pointer("/frame/file").and_then(serde_json::Value::as_str).map(|file| {
            match ex.pointer("/frame/line").and_then(serde_json::Value::as_u64) {
                Some(line) => format!("{}:{line}", file.rsplit('/').next().unwrap_or(file)),
                None => file.rsplit('/').next().unwrap_or(file).to_string(),
            }
        });
        let adapter = frame
            .clone()
            .unwrap_or_else(|| store.text(key::NVIM_DAP_ADAPTER).unwrap_or("").to_string());
        let adapter = adapter.as_str();
        let x = r.left + 4.0;
        let cy = r.y_shift + r.height as f64 / 2.0;
        theme::toggle_dot(c, x + 6.0, cy, true, tone);
        c.save().unwrap();
        c.set_font_size(size::LABEL - 2.0);
        let label_x = x + 22.0;
        let label_w = theme::text_width(c, label);
        theme::draw_text(c, r, label_x, label_w, label, color::TEXT, Align::Left);
        if !adapter.is_empty() {
            let ax = label_x + label_w + 12.0;
            if frame.is_some() {
                theme::use_mono(c);
                // Monospace runs wide: a point smaller keeps "file:line" whole.
                c.set_font_size(size::CAPTION + 2.0);
            } else {
                c.set_font_size(size::SMALL);
            }
            let room = r.left + r.width - ax;
            // Never cut the line number: shorten the file name instead.
            let adapter = match adapter.rsplit_once(':') {
                Some((file, line)) if frame.is_some() && theme::text_width(c, adapter) > room => {
                    let suffix = format!(":{line}");
                    let file_room = room - theme::text_width(c, &suffix);
                    format!("{}{suffix}", crate::widgets::t3code::middle_ellipsize(c, file, file_room))
                }
                _ => theme::ellipsize(c, adapter, room),
            };
            let tint = if frame.is_some() { color::TEXT_2 } else { color::TEXT_DIM };
            theme::draw_text(c, r, ax, 0.0, &adapter, tint, Align::Left);
        }
        c.restore().unwrap();
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        dirty(store, &[key::NVIM_DAP_STATE, key::NVIM_DAP_ADAPTER, key::NVIM_EXTRAS_JSON])
    }
}

/// Test results for the test layer: "41 passed · 2 failed", or running.
pub(crate) struct TestStatus;

impl IndicatorBackend for TestStatus {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let ex = extras(store);
        let x = r.left + 4.0;
        let cy = r.y_shift + r.height as f64 / 2.0;
        c.save().unwrap();
        c.set_font_size(size::LABEL - 2.0);
        if ex.get("tests").is_none_or(|t| t.is_null()) {
            theme::draw_text(c, r, x, 0.0, "No results yet", color::TEXT_DIM, Align::Left);
            c.restore().unwrap();
            return;
        }
        let (passed, failed, skipped, running) = (
            count(&ex, "/tests/passed"),
            count(&ex, "/tests/failed"),
            count(&ex, "/tests/skipped"),
            count(&ex, "/tests/running"),
        );
        let (tone, head) = if running > 0 {
            (color::ACCENT, format!("Running {running}"))
        } else if failed > 0 {
            (color::RED, format!("{failed} failed"))
        } else {
            (color::GREEN, format!("{passed} passed"))
        };
        theme::toggle_dot(c, x + 6.0, cy, true, tone);
        let mut parts = vec![(head, color::TEXT)];
        // Failures first (even while running), then passes, then skips.
        if running > 0 && failed > 0 {
            parts.push((format!(" · {failed} failed"), color::RED_TEXT));
        }
        if running > 0 || failed > 0 {
            parts.push((format!(" · {passed} passed"), color::TEXT_2));
        }
        if skipped > 0 {
            parts.push((format!(" · {skipped} skipped"), color::TEXT_DIM));
        }
        let tail_w = |c: &Context, parts: &[(String, Rgb)]| -> f64 {
            parts.iter().map(|p| theme::text_width(c, &p.0)).sum()
        };
        let compact = |parts: &mut Vec<(String, Rgb)>| {
            for part in parts[1..].iter_mut() {
                part.0 = part.0
                    .replace(" failed", " fail")
                    .replace(" passed", " ok")
                    .replace(" skipped", " skip")
                    .replace(" · ", " ·\u{2009}");
            }
        };
        // Words, then compact forms, then a smaller tail, then a smaller
        // head: every count stays before any is dropped.
        let end = r.left + r.width - 4.0;
        let mut head_size = size::LABEL - 2.0;
        let mut tail_size = size::SMALL;
        let fits = |c: &Context, parts: &[(String, Rgb)], head: f64, tail: f64| {
            c.set_font_size(head);
            let hw = theme::text_width(c, &parts[0].0);
            c.set_font_size(tail);
            x + 22.0 + hw + tail_w(c, &parts[1..]) <= end
        };
        if !fits(c, &parts, head_size, tail_size) {
            compact(&mut parts);
            for (h, t) in [(size::LABEL - 2.0, size::SMALL), (size::LABEL - 2.0, size::CAPTION + 1.0), (size::SMALL + 1.0, size::CAPTION)] {
                (head_size, tail_size) = (h, t);
                if fits(c, &parts, h, t) {
                    break;
                }
            }
        }
        if !fits(c, &parts, head_size, tail_size) {
            // Still too much for one line (a big suite mid-run): the state on
            // top, every count below it, compact. Nothing is dropped.
            let big = |n: u64| if n >= 1000 { format!("{:.1}k", n as f64 / 1000.0) } else { n.to_string() };
            let mut counts: Vec<(String, Rgb)> = Vec::new();
            if failed > 0 {
                counts.push((format!("{} fail", big(failed)), color::RED_TEXT));
            }
            counts.push((format!("{} ok", big(passed)), color::TEXT_2));
            if skipped > 0 {
                counts.push((format!("{} skip", big(skipped)), color::TEXT_DIM));
            }
            let top = Region { left: r.left, width: r.width, height: 30, y_shift: r.y_shift + 2.0 };
            let bottom = Region { left: r.left, width: r.width, height: 28, y_shift: r.y_shift + 29.0 };
            c.set_font_size(size::SMALL);
            theme::draw_text(c, &top, x + 22.0, 0.0, &parts[0].0, parts[0].1, Align::Left);
            // Failures a step larger than the other counts, when they fit.
            let width_at = |c: &Context, fs: f64, rest: f64| -> f64 {
                counts.iter().enumerate().map(|(i, (t, _))| {
                    c.set_font_size(if i == 0 && failed > 0 { fs } else { rest });
                    theme::text_width(c, &if i == 0 { t.clone() } else { format!(" · {t}") })
                }).sum()
            };
            let big_fail = if failed > 0 { size::SMALL - 1.0 } else { size::CAPTION + 1.0 };
            // Largest that fits: failures a step above the rest.
            let (fail_size, rest_size) = [(big_fail, size::CAPTION + 1.0), (big_fail, size::CAPTION), (size::CAPTION, size::CAPTION)]
                .into_iter()
                .find(|(f, r)| x + 22.0 + width_at(c, *f, *r) <= end)
                .unwrap_or((size::CAPTION, size::CAPTION));
            let mut cx = x + 22.0;
            for (i, (text, tint)) in counts.iter().enumerate() {
                c.set_font_size(if i == 0 && failed > 0 { fail_size } else { rest_size });
                let text = if i == 0 { text.clone() } else { format!(" · {text}") };
                let w = theme::text_width(c, &text);
                theme::draw_text(c, &bottom, cx, w, &text, *tint, Align::Left);
                cx += w;
            }
            c.restore().unwrap();
            return;
        }
        c.set_font_size(head_size);
        let head_w = theme::text_width(c, &parts[0].0);
        theme::draw_text(c, r, x + 22.0, head_w, &parts[0].0, parts[0].1, Align::Left);
        let mut tail_x = x + 22.0 + head_w;
        c.set_font_size(tail_size);
        for part in &parts[1..] {
            let w = theme::text_width(c, &part.0);
            if tail_x + w > r.left + r.width - 4.0 {
                break;
            }
            tail_x = runs(c, r, tail_x, std::slice::from_ref(part));
        }
        c.restore().unwrap();
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        dirty(store, &[key::NVIM_EXTRAS_JSON])
    }
}

/// Diagnostics in the current buffer: "2 errors  5 warnings"; tap jumps to
/// the next one.
pub(crate) struct DiagnosticsButton;

impl crate::widgets::ButtonBackend for DiagnosticsButton {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let ex = extras(store);
        let (e, w) = (count(&ex, "/diagnostics/errors"), count(&ex, "/diagnostics/warnings"));
        c.save().unwrap();
        let cy = r.y_shift + r.height as f64 / 2.0;
        if e + w == 0 {
            c.set_font_size(size::SMALL + 1.0);
            let text = "No problems";
            let tw = theme::text_width(c, text);
            let x = r.left + ((r.width - tw) / 2.0).max(theme::PAD).round();
            theme::draw_text(c, r, x, tw, text, color::TEXT_2, Align::Left);
            c.restore().unwrap();
            return;
        }
        // Glyph + count pairs, like an editor's status line: ● 2   ▲ 5.
        c.set_font_size(size::LABEL);
        const GLYPH: f64 = 22.0;
        const GAP: f64 = 8.0;
        const BETWEEN: f64 = 26.0;
        let shown = |n: u64| if n > 99 { "99+".to_string() } else { n.to_string() };
        let items: Vec<(u64, Rgb, bool)> = [(e, color::RED, true), (w, color::AMBER, false)]
            .into_iter()
            .filter(|(n, _, _)| *n > 0)
            .collect();
        let widths: Vec<f64> = items
            .iter()
            .map(|(n, _, _)| GLYPH + GAP + theme::text_width(c, &shown(*n)))
            .collect();
        let total = widths.iter().sum::<f64>() + BETWEEN * (items.len() as f64 - 1.0);
        // Tapping jumps to the next problem: a "go to next" arrow (down, as
        // in the editor's ]d), not a disclosure chevron.
        let chev = 26.0;
        let cx = r.left + r.width - theme::PAD - 8.0;
        c.save().unwrap();
        theme::set(c, color::TEXT_2);
        c.set_line_width(2.5);
        c.set_line_cap(cairo::LineCap::Round);
        c.set_line_join(cairo::LineJoin::Round);
        c.move_to(cx, cy - 9.0);
        c.line_to(cx, cy + 8.0);
        c.move_to(cx - 6.0, cy + 2.0);
        c.line_to(cx, cy + 8.0);
        c.line_to(cx + 6.0, cy + 2.0);
        c.stroke().unwrap();
        c.restore().unwrap();
        let mut x = r.left + ((r.width - chev - total) / 2.0).max(theme::PAD).round();
        for ((n, tint, error), w) in items.iter().zip(&widths) {
            let gx = x + GLYPH / 2.0;
            c.set_source_rgb(tint.0, tint.1, tint.2);
            if *error {
                c.arc(gx, cy, GLYPH / 2.0, 0.0, std::f64::consts::TAU);
            } else {
                let h = GLYPH * 0.9;
                c.move_to(gx, cy - h / 2.0 - 1.0);
                c.line_to(gx + GLYPH / 2.0, cy + h / 2.0);
                c.line_to(gx - GLYPH / 2.0, cy + h / 2.0);
                c.close_path();
            }
            c.fill().unwrap();
            // The mark inside the glyph: a dark "!" bar and dot.
            c.set_source_rgb(0.0, 0.0, 0.0);
            let top = if *error { cy - 5.5 } else { cy - 3.0 };
            c.rectangle(gx - 1.25, top, 2.5, if *error { 7.0 } else { 6.0 });
            c.fill().unwrap();
            c.arc(gx, cy + if *error { 4.5 } else { 5.5 }, 1.4, 0.0, std::f64::consts::TAU);
            c.fill().unwrap();
            let label = shown(*n);
            theme::draw_text(c, r, x + GLYPH + GAP, 0.0, &label, color::TEXT, Align::Left);
            x += w + BETWEEN;
        }
        c.restore().unwrap();
    }

    fn on_press(&mut self, store: &Store) -> Option<crate::action::Action> {
        let ex = extras(store);
        (count(&ex, "/diagnostics/errors") + count(&ex, "/diagnostics/warnings") > 0)
            .then(|| crate::action::Action::NvimBridge("diagnostic.next".to_string()))
    }

    fn on_release(&mut self, _store: &Store) -> Option<crate::action::Action> {
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        dirty(store, &[key::NVIM_EXTRAS_JSON])
    }
}

#[derive(Deserialize)]
struct DbConnection {
    name: String,
    #[serde(default)]
    key_name: String,
    is_connected: bool,
}

/// The connected database, or "Not connected".
pub(crate) struct DbStatus;

impl IndicatorBackend for DbStatus {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let json = store.text(key::NVIM_DBUI_CONNECTIONS_JSON).unwrap_or("[]");
        let connections: Vec<DbConnection> = serde_json::from_str(json).unwrap_or_default();
        let connected: Vec<&str> = connections
            .iter()
            .filter(|db| db.is_connected)
            .map(|db| db.name.as_str())
            .collect();
        let x = r.left + 4.0;
        let cy = r.y_shift + r.height as f64 / 2.0;
        c.save().unwrap();
        // Where a query from this buffer would actually run: the buffer's
        // own connection, when the editor reports one.
        let ex = extras(store);
        let bound = ex
            .pointer("/db/key")
            .and_then(serde_json::Value::as_str)
            .filter(|k| !k.is_empty())
            .map(|k| {
                connections
                    .iter()
                    .find(|db| db.key_name == k)
                    .map(|db| db.name.clone())
                    .unwrap_or_else(|| k.to_string())
            });
        let reported = ex.pointer("/db").is_some_and(|d| !d.is_null());
        let (label, tone, tint) = match (bound, connected.as_slice()) {
            (Some(name), _) => {
                let tone = db_env_color(&name);
                (name, tone, color::TEXT)
            }
            // Several open and this buffer bound to none: say so, rather
            // than imply the first one is where a query goes.
            (None, [_, _, ..]) if reported => {
                ("Buffer not bound".to_string(), color::AMBER, color::TEXT_2)
            }
            (None, []) => ("Not connected".to_string(), color::TEXT_FAINT, color::TEXT_DIM),
            (None, [one]) => (one.to_string(), db_env_color(one), color::TEXT),
            (None, [first, rest @ ..]) => (
                format!("{first} +{}", rest.len()),
                db_env_color(first),
                color::TEXT,
            ),
        };
        theme::toggle_dot(c, x + 6.0, cy, !connected.is_empty(), tone);
        // Keep a database name's distinguishing end if it must be cut.
        c.set_font_size(size::LABEL - 2.0);
        let label = if theme::text_width(c, &label) <= r.width - 30.0 {
            label
        } else {
            c.set_font_size(size::SMALL);
            crate::widgets::dbui_connections::segment_middle_ellipsize(c, &label, r.width - 30.0)
        };
        theme::draw_text(c, r, x + 22.0, 0.0, &label, tint, Align::Left);
        c.restore().unwrap();
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        dirty(store, &[key::NVIM_DBUI_CONNECTIONS_JSON, key::NVIM_EXTRAS_JSON])
    }
}

/// Risk colour for a database by its name: production red, staging amber.
pub(crate) fn db_env_color(name: &str) -> Rgb {
    let name = name.to_ascii_lowercase();
    if name.contains("prod") {
        color::RED
    } else if name.contains("stag") || name.contains("preprod") || name.contains("uat") {
        color::AMBER
    } else {
        color::GREEN
    }
}

/// The home bar's clock: the time bright, the date dim beside it.
pub(crate) struct HomeClock;

impl IndicatorBackend for HomeClock {
    fn draw_content(&self, c: &Context, r: &Region, _store: &Store) {
        #[cfg(not(test))]
        let now = chrono::Local::now();
        #[cfg(test)]
        let now = {
            use chrono::TimeZone;
            chrono::Local.with_ymd_and_hms(2026, 12, 15, 9, 41, 0).unwrap()
        };
        let time = now.format("%H:%M").to_string();
        let date = now.format("%a %-e %b").to_string();
        c.save().unwrap();
        let x = r.left + theme::PAD;
        c.set_font_size(size::LABEL - 2.0);
        let tw = theme::text_width(c, &time);
        theme::draw_text(c, r, x, tw, &time, color::TEXT, Align::Left);
        c.set_font_size(size::SMALL);
        let room = r.width - theme::PAD * 2.0 - tw - 12.0;
        // The date goes whole or not at all.
        if theme::text_width(c, &date) <= room {
            theme::draw_text(c, r, x + tw + 12.0, room, &date, color::TEXT_DIM, Align::Left);
        }
        c.restore().unwrap();
    }
    fn needs_redraw(&self, _store: &Store) -> bool {
        false
    }
    fn is_clock(&self) -> bool {
        true
    }
}

/// The home bar's battery: a drawn cell (green while charging, red when
/// low) and the percentage, right-aligned. Empty on machines without one.
pub(crate) struct HomeBattery {
    device: Option<String>,
}

impl HomeBattery {
    pub(crate) fn new() -> HomeBattery {
        HomeBattery {
            device: crate::battery::find_battery_device(),
        }
    }

    fn state(&self) -> Option<(u32, crate::battery::BatteryState)> {
        #[cfg(test)]
        if self.device.is_none() {
            return Some((82, crate::battery::BatteryState::Charging));
        }
        self.device
            .as_deref()
            .map(crate::battery::get_battery_state)
    }
}

impl IndicatorBackend for HomeBattery {
    fn draw_content(&self, c: &Context, r: &Region, _store: &Store) {
        use crate::battery::BatteryState;
        let Some((pct, state)) = self.state() else {
            return;
        };
        let charging = state == BatteryState::Charging;
        // Colour only means something: green while charging, amber/red low.
        let (fill, text_color) = if charging {
            (color::GREEN, color::TEXT)
        } else if pct <= 10 || state == BatteryState::Low {
            (color::RED, color::RED)
        } else if pct <= 20 {
            (color::AMBER, color::AMBER)
        } else {
            (color::TEXT, color::TEXT)
        };
        c.save().unwrap();
        c.set_font_size(size::SMALL + 1.0);
        let text = format!("{pct}%");
        let tw = theme::text_width(c, &text);
        let (bw, bh) = (34.0, 17.0);
        let right = r.left + r.width - theme::PAD;
        let bx = (right - 4.0 - bw).round() + 0.5;
        let by = (r.y_shift + (r.height as f64 - bh) / 2.0).round() + 0.5;
        // Body outline, nub, then the charge fill inset by 2 px.
        theme::set(c, color::TEXT_DIM);
        c.set_line_width(1.5);
        theme::rounded_rect(c, bx, by, bw, bh, 4.0);
        c.stroke().unwrap();
        theme::rounded_rect(c, bx + bw + 1.5, by + 5.0, 2.5, bh - 10.0, 1.0);
        c.fill().unwrap();
        let fill_w = ((bw - 5.0) * pct.min(100) as f64 / 100.0).max(2.0);
        theme::set(c, fill);
        theme::rounded_rect(c, bx + 2.5, by + 2.5, fill_w, bh - 5.0, 2.0);
        c.fill().unwrap();
        if charging {
            // A bolt over the cell, outlined in black so it reads on the fill.
            let (cx, cy) = (bx + bw / 2.0, by + bh / 2.0);
            c.move_to(cx + 2.0, cy - 8.0);
            c.line_to(cx - 5.0, cy + 1.5);
            c.line_to(cx - 0.5, cy + 1.5);
            c.line_to(cx - 2.0, cy + 8.0);
            c.line_to(cx + 5.0, cy - 1.5);
            c.line_to(cx + 0.5, cy - 1.5);
            c.close_path();
            theme::set(c, color::TEXT);
            c.fill_preserve().unwrap();
            c.set_source_rgb(0.0, 0.0, 0.0);
            c.set_line_width(1.2);
            c.stroke().unwrap();
        }
        let tx = bx - 10.0 - tw;
        theme::draw_text(c, r, tx, tw, &text, text_color, Align::Left);
        c.restore().unwrap();
    }
    fn needs_redraw(&self, _store: &Store) -> bool {
        true
    }
}

/// The test layer's Stop: live only while tests run; otherwise a recessed,
/// dimmed key in the same place that ignores touches.
pub(crate) struct TestStopButton {
    live: crate::widgets::button::KeyButton,
    idle: crate::widgets::button::KeyButton,
    /// Pressed while tests were running: only then may the release stop them.
    pressed_live: bool,
}

impl TestStopButton {
    pub(crate) fn new(
        live: crate::widgets::button::KeyButton,
        idle: crate::widgets::button::KeyButton,
    ) -> TestStopButton {
        TestStopButton { live, idle, pressed_live: false }
    }

    fn running(store: &Store) -> bool {
        count(&extras(store), "/tests/running") > 0
    }
}

impl crate::widgets::ButtonBackend for TestStopButton {
    fn shows_pressed(&self, store: &Store) -> bool {
        Self::running(store)
    }

    fn chrome(&self, store: &Store) -> theme::Chrome {
        if Self::running(store) {
            self.live.chrome(store)
        } else {
            theme::Chrome::Filled(color::WELL)
        }
    }

    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        if Self::running(store) {
            self.live.draw_content(c, r, store)
        } else {
            self.idle.draw_content(c, r, store)
        }
    }

    fn on_press(&mut self, store: &Store) -> Option<crate::action::Action> {
        self.pressed_live = Self::running(store);
        if self.pressed_live {
            self.live.on_press(store)
        } else {
            None
        }
    }

    fn on_release(&mut self, store: &Store) -> Option<crate::action::Action> {
        // Acts only if it was a live Stop under the finger and still is.
        if std::mem::take(&mut self.pressed_live) && Self::running(store) {
            self.live.on_release(store)
        } else {
            None
        }
    }

    fn on_cancel(&mut self, store: &Store) -> Option<crate::action::Action> {
        if std::mem::take(&mut self.pressed_live) {
            self.live.on_cancel(store)
        } else {
            None
        }
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        dirty(store, &[key::NVIM_EXTRAS_JSON])
    }
}

/// A DB-layer key that depends on whether the current query buffer is bound
/// to a connection: Run query is a recessed, inert key while unbound (it
/// would have nowhere safe to run); Attach/Find buffer swaps its caption.
pub(crate) struct DbBoundKey {
    bound: crate::widgets::button::KeyButton,
    unbound: crate::widgets::button::KeyButton,
    /// Unbound: draw recessed and ignore touches.
    unbound_inert: bool,
    /// Which face took the touch-down.
    pressed_bound: Option<bool>,
}

impl DbBoundKey {
    pub(crate) fn new(
        bound: crate::widgets::button::KeyButton,
        unbound: crate::widgets::button::KeyButton,
        unbound_inert: bool,
    ) -> DbBoundKey {
        DbBoundKey { bound, unbound, unbound_inert, pressed_bound: None }
    }

    fn is_bound(store: &Store) -> bool {
        crate::widgets::button::KeyButton::bound_db(store).is_some()
    }

    fn face(&self, store: &Store) -> &crate::widgets::button::KeyButton {
        if Self::is_bound(store) { &self.bound } else { &self.unbound }
    }
}

impl crate::widgets::ButtonBackend for DbBoundKey {
    fn chrome(&self, store: &Store) -> theme::Chrome {
        if self.unbound_inert && !Self::is_bound(store) {
            theme::Chrome::Filled(color::WELL)
        } else {
            self.face(store).chrome(store)
        }
    }

    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        self.face(store).draw_content(c, r, store)
    }

    fn on_press(&mut self, store: &Store) -> Option<crate::action::Action> {
        let bound = Self::is_bound(store);
        if self.unbound_inert && !bound {
            self.pressed_bound = None;
            return None;
        }
        self.pressed_bound = Some(bound);
        if bound { self.bound.on_press(store) } else { self.unbound.on_press(store) }
    }

    fn on_release(&mut self, store: &Store) -> Option<crate::action::Action> {
        match self.pressed_bound.take() {
            Some(true) => self.bound.on_release(store),
            Some(false) => self.unbound.on_release(store),
            None => None,
        }
    }

    fn on_cancel(&mut self, store: &Store) -> Option<crate::action::Action> {
        match self.pressed_bound.take() {
            Some(true) => self.bound.on_cancel(store),
            Some(false) => self.unbound.on_cancel(store),
            None => None,
        }
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        dirty(store, &[key::NVIM_EXTRAS_JSON])
    }
}
