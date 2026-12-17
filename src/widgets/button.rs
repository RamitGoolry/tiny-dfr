use std::{
    fs::File,
    path::{Path, PathBuf},
};

use anyhow::{anyhow, Result};
use cairo::{Antialias, Context, Format, ImageSurface};
use freedesktop_icons::lookup;
use input_linux::Key;
use librsvg_rebind::{prelude::HandleExt, Handle, Rectangle};

use drm::control::ClipRect;

use crate::action::{Action, Edge};
use crate::config::{ButtonConfig, Config};
use crate::store::{key, Store};
use crate::widgets::{ButtonBackend, Region};
use crate::theme::{self, size, Align};
use crate::{dbg_ts, DEFAULT_ICON_SIZE};

pub(crate) enum ButtonImage {
    Text(String),
    Svg(Handle),
    Bitmap(ImageSurface),
}

/// Shared interactive button UI: the chrome box plus the transient press
/// highlight (`active`, governed by `sticky`). The behavior — what it draws and
/// what it emits — lives in the `backend`.
pub(crate) struct Button {
    pub(crate) changed: bool,
    pub(crate) active: bool,
    /// A local latch: when set, a press toggles `active` and it stays after
    /// release. Always false for now (no config yet) — preserving today's
    /// transient-only highlight.
    sticky: bool,
    backend: Box<dyn ButtonBackend>,
}

/// The default button behavior: render a static image and emit configured keys
/// on press/release, or open a modal layer instead of sending a key.
pub(crate) struct DapContinuePauseButton {
    continue_icon: ButtonImage,
    pause_icon: ButtonImage,
    icon_width: f64,
    icon_height: f64,
}

