//! T3 Code widgets. They read the `t3.*` Store keys published by
//! [`crate::t3code`] and return `Action::T3` commands, reading thread and
//! request ids from the Store at press time so a tap acts on what was drawn.
use cairo::Context;
use chrono::Utc;
use input_linux::Key;

use crate::action::{Action, Edge};
use crate::store::{key, Store};
use crate::t3code::{approval_kind_is_answerable, T3Command, T3Decision};
use crate::widgets::{ButtonBackend, IndicatorBackend, Region};

use crate::theme::{self, color, size, Align, Chrome, Rgb};

fn text(store: &Store, key: &str) -> String {
    store.text(key).unwrap_or("").to_string()
}

fn any_dirty(store: &Store, keys: &[&str]) -> bool {
    keys.iter().any(|k| store.is_dirty(k).unwrap_or(false))
}

fn connected(store: &Store) -> bool {
    store.bool(key::T3_CONNECTED).unwrap_or(false)
}

/// A check mark centred at (`cx`, `cy`), `size` px wide.
pub(crate) fn check_mark(c: &Context, cx: f64, cy: f64, size: f64, color: Rgb) {
    theme::set(c, color);
    c.set_line_width(3.0);
    c.set_line_cap(cairo::LineCap::Round);
    c.set_line_join(cairo::LineJoin::Round);
    c.move_to(cx - size * 0.45, cy);
    c.line_to(cx - size * 0.12, cy + size * 0.32);
    c.line_to(cx + size * 0.45, cy - size * 0.32);
    c.stroke().unwrap();
}

/// A downward chevron (a picker affordance) centred at (`cx`, `cy`).
pub(crate) fn chevron(c: &Context, cx: f64, cy: f64, color: Rgb) {
    theme::set(c, color);
    c.set_line_width(2.5);
    c.set_line_cap(cairo::LineCap::Round);
    c.set_line_join(cairo::LineJoin::Round);
    c.move_to(cx - 6.0, cy - 3.0);
    c.line_to(cx, cy + 3.0);
    c.line_to(cx + 6.0, cy - 3.0);
    c.stroke().unwrap();
}

/// An icon of width `icon_w` (drawn by `icon` at its centre x) followed by a
/// label, centred as a group in `r`.
pub(crate) fn icon_and_label(
    c: &Context,
    r: &Region,
    icon_w: f64,
    label: &str,
    label_color: Rgb,
    icon: impl FnOnce(f64, f64),
) {
    icon_and_label_sized(c, r, icon_w, label, label_color, size::LABEL, icon)
}

/// `icon_and_label` at a given label size (shrinking only to fit).
pub(crate) fn icon_and_label_sized(
    c: &Context,
    r: &Region,
    icon_w: f64,
    label: &str,
    label_color: Rgb,
    font: f64,
    icon: impl FnOnce(f64, f64),
) {
    c.save().unwrap();
    let gap = 10.0;
    let label = theme::fit(c, label, r.width - theme::PAD * 2.0 - icon_w - gap, font);
    let total = icon_w + gap + theme::text_width(c, &label);
    let x = r.left + ((r.width - total) / 2.0).round();
    icon(x + icon_w / 2.0, r.y_shift + r.height as f64 / 2.0);
    theme::draw_text(c, r, x + icon_w + gap, total, &label, label_color, Align::Left);
    c.restore().unwrap();
}

/// Run state, and Stop while a run is active.
#[derive(Default)]
pub(crate) struct T3StopButton {
    /// The thread under the finger at touch-down.
    pressed_thread: Option<String>,
}

fn running(store: &Store) -> bool {
    store.bool(key::T3_THREAD_RUNNING).unwrap_or(false)
}

impl ButtonBackend for T3StopButton {
    /// A finished run is a readout: touching it changes nothing.
    fn shows_pressed(&self, store: &Store) -> bool {
        running(store)
    }

    fn chrome(&self, store: &Store) -> Chrome {
        // Only Stop is tappable; a finished run is a passive status readout.
        if connected(store) && running(store) {
            Chrome::Key
        } else {
            Chrome::Plain
        }
    }

    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        if !connected(store) {
            theme::label(c, r, "T3 offline", color::TEXT_FAINT, size::LABEL);
            return;
        }
        if running(store) {
            icon_and_label(c, r, 18.0, "Stop", color::TEXT, |cx, cy| {
                theme::set(c, color::RED);
                theme::rounded_rect(c, cx - 9.0, cy - 9.0, 18.0, 18.0, 3.0);
                c.fill().unwrap();
            });
            return;
        }
        let (label, tone) = match store.text(key::T3_THREAD_STATUS).unwrap_or("") {
            "completed" => ("Done", Some(color::GREEN)),
            "failed" => ("Failed", Some(color::RED)),
            "interrupted" | "cancelled" => ("Stopped", None),
            "queued" | "preparing" | "starting" => ("Starting", None),
            "waiting" => ("Waiting", Some(color::AMBER)),
            "" => ("No thread", None),
            _ => ("Idle", None),
        };
        match tone {
            Some(tone) if label == "Done" => {
                icon_and_label(c, r, 20.0, label, color::TEXT, |cx, cy| {
                    check_mark(c, cx, cy, 20.0, tone)
                });
            }
            Some(tone) => {
                icon_and_label(c, r, 12.0, label, color::TEXT, |cx, cy| {
                    theme::toggle_dot(c, cx, cy, true, tone)
                });
            }
            None => theme::label(c, r, label, color::TEXT_DIM, size::LABEL),
        }
    }

    fn on_press(&mut self, store: &Store) -> Option<Action> {
        // Remember which thread was pressed; Stop commits on release inside
        // the key, and only if that thread is still the one running.
        // Only a Stop that's live at touch-down can act on release.
        self.pressed_thread = running(store).then(|| text(store, key::T3_THREAD_ID));
        None
    }

    fn on_release(&mut self, store: &Store) -> Option<Action> {
        let pressed = self.pressed_thread.take()?;
        let thread_id = text(store, key::T3_THREAD_ID);
        (running(store) && !thread_id.is_empty() && thread_id == pressed)
            .then_some(Action::T3(T3Command::Stop { thread_id }))
    }

    fn on_cancel(&mut self, _store: &Store) -> Option<Action> {
        self.pressed_thread = None;
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        any_dirty(
            store,
            &[
                key::T3_CONNECTED,
                key::T3_THREAD_RUNNING,
                key::T3_THREAD_STATUS,
            ],
        )
    }
}

/// Plan / default interaction mode toggle.
pub(crate) struct T3InteractionModeButton {
    icon: Option<crate::widgets::button::ButtonImage>,
}

impl T3InteractionModeButton {
    pub(crate) fn new() -> T3InteractionModeButton {
        T3InteractionModeButton {
            icon: crate::widgets::button::try_load_image("t3_plan", None::<&str>, 48, 48).ok(),
        }
    }
}

impl ButtonBackend for T3InteractionModeButton {
    fn chrome(&self, store: &Store) -> theme::Chrome {
        if store.text(key::T3_INTERACTION_MODE).unwrap_or("") == "plan" {
            theme::Chrome::On
        } else {
            theme::Chrome::Key
        }
    }