pub(crate) struct PiModelButton;
pub(crate) struct PiThinkingButton;
/// Pi's workflow mode, with the mode's own glyph; tap toggles it.
pub(crate) struct PiWorkflowModeButton {
    icons: [ButtonImage; 3],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkflowModePresentation {
    Plan,
    Build,
    Auto,
    Unknown,
}

fn workflow_mode_presentation(mode: &str) -> WorkflowModePresentation {
    match mode {
        "plan" => WorkflowModePresentation::Plan,
        "build" => WorkflowModePresentation::Build,
        "auto" => WorkflowModePresentation::Auto,
        _ => WorkflowModePresentation::Unknown,
    }
}

pub(crate) struct KeyButton {
    keys: Vec<Key>,
    content: ButtonImage,
    icon_width: f64,
    icon_height: f64,
    /// If set, pressing this button opens the named layer as a momentary modal
    /// (e.g. a slider) instead of sending its keys.
    open_layer: Option<String>,
    /// If set, pressing this button opens the named full-bar transient layer.
    push_layer: Option<String>,
    /// If set, pressing this button closes the current transient layer.
    pop_layer: bool,
    /// If set, pressing this button sends a one-shot action to the local nvim bridge.
    nvim_action: Option<String>,
    /// Send `nvim_action` on release inside the key (sliding off cancels),
    /// for consequential actions such as terminate or run query.
    commit_on_release: bool,
    /// What a commit-on-release key would act on, captured at touch-down.
    pressed_target: Option<String>,
    /// A shorter caption to try before falling back to the icon alone.
    short_caption: Option<String>,
    /// Send the buffer and DB connection seen at touch-down with the
    /// action, so Neovim itself refuses if the query's target moved.
    expect_query_target: bool,
    /// If set, pressing this button launches an app command.
    launch: Option<String>,
    /// Text-label size (labels shrink below it only when they don't fit).
    label_size: f64,
    /// A short label drawn beside the icon (icon buttons only).
    caption: Option<String>,
    /// Draw without a key shape (e.g. launcher icons).
    plain: bool,
    /// Caption font size; 0 = the default (shrinks to fit).
    caption_font: f64,
    /// Draw the icon as a single-colour glyph in this colour.
    tint: Option<theme::Rgb>,
    /// Caption colour; default primary text.
    caption_tint: Option<theme::Rgb>,
}

fn try_load_svg(path: &str) -> Result<ButtonImage> {
    Ok(ButtonImage::Svg(
        Handle::from_file(path).map_err(|_| anyhow!("failed to load image"))?,
    ))
}

/// Re-centres an app icon on its visible artwork, so icons drawn with
/// different transparent margins (and square vs round silhouettes) come out
/// the same optical size. Square artwork gets a little more margin than
/// round, since a full square reads larger than a circle of the same width.
fn trim_to_visible(surf: &mut ImageSurface) -> Option<ImageSurface> {
    let (w, h) = (surf.width() as usize, surf.height() as usize);
    let stride = surf.stride() as usize;
    let data = surf.data().ok()?;
    let alpha = |x: usize, y: usize| data[y * stride + x * 4 + 3];
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
    let mut opaque = 0usize;
    for y in 0..h {
        for x in 0..w {
            if alpha(x, y) > 128 {
                opaque += 1;
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    if x1 < x0 || y1 < y0 {
        return None;
    }
    let (bw, bh) = ((x1 - x0 + 1) as f64, (y1 - y0 + 1) as f64);
    let fill = opaque as f64 / (bw * bh);
    // A circle fills ~0.785 of its box; scale squares down to match.
    let side = bw.max(bh) * (fill / 0.785).sqrt().clamp(1.0, 1.06);
    drop(data);
    let out = ImageSurface::create(Format::ARgb32, w as i32, h as i32).ok()?;
    let c = Context::new(&out).ok()?;
    let scale = w as f64 / side;
    c.translate(w as f64 / 2.0, h as f64 / 2.0);
    c.scale(scale, scale);
    c.translate(-(x0 as f64 + bw / 2.0), -(y0 as f64 + bh / 2.0));
    c.set_source_surface(&*surf, 0.0, 0.0).ok()?;
    c.paint().ok()?;
    drop(c);
    Some(out)
}

fn try_load_png(path: impl AsRef<Path>, icon_width: i32, icon_height: i32) -> Result<ButtonImage> {
    let mut file = File::open(path)?;
    let surf = ImageSurface::create_from_png(&mut file)?;
    if surf.height() == icon_height && surf.width() == icon_width {
        return Ok(ButtonImage::Bitmap(surf));
    }
    let resized = ImageSurface::create(Format::ARgb32, icon_width, icon_height).unwrap();
    let c = Context::new(&resized).unwrap();
    c.scale(
        icon_width as f64 / surf.width() as f64,
        icon_height as f64 / surf.height() as f64,
    );
    c.set_source_surface(surf, 0.0, 0.0).unwrap();
    c.set_antialias(Antialias::Best);
    c.paint().unwrap();
    Ok(ButtonImage::Bitmap(resized))
}

pub(crate) fn try_load_image(
    name: impl AsRef<str>,
    theme: Option<impl AsRef<str>>,
    icon_width: i32,
    icon_height: i32,
) -> Result<ButtonImage> {
    let name = name.as_ref();
    let locations;

    // Load list of candidate locations
    if Path::new(name).is_absolute() {
        locations = vec![PathBuf::from(name)];
    } else if let Some(theme) = theme {
        // Freedesktop icons
        let theme = theme.as_ref();
        let candidates = vec![
            lookup(name)
                .with_cache()
                .with_theme(theme)
                .with_size(icon_height as u16)
                .force_svg()
                .find(),
            lookup(name)
                .with_cache()
                .with_theme(theme)
                .force_svg()
                .find(),
        ];

        // .flatten() removes `None` and unwraps `Some` values
        locations = candidates.into_iter().flatten().collect();
    } else {
        // Standard file icons
        #[allow(unused_mut)]
        let mut standard = vec![
            PathBuf::from(format!("/etc/tiny-dfr/{name}.svg")),
            PathBuf::from(format!("/etc/tiny-dfr/{name}.png")),
            PathBuf::from(format!("/usr/share/tiny-dfr/{name}.svg")),
            PathBuf::from(format!("/usr/share/tiny-dfr/{name}.png")),
        ];
        // Previews render the repo's icons, not whatever is installed.
        #[cfg(test)]
        {
            let repo = concat!(env!("CARGO_MANIFEST_DIR"), "/share/tiny-dfr");
            standard.insert(0, PathBuf::from(format!("{repo}/{name}.png")));
            standard.insert(0, PathBuf::from(format!("{repo}/{name}.svg")));
        }
        locations = standard;
    };

    // Try to load each candidate
    let mut last_err = anyhow!("no suitable icon path was found"); // in case locations is empty

    for location in locations {
        let result = match location.extension().and_then(|s| s.to_str()) {
            Some("png") => try_load_png(&location, icon_width, icon_height),
            Some("svg") => try_load_svg(
                location
                    .to_str()
                    .ok_or(anyhow!("image path is not unicode"))?,
            ),
            _ => Err(anyhow!("invalid file extension")),
        };

        match result {
            Ok(image) => return Ok(image),
            Err(err) => {
                last_err = err.context(format!("while loading path {}", location.display()));
            }
        };
    }

    // if function hasn't returned by now, all sources have been exhausted
    Err(last_err.context(format!("failed loading all possible paths for icon {name}")))
}

impl DapContinuePauseButton {
    pub(crate) fn new() -> Result<DapContinuePauseButton> {
        let icon_width = 34;
        let icon_height = 34;
        Ok(DapContinuePauseButton {
            continue_icon: try_load_image("debug_continue", None::<&str>, icon_width, icon_height)?,
            pause_icon: try_load_image("debug_pause", None::<&str>, icon_width, icon_height)?,
            icon_width: icon_width as f64,
            icon_height: icon_height as f64,
        })
    }

    fn running(store: &Store) -> bool {
        store.text(key::NVIM_DAP_STATE).unwrap_or("") == "running"
    }

}

impl ButtonBackend for DapContinuePauseButton {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        // The play / pause glyphs need no words.
        let icon = if Self::running(store) {
            &self.pause_icon
        } else {
            &self.continue_icon
        };
        let x = r.left + ((r.width - self.icon_width) / 2.0).round();
        let y = r.y_shift + ((r.height as f64 - self.icon_height) / 2.0).round();
        draw_tinted(c, icon, x, y, self.icon_width, self.icon_height, Some(theme::color::TEXT));
    }

    fn on_press(&mut self, store: &Store) -> Option<Action> {
        if Self::running(store) {
            Some(Action::NvimBridge("dap.pause".to_string()))
        } else {
            Some(Action::NvimBridge("dap.continue".to_string()))
        }
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        store.is_dirty(key::NVIM_DAP_STATE).unwrap_or(false)
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn pi_bridge(action: &str, keys: &[Key], edge: Edge) -> Option<Action> {
    Some(Action::AppBridge {
        app: "pi".to_string(),
        action: action.to_string(),
        fallback_keys: keys.to_vec(),
        edge,
    })
}

fn pi_running(store: &Store) -> bool {
    store.bool(key::PI_RUNNING).unwrap_or(false)
}

/// "claude-opus-5-5" -> "Opus 5.5" when Pi gives no display name.
fn pi_model_label(store: &Store) -> String {
    let name = store.text(key::PI_MODEL_NAME).unwrap_or("");
    if !name.is_empty() {
        return name.strip_prefix("Claude ").unwrap_or(name).to_string();
    }
    let id = store.text(key::PI_MODEL).unwrap_or("");
    let id = id.strip_prefix("claude-").unwrap_or(id);
    let mut words: Vec<String> = Vec::new();
    for part in id.split('-') {
        match (words.last_mut(), part.parse::<u32>()) {
            // Join version digits: "5", "5" -> "5.5".
            (Some(last), Ok(_)) if last.chars().all(|ch| ch.is_ascii_digit() || ch == '.') => {
                last.push('.');
                last.push_str(part);
            }
            _ if part.chars().all(|ch| ch.is_ascii_digit()) && part.len() >= 6 => {} // date stamps
            _ => words.push(capitalize(part)),
        }
    }
    words.join(" ")
}

/// Run state; Stop (Escape fallback) while Pi is working.
#[derive(Default)]
pub(crate) struct PiStopButton {
    /// Pressed while Pi was running: only then may the release stop it.
    pressed_running: bool,
    /// Which Pi (terminal process and pane) was under the finger.
    pressed_target: Option<String>,
}

fn pi_target(store: &Store) -> String {
    store.identity(&[
        key::TERMINAL_APP_PID,
        key::TERMINAL_TMUX_SESSION,
        key::TERMINAL_TMUX_WINDOW,
        key::TERMINAL_TMUX_PANE_INDEX,
    ])
}

const PI_ABORT_KEYS: [Key; 1] = [Key::Esc];

impl ButtonBackend for PiStopButton {
    fn chrome(&self, store: &Store) -> theme::Chrome {
        if pi_running(store) {
            theme::Chrome::Key
        } else {
            theme::Chrome::Plain
        }
    }

    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        if store.text(key::PI_MODEL).unwrap_or("").is_empty() {
            theme::label(c, r, "Pi", theme::color::TEXT_DIM, size::LABEL);
        } else if pi_running(store) {
            crate::widgets::t3code::icon_and_label(c, r, 18.0, "Stop", theme::color::TEXT, |cx, cy| {
                theme::set(c, theme::color::RED);
                theme::rounded_rect(c, cx - 9.0, cy - 9.0, 18.0, 18.0, 3.0);
                c.fill().unwrap();
            });
        } else {
            crate::widgets::t3code::icon_and_label(c, r, 20.0, "Ready", theme::color::TEXT, |cx, cy| {
                crate::widgets::t3code::check_mark(c, cx, cy, 20.0, theme::color::GREEN)
            });
        }
    }

    fn on_press(&mut self, store: &Store) -> Option<Action> {
        // Stop commits on release inside the key, so sliding off cancels.
        self.pressed_running = pi_running(store);
        self.pressed_target = Some(pi_target(store));
        None
    }

    fn on_release(&mut self, store: &Store) -> Option<Action> {
        let release = pi_bridge("agent.abort", &PI_ABORT_KEYS, Edge::Release)?;
        let same_pi = self.pressed_target.take().as_deref() == Some(pi_target(store).as_str());
        if !std::mem::take(&mut self.pressed_running) || !pi_running(store) || !same_pi {
            return None;
        }
        let press = pi_bridge("agent.abort", &PI_ABORT_KEYS, Edge::Press)?;
        Some(Action::Sequence(vec![press, release]))
    }

    fn on_cancel(&mut self, _store: &Store) -> Option<Action> {
        // Nothing was sent on touch-down, so there is nothing to undo.
        self.pressed_running = false;
        self.pressed_target = None;
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        store.is_dirty(key::PI_RUNNING).unwrap_or(false) || store.is_dirty(key::PI_MODEL).unwrap_or(false)
    }
}

const PI_MODEL_KEYS: [Key; 2] = [Key::LeftCtrl, Key::L];

impl ButtonBackend for PiModelButton {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let label = pi_model_label(store);
        let (label, tint) = if label.is_empty() {
            ("Model".to_string(), theme::color::TEXT_DIM)
        } else {
            (label, theme::color::TEXT)
        };
        // Who makes the model (Pi runs many); Pi's own mark otherwise.
        let hint = format!(
            "{}/{}",
            store.text(key::PI_PROVIDER).unwrap_or(""),
            store.text(key::PI_MODEL).unwrap_or("")
        );
        let mark = match crate::widgets::t3code::provider_mark(&hint) {
            Some(m) => Some(m),
            None if !label.is_empty() && tint == theme::color::TEXT => Some("provider_pi"),
            None => None,
        };
        crate::widgets::t3code::draw_model_key(c, r, mark, &label, tint);
    }

    fn on_press(&mut self, _store: &Store) -> Option<Action> {
        pi_bridge("model.select", &PI_MODEL_KEYS, Edge::Press)
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        pi_bridge("model.select", &PI_MODEL_KEYS, Edge::Release)
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        store.is_dirty(key::PI_MODEL).unwrap_or(false)
            || store.is_dirty(key::PI_MODEL_NAME).unwrap_or(false)
            || store.is_dirty(key::PI_PROVIDER).unwrap_or(false)
    }
}

const PI_THINKING_KEYS: [Key; 2] = [Key::LeftShift, Key::Tab];

/// Thinking level as a row of filled pips plus its name; tap cycles it.
/// A small circular arrow at the key's trailing edge: tapping cycles the
/// value. Returns the region left for the content.
fn cycle_mark(c: &Context, r: &Region) -> Region {
    // Two opposing curved arrows (the "cycle" glyph), so it can't be
    // mistaken for reload.
    use std::f64::consts::PI;
    let cx = r.left + r.width - theme::PAD - 10.0;
    let cy = r.y_shift + r.height as f64 / 2.0;
    let rad = 9.0;
    c.save().unwrap();
    theme::set(c, theme::color::TEXT_2);
    c.set_line_width(2.2);
    c.set_line_cap(cairo::LineCap::Round);
    c.set_line_join(cairo::LineJoin::Round);
    for start in [PI * 1.08, PI * 0.08] {
        let end = start + PI * 0.72;
        c.new_sub_path();
        c.arc(cx, cy, rad, start, end);
        c.stroke().unwrap();
        // Arrowhead at the arc's end, along the clockwise tangent.
        let (hx, hy) = (cx + rad * end.cos(), cy + rad * end.sin());
        let (tx, ty) = (-end.sin(), end.cos());
        let (nx, ny) = (end.cos(), end.sin());
        let (back, side) = (4.5, 3.5);
        c.move_to(hx - tx * back + nx * side, hy - ty * back + ny * side);
        c.line_to(hx, hy);
        c.line_to(hx - tx * back - nx * side, hy - ty * back - ny * side);
        c.stroke().unwrap();
    }
    c.restore().unwrap();
    Region { width: r.width - 28.0, ..*r }
}

impl ButtonBackend for PiThinkingButton {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let r = &cycle_mark(c, r);
        const LEVELS: [&str; 6] = ["off", "minimal", "low", "medium", "high", "xhigh"];
        let thinking = store.text(key::PI_THINKING).unwrap_or("");
        let level = LEVELS.iter().position(|l| *l == thinking);
        let value = match thinking {
            "" => "Effort".to_string(),
            "xhigh" => "Effort · Max".to_string(),
            "off" => "Effort · Off".to_string(),
            other => format!("Effort · {}", capitalize(other)),
        };
        c.save().unwrap();
        // The value says the level; the cycle mark says a tap changes it.
        c.set_font_size(size::LABEL);
        let value = theme::ellipsize(c, &value, r.width - theme::PAD * 2.0);
        let total = theme::text_width(c, &value);
        let x = r.left + ((r.width - total) / 2.0).round();
        let tint = if level.is_some() { theme::color::TEXT } else { theme::color::TEXT_DIM };
        theme::draw_text(c, r, x, total, &value, tint, Align::Left);
        c.restore().unwrap();
    }

    fn on_press(&mut self, _store: &Store) -> Option<Action> {
        pi_bridge("thinking.cycle", &PI_THINKING_KEYS, Edge::Press)
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        pi_bridge("thinking.cycle", &PI_THINKING_KEYS, Edge::Release)
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        store.is_dirty(key::PI_THINKING).unwrap_or(false)
    }
}

impl PiWorkflowModeButton {
    pub(crate) fn new() -> Result<PiWorkflowModeButton> {
        let load = |name: &str| try_load_image(name, None::<&str>, 48, 48);
        Ok(PiWorkflowModeButton {
            icons: [load("pi_plan")?, load("pi_build")?, load("pi_auto")?],
        })
    }
}

const PI_MODE_KEYS: [Key; 3] = [Key::LeftCtrl, Key::LeftShift, Key::M];

impl ButtonBackend for PiWorkflowModeButton {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let r = &cycle_mark(c, r);
        // Monochrome glyph + name; amber only for Auto, the mode that acts
        // without asking.
        let (value, icon, tint) = match workflow_mode_presentation(
            store.text(key::PI_WORKFLOW_MODE).unwrap_or(""),
        ) {
            WorkflowModePresentation::Plan => ("Plan", Some(0), theme::color::TEXT),
            WorkflowModePresentation::Build => ("Build", Some(1), theme::color::TEXT),
            WorkflowModePresentation::Auto => ("Auto", Some(2), theme::color::AMBER),
            WorkflowModePresentation::Unknown => ("Mode", None, theme::color::TEXT_DIM),
        };
        let size = 28.0;
        // "Mode · Build": a setting, not a Build command.
        let value = format!("Mode · {value}");
        crate::widgets::t3code::icon_and_label(c, r, size, &value, theme::color::TEXT, |cx, cy| {
            if let Some(i) = icon {
                draw_tinted(c, &self.icons[i], cx - size / 2.0, cy - size / 2.0, size, size, Some(tint));
            }
        });
    }

    fn on_press(&mut self, _store: &Store) -> Option<Action> {
        pi_bridge("workflow.toggle", &PI_MODE_KEYS, Edge::Press)
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        pi_bridge("workflow.toggle", &PI_MODE_KEYS, Edge::Release)
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        store.is_dirty(key::PI_WORKFLOW_MODE).unwrap_or(false)
    }
}

/// Pi's context window use, as a meter.
pub(crate) struct PiContextGauge;

impl crate::widgets::IndicatorBackend for PiContextGauge {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let percent = store.number(key::PI_CONTEXT_PERCENT).unwrap_or(-1.0);
        let tokens = store.number(key::PI_CONTEXT_TOKENS).unwrap_or(0.0);
        let (value, fraction) = if percent < 0.0 {
            ("—".to_string(), None)
        } else if tokens > 0.0 {
            (
                format!("{percent:.0}% · {}", crate::widgets::t3code::format_tokens(tokens)),
                Some(percent / 100.0),
            )
        } else {
            (format!("{percent:.0}%"), Some(percent / 100.0))
        };
        crate::widgets::t3code::draw_meter(c, r, "Context", &value, fraction.map(|f| f.clamp(0.0, 1.0)));
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        store.is_dirty(key::PI_CONTEXT_PERCENT).unwrap_or(false)
            || store.is_dirty(key::PI_CONTEXT_TOKENS).unwrap_or(false)
    }
}