    fn draw_content(&self, c: &Context, r: &Region, _store: &Store) {
        // Same icon + caption as the keys beside it in the shortcut overlay.
        let (icon, gap) = (30.0, 10.0);
        c.save().unwrap();
        c.set_font_size(size::SMALL + 1.0);
        let w = theme::text_width(c, "Plan");
        let x = r.left + ((r.width - icon - gap - w) / 2.0).round();
        if let Some(image) = &self.icon {
            let y = r.y_shift + ((r.height as f64 - icon) / 2.0).round();
            crate::widgets::button::draw_image(c, image, x, y, icon, icon);
        }
        theme::draw_text(c, r, x + icon + gap, w, "Plan", color::TEXT, Align::Left);
        c.restore().unwrap();
    }

    fn on_press(&mut self, store: &Store) -> Option<Action> {
        let thread_id = text(store, key::T3_THREAD_ID);
        if thread_id.is_empty() {
            return None;
        }
        let mode = match store.text(key::T3_INTERACTION_MODE).unwrap_or("") {
            "plan" => "default",
            _ => "plan",
        };
        Some(Action::T3(T3Command::SetInteractionMode {
            thread_id,
            mode: mode.to_string(),
        }))
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        any_dirty(store, &[key::T3_INTERACTION_MODE])
    }
}

/// Label and risk colour (green = asks first, amber = acts unasked).
fn runtime_mode_presentation(mode: &str) -> (&'static str, Rgb) {
    match mode {
        "approval-required" => ("Supervised", color::GREEN),
        "auto-accept-edits" => ("Auto edits", color::ACCENT),
        "auto" => ("Auto", color::AMBER),
        "full-access" => ("Full access", color::AMBER),
        _ => ("Access", color::TEXT_FAINT),
    }
}

/// Permission mode, with a chevron: tap opens the chooser, so a more
/// permissive mode is always a deliberate pick, never a side effect of cycling.
pub(crate) struct T3RuntimeModeButton;

impl ButtonBackend for T3RuntimeModeButton {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let (label, tone) =
            runtime_mode_presentation(store.text(key::T3_RUNTIME_MODE).unwrap_or(""));
        c.save().unwrap();
        let (dot_w, gap, chevron_w) = (12.0, 10.0, 12.0);
        let room = r.width - theme::PAD * 2.0 - dot_w - chevron_w - 2.0 * gap;
        // Narrow (other keys took room): a short word beats a shrunken or
        // cut one. The colour and the chooser carry the rest.
        c.set_font_size(size::SMALL);
        let label = if theme::text_width(c, label) > room {
            match label {
                "Supervised" => "Ask",
                "Auto edits" => "Edits",
                "Full access" => "Full",
                other => other,
            }
        } else {
            label
        };
        let label = theme::fit(c, label, room, size::LABEL);
        let label_w = theme::text_width(c, &label);
        let total = dot_w + gap + label_w + gap + chevron_w;
        let x = r.left + ((r.width - total) / 2.0).round();
        let cy = r.y_shift + r.height as f64 / 2.0;
        theme::toggle_dot(c, x + dot_w / 2.0, cy, true, tone);
        theme::draw_text(c, r, x + dot_w + gap, label_w, &label, color::TEXT, Align::Left);
        chevron(c, x + total - chevron_w / 2.0, cy, color::TEXT_DIM);
        c.restore().unwrap();
    }

    fn on_press(&mut self, store: &Store) -> Option<Action> {
        (!text(store, key::T3_THREAD_ID).is_empty())
            .then(|| Action::PushLayer("t3code-runtime".to_string()))
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        any_dirty(store, &[key::T3_RUNTIME_MODE, key::T3_RUNTIME_MODES])
    }
}

/// One permission mode in the chooser; the current one is lit. Modes the
/// provider doesn't support are shown dimmed and do nothing.
pub(crate) struct T3RuntimeChoice {
    mode: &'static str,
}

impl T3RuntimeChoice {
    pub(crate) fn new(mode: &'static str) -> T3RuntimeChoice {
        T3RuntimeChoice { mode }
    }

    fn supported(&self, store: &Store) -> bool {
        let modes = store.text(key::T3_RUNTIME_MODES).unwrap_or("");
        modes.is_empty() || modes.split(',').any(|m| m == self.mode)
    }
}

impl ButtonBackend for T3RuntimeChoice {
    fn chrome(&self, store: &Store) -> Chrome {
        if store.text(key::T3_RUNTIME_MODE).unwrap_or("") == self.mode {
            Chrome::On
        } else if self.supported(store) {
            Chrome::Key
        } else {
            Chrome::Plain
        }
    }

    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let (label, tone) = runtime_mode_presentation(self.mode);
        let (tint, tone) = if self.supported(store) {
            (color::TEXT, tone)
        } else {
            (color::TEXT_FAINT, color::TEXT_FAINT)
        };
        icon_and_label(c, r, 12.0, label, tint, |cx, cy| theme::toggle_dot(c, cx, cy, true, tone));
    }

    fn on_press(&mut self, store: &Store) -> Option<Action> {
        let thread_id = text(store, key::T3_THREAD_ID);
        (self.supported(store) && !thread_id.is_empty()).then(|| {
            Action::T3(T3Command::SetRuntimeMode { thread_id, mode: self.mode.to_string() })
        })
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        any_dirty(store, &[key::T3_RUNTIME_MODE, key::T3_RUNTIME_MODES])
    }
}

/// Shows the thread's model; tap opens T3's model picker (Ctrl+Shift+M).
pub(crate) struct T3ModelButton;

const MODEL_PICKER_KEYS: [Key; 3] = [Key::LeftCtrl, Key::LeftShift, Key::M];

fn short_model_name(name: &str) -> &str {
    name.strip_prefix("Claude ").unwrap_or(name)
}

/// With the maker's mark beside it, the name drops what the mark already
/// says: "GPT-6.3 Astra" -> "6.3 Astra", "vllm/pennyroyal" -> "pennyroyal".
pub(crate) fn name_beside_mark(name: &str) -> &str {
    let name = name.rsplit('/').next().unwrap_or(name);
    ["Claude ", "GPT-", "GPT "]
        .iter()
        .find_map(|p| name.strip_prefix(p))
        .filter(|rest| !rest.is_empty())
        .unwrap_or(name)
}

/// The maker's mark for a model key, from "<driver or provider>/<model>":
/// Claude, OpenAI, Google Antigravity, or Pi for Pi-run threads.
pub(crate) fn provider_mark(hint: &str) -> Option<&'static str> {
    let hint = hint.to_ascii_lowercase();
    let (driver, model) = hint.split_once('/').unwrap_or((hint.as_str(), ""));
    if hint.contains("antigravity") {
        Some("provider_antigravity")
    } else if driver == "pi" {
        Some("provider_pi")
    } else if driver.contains("claude") || driver == "anthropic" || model.starts_with("claude") {
        Some("provider_claude")
    } else if driver.contains("codex") || driver.contains("openai") || model.starts_with("gpt") {
        Some("provider_openai")
    } else {
        None
    }
}

thread_local! {
    static MARKS: std::cell::RefCell<std::collections::HashMap<&'static str, Option<crate::widgets::button::ButtonImage>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// A model chooser key's face: the maker's mark, the model, a chevron.
/// The mark gives way first when the key is too narrow for the name.
pub(crate) fn draw_model_key(c: &Context, r: &Region, mark: Option<&'static str>, label: &str, tint: Rgb) {
    const MARK: f64 = 26.0;
    const MARK_GAP: f64 = 10.0;
    c.save().unwrap();
    let chevron_w = 12.0;
    let gap = 10.0;
    let room = r.width - theme::PAD * 2.0 - chevron_w - gap;
    c.set_font_size(size::LABEL);
    let whole_with_mark = theme::text_width(c, name_beside_mark(label)) <= room - MARK - MARK_GAP;
    let mark = mark.filter(|_| whole_with_mark || room - MARK - MARK_GAP >= 96.0);
    let label_room = if mark.is_some() { room - MARK - MARK_GAP } else { room };
    let label = if mark.is_some() { name_beside_mark(label) } else { label };
    let label = theme::fit(c, label, label_room, size::LABEL);
    let text_w = theme::text_width(c, &label);
    let lead = if mark.is_some() { MARK + MARK_GAP } else { 0.0 };
    let total = lead + text_w + gap + chevron_w;
    let x = r.left + ((r.width - total) / 2.0).round();
    if let Some(name) = mark {
        MARKS.with(|marks| {
            let mut marks = marks.borrow_mut();
            let image = marks.entry(name).or_insert_with(|| {
                crate::widgets::button::try_load_image(name, None::<&str>, 64, 64).ok()
            });
            if let Some(image) = image {
                let y = r.y_shift + ((r.height as f64 - MARK) / 2.0).round();
                crate::widgets::button::draw_image(c, image, x, y, MARK, MARK);
            }
        });
    }
    theme::draw_text(c, r, x + lead, text_w, &label, tint, Align::Left);
    chevron(c, x + total - chevron_w / 2.0, r.y_shift + r.height as f64 / 2.0, color::TEXT_DIM);
    c.restore().unwrap();
}

impl ButtonBackend for T3ModelButton {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let model = store.text(key::T3_MODEL).unwrap_or("");
        let (label, tint) = if model.is_empty() {
            ("Model", color::TEXT_DIM)
        } else {
            (short_model_name(model), color::TEXT)
        };
        let mark = provider_mark(store.text(key::T3_PROVIDER).unwrap_or("")).filter(|_| !model.is_empty());
        draw_model_key(c, r, mark, label, tint);
    }

    fn on_press(&mut self, _store: &Store) -> Option<Action> {
        Some(Action::Key(MODEL_PICKER_KEYS.to_vec(), Edge::Press))
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        Some(Action::Key(MODEL_PICKER_KEYS.to_vec(), Edge::Release))
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        any_dirty(store, &[key::T3_MODEL, key::T3_PROVIDER])
    }
}

/// Which number a [`T3Gauge`] shows.
pub(crate) enum T3GaugeSource {
    /// The focused thread's context window.
    Context,
    /// A usage-limit window of the focused thread's provider (slot index).
    Limit(usize),
}

/// A labelled horizontal meter.
pub(crate) struct T3Gauge {
    source: T3GaugeSource,
    keys: Vec<String>,
}

impl T3Gauge {
    pub(crate) fn new(source: T3GaugeSource) -> T3Gauge {
        let keys = match &source {
            T3GaugeSource::Context => vec![
                key::T3_CONTEXT_USED.to_string(),
                key::T3_CONTEXT_MAX.to_string(),
            ],
            T3GaugeSource::Limit(slot) => ["label", "percent", "resets_at_ms"]
                .iter()
                .map(|field| key::t3_limit(*slot, field))
                .collect(),
        };
        T3Gauge { source, keys }
    }

    /// (left label, right label, fill fraction or None for an empty slot).
    fn reading(&self, store: &Store) -> Option<(String, String, Option<f64>)> {
        match self.source {
            T3GaugeSource::Context => {
                if !store.bool(key::T3_CONNECTED).unwrap_or(false) {
                    return None;
                }
                let used = store.number(key::T3_CONTEXT_USED).unwrap_or(0.0);
                let max = store.number(key::T3_CONTEXT_MAX).unwrap_or(0.0);
                if used <= 0.0 {
                    return Some(("Context".into(), "—".into(), None));
                }
                if max <= 0.0 {
                    return Some(("Context".into(), format!("{} used", format_tokens(used)), None));
                }
                let fraction = (used / max).clamp(0.0, 1.0);
                Some((
                    // The collapsed key already says these are "used".
                    "Context".into(),
                    format!("{:.0}%  ·  {} of {}", fraction * 100.0, format_tokens(used), format_tokens(max)),
                    Some(fraction),
                ))
            }
            T3GaugeSource::Limit(slot) => {
                let percent = store
                    .number(&key::t3_limit(slot, "percent"))
                    .unwrap_or(-1.0);
                if percent < 0.0 {
                    return None;
                }
                let label = text(store, &key::t3_limit(slot, "label"));
                let resets = store
                    .number(&key::t3_limit(slot, "resets_at_ms"))
                    .unwrap_or(0.0);
                // The window name can be long ("Weekly · Fable"); the numbers
                // sit on the right so truncation never hides them.
                let right = if resets > 0.0 {
                    format!("{percent:.0}%  ·  resets {}", format_until(resets))
                } else {
                    format!("{percent:.0}%")
                };
                // A limit's percentage is consumed, not remaining (the
                // collapsed key says "used").
                let label = if label.is_empty() { "Limit" } else { label.as_str() };
                Some((label.to_string(), right, Some((percent / 100.0).clamp(0.0, 1.0))))
            }
        }
    }
}

pub(crate) fn gauge_color(fraction: f64) -> Rgb {
    if fraction >= 0.85 {
        color::RED
    } else if fraction >= 0.6 {
        color::AMBER
    } else {
        color::ACCENT
    }
}

pub(crate) fn format_tokens(tokens: f64) -> String {
    if tokens >= 1_000_000.0 {
        let m = tokens / 1_000_000.0;
        if (m - m.round()).abs() < 0.05 {
            format!("{:.0}M", m)
        } else {
            format!("{m:.1}M")
        }
    } else if tokens >= 1_000.0 {
        format!("{:.0}k", tokens / 1_000.0)
    } else {
        format!("{tokens:.0}")
    }
}

/// "45m", "7h", "3d" until `epoch_ms`.
fn format_until(epoch_ms: f64) -> String {
    let minutes = ((epoch_ms - Utc::now().timestamp_millis() as f64) / 60_000.0).max(0.0);
    // Precise near a reset; coarser further out.
    let minutes = minutes.round().max(1.0);
    let (d, h, m) = ((minutes / 1440.0).floor(), ((minutes % 1440.0) / 60.0).floor(), minutes % 60.0);
    if minutes < 60.0 {
        format!("{m:.0}m")
    } else if minutes < 6.0 * 60.0 {
        if m == 0.0 { format!("{h:.0}h") } else { format!("{h:.0}h {m:.0}m") }
    } else if minutes < 24.0 * 60.0 {
        format!("{:.0}h", (minutes / 60.0).round())
    } else if minutes < 7.0 * 1440.0 {
        if h == 0.0 { format!("{d:.0}d") } else { format!("{d:.0}d {h:.0}h") }
    } else {
        format!("{:.0}d", (minutes / 1440.0).round())
    }
}

impl IndicatorBackend for T3Gauge {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let Some((name, value, fraction)) = self.reading(store) else {
            return;
        };
        draw_meter(c, r, &name, &value, fraction);
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        store.is_dirty(key::T3_CONNECTED).unwrap_or(false)
            || self.keys.iter().any(|k| store.is_dirty(k).unwrap_or(false))
    }
}