/// Shows the active MPRIS player's playback rate and steps it on press.
pub(crate) struct MediaRateButton;

impl MediaRateButton {
    pub(crate) fn new() -> Result<MediaRateButton> {
        Ok(MediaRateButton)
    }
}

fn format_rate(rate: f64) -> String {
    let rate = (rate * 100.0).round() / 100.0;
    format!("{rate}×")
}

impl ButtonBackend for MediaRateButton {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        // Tapping cycles the rate, like Pi's Effort and Mode.
        let r = &cycle_mark(c, r);
        let label = format_rate(store.number(key::MEDIA_ACTIVE_RATE).unwrap_or(1.0));
        c.save().unwrap();
        c.set_font_size(27.0);
        let extents = c.text_extents(&label).unwrap();
        let text_x =
            r.left + (r.width / 2.0 - extents.width() / 2.0 - extents.x_bearing()).round();
        let text_y = r.y_shift
            + (r.height as f64 / 2.0 - extents.height() / 2.0 - extents.y_bearing()).round();
        theme::set(c, theme::color::TEXT);
        c.move_to(text_x, text_y);
        c.show_text(&label).unwrap();
        c.restore().unwrap();
    }

    fn on_press(&mut self, _store: &Store) -> Option<Action> {
        Some(Action::MediaCycleRate)
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        store.is_dirty(key::MEDIA_ACTIVE_RATE).unwrap_or(false)
    }
}