/// A caption row (dim name left, bright reading right) over a thin meter
/// that turns amber, then red, as it fills.
pub(crate) fn draw_meter(c: &Context, r: &Region, name: &str, value: &str, fraction: Option<f64>) {
    {
        let pad = 8.0;
        let h = r.height as f64;
        let x = r.left + pad;
        let w = (r.width - pad * 2.0).max(1.0);

        c.save().unwrap();
        // Caption row: name (dim) left, reading (bright) right.
        c.set_font_size(size::SMALL + 1.0);
        let value_w = theme::text_width(c, &value);
        c.set_font_size(size::SMALL);
        let name = theme::ellipsize(c, &name, (w - value_w - 10.0).max(20.0));
        let caption = Region {
            left: r.left,
            width: r.width,
            height: 30,
            y_shift: r.y_shift + 6.0,
        };
        theme::draw_text(c, &caption, x, w, &name, color::TEXT_2, Align::Left);
        c.set_font_size(size::SMALL + 1.0);
        theme::draw_text(c, &caption, x, w, &value, color::TEXT, Align::Right);

        // Meter.
        let bar_h = 8.0;
        let bar_y = r.y_shift + (h * 0.64).round();
        theme::set(c, theme::rgb(0x48, 0x48, 0x4a));
        theme::rounded_rect(c, x, bar_y, w, bar_h, bar_h / 2.0);
        c.fill().unwrap();
        if let Some(fraction) = fraction.filter(|f| *f > 0.0) {
            // Calm grey while there's room; colour only once it's a concern.
            let fill = if fraction >= 0.6 { gauge_color(fraction) } else { color::TEXT_2 };
            theme::set(c, fill);
            theme::rounded_rect(c, x, bar_y, (w * fraction).max(bar_h), bar_h, bar_h / 2.0);
            c.fill().unwrap();
        }
        c.restore().unwrap();
    }
}

/// Usage at a glance: context used and the tightest usage limit, as two
/// short rows, each value tinted as it fills. Tap for the full gauges.
pub(crate) struct T3UsageButton;

impl T3UsageButton {
    fn rows(store: &Store) -> Vec<(String, String, f64)> {
        let mut rows = Vec::new();
        if let Some((_, _, Some(f))) = T3Gauge::new(T3GaugeSource::Context).reading(store) {
            rows.push(("Context".to_string(), format!("{:.0}%", f * 100.0), f));
        }
        let tightest = (0..key::T3_LIMIT_SLOTS)
            .filter_map(|slot| {
                let pct = store.number(&key::t3_limit(slot, "percent")).unwrap_or(-1.0);
                (pct >= 0.0).then(|| (text(store, &key::t3_limit(slot, "label")), pct))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((label, pct)) = tightest {
            // Compact: "5-hour" → "5h" leaves the numbers room.
            let label = if label.is_empty() {
                "Limit used".to_string()
            } else {
                format!("{} used", label.replace("-hour", "h"))
            };
            rows.push((label, format!("{pct:.0}%"), pct / 100.0));
        }
        rows
    }
}

impl ButtonBackend for T3UsageButton {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let rows = Self::rows(store);
        if rows.is_empty() {
            theme::label(c, r, "Usage", color::TEXT_DIM, size::LABEL);
            return;
        }
        c.save().unwrap();
        c.set_font_size(size::CAPTION + 2.0);
        let x = r.left + theme::PAD;
        // A trailing chevron, like the other keys that open a popover.
        let w = r.width - theme::PAD * 2.0 - 24.0;
        chevron(c, r.left + r.width - theme::PAD - 6.0, r.y_shift + r.height as f64 / 2.0, color::TEXT_2);
        let n = rows.len() as f64;
        let band = (r.height as f64 - 4.0) / n;
        for (i, (name, value, fraction)) in rows.iter().enumerate() {
            let row = Region {
                left: r.left,
                width: r.width,
                height: band as i32,
                y_shift: r.y_shift + 2.0 + band * i as f64,
            };
            // The percentages are the point: larger than their labels, in
            // one right-aligned column. The label says they're "used".
            c.set_font_size(size::SMALL + 2.0);
            let value_w = theme::text_width(c, value);
            let tint = if *fraction >= 0.6 { gauge_color(*fraction) } else { color::TEXT };
            theme::draw_text(c, &row, x, w, value, tint, Align::Right);
            c.set_font_size(size::SMALL);
            let name = name.to_string();
            let name = theme::ellipsize(c, &name, (w - value_w - 10.0).max(20.0));
            // A step below the values, so the numbers win at a glance.
            theme::draw_text(c, &row, x, w, &name, theme::rgb(0xae, 0xae, 0xb2), Align::Left);
        }
        c.restore().unwrap();
    }

    fn on_press(&mut self, _store: &Store) -> Option<Action> {
        Some(Action::PushLayer("t3code-usage".to_string()))
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        let mut keys = vec![
            key::T3_CONNECTED.to_string(),
            key::T3_CONTEXT_USED.to_string(),
            key::T3_CONTEXT_MAX.to_string(),
        ];
        for slot in 0..key::T3_LIMIT_SLOTS {
            keys.push(key::t3_limit(slot, "percent"));
            keys.push(key::t3_limit(slot, "label"));
        }
        keys.iter().any(|k| store.is_dirty(k).unwrap_or(false))
    }
}

/// The Diff panel key, showing how much the thread has changed: "+2.4k −310".
pub(crate) struct T3DiffButton {
    icon: Option<crate::widgets::button::ButtonImage>,
}

impl T3DiffButton {
    pub(crate) fn new() -> T3DiffButton {
        T3DiffButton {
            icon: crate::widgets::button::try_load_image("t3_diff", None::<&str>, 48, 48).ok(),
        }
    }