impl KeyButton {
    pub(crate) fn new_text(
        text: String,
        keys: Vec<Key>,
        open_layer: Option<String>,
        push_layer: Option<String>,
        pop_layer: bool,
    ) -> KeyButton {
        KeyButton {
            keys,
            content: ButtonImage::Text(text),
            icon_width: 0.0,
            icon_height: 0.0,
            open_layer,
            push_layer,
            pop_layer,
            nvim_action: None,
            commit_on_release: false,
            pressed_target: None,
            short_caption: None,
            expect_query_target: false,
            caption_tint: None,
            launch: None,
            label_size: theme::size::LABEL,
            caption: None,
            caption_font: 0.0,
            tint: None,
            plain: false,
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_icon(
        path: impl AsRef<str>,
        theme: Option<impl AsRef<str>>,
        keys: Vec<Key>,
        icon_width: i32,
        icon_height: i32,
        open_layer: Option<String>,
        push_layer: Option<String>,
        pop_layer: bool,
    ) -> Result<KeyButton> {
        let content = try_load_image(path, theme, icon_width, icon_height)?;
        Ok(KeyButton {
            keys,
            content,
            icon_width: icon_width as f64,
            icon_height: icon_height as f64,
            open_layer,
            push_layer,
            pop_layer,
            nvim_action: None,
            commit_on_release: false,
            pressed_target: None,
            short_caption: None,
            expect_query_target: false,
            caption_tint: None,
            launch: None,
            label_size: theme::size::LABEL,
            caption: None,
            caption_font: 0.0,
            tint: None,
            plain: false,
        })
    }

    pub(crate) fn new_nvim_action_icon(
        icon: impl AsRef<str>,
        action: impl Into<String>,
    ) -> Result<KeyButton> {
        let icon_width = DEFAULT_ICON_SIZE;
        let icon_height = DEFAULT_ICON_SIZE;
        Ok(KeyButton {
            keys: Vec::new(),
            content: try_load_image(icon, None::<&str>, icon_width, icon_height)?,
            icon_width: icon_width as f64,
            icon_height: icon_height as f64,
            open_layer: None,
            push_layer: None,
            pop_layer: false,
            nvim_action: Some(action.into()),
            commit_on_release: false,
            pressed_target: None,
            short_caption: None,
            expect_query_target: false,
            caption_tint: None,
            launch: None,
            label_size: theme::size::LABEL,
            caption: None,
            caption_font: 0.0,
            tint: None,
            plain: false,
        })
    }

    pub(crate) fn new_launch_text(text: impl Into<String>, launch: impl Into<String>) -> KeyButton {
        KeyButton {
            keys: Vec::new(),
            content: ButtonImage::Text(text.into()),
            icon_width: 0.0,
            icon_height: 0.0,
            open_layer: None,
            push_layer: None,
            pop_layer: false,
            nvim_action: None,
            commit_on_release: false,
            pressed_target: None,
            short_caption: None,
            expect_query_target: false,
            caption_tint: None,
            launch: Some(launch.into()),
            label_size: theme::size::LABEL,
            caption: None,
            caption_font: 0.0,
            tint: None,
            plain: false,
        }
    }

    pub(crate) fn new_launch_icon(
        icon: impl AsRef<str>,
        theme: Option<impl AsRef<str>>,
        launch: impl Into<String>,
        icon_width: i32,
        icon_height: i32,
    ) -> Result<KeyButton> {
        let content = match try_load_image(icon, theme, icon_width, icon_height)? {
            ButtonImage::Bitmap(mut surf) => {
                ButtonImage::Bitmap(trim_to_visible(&mut surf).unwrap_or(surf))
            }
            other => other,
        };
        Ok(KeyButton {
            keys: Vec::new(),
            content,
            icon_width: icon_width as f64,
            icon_height: icon_height as f64,
            open_layer: None,
            push_layer: None,
            pop_layer: false,
            nvim_action: None,
            commit_on_release: false,
            pressed_target: None,
            short_caption: None,
            expect_query_target: false,
            caption_tint: None,
            launch: Some(launch.into()),
            label_size: theme::size::LABEL,
            caption: None,
            caption_font: 0.0,
            tint: None,
            plain: false,
        })
    }

    fn render(
        &self,
        c: &Context,
        height: i32,
        button_left_edge: f64,
        button_width: u64,
        y_shift: f64,
    ) {
        match &self.content {
            ButtonImage::Text(text) => {
                let region = Region {
                    left: button_left_edge,
                    width: button_width as f64,
                    height,
                    y_shift,
                };
                if text == "×" {
                    // A drawn cross: optically centred, unlike the glyph.
                    let cx = button_left_edge + button_width as f64 / 2.0;
                    let cy = y_shift + height as f64 / 2.0;
                    let arm = 9.0;
                    theme::set(c, theme::color::TEXT);
                    c.set_line_width(3.0);
                    c.set_line_cap(cairo::LineCap::Round);
                    c.move_to(cx - arm, cy - arm);
                    c.line_to(cx + arm, cy + arm);
                    c.move_to(cx + arm, cy - arm);
                    c.line_to(cx - arm, cy + arm);
                    c.stroke().unwrap();
                    return;
                }
                // All-lowercase words ("esc") have no cap height to centre
                // on and read low: lift them a little.
                let lift = if text.chars().all(|ch| !ch.is_uppercase()) { 2.0 } else { 0.0 };
                let region = Region { y_shift: y_shift - lift, ..region };
                theme::label(c, &region, text, theme::color::TEXT, self.label_size);
            }
            ButtonImage::Svg(_) | ButtonImage::Bitmap(_) => {
                let x =
                    button_left_edge + (button_width as f64 / 2.0 - self.icon_width / 2.0).round();
                let y = y_shift + ((height as f64 - self.icon_height) / 2.0).round();
                self.draw_icon(c, x, y);
            }
        }
    }
}

impl KeyButton {

    /// Show `caption` beside the icon (dropped when the key is too narrow).
    pub(crate) fn with_caption(mut self, caption: impl Into<String>) -> KeyButton {
        self.caption = Some(caption.into());
        self
    }

    /// Draw the icon as a one-colour glyph (Touch Bar icons are monochrome;
    /// colour only for meaning, e.g. red for stop).
    /// Act on release inside the key instead of on touch-down.
    /// The Neovim instance, debug session and database connections an
    /// action would land on: if any change while the key is held, the
    /// release does nothing.
    fn nvim_target(store: &Store) -> String {
        store.identity(&[
            key::TERMINAL_NVIM_PID,
            key::NVIM_PID,
            key::NVIM_BRIDGE_SOCKET,
            key::NVIM_DAP_SESSION,
            key::NVIM_DBUI_CONNECTIONS_JSON,
            // The buffer a query would run from.
            key::NVIM_FILE,
        ]) + &Self::query_target(store).map(|(b, k)| format!("\u{1f}{b}\u{1f}{k}")).unwrap_or_default()
    }

    /// The current buffer number and its DB connection key ("" if none),
    /// as the Neovim bridge last reported them.
    fn query_target(store: &Store) -> Option<(i64, String)> {
        let extras: serde_json::Value =
            serde_json::from_str(store.text(key::NVIM_EXTRAS_JSON).ok()?).ok()?;
        let buffer = extras.pointer("/db/buffer")?.as_i64()?;
        let db = extras.pointer("/db/key").and_then(|k| k.as_str()).unwrap_or("").to_string();
        Some((buffer, db))
    }

    /// Run query: also have Neovim check the target when it runs.
    pub(crate) fn expect_query_target(mut self) -> KeyButton {
        self.expect_query_target = true;
        self
    }

    /// The caption to use when the full one doesn't fit.
    pub(crate) fn with_short_caption(mut self, short: &str) -> KeyButton {
        self.short_caption = Some(short.to_string());
        self
    }

    pub(crate) fn commit_on_release(mut self) -> KeyButton {
        self.commit_on_release = true;
        self
    }

    pub(crate) fn caption_tint(mut self, color: theme::Rgb) -> KeyButton {
        self.caption_tint = Some(color);
        self
    }

    /// The buffer's bound DB connection key, if it has one.
    pub(crate) fn bound_db(store: &Store) -> Option<String> {
        Self::query_target(store).map(|(_, k)| k).filter(|k| !k.is_empty())
    }

    pub(crate) fn tint(mut self, color: theme::Rgb) -> KeyButton {
        self.tint = Some(color);
        self
    }

    fn draw_icon(&self, c: &Context, x: f64, y: f64) {
        draw_tinted(c, &self.content, x, y, self.icon_width, self.icon_height, self.tint);
    }

    /// Below `width` px, draw the icon alone (no shrunken caption), so a row
    /// of same-width keys switches to icons together.
    /// Pin the caption size, so a row of keys share one type size.
    pub(crate) fn with_caption_font(mut self, size: f64) -> KeyButton {
        self.caption_font = size;
        self
    }

    /// Draw the icon at `size` px (SVGs scale cleanly; bitmaps are resampled).
    pub(crate) fn with_icon_size(mut self, size: f64) -> KeyButton {
        self.icon_width = size;
        self.icon_height = size;
        self
    }

    /// Icon at its size, then the caption, centred as a group.
    fn render_icon_caption(&self, c: &Context, r: &Region, caption: &str) {
        let gap = 8.0;
        // A trailing " ›" in a caption is drawn as a proper chevron, matching
        // the chevrons on chooser keys elsewhere.
        let (caption, chevron_w) = match caption.strip_suffix(" ›") {
            Some(text) => (text, 18.0),
            None => (caption, 0.0),
        };
        c.save().unwrap();
        let room = r.width - 16.0 - self.icon_width - gap - chevron_w;
        // Shrink the caption a little before giving up on it.
        let mut font = if self.caption_font > 0.0 {
            self.caption_font
        } else {
            theme::size::SMALL + 1.0
        };
        c.set_font_size(font);
        let mut caption_w = theme::text_width(c, caption);
        if caption_w > room && room > 0.0 {
            font = (font * room / caption_w).floor().max(theme::size::MIN);
            c.set_font_size(font);
            caption_w = theme::text_width(c, caption);
        }
        if caption_w > room {
            c.restore().unwrap();
            if let Some(short) = self.short_caption.as_deref().filter(|s| *s != caption) {
                return self.render_icon_caption(c, r, short);
            }
            let x = r.left + ((r.width - self.icon_width) / 2.0).round();
            let y = r.y_shift + ((r.height as f64 - self.icon_height) / 2.0).round();
            self.draw_icon(c, x, y);
            return;
        }
        let total = self.icon_width + gap + caption_w + chevron_w;
        let x = r.left + ((r.width - total) / 2.0).round();
        let y = r.y_shift + ((r.height as f64 - self.icon_height) / 2.0).round();
        self.draw_icon(c, x, y);
        theme::draw_text(
            c,
            r,
            x + self.icon_width + gap,
            caption_w,
            caption,
            self.caption_tint.unwrap_or(theme::color::TEXT),
            theme::Align::Left,
        );
        if chevron_w > 0.0 {
            let cx = x + self.icon_width + gap + caption_w + 12.0;
            let cy = r.y_shift + r.height as f64 / 2.0;
            theme::set(c, theme::color::TEXT_2);
            c.set_line_width(2.5);
            c.set_line_cap(cairo::LineCap::Round);
            c.set_line_join(cairo::LineJoin::Round);
            c.move_to(cx - 2.5, cy - 6.0);
            c.line_to(cx + 3.5, cy);
            c.line_to(cx - 2.5, cy + 6.0);
            c.stroke().unwrap();
        }
        c.restore().unwrap();
    }
}

/// Draw an icon, optionally as a one-colour glyph: its alpha used as a mask.
pub(crate) fn draw_tinted(
    c: &Context,
    image: &ButtonImage,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    tint: Option<theme::Rgb>,
) {
    let Some(tint) = tint else {
        draw_image(c, image, x, y, w, h);
        return;
    };
    c.save().unwrap();
    c.push_group();
    draw_image(c, image, x, y, w, h);
    let glyph = c.pop_group().unwrap();
    theme::set(c, tint);
    c.mask(&glyph).unwrap();
    c.restore().unwrap();
}

/// Draw an icon image at (`x`, `y`) scaled into `w`×`h`.
pub(crate) fn draw_image(c: &Context, image: &ButtonImage, x: f64, y: f64, w: f64, h: f64) {
    match image {
        ButtonImage::Svg(svg) => {
            svg.render_document(c, &Rectangle::new(x, y, w, h)).unwrap();
        }
        ButtonImage::Bitmap(surf) => {
            c.save().unwrap();
            c.translate(x, y);
            c.scale(w / surf.width() as f64, h / surf.height() as f64);
            c.set_source_surface(surf, 0.0, 0.0).unwrap();
            c.paint().unwrap();
            c.restore().unwrap();
        }
        ButtonImage::Text(_) => {}
    }
}

impl ButtonBackend for KeyButton {
    fn chrome(&self, _store: &Store) -> theme::Chrome {
        if self.plain {
            theme::Chrome::Plain
        } else {
            theme::Chrome::Key
        }
    }

    fn draw_content(&self, c: &Context, r: &Region, _store: &Store) {
        match (&self.caption, &self.content) {
            (Some(caption), ButtonImage::Svg(_) | ButtonImage::Bitmap(_)) => {
                self.render_icon_caption(c, r, caption)
            }
            _ => self.render(c, r.height, r.left, r.width.ceil() as u64, r.y_shift),
        }
    }
    fn on_press(&mut self, store: &Store) -> Option<Action> {
        if let Some(layer) = &self.open_layer {
            Some(Action::OpenModal(layer.clone()))
        } else if let Some(layer) = &self.push_layer {
            Some(Action::PushLayer(layer.clone()))
        } else if self.pop_layer {
            Some(Action::PopLayer)
        } else if self.commit_on_release && self.nvim_action.is_some() {
            // Only lights the key; the action waits for the release.
            self.pressed_target = Some(Self::nvim_target(store));
            None
        } else if let Some(action) = &self.nvim_action {
            Some(Action::NvimBridge(action.clone()))
        } else if let Some(command) = &self.launch {
            Some(Action::LaunchApp(command.clone()))
        } else if self.keys.is_empty() {
            None
        } else {
            Some(Action::Key(self.keys.clone(), Edge::Press))
        }
    }
    fn on_cancel(&mut self, store: &Store) -> Option<Action> {
        if self.commit_on_release && self.nvim_action.is_some() {
            // Slid off: the action never happened.
            self.pressed_target = None;
            return None;
        }
        self.on_release(store)
    }

    fn on_release(&mut self, store: &Store) -> Option<Action> {
        if self.commit_on_release && self.open_layer.is_none() && self.push_layer.is_none() && !self.pop_layer {
            if let Some(action) = &self.nvim_action {
                // Only if it still lands where it would have at touch-down.
                let pressed = self.pressed_target.take();
                if pressed.as_deref() != Some(Self::nvim_target(store).as_str()) {
                    return None;
                }
                if self.expect_query_target {
                    // No known, bound target: never run blind.
                    let (buffer, db) = Self::query_target(store).filter(|(_, k)| !k.is_empty())?;
                    let mut params = serde_json::Map::new();
                    params.insert("expect_buffer".into(), buffer.into());
                    params.insert("expect_db".into(), db.into());
                    return Some(Action::NvimBridgeWith(action.clone(), params));
                }
                return Some(Action::NvimBridge(action.clone()));
            }
        }
        if self.open_layer.is_some()
            || self.push_layer.is_some()
            || self.pop_layer
            || self.nvim_action.is_some()
            || self.launch.is_some()
            || self.keys.is_empty()
        {
            None
        } else {
            Some(Action::Key(self.keys.clone(), Edge::Release))
        }
    }
}

impl Button {
    pub(crate) fn changed(&self, store: &Store) -> bool {
        self.changed || self.backend.needs_redraw(store)
    }

    pub(crate) fn new(backend: Box<dyn ButtonBackend>) -> Button {
        Button {
            changed: false,
            active: false,
            sticky: false,
            backend,
        }
    }
    /// Build an interactive button from its config. Only the text/icon cases
    /// live here; the indicator/battery-N/A/spacer dispatch is decided one level
    /// up in [`crate::widgets::Widget::from_config`].
    pub(crate) fn from_config(cfg: ButtonConfig) -> Result<Button> {
        let open_layer = cfg.open_layer.clone();
        let push_layer = cfg.push_layer.clone();
        let pop_layer = cfg.pop_layer.unwrap_or(false);
        let backend = if let Some(launch) = cfg.launch {
            if let Some(text) = cfg.text {
                KeyButton::new_launch_text(text, launch)
            } else {
                let icon = cfg
                    .icon
                    .ok_or_else(|| anyhow!("launch button config requires either text or icon"))?;
                KeyButton::new_launch_icon(
                    &icon,
                    cfg.theme,
                    launch,
                    cfg.icon_width.unwrap_or(DEFAULT_ICON_SIZE),
                    cfg.icon_height.unwrap_or(DEFAULT_ICON_SIZE),
                )?
            }
        } else if let Some(text) = cfg.text {
            KeyButton::new_text(text, cfg.action, open_layer, push_layer, pop_layer)
        } else {
            let icon = cfg
                .icon
                .ok_or_else(|| anyhow!("button config requires either text or icon"))?;
            KeyButton::new_icon(
                &icon,
                cfg.theme,
                cfg.action,
                cfg.icon_width.unwrap_or(DEFAULT_ICON_SIZE),
                cfg.icon_height.unwrap_or(DEFAULT_ICON_SIZE),
                open_layer,
                push_layer,
                pop_layer,
            )?
        };
        Ok(Button::new(Box::new(backend)))
    }

    /// Press edge: light the transient highlight (unless this hands off to a
    /// modal, which must not leave the trigger lit) and return the backend's
    /// effect. Idempotent — re-pressing an already-active button is a no-op, so a
    /// finger sliding within the button never re-emits.
    pub(crate) fn on_press(&mut self, store: &Store) -> Option<Action> {
        let action = self.backend.on_press(store);
        if matches!(
            action,
            Some(
                Action::OpenModal(_)
                    | Action::PushLayer(_)
                    | Action::PopLayer
                    | Action::NvimBridge(_)
                    | Action::NvimDbConnect(_)
                    | Action::LaunchApp(_),
            )
        ) {
            return action;
        }
        if self.active {
            return None;
        }
        self.active = true;
        self.changed = true;
        let key = match &action {
            Some(Action::Key(keys, _)) => keys.first().copied(),
            _ => None,
        };
        eprintln!("[dbg {:.6}] set_active=true key={:?}", dbg_ts(), key);
        action
    }

    /// Release edge: clear the highlight (unless `sticky`) and return the
    /// backend's effect. Only acts when the button was actually active, so it
    /// never emits a stray key-up after the finger has already left.
    /// The finger slid off: clear the highlight, let the backend cancel.
    pub(crate) fn on_cancel(&mut self, store: &Store) -> Option<Action> {
        if self.sticky || !self.active {
            return None;
        }
        self.active = false;
        self.changed = true;
        self.backend.on_cancel(store)
    }

    pub(crate) fn on_release(&mut self, store: &Store) -> Option<Action> {
        if self.sticky || !self.active {
            return None;
        }
        self.active = false;
        self.changed = true;
        let action = self.backend.on_release(store);
        let key = match &action {
            Some(Action::Key(keys, _)) => keys.first().copied(),
            _ => None,
        };
        eprintln!("[dbg {:.6}] set_active=false key={:?}", dbg_ts(), key);
        action
    }

    /// Render this button into its slot: the key chrome its backend asks for
    /// (brightened while pressed), then the content. Returns the damage rect on
    /// a partial redraw (empty on a complete one, which the layer already
    /// damages whole). The cairo context is already rotated by the layer.
    pub(crate) fn draw(
        &mut self,
        c: &Context,
        config: &Config,
        region: &Region,
        store: &Store,
        complete_redraw: bool,
    ) -> Result<Vec<ClipRect>> {
        if !complete_redraw {
            c.set_source_rgb(0.0, 0.0, 0.0);
            c.rectangle(region.left, 0.0, region.width.ceil(), region.height as f64);
            c.fill().unwrap();
        }
        self.backend.prepare(region, store);
        let chrome = self.backend.chrome(store);
        let pressed = self.active && self.backend.shows_pressed(store);
        theme::chrome(c, region, chrome, pressed, config.show_button_outlines);
        theme::set(c, theme::color::TEXT);
        c.set_font_size(theme::size::LABEL);
        self.backend.draw_content(c, region, store);
        self.changed = false;

        let clips = if complete_redraw {
            vec![]
        } else {
            vec![ClipRect::new(
                0,
                region.left as u16,
                region.height as u16,
                (region.left + region.width.ceil()) as u16,
            )]
        };
        Ok(clips)
    }
}

#[cfg(test)]
mod tests {
    use super::{workflow_mode_presentation, WorkflowModePresentation};

    #[test]
    fn consequential_keys_act_only_on_release_inside() {
        use super::{Button, KeyButton};
        use crate::action::Action;
        use crate::store::{key, Store, Value};
        // Run query: touch-down lights, slide-off cancels, release inside acts.
        let key_button = KeyButton::new_nvim_action_icon("db_execute", "dbui.execute_query")
            .unwrap()
            .commit_on_release();
        let mut button = Button::new(Box::new(key_button));
        let store = Store::new();
        assert!(button.on_press(&store).is_none());
        assert!(button.on_cancel(&store).is_none());
        // Slid back on: no new press, so nothing fires on release either.
        assert!(button.on_release(&store).is_none());
        assert!(button.on_press(&store).is_none());
        assert!(matches!(button.on_release(&store), Some(Action::NvimBridge(a)) if a == "dbui.execute_query"));

        // Pi Stop: idle at touch-down never stops, even if Pi starts running.
        let mut store = Store::new();
        let mut stop = Button::new(Box::new(super::PiStopButton::default()));
        store.set(key::PI_RUNNING, Value::Bool(false)).unwrap();
        stop.on_press(&store);
        store.set(key::PI_RUNNING, Value::Bool(true)).unwrap();
        assert!(stop.on_release(&store).is_none());
        // Running at touch-down, then slid off: nothing.
        stop.on_press(&store);
        assert!(stop.on_cancel(&store).is_none());
    }

    #[test]
    fn run_query_refuses_when_buffer_changes_mid_hold() {
        use super::{Button, KeyButton};
        use crate::action::Action;
        use crate::store::{key, Store, Value};
        let key_button = KeyButton::new_nvim_action_icon("db_execute", "dbui.execute_query")
            .unwrap()
            .commit_on_release()
            .expect_query_target();
        let mut button = Button::new(Box::new(key_button));
        let mut store = Store::new();
        let extras = |buf: i64, db: &str| {
            Value::Text(format!(r#"{{"db":{{"buffer":{buf},"key":"{db}"}}}}"#))
        };
        store.set(key::NVIM_EXTRAS_JSON, extras(3, "dev")).unwrap();
        button.on_press(&store);
        store.set(key::NVIM_EXTRAS_JSON, extras(7, "prod")).unwrap();
        assert!(button.on_release(&store).is_none());
        // Unchanged target: the release carries the expected buffer and db.
        button.on_press(&store);
        match button.on_release(&store) {
            Some(Action::NvimBridgeWith(a, p)) => {
                assert_eq!(a, "dbui.execute_query");
                assert_eq!(p.get("expect_buffer").and_then(|v| v.as_i64()), Some(7));
                assert_eq!(p.get("expect_db").and_then(|v| v.as_str()), Some("prod"));
            }
            _ => panic!("expected a guarded query"),
        }
        // Unbound, or no target reported at all: never runs blind.
        store.set(key::NVIM_EXTRAS_JSON, Value::Text(r#"{"db":{"buffer":7,"key":null}}"#.into())).unwrap();
        button.on_press(&store);
        assert!(button.on_release(&store).is_none());
        store.set(key::NVIM_EXTRAS_JSON, Value::Text("{}".into())).unwrap();
        button.on_press(&store);
        assert!(button.on_release(&store).is_none());
    }

    #[test]
    fn recognizes_all_workflow_mode_presentations() {
        assert_eq!(
            workflow_mode_presentation("plan"),
            WorkflowModePresentation::Plan
        );
        assert_eq!(
            workflow_mode_presentation("build"),
            WorkflowModePresentation::Build
        );
        assert_eq!(
            workflow_mode_presentation("auto"),
            WorkflowModePresentation::Auto
        );
        assert_eq!(
            workflow_mode_presentation(""),
            WorkflowModePresentation::Unknown
        );
    }
}