    const KEYS: [Key; 2] = [Key::LeftCtrl, Key::D];
}

/// "940", "2.4k", "12k".
fn format_lines(n: f64) -> String {
    if n >= 10_000.0 {
        format!("{:.0}k", n / 1000.0)
    } else if n >= 1000.0 {
        format!("{:.1}k", n / 1000.0)
    } else {
        format!("{n:.0}")
    }
}

impl ButtonBackend for T3DiffButton {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let added = store.number(key::T3_DIFF_ADDED).unwrap_or(0.0);
        let removed = store.number(key::T3_DIFF_REMOVED).unwrap_or(0.0);
        let icon = 28.0;
        let gap = 10.0;
        c.save().unwrap();
        // (text, colour) runs after the icon.
        let runs: Vec<(String, Rgb)> = if added + removed > 0.0 {
            vec![
                // Softened: counts, not alarms.
                (format!("+{}", format_lines(added)), theme::rgb(0x8c, 0xc9, 0xa2)),
                (format!("  −{}", format_lines(removed)), theme::rgb(0xe0, 0x9a, 0x94)),
            ]
        } else {
            vec![("Diff".to_string(), color::TEXT)]
        };
        let counted = added + removed > 0.0;
        // Fit both counts together: shrink the pair (never below 19 px)
        // rather than clip either one.
        // A quiet disclosure mark (the key opens the diff panel) keeps its
        // room while the counts stay at 20 px or more.
        let mark = 14.0;
        let fit = |c: &Context, room: f64, floor: f64| -> (f64, f64) {
            let mut font = size::SMALL;
            c.set_font_size(font);
            let mut w: f64 = runs.iter().map(|(t, _)| theme::text_width(c, t)).sum();
            while w > room && font > floor {
                font -= 0.5;
                c.set_font_size(font);
                w = runs.iter().map(|(t, _)| theme::text_width(c, t)).sum();
            }
            (font, w)
        };
        let room = r.width - theme::PAD * 2.0;
        let (mut font, mut text_w) = fit(c, room - mark, 20.0);
        let mut show_mark = counted && text_w <= room - mark;
        if !show_mark {
            (font, text_w) = fit(c, room, 19.0);
            show_mark = false;
        }
        c.set_font_size(font);
        // Signed counts speak for themselves; the icon labels the empty state.
        let show_icon = !counted && r.width >= icon + gap + text_w + theme::PAD * 2.0;
        let total = text_w
            + if show_icon { icon + gap } else { 0.0 }
            + if show_mark { mark } else { 0.0 };
        let mut x = r.left + ((r.width - total) / 2.0).round();
        if show_icon {
            if let Some(image) = &self.icon {
                let y = r.y_shift + ((r.height as f64 - icon) / 2.0).round();
                crate::widgets::button::draw_image(c, image, x, y, icon, icon);
            }
            x += icon + gap;
        }
        for (text, tint) in &runs {
            let w = theme::text_width(c, text);
            theme::draw_text(c, r, x, w, text, *tint, Align::Left);
            x += w;
        }
        if show_mark {
            let (cx, cy) = (x + mark - 3.5, r.y_shift + r.height as f64 / 2.0);
            theme::set(c, color::TEXT_DIM);
            c.set_line_width(2.0);
            c.set_line_cap(cairo::LineCap::Round);
            c.set_line_join(cairo::LineJoin::Round);
            c.move_to(cx - 3.0, cy - 5.0);
            c.line_to(cx + 2.0, cy);
            c.line_to(cx - 3.0, cy + 5.0);
            c.stroke().unwrap();
        }
        c.restore().unwrap();
    }

    fn on_press(&mut self, _store: &Store) -> Option<Action> {
        Some(Action::Key(Self::KEYS.to_vec(), Edge::Press))
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        Some(Action::Key(Self::KEYS.to_vec(), Edge::Release))
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        any_dirty(store, &[key::T3_DIFF_ADDED, key::T3_DIFF_REMOVED])
    }
}

const APPROVAL_KEYS: [&str; 6] = [
    key::T3_APPROVAL_THREAD_ID,
    key::T3_APPROVAL_REQUEST_ID,
    key::T3_APPROVAL_KIND,
    key::T3_APPROVAL_THREAD_TITLE,
    key::T3_APPROVAL_DETAIL,
    key::T3_APPROVAL_COUNT,
];

/// What the agent is asking and in which thread; tap to open that thread.
pub(crate) struct T3ApprovalSummary;

/// Set by the summary each frame when the command didn't fit on screen
/// whole: the bar then refuses to approve what it can't show.
static APPROVAL_TRUNCATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn approval_truncated() -> bool {
    APPROVAL_TRUNCATED.load(std::sync::atomic::Ordering::Relaxed)
}

fn command_is_risky(command: &str) -> bool {
    command.split_whitespace().any(|w| RISKY_WORDS.contains(&w))
}

/// Greedy word wrap into at most `lines` lines of `max_w`; None if it
/// doesn't fit.
fn wrap(c: &Context, text: &str, max_w: f64, lines: usize) -> Option<Vec<String>> {
    let mut out: Vec<String> = vec![String::new()];
    for word in text.split(' ') {
        let line = out.last_mut().unwrap();
        let candidate = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
        if theme::text_width(c, &candidate) <= max_w {
            *line = candidate;
        } else if line.is_empty() || out.len() == lines {
            return None;
        } else if theme::text_width(c, word) > max_w {
            return None;
        } else {
            out.push(word.to_string());
        }
    }
    Some(out)
}

/// The longest prefix of `text` that fits `max_w`, broken at a space when
/// possible, and the rest.
fn greedy_line<'a>(c: &Context, text: &'a str, max_w: f64) -> (String, &'a str) {
    let mut end = 0;
    let mut last_space = None;
    for (i, ch) in text.char_indices() {
        let next = i + ch.len_utf8();
        if theme::text_width(c, &text[..next]) > max_w {
            break;
        }
        if ch == ' ' {
            last_space = Some(i);
        }
        end = next;
    }
    if end >= text.len() {
        return (text.to_string(), "");
    }
    let cut = last_space.filter(|&s| s > 0).unwrap_or(end);
    (text[..cut].to_string(), text[cut..].trim_start())
}

/// `text` cut from the front to fit `max_w`: "…" then its end.
fn tail_ellipsize(c: &Context, text: &str, max_w: f64) -> String {
    if theme::text_width(c, text) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    for start in 1..chars.len() {
        let candidate = format!("…{}", chars[start..].iter().collect::<String>());
        if theme::text_width(c, &candidate) <= max_w {
            return candidate;
        }
    }
    "…".to_string()
}

/// One line of a command, risky words in red.
fn draw_command_line(c: &Context, r: &Region, x: f64, line: &str) {
    let mut cx = x;
    for (i, word) in line.split(' ').enumerate() {
        let word = if i > 0 { format!(" {word}") } else { word.to_string() };
        let risky = RISKY_WORDS.contains(&word.trim());
        let ww = theme::text_width(c, &word);
        theme::draw_text(c, r, cx, ww, &word, if risky { color::RED } else { color::TEXT }, Align::Left);
        cx += ww;
    }
}

/// Words in a command that deserve a second look before allowing it.
const RISKY_WORDS: &[&str] = &[
    "sudo", "doas", "rm", "dd", "mkfs", "chmod", "chown", "shred", "reboot", ">", "|", "--force", "-rf",
];

/// Fit `text` in `max_w` by cutting from the middle: "head … tail".
pub(crate) fn middle_ellipsize(c: &Context, text: &str, max_w: f64) -> String {
    if theme::text_width(c, text) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    // Grow the kept length until it no longer fits; ~45% head, 55% tail.
    let mut best = "…".to_string();
    for keep in 2..chars.len() {
        let head = keep * 45 / 100;
        let tail = keep - head;
        let candidate = format!(
            "{} … {}",
            chars[..head].iter().collect::<String>().trim_end(),
            chars[chars.len() - tail..].iter().collect::<String>().trim_start()
        );
        if theme::text_width(c, &candidate) > max_w {
            break;
        }
        best = candidate;
    }
    best
}

impl ButtonBackend for T3ApprovalSummary {
    fn chrome(&self, _store: &Store) -> Chrome {
        Chrome::Plain
    }

    /// The ask itself, alone: a command on one line, or wrapped onto two in
    /// mono; anything else as up to two lines of text. Where it comes from
    /// is the origin key's job.
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let kind = store.text(key::T3_APPROVAL_KIND).unwrap_or("");
        let detail = store.text(key::T3_APPROVAL_DETAIL).unwrap_or("");
        let x = r.left + 4.0;
        let w = r.width - 8.0;
        APPROVAL_TRUNCATED.store(false, std::sync::atomic::Ordering::Relaxed);
        c.save().unwrap();
        c.rectangle(r.left, r.y_shift, r.width, r.height as f64);
        c.clip();
        if detail.is_empty() {
            // Nothing to judge from here: only the app can answer.
            APPROVAL_TRUNCATED.store(true, std::sync::atomic::Ordering::Relaxed);
            c.set_font_size(size::SMALL + 1.0);
            let ask = theme::clamp(c, "Open T3 Code to see the request", w, size::SMALL + 1.0);
            theme::draw_text(c, r, x, w, &ask, color::TEXT_DIM, Align::Left);
            c.restore().unwrap();
            return;
        }
        let command = kind == "command";
        // Newlines, tabs or runs of spaces (quoted arguments) can't be shown
        // as they are: show a one-line version, but only T3 may approve it.
        let collapsed = detail.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed != detail {
            APPROVAL_TRUNCATED.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let detail = collapsed.as_str();
        if command {
            theme::use_mono(c);
        }
        let draw_line = |row: &Region, line: &str| {
            if command {
                draw_command_line(c, row, x, line);
            } else {
                theme::draw_text(c, row, x, w, line, color::TEXT, Align::Left);
            }
        };
        c.set_font_size(size::SMALL + 2.0);
        if theme::text_width(c, detail) <= w {
            draw_line(r, detail);
            c.restore().unwrap();
            return;
        }
        // Two lines at a point smaller, so they keep clear of the strip's
        // top and bottom edges.
        // A chained command breaks after its first "&&" (each half one
        // whole step), a little smaller if that's what it takes.
        let chained = detail.split_once(" && ").and_then(|(a, b)| {
            let first = format!("{a} &&");
            [size::SMALL, size::SMALL - 1.0, size::SMALL - 2.0, size::SMALL - 3.0].into_iter().find_map(|font| {
                c.set_font_size(font);
                (theme::text_width(c, &first) <= w && theme::text_width(c, b) <= w)
                    .then(|| vec![first.clone(), b.to_string()])
            })
        });
        // Otherwise wrap, continuing with a hanging indent so the second
        // line reads as arguments of the first; as large as fits.
        let indent = "  ";
        let hanging = || {
            [size::SMALL, size::SMALL - 1.0].into_iter().find_map(|font| {
                c.set_font_size(font);
                let (first, rest) = greedy_line(c, detail, w);
                let rest = rest.trim_start();
                (!rest.is_empty() && theme::text_width(c, &format!("{indent}{rest}")) <= w)
                    .then(|| vec![first, format!("{indent}{rest}")])
            })
        };
        let lines = chained.or_else(hanging).or_else(|| {
            c.set_font_size(size::SMALL - 1.0);
            wrap(c, detail, w, 2)
        }).unwrap_or_else(|| {
            // Too long even for two lines: fill the first greedily, end the
            // second with the request's tail, and refuse to approve here.
            APPROVAL_TRUNCATED.store(true, std::sync::atomic::Ordering::Relaxed);
            let (first, rest) = greedy_line(c, detail, w);
            vec![first, tail_ellipsize(c, rest, w)]
        });
        if lines.len() == 1 {
            // It fit on one line at the smaller size: centre it.
            draw_line(r, &lines[0]);
            c.restore().unwrap();
            return;
        }
        for (i, line) in lines.iter().enumerate() {
            let row = Region {
                left: r.left,
                width: r.width,
                height: 26,
                y_shift: r.y_shift + 4.0 + 26.0 * i as f64,
            };
            draw_line(&row, line);
        }
        c.restore().unwrap();
    }

    fn on_press(&mut self, store: &Store) -> Option<Action> {
        let thread_id = text(store, key::T3_APPROVAL_THREAD_ID);
        (!thread_id.is_empty()).then_some(Action::T3OpenThread(thread_id))
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        any_dirty(store, &APPROVAL_KEYS)
    }
}

/// What is asking: the kind of request and its place in the queue
/// ("Command", "1 of 2"). Tap to open the thread in T3.
pub(crate) struct T3ApprovalOrigin;

/// The standing-permission key's quieter fill.
const SESSION_FILL: Rgb = theme::rgb(0x29, 0x29, 0x2b);

fn approval_kind_short(kind: &str) -> &'static str {
    match kind {
        "command" => "Command",
        "file-change" => "Edit files",
        "file-read" => "Read files",
        "permission" => "Permission",
        "mcp-elicitation" => "App access",
        "user_input" | "user-input" => "Question",
        "auth_refresh" => "Sign-in",
        _ => "Request",
    }
}

impl ButtonBackend for T3ApprovalOrigin {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let kind = approval_kind_short(store.text(key::T3_APPROVAL_KIND).unwrap_or(""));
        let count = store.number(key::T3_APPROVAL_COUNT).unwrap_or(1.0).max(1.0) as usize;
        let x = r.left + theme::PAD;
        let w = r.width - theme::PAD * 2.0;
        c.save().unwrap();
        // Top: who's asking (a small "T3" mark, since this can appear over
        // any app), what's being asked, and the queue. Bottom: the thread.
        let top = Region { left: r.left, width: r.width, height: 30, y_shift: r.y_shift + 3.0 };
        c.set_font_size(size::SMALL + 1.0);
        let mark = "T3";
        let mark_w = theme::text_width(c, mark);
        let mx = x;
        // A flat wordmark, not a badge (which would read as a nested key).
        theme::draw_text(c, &top, mx, mark_w, mark, color::TEXT_DIM, Align::Left);
        let kx = mx + mark_w + 10.0;
        c.set_font_size(size::SMALL + 1.0);
        let queue = if count > 1 { format!("  1/{count}") } else { String::new() };
        let queue_w = theme::text_width(c, &queue);
        let kind_label = theme::ellipsize(c, kind, x + w - kx - queue_w);
        let kind_w = theme::text_width(c, &kind_label);
        theme::draw_text(c, &top, kx, w, &kind_label, color::AMBER, Align::Left);
        theme::draw_text(c, &top, kx + kind_w, w, &queue, color::TEXT_2, Align::Left);
        c.set_font_size(size::CAPTION + 1.0);
        let bottom = Region { left: r.left, width: r.width, height: 28, y_shift: r.y_shift + 29.0 };
        let thread = store.text(key::T3_APPROVAL_THREAD_TITLE).unwrap_or("");
        let thread = if thread.is_empty() { "Open in T3" } else { thread };
        // Whole a point smaller beats cut; else keep the last word too: it's
        // often what tells threads apart.
        if theme::text_width(c, thread) > w {
            c.set_font_size(size::CAPTION);
        }
        let thread = crate::widgets::browser_tabs::word_middle_ellipsize(c, thread, w);
        theme::draw_text(c, &bottom, x, w, &thread, color::TEXT_2, Align::Left);
        c.restore().unwrap();
    }

    fn on_press(&mut self, store: &Store) -> Option<Action> {
        let thread_id = text(store, key::T3_APPROVAL_THREAD_ID);
        (!thread_id.is_empty()).then_some(Action::T3OpenThread(thread_id))
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        any_dirty(store, &APPROVAL_KEYS)
    }
}

/// Allow / allow-for-session / deny for the pending request. Blank for kinds
/// that need the app itself (questions, sign-in).
pub(crate) struct T3ApprovalButton {
    decision: T3Decision,
    /// The request on screen and when it appeared: taps in the first
    /// moments are ignored, so a finger already on its way to the bar
    /// can't answer a prompt that just popped up.
    seen: std::cell::RefCell<Option<(String, std::time::Instant)>>,
    /// Whether the last draw showed the key armed, to repaint when it arms.
    drawn_armed: std::cell::Cell<bool>,
    /// Where the key was last drawn (left, width). If the layout moves it
    /// (media appearing, say), the delay restarts and held presses lapse:
    /// an approaching finger may now land on a different decision.
    drawn_rect: std::cell::Cell<(f64, f64)>,
    /// Bumped on every move: part of a press's identity, so a press made
    /// before a move never matches again, even if the key moves back.
    layout_generation: std::cell::Cell<u64>,
    /// What a finger pressed on (request, details, action); answered only on
    /// release inside the key, and only if all of it is unchanged.
    pressed: Option<String>,
}

/// How long a new request must be visible before its buttons respond.
const ARM_DELAY: std::time::Duration = std::time::Duration::from_millis(600);

impl T3ApprovalButton {
    pub(crate) fn new(decision: T3Decision) -> T3ApprovalButton {
        T3ApprovalButton {
            decision,
            seen: std::cell::RefCell::new(None),
            drawn_armed: std::cell::Cell::new(false),
            drawn_rect: std::cell::Cell::new((0.0, 0.0)),
            layout_generation: std::cell::Cell::new(0),
            pressed: None,
        }
    }

    /// Note the request on screen (starting its delay when new) and say
    /// whether the delay has passed.
    /// What the keys answer: the request and everything shown about it. Any
    /// change (details arriving, say) restarts the arming delay.
    fn identity(store: &Store) -> String {
        format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}",
            text(store, key::T3_APPROVAL_THREAD_ID),
            text(store, key::T3_APPROVAL_REQUEST_ID),
            text(store, key::T3_APPROVAL_KIND),
            text(store, key::T3_APPROVAL_DETAIL),
        )
    }

    /// Everything a press commits to: the request, how it's shown, which
    /// action the key offers, and where the key is.
    fn press_identity(&self, store: &Store) -> String {
        format!(
            "{}\u{1f}{}\u{1f}{}",
            Self::identity(store),
            self.blocked(),
            self.layout_generation.get()
        )
    }

    fn armed(&self, store: &Store) -> bool {
        let request = Self::identity(store);
        let mut seen = self.seen.borrow_mut();
        match seen.as_ref() {
            Some((id, at)) if *id == request => at.elapsed() >= ARM_DELAY,
            _ => {
                *seen = Some((request, std::time::Instant::now()));
                false
            }
        }
    }

    fn blocked(&self) -> bool {
        self.decision != T3Decision::Decline && approval_truncated()
    }
}

impl ButtonBackend for T3ApprovalButton {
    fn prepare(&self, r: &Region, _store: &Store) {
        if self.drawn_rect.get() != (r.left, r.width) {
            self.drawn_rect.set((r.left, r.width));
            self.layout_generation.set(self.layout_generation.get() + 1);
            *self.seen.borrow_mut() = None;
        }
    }

    fn shows_pressed(&self, store: &Store) -> bool {
        // Only a press that would still commit looks pressed.
        self.pressed.as_deref() == Some(self.press_identity(store).as_str())
            && self.armed(store)
            && self.drawn_armed.get()
    }

    fn chrome(&self, store: &Store) -> Chrome {
        if !self.armed(store) {
            // Not answerable yet: a recessed, dim key.
            return Chrome::Filled(color::WELL);
        }
        match self.decision {
            // The way forward when the bar can't show the whole request.
            T3Decision::AcceptForSession if self.blocked() => Chrome::Filled(color::ACCENT_FILL),
            _ if self.blocked() => Chrome::Plain,
            // Standing permission: deliberately quieter than the one-off
            // answers; its caution mark carries the meaning.
            T3Decision::AcceptForSession => Chrome::Filled(SESSION_FILL),
            // Blue marks the default action, unless the command does
            // something privileged or destructive.
            T3Decision::Accept if !command_is_risky(store.text(key::T3_APPROVAL_DETAIL).unwrap_or("")) => {
                Chrome::Filled(color::ACCENT_FILL)
            }
            _ => Chrome::Key,
        }
    }

    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let armed = self.armed(store);
        self.drawn_armed.set(armed);
        let blocked = self.blocked();
        let label = match self.decision {
            // The command isn't fully visible: send the user to read it.
            T3Decision::AcceptForSession if blocked => "Review in T3",
            T3Decision::Accept if store.text(key::T3_APPROVAL_KIND).unwrap_or("") == "command" => "Run once",
            T3Decision::Accept => "Allow once",
            T3Decision::AcceptForSession => "Allow session",
            T3Decision::Decline => "Deny",
        };
        let tint = if !armed || (blocked && self.decision == T3Decision::Accept) {
            color::TEXT_FAINT
        } else {
            color::TEXT
        };
        if armed && !blocked && self.decision == T3Decision::AcceptForSession {
            // Standing permission: a small amber caution mark, not a louder key.
            icon_and_label_sized(c, r, 18.0, label, tint, size::SMALL + 1.0, |cx, cy| {
                theme::set(c, color::AMBER);
                c.move_to(cx, cy - 8.0);
                c.line_to(cx + 9.0, cy + 7.5);
                c.line_to(cx - 9.0, cy + 7.5);
                c.close_path();
                c.fill().unwrap();
                theme::set(c, SESSION_FILL);
                c.rectangle(cx - 1.1, cy - 2.5, 2.2, 5.5);
                c.rectangle(cx - 1.1, cy + 4.0, 2.2, 2.0);
                c.fill().unwrap();
            });
            return;
        }
        theme::label(c, r, label, tint, size::LABEL);
    }

    fn on_press(&mut self, store: &Store) -> Option<Action> {
        // Remember exactly what was on the key: the release must answer the
        // same request, shown the same way, with the same action.
        // Armed, and shown armed: never accept a touch on a key that still
        // looks dim.
        // A dimmed Allow once (request not fully shown) takes no press.
        let disabled = self.decision == T3Decision::Accept && self.blocked();
        self.pressed = (self.armed(store) && self.drawn_armed.get() && !disabled)
            .then(|| self.press_identity(store));
        None
    }

    fn on_cancel(&mut self, _store: &Store) -> Option<Action> {
        self.pressed = None;
        None
    }

    fn on_release(&mut self, store: &Store) -> Option<Action> {
        let pressed = self.pressed.take()?;
        let request_id = text(store, key::T3_APPROVAL_REQUEST_ID);
        let now = self.press_identity(store);
        if pressed != now || request_id.is_empty() || !self.armed(store) {
            return None;
        }
        let thread_id = text(store, key::T3_APPROVAL_THREAD_ID);
        if thread_id.is_empty() {
            return None;
        }
        if self.blocked() {
            return (self.decision == T3Decision::AcceptForSession)
                .then_some(Action::T3OpenThread(thread_id));
        }
        if !approval_kind_is_answerable(store.text(key::T3_APPROVAL_KIND).unwrap_or("")) {
            return None;
        }
        Some(Action::T3(T3Command::Respond {
            thread_id,
            request_id,
            decision: self.decision,
        }))
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        any_dirty(store, &APPROVAL_KEYS) || self.armed(store) != self.drawn_armed.get()
    }
}

/// Opens the thread whose request needs the app (questions, sign-in).
pub(crate) struct T3OpenRequestButton;

impl ButtonBackend for T3OpenRequestButton {
    fn chrome(&self, _store: &Store) -> Chrome {
        Chrome::Filled(color::ACCENT_FILL)
    }

    fn draw_content(&self, c: &Context, r: &Region, _store: &Store) {
        theme::label(c, r, "Answer in T3", color::TEXT, size::LABEL);
    }

    fn on_press(&mut self, store: &Store) -> Option<Action> {
        let thread_id = text(store, key::T3_APPROVAL_THREAD_ID);
        (!thread_id.is_empty()).then_some(Action::T3OpenThread(thread_id))
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn provider_marks() {
        use super::provider_mark;
        assert_eq!(provider_mark("claudeAgent/claude-opus-5-5"), Some("provider_claude"));
        assert_eq!(provider_mark("codex/gpt-6.3-astra"), Some("provider_openai"));
        assert_eq!(provider_mark("pi/vllm/pennyroyal"), Some("provider_pi"));
        assert_eq!(provider_mark("google-antigravity/gemini-3.5-pro"), Some("provider_antigravity"));
        assert_eq!(provider_mark("anthropic/claude-opus-5-5"), Some("provider_claude"));
        assert_eq!(provider_mark("openai-codex/gpt-6-astra"), Some("provider_openai"));
        assert_eq!(provider_mark("grok/grok-build"), None);
    }

    use super::*;

    #[test]
    fn runtime_choices_follow_supported_modes() {
        let mut store = Store::new();
        store.set(key::T3_RUNTIME_MODES, crate::store::Value::Text("approval-required,full-access".into())).unwrap();
        assert!(T3RuntimeChoice::new("full-access").supported(&store));
        assert!(!T3RuntimeChoice::new("auto").supported(&store));
    }

    #[test]
    fn approval_answers_only_what_was_pressed() {
        use crate::store::Value;
        let set = |store: &mut Store, k: &str, v: &str| store.set(k, Value::Text(v.into())).unwrap();
        let mut store = Store::new();
        set(&mut store, key::T3_APPROVAL_REQUEST_ID, "req-1");
        set(&mut store, key::T3_APPROVAL_THREAD_ID, "thread-1");
        set(&mut store, key::T3_APPROVAL_KIND, "command");
        set(&mut store, key::T3_APPROVAL_DETAIL, "ls");
        let mut allow = T3ApprovalButton::new(T3Decision::Accept);
        // Not armed yet: a press does nothing.
        allow.drawn_armed.set(allow.armed(&store));
        allow.on_press(&store);
        assert!(allow.on_release(&store).is_none());
        std::thread::sleep(ARM_DELAY + std::time::Duration::from_millis(50));
        // Armed: press + release answers.
        allow.drawn_armed.set(allow.armed(&store));
        allow.on_press(&store);
        assert!(matches!(allow.on_release(&store), Some(Action::T3(T3Command::Respond { .. }))));
        // The details change under the finger: the release answers nothing.
        allow.drawn_armed.set(allow.armed(&store));
        allow.on_press(&store);
        set(&mut store, key::T3_APPROVAL_DETAIL, "rm -rf /");
        assert!(allow.on_release(&store).is_none());
        // Armed but not yet drawn armed: ignored.
        set(&mut store, key::T3_APPROVAL_DETAIL, "ls -la");
        std::thread::sleep(ARM_DELAY + std::time::Duration::from_millis(50));
        allow.drawn_armed.set(false);
        allow.on_press(&store);
        assert!(allow.on_release(&store).is_none());
        // The thread changes under the finger (same request id and text).
        std::thread::sleep(ARM_DELAY + std::time::Duration::from_millis(50));
        allow.drawn_armed.set(allow.armed(&store));
        allow.on_press(&store);
        set(&mut store, key::T3_APPROVAL_THREAD_ID, "thread-2");
        assert!(allow.on_release(&store).is_none());
        // The key moves away and back under a held finger: the press lapses
        // for good.
        set(&mut store, key::T3_APPROVAL_THREAD_ID, "thread-1");
        let at = |left: f64| Region { left, width: 200.0, height: 60, y_shift: 0.0 };
        allow.prepare(&at(1000.0), &store);
        allow.armed(&store); // starts the delay, as a draw would
        std::thread::sleep(ARM_DELAY + std::time::Duration::from_millis(50));
        allow.drawn_armed.set(allow.armed(&store));
        allow.on_press(&store);
        assert!(allow.pressed.is_some());
        allow.prepare(&at(700.0), &store);
        allow.prepare(&at(1000.0), &store);
        allow.armed(&store);
        std::thread::sleep(ARM_DELAY + std::time::Duration::from_millis(50));
        allow.drawn_armed.set(allow.armed(&store));
        assert!(allow.on_release(&store).is_none());
        // A dimmed Allow once (request not fully shown) never takes a press.
        set(&mut store, key::T3_APPROVAL_DETAIL, "ls");
        APPROVAL_TRUNCATED.store(true, std::sync::atomic::Ordering::Relaxed);
        allow.armed(&store);
        std::thread::sleep(ARM_DELAY + std::time::Duration::from_millis(50));
        allow.drawn_armed.set(allow.armed(&store));
        allow.on_press(&store);
        assert!(allow.pressed.is_none());
        assert!(!allow.shows_pressed(&store));
        APPROVAL_TRUNCATED.store(false, std::sync::atomic::Ordering::Relaxed);
        // A held press stops looking pressed once the key moves.
        allow.on_press(&store);
        assert!(allow.shows_pressed(&store));
        allow.prepare(&at(700.0), &store);
        assert!(!allow.shows_pressed(&store));
        allow.on_cancel(&store);
        allow.prepare(&at(1000.0), &store);
        allow.armed(&store);
        std::thread::sleep(ARM_DELAY + std::time::Duration::from_millis(50));
        allow.drawn_armed.set(allow.armed(&store));
        // Sliding off cancels.
        std::thread::sleep(ARM_DELAY + std::time::Duration::from_millis(50));
        allow.drawn_armed.set(allow.armed(&store));
        allow.on_press(&store);
        allow.on_cancel(&store);
        assert!(allow.on_release(&store).is_none());
    }

    #[test]
    fn formats_token_counts() {
        assert_eq!(format_tokens(145_177.0), "145k");
        assert_eq!(format_tokens(1_000_000.0), "1M");
        assert_eq!(format_tokens(200_000.0), "200k");
        assert_eq!(format_tokens(1_500_000.0), "1.5M");
        assert_eq!(format_tokens(950.0), "950");
    }

    #[test]
    fn formats_time_until_reset() {
        let now = Utc::now().timestamp_millis() as f64;
        assert_eq!(format_until(now + 30.0 * 60_000.0), "30m");
        assert_eq!(format_until(now + 5.0 * 3_600_000.0 + 1000.0), "5h");
        assert_eq!(format_until(now + 135.0 * 60_000.0 + 1000.0), "2h 15m");
        assert_eq!(format_until(now + 3.0 * 86_400_000.0 + 1000.0), "3d");
        assert_eq!(format_until(now + 29.0 * 3_600_000.0 + 1000.0), "1d 5h");
        assert_eq!(format_until(now - 1.0), "1m");
    }
}
