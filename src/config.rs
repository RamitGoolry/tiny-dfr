use crate::fonts::{FontConfig, Pattern};
use crate::function_layer::FunctionLayer;
use crate::layer::LayerStore;
use crate::t3code::T3Decision;
use crate::widgets::button::KeyButton;
use crate::store::key;
use crate::widgets::global::{LevelButton, NowPlayingButton, TabsButton};
use crate::DEFAULT_ICON_SIZE;
use crate::widgets::status::{
    DapStatus, DbStatus, DiagnosticsButton, HomeBattery, HomeClock, NvimStatus, TestStatus,
};
use crate::theme;
use crate::widgets::t3code::{
    T3ApprovalButton, T3ApprovalOrigin, T3ApprovalSummary, T3OpenRequestButton, T3Gauge, T3GaugeSource, T3InteractionModeButton,
    T3ModelButton, T3RuntimeModeButton, T3StopButton, T3UsageButton, T3DiffButton,
};
use crate::widgets::{
    BrightnessSlider, Button, Cell, DapContinuePauseButton, DbuiConnectionsWidget, KbdIllumSlider,
    MediaRateButton, MediaWidget, PiModelButton, PiThinkingButton,
    PiWorkflowModeButton, VolumeSlider, Widget,
};
use anyhow::{anyhow, Context, Result};
use cairo::FontFace;
use freetype::Library as FtLibrary;
use input_linux::Key;
use nix::{
    errno::Errno,
    sys::inotify::{AddWatchFlags, InitFlags, Inotify, InotifyEvent, WatchDescriptor},
};
use serde::{
    de::{self, Visitor},
    Deserialize, Deserializer,
};
use std::{
    collections::HashMap, env, fmt, fs::read_to_string, io::ErrorKind, os::fd::AsFd, path::PathBuf,
};

const USER_CFG_REL_PATH: &str = ".config/tiny-dfr/config.toml";

fn user_cfg_path() -> Option<PathBuf> {
    env::var_os("HOME").map(|home| PathBuf::from(home).join(USER_CFG_REL_PATH))
}

pub struct Config {
    pub show_button_outlines: bool,
    pub enable_pixel_shift: bool,
    pub font_face: FontFace,
    pub adaptive_brightness: bool,
    pub active_brightness: u32,
    pub double_press_switch_layers: u32,
    /// Focused-window class -> layer name. When the focused app matches, that layer
    /// takes precedence over the base layers (see `app.rs::on_focus`).
    pub app_layers: HashMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ConfigProxy {
    media_layer_default: Option<bool>,
    show_button_outlines: Option<bool>,
    enable_pixel_shift: Option<bool>,
    font_template: Option<String>,
    adaptive_brightness: Option<bool>,
    active_brightness: Option<u32>,
    double_press_switch_layers: Option<u32>,
    primary_layer_keys: Option<Vec<ButtonConfig>>,
    media_layer_keys: Option<Vec<ButtonConfig>>,
    app_layers: Option<HashMap<String, String>>,
    layers: Option<HashMap<String, LayerConfig>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LayerConfig {
    keys: Vec<ButtonConfig>,
}

fn canonicalize_app_layers(app_layers: &mut Option<HashMap<String, String>>) {
    for layer in app_layers
        .as_mut()
        .into_iter()
        .flat_map(HashMap::values_mut)
    {
        if layer == "chromium-tabs" {
            *layer = "browser-tabs".to_string();
        }
    }
}

fn array_or_single<'de, D>(deserializer: D) -> Result<Vec<Key>, D::Error>
where
    D: Deserializer<'de>,
{
    struct ArrayOrSingle;

    impl<'de> Visitor<'de> for ArrayOrSingle {
        type Value = Vec<Key>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("string or array of strings")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<Vec<Key>, E> {
            Ok(vec![Deserialize::deserialize(
                de::value::BorrowedStrDeserializer::new(value),
            )?])
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, seq: A) -> Result<Vec<Key>, A::Error> {
            Deserialize::deserialize(de::value::SeqAccessDeserializer::new(seq))
        }
    }

    deserializer.deserialize_any(ArrayOrSingle)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ButtonConfig {
    #[serde(alias = "Svg")]
    pub icon: Option<String>,
    pub text: Option<String>,
    pub theme: Option<String>,
    pub time: Option<String>,
    pub battery: Option<String>,
    pub media: Option<String>,
    #[serde(alias = "ChromiumTabs")]
    pub browser_tabs: Option<String>,
    pub locale: Option<String>,
    /// Launch command run through `hyprctl dispatch exec`.
    pub launch: Option<String>,
    #[serde(deserialize_with = "array_or_single", default)]
    pub action: Vec<Key>,
    pub stretch: Option<usize>,
    pub icon_width: Option<i32>,
    pub icon_height: Option<i32>,
    /// Touching this button opens the named layer (e.g. a slider) as a
    /// momentary modal instead of sending a key.
    pub open_layer: Option<String>,
    /// Touching this button opens a named full-bar transient overlay.
    pub push_layer: Option<String>,
    /// Touching this button closes the current transient overlay.
    pub pop_layer: Option<bool>,
}

/// Unwrap a config field the merged base config is expected to define. A missing
/// one means the shipped `/usr/share/tiny-dfr/config.toml` is incomplete (an
/// install error), surfaced as an error rather than a panic.
fn require<T>(value: Option<T>, key: &str) -> Result<T> {
    value.ok_or_else(|| anyhow!("config is missing required key `{key}`"))
}

pub(crate) fn load_font(name: &str) -> Result<FontFace> {
    let fontconfig = FontConfig::new();
    let mut pattern = Pattern::new(name);
    fontconfig.perform_substitutions(&mut pattern);
    let pat_match = fontconfig.match_pattern(&pattern).map_err(|_| {
        anyhow!("no font matches template '{name}'; ensure at least one font is installed")
    })?;
    let file_name = pat_match.get_file_name();
    let file_idx = pat_match.get_font_index();
    let ft_library = FtLibrary::init().map_err(|e| anyhow!("FreeType init failed: {e}"))?;
    let face = ft_library
        .new_face(file_name, file_idx)
        .map_err(|e| anyhow!("loading font face '{file_name}': {e}"))?;
    FontFace::create_from_ft(&face).map_err(|e| anyhow!("creating cairo font face: {e}"))
}

/// A text button that opens (`push`) or closes (`pop`) a full-bar overlay.
fn text_layer_cell(text: &str, push_layer: Option<&str>, stretch: usize) -> Result<Cell> {
    let cfg = ButtonConfig {
        icon: None,
        text: Some(text.into()),
        theme: None,
        action: Vec::new(),
        stretch: None,
        time: None,
        locale: None,
        launch: None,
        battery: None,
        media: None,
        browser_tabs: None,
        icon_width: None,
        icon_height: None,
        open_layer: None,
        push_layer: push_layer.map(str::to_string),
        pop_layer: push_layer.is_none().then_some(true),
    };
    Ok(Cell {
        stretch,
        fixed: 0,
        widget: Widget::Button(Button::from_config(cfg)?),
    })
}

/// Width of every overlay's close key, so × sits in the same place.
const CLOSE_WIDTH: i32 = 110;

/// The × that closes an overlay: one fixed size, always at the overlay's
/// left edge (where Apple put the close key of an expanded control).
/// Launcher key width: six of these, the clock and the battery fit the
/// home bar even with the double-width now-playing key on the right.
const LAUNCHER_KEY_PX: i32 = 158;
/// The Neovim layers' leading context well and trailing Stop key.
const NVIM_STATUS_PX: i32 = 290;
const NVIM_STOP_PX: i32 = 110;

fn close_cell() -> Result<Cell> {
    let mut cell = text_layer_cell("×", None, 1)?;
    cell.fixed = CLOSE_WIDTH;
    Ok(cell)
}

/// A layer built from config buttons, closed by a standard × key.
fn overlay_layer(cfg: Vec<ButtonConfig>) -> Result<FunctionLayer> {
    let mut cells = cfg
        .into_iter()
        .map(|cfg| {
            Ok(Cell {
                stretch: cfg.stretch.unwrap_or(1).max(1),
                fixed: 0,
                widget: Widget::from_config(cfg)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    cells.insert(0, close_cell()?);
    FunctionLayer::from_cells(cells)
}

fn button_cell(backend: impl crate::widgets::ButtonBackend + 'static, stretch: usize) -> Cell {
    Cell {
        stretch,
        fixed: 0,
        widget: Widget::Button(Button::new(Box::new(backend))),
    }
}

fn gauge_cell(source: T3GaugeSource, stretch: usize) -> Cell {
    Cell {
        stretch,
        fixed: 0,
        widget: Widget::Indicator(Box::new(T3Gauge::new(source))),
    }
}

/// A button of a fixed pixel width.
fn fixed_cell(backend: impl crate::widgets::ButtonBackend + 'static, px: i32) -> Cell {
    Cell {
        stretch: 0,
        fixed: px,
        widget: Widget::Button(Button::new(Box::new(backend))),
    }
}

/// Space between groups of keys: with the key spacing either side it makes
/// the 32 px group gap.
/// A smaller group gap (24 px in all) for the densest rows: a negative
/// width pulls the two standard spacings in.
fn tight_gap() -> Cell {
    Cell {
        stretch: 0,
        fixed: -8,
        widget: Widget::Spacer,
    }
}

/// Fuses the cells either side into one segmented control.
fn joint() -> Cell {
    Cell {
        stretch: 0,
        fixed: 0,
        widget: Widget::Joint,
    }
}

fn group_gap() -> Cell {
    Cell {
        stretch: 0,
        fixed: 1,
        widget: Widget::Spacer,
    }
}

/// T3 Code, while its window is focused: run state / Stop, plan mode,
/// permission mode, model, context and usage-limit gauges, and a button for
/// the shortcut overlay.
fn t3code_layer() -> Result<FunctionLayer> {
    FunctionLayer::from_cells(vec![
        button_cell(T3StopButton::default(), 3),
        button_cell(T3RuntimeModeButton, 4),
        button_cell(T3ModelButton, 4),
        button_cell(T3UsageButton, 6),
        group_gap(),
        button_cell(T3DiffButton::new(), 4),
        // Familiar glyphs, no captions: new thread, terminal, then the left
        // sidebar and right panel as one segmented pair.
        icon_key_cell("t3_new", vec![Key::LeftCtrl, Key::N], 2)?,
        icon_key_cell("t3_terminal", vec![Key::LeftCtrl, Key::J], 2)?,
        icon_key_cell("t3_sidebar", vec![Key::LeftCtrl, Key::B], 2)?,
        joint(),
        icon_key_cell("t3_right_panel", vec![Key::LeftCtrl, Key::LeftAlt, Key::B], 2)?,
        text_layer_cell("•••", Some("t3code-keys"), 2)?,
    ])
    .context("building the t3code layer")
}

/// T3 Code keyboard shortcuts (the app's default bindings), as a full-bar
/// overlay. Keys go to the focused window, so these assume T3 Code is it.
fn t3code_keys_layer() -> Result<FunctionLayer> {
    use Key::{LeftBrace, LeftCtrl, LeftShift, RightBrace};
    // One label size for the whole row, small enough for the longest label in
    // the narrowest center (while media plays).
    let key = |icon: &str, label: &str, keys: Vec<Key>| caption_key_cell(icon, label, keys, 2);
    // Groups: thread, agent, panels.
    FunctionLayer::from_cells(vec![
        close_cell()?,
        key("chevron_left", "Prev thread", vec![LeftCtrl, LeftShift, LeftBrace])?,
        key("chevron_right", "Next thread", vec![LeftCtrl, LeftShift, RightBrace])?,
        group_gap(),
        key("speed", "Effort", vec![LeftCtrl, LeftShift, Key::E])?,
        button_cell(T3InteractionModeButton::new(), 2),
        group_gap(),
        key("t3_files", "Files", vec![LeftCtrl, Key::P])?,
    ])
    .context("building the t3code-keys layer")
}

/// A pending agent approval, shown in place of any app's controls.
fn t3code_approval_layer() -> Result<FunctionLayer> {
    FunctionLayer::from_cells(vec![
        fixed_cell(T3ApprovalOrigin, 248),
        button_cell(T3ApprovalSummary, 1),
        fixed_cell(T3ApprovalButton::new(T3Decision::Decline), 112),
        fixed_cell(T3ApprovalButton::new(T3Decision::Accept), 168),
        // Standing permission sits well apart from the one-off answers.
        Cell {
            stretch: 0,
            fixed: 24,
            widget: Widget::Spacer,
        },
        fixed_cell(T3ApprovalButton::new(T3Decision::AcceptForSession), 220),
    ])
    .context("building the t3code-approval layer")
}

/// A pending agent question (or sign-in): it needs typing, so the bar shows
/// the question and a way to jump to it.
fn t3code_question_layer() -> Result<FunctionLayer> {
    FunctionLayer::from_cells(vec![
        fixed_cell(T3ApprovalOrigin, 248),
        button_cell(T3ApprovalSummary, 17),
        button_cell(T3OpenRequestButton, 5),
    ])
    .context("building the t3code-question layer")
}

/// An icon-only key that sends `keys`, for glyphs that need no words.
fn icon_key_cell(icon: &str, keys: Vec<Key>, stretch: usize) -> Result<Cell> {
    Ok(button_cell(
        KeyButton::new_icon(icon, None::<&str>, keys, 48, 48, None, None, false)?.with_icon_size(32.0),
        stretch,
    ))
}

/// An icon + caption key that sends `keys`.
fn caption_key_cell(icon: &str, caption: &str, keys: Vec<Key>, stretch: usize) -> Result<Cell> {
    Ok(button_cell(
        KeyButton::new_icon(icon, None::<&str>, keys, 48, 48, None, None, false)?
            .with_icon_size(30.0)
            .with_caption(caption),
        stretch,
    ))
}

pub(crate) fn load_config() -> Result<(Config, LayerStore)> {
    let base_str = read_to_string("/usr/share/tiny-dfr/config.toml")
        .context("reading /usr/share/tiny-dfr/config.toml")?;
    let mut base = toml::from_str::<ConfigProxy>(&base_str)
        .context("parsing /usr/share/tiny-dfr/config.toml")?;

    // A user config is optional (absence is normal), but if one exists it must
    // parse — surfacing the error rejects the reload and keeps the running config,
    // rather than silently reverting to the shipped defaults.
    if let Some(user_cfg_path) = user_cfg_path() {
        match read_to_string(&user_cfg_path) {
            Ok(user_str) => {
                let user = toml::from_str::<ConfigProxy>(&user_str)
                    .with_context(|| format!("parsing {}", user_cfg_path.display()))?;
                base.media_layer_default = user.media_layer_default.or(base.media_layer_default);
                base.show_button_outlines = user.show_button_outlines.or(base.show_button_outlines);
                base.enable_pixel_shift = user.enable_pixel_shift.or(base.enable_pixel_shift);
                base.font_template = user.font_template.or(base.font_template);
                base.adaptive_brightness = user.adaptive_brightness.or(base.adaptive_brightness);
                base.media_layer_keys = user.media_layer_keys.or(base.media_layer_keys);
                base.primary_layer_keys = user.primary_layer_keys.or(base.primary_layer_keys);
                base.active_brightness = user.active_brightness.or(base.active_brightness);
                base.double_press_switch_layers = user
                    .double_press_switch_layers
                    .or(base.double_press_switch_layers);
                base.app_layers = user.app_layers.or(base.app_layers);
                if let Some(user_layers) = user.layers {
                    base.layers
                        .get_or_insert_with(HashMap::new)
                        .extend(user_layers);
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(
                    anyhow::Error::from(e).context(format!("reading {}", user_cfg_path.display()))
                )
            }
        }
    }
    let media_layer =
        FunctionLayer::with_config(require(base.media_layer_keys.take(), "MediaLayerKeys")?)
            .context("building the media layer")?;
    let fkey_layer =
        FunctionLayer::with_config(require(base.primary_layer_keys.take(), "PrimaryLayerKeys")?)
            .context("building the primary layer")?;
    let global_left_layer = FunctionLayer::with_config(vec![ButtonConfig {
        icon: None,
        text: Some("esc".into()),
        theme: None,
        action: vec![Key::Esc],
        stretch: None,
        time: None,
        locale: None,
        launch: None,
        battery: None,
        media: None,
        browser_tabs: None,
        icon_width: None,
        icon_height: None,
        open_layer: None,
        push_layer: None,
        pop_layer: None,
    }])
    .context("building the global-left layer")?;
    let volume = || button_cell(LevelButton::new("volume_up", key::AUDIO_VOLUME, "volume"), 1);
    let brightness = || {
        button_cell(
            LevelButton::new("brightness_high", key::HARDWARE_BRIGHTNESS, "brightness"),
            1,
        )
    };
    let global_right_layer = FunctionLayer::from_cells(vec![volume(), brightness()])
        .context("building the global-right layer")?;
    let global_right_media_layer =
        FunctionLayer::from_cells(vec![
            button_cell(NowPlayingButton::new(), 2),
            fixed_cell(crate::widgets::global::MediaPlayPauseButton, 96),
            Cell { stretch: 0, fixed: 150, ..volume() },
            Cell { stretch: 0, fixed: 150, ..brightness() },
        ])
            .context("building the global-right-media layer")?;
    let media_active_layer = FunctionLayer::with_config(vec![ButtonConfig {
        icon: None,
        text: None,
        theme: None,
        action: Vec::new(),
        stretch: Some(8),
        time: None,
        locale: None,
        launch: None,
        battery: None,
        media: Some("active".into()),
        browser_tabs: None,
        icon_width: None,
        icon_height: None,
        open_layer: None,
        push_layer: None,
        pop_layer: None,
    }])
    .context("building the media-active layer")?;
    let media_overlay_layer = overlay_layer(vec![
        ButtonConfig {
            icon: None,
            text: None,
            theme: None,
            action: Vec::new(),
            stretch: Some(16),
            time: None,
            locale: None,
            launch: None,
            battery: None,
            media: Some("scrub".into()),
            browser_tabs: None,
            icon_width: None,
            icon_height: None,
            open_layer: None,
            push_layer: None,
            pop_layer: None,
        },
    ])
    .context("building the media-overlay layer")?;
    // Browser: back / forward / reload / new tab, then the tab strip.
    let nav = |icon: &str, keys: Vec<Key>| -> Result<Cell> {
        let mut cell = button_cell(
            KeyButton::new_icon(icon, None::<&str>, keys, 48, 48, None, None, false)?
                .with_icon_size(30.0),
            1,
        );
        cell.fixed = 96;
        Ok(cell)
    };
    // A browser tab playing video: the media row, but Back stays where the
    // browser row has it, so leaving the video is predictable.
    let browser_video_layer = FunctionLayer::from_cells(vec![
        nav("nav_back", vec![Key::LeftAlt, Key::Left])?,
        Cell {
            stretch: 1,
            fixed: 0,
            widget: Widget::Media(MediaWidget::expanding_to("media-overlay")),
        },
    ])
    .context("building the browser-video layer")?;
    let browser_tabs_layer = FunctionLayer::from_cells(vec![
        nav("nav_back", vec![Key::LeftAlt, Key::Left])?,
        nav("nav_forward", vec![Key::LeftAlt, Key::Right])?,
        nav("nav_reload", vec![Key::LeftCtrl, Key::R])?,
        nav("nav_new_tab", vec![Key::LeftCtrl, Key::T])?,
        Cell {
            stretch: 1,
            fixed: 0,
            widget: Widget::BrowserTabs(crate::widgets::BrowserTabsWidget::new()),
        },
    ])
    .context("building the browser-tabs layer")?;
    let browser_tabs_overlay_layer = overlay_layer(vec![
        ButtonConfig {
            icon: None,
            text: None,
            theme: None,
            action: Vec::new(),
            stretch: Some(16),
            time: None,
            locale: None,
            launch: None,
            battery: None,
            media: None,
            browser_tabs: Some("overlay".into()),
            icon_width: None,
            icon_height: None,
            open_layer: None,
            push_layer: None,
            pop_layer: None,
        },
    ])
    .context("building the browser-tabs-overlay layer")?;
    // Neovim layers: a status cell for context, then icon + caption keys.
    // Destructive Stop sits last, after a gap.
    let nvim_key = |icon: &str, caption: &str, action: &str, stretch: usize| -> Result<Cell> {
        Ok(button_cell(
            KeyButton::new_nvim_action_icon(icon, action)?
                .with_icon_size(30.0)
                .with_caption(caption)
                .tint(theme::color::TEXT),
            stretch,
        ))
    };
    let gap = || Cell {
        stretch: 1,
        fixed: 0,
        widget: Widget::Spacer,
    };
    let status = |backend: Box<dyn crate::widgets::IndicatorBackend>, stretch: usize| Cell {
        stretch,
        fixed: 0,
        widget: Widget::Indicator(backend),
    };
    // Every Neovim layer starts with the same context well and ends with the
    // same Stop key, so actions begin and end in the same place.
    let nvim_status = |backend: Box<dyn crate::widgets::IndicatorBackend>| Cell {
        stretch: 0,
        fixed: NVIM_STATUS_PX,
        widget: Widget::Indicator(backend),
    };
    let nvim_stop = |action: &str, width: i32| -> Result<Cell> {
        Ok(Cell {
            stretch: 0,
            fixed: width,
            widget: Widget::Button(Button::new(Box::new(
                KeyButton::new_nvim_action_icon("stop_filled", action)?
                    .commit_on_release()
                    .with_icon_size(30.0)
                    .tint(theme::color::RED),
            ))),
        })
    };
    // Well-known debugger glyphs, no captions: the room goes to stepping
    // through frames and inspecting values.
    let nvim_icon_w = |icon: &str, action: &str, weight: usize| -> Result<Cell> {
        Ok(button_cell(
            KeyButton::new_nvim_action_icon(icon, action)?
                .with_icon_size(34.0)
                .tint(theme::color::TEXT),
            weight,
        ))
    };
    // Stepping is what a debugging session mostly is: those keys get the
    // widest targets; the rest share what's left.
    let step = |icon: &str, action: &str| nvim_icon_w(icon, action, 7);
    let nvim_icon = |icon: &str, action: &str| nvim_icon_w(icon, action, 5);
    let terminal_nvim_debug_layer = FunctionLayer::from_cells(vec![
        // Narrower than the other rows' well: "Paused app.rs:412" fits, and
        // every step key gains width (it's the densest row).
        Cell { stretch: 0, fixed: 266, widget: Widget::Indicator(Box::new(DapStatus)) },
        button_cell(DapContinuePauseButton::new()?, 7),
        // Families read as segmented controls: stepping, then frames.
        step("debug_step_over", "dap.step_over")?,
        joint(),
        step("debug_step_into", "dap.step_into")?,
        joint(),
        step("debug_step_out", "dap.step_out")?,
        tight_gap(),
        nvim_icon("debug_run_cursor", "dap.run_to_cursor")?,
        nvim_icon_w("debug_frame_up", "dap.up", 6)?,
        joint(),
        nvim_icon_w("debug_frame_down", "dap.down", 6)?,
        nvim_icon("debug_inspect", "dap.hover")?,
        tight_gap(),
        // A white ring with a red centre: the editor's breakpoint red, without
        // the solid red reserved for Stop. (Drawn in its own colours.)
        button_cell(
            KeyButton::new_nvim_action_icon("debug_breakpoint", "dap.toggle_breakpoint")?.with_icon_size(34.0),
            5,
        ),
        nvim_icon_w("debug_restart_frame", "dap.restart_frame", 6)?,
        tight_gap(),
        // Narrower here than on other rows (its right edge is unchanged):
        // the room goes to the frame keys.
        nvim_stop("dap.terminate", 86)?,
    ])
    .context("building the terminal-nvim-debug layer")?;
    let terminal_nvim_layer = FunctionLayer::from_cells(vec![
        nvim_status(Box::new(NvimStatus::new())),
        button_cell(DiagnosticsButton, 4),
        nvim_key("nvim_format", "Format", "lsp.format", 3)?,
        nvim_key("nvim_action", "Actions", "lsp.code_action", 3)?,
        nvim_key("nvim_rename", "Rename", "lsp.rename", 3)?,
        gap(),
        // These swap the whole bar to a mode: "›" says so.
        nvim_key("test_bug", "Debug ›", "debug.open", 3)?,
        nvim_key("test_summary", "Tests ›", "neotest.summary_open", 3)?,
        nvim_key("db_database", "DB ›", "dbui.open", 3)?,
    ])
    .context("building the terminal-nvim layer")?;
    let terminal_nvim_test_layer = FunctionLayer::from_cells(vec![
        // A touch wider than the other wells: a busy suite's counts need it.
        Cell { stretch: 0, fixed: NVIM_STATUS_PX + 24, widget: Widget::Indicator(Box::new(TestStatus)) },
        button_cell(
            KeyButton::new_nvim_action_icon("test_run", "neotest.run_nearest")?
                .with_icon_size(30.0)
                .with_caption("Run nearest")
                .with_short_caption("Nearest")
                .tint(theme::color::TEXT),
            4,
        ),
        button_cell(
            KeyButton::new_nvim_action_icon("test_bug", "neotest.debug_nearest")?
                .with_icon_size(30.0)
                .with_caption("Debug test")
                .with_short_caption("Debug")
                .tint(theme::color::TEXT),
            4,
        ),
        nvim_key("test_file", "Run file", "neotest.run_file", 4)?,
        nvim_key("test_run_all", "Run all", "neotest.run_all", 4)?,
        nvim_key("test_output", "Output", "neotest.output_open", 4)?,
        group_gap(),
        Cell {
            stretch: 0,
            fixed: NVIM_STOP_PX,
            widget: Widget::Button(Button::new(Box::new(crate::widgets::status::TestStopButton::new(
                KeyButton::new_nvim_action_icon("stop_filled", "neotest.stop")?
                    .commit_on_release()
                    .with_icon_size(30.0)
                    .tint(theme::color::RED),
                KeyButton::new_nvim_action_icon("stop_filled", "neotest.stop")?
                    .commit_on_release()
                    .with_icon_size(30.0)
                    .tint(theme::mix(theme::color::WELL, theme::color::RED, 0.35)),
            )))),
        },
    ])
    .context("building the terminal-nvim-test layer")?;
    let terminal_nvim_db_layer = FunctionLayer::from_cells(vec![
        nvim_status(Box::new(DbStatus)),
        button_cell(
            KeyButton::new_icon(
                "db_database",
                None::<&str>,
                Vec::new(),
                DEFAULT_ICON_SIZE,
                DEFAULT_ICON_SIZE,
                None,
                Some("terminal-nvim-db-connections".to_string()),
                false,
            )?
            .with_icon_size(30.0)
            .with_caption("Switch DB ›")
            .tint(theme::color::TEXT),
            4,
        ),
        // Run query only where it has a known destination; unbound, it's a
        // recessed key that ignores touches (Attach buffer is the way on).
        button_cell(
            crate::widgets::status::DbBoundKey::new(
                KeyButton::new_nvim_action_icon("db_execute", "dbui.execute_query")?
                    .with_icon_size(30.0)
                    .with_caption("Run query")
                    .tint(theme::color::TEXT)
                    .commit_on_release()
                    .expect_query_target(),
                KeyButton::new_nvim_action_icon("db_execute", "dbui.execute_query")?
                    .with_icon_size(30.0)
                    .with_caption("Run query")
                    .tint(theme::color::TEXT_FAINT)
                    .caption_tint(theme::color::TEXT_FAINT),
                true,
            ),
            4,
        ),
        // Bound: the action finds this buffer's place in the drawer.
        button_cell(
            crate::widgets::status::DbBoundKey::new(
                KeyButton::new_nvim_action_icon("db_find_buffer", "dbui.find_buffer")?
                    .with_icon_size(30.0)
                    .with_caption("Find buffer")
                    .tint(theme::color::TEXT),
                KeyButton::new_nvim_action_icon("db_find_buffer", "dbui.find_buffer")?
                    .with_icon_size(30.0)
                    .with_caption("Attach buffer")
                    .tint(theme::color::TEXT),
                false,
            ),
            4,
        ),
        nvim_key("db_info", "Query info", "dbui.last_query_info", 4)?,
    ])
    .context("building the terminal-nvim-db layer")?;
    let terminal_nvim_db_connections_layer = FunctionLayer::from_cells(vec![
        close_cell()?,
        Cell {
            stretch: 12,
            fixed: 0,
            widget: Widget::DbuiConnections(DbuiConnectionsWidget::new()),
        },
    ])
    .context("building the terminal-nvim-db-connections layer")?;
    let pi_button = |backend: Box<dyn crate::widgets::ButtonBackend>, stretch: usize| Cell {
        stretch,
        fixed: 0,
        widget: Widget::Button(Button::new(backend)),
    };
    // Mirrors the T3 Code layer: run state / Stop first, then the model and
    // its settings, then context use.
    let terminal_pi_layer = FunctionLayer::from_cells(vec![
        pi_button(Box::new(crate::widgets::button::PiStopButton::default()), 3),
        pi_button(Box::new(PiModelButton), 5),
        pi_button(Box::new(PiThinkingButton), 5),
        pi_button(Box::new(PiWorkflowModeButton::new()?), 5),
        group_gap(),
        // A passive readout: no wider than it needs to be.
        Cell {
            fixed: 310,
            ..status(Box::new(crate::widgets::button::PiContextGauge), 0)
        },
    ])
    .context("building the terminal-pi layer")?;
    // Shown while VLC is focused. Transport goes over MPRIS; track/fullscreen
    // toggles send VLC's default hotkeys to the focused window. The compact
    // scrubber opens the full-width media overlay to scrub.
    // The rate and track keys, shared by the VLC row and its scrub overlay so
    // nothing moves when the scrubber opens.
    let vlc_secondary = || -> Result<Vec<Cell>> {
        Ok(vec![
            // Secondary controls are bare glyphs, so the title and scrubber
            // get the room.
            fixed_cell(MediaRateButton::new()?, 144),
            Cell { fixed: 100, stretch: 0, ..icon_key_cell("subtitles", vec![Key::V], 0)? },
            Cell { fixed: 100, stretch: 0, ..icon_key_cell("audio_tracks", vec![Key::B], 0)? },
            Cell { fixed: 100, stretch: 0, ..icon_key_cell("fullscreen", vec![Key::F], 0)? },
        ])
    };
    let mut vlc_cells = vec![Cell {
        stretch: 9,
        fixed: 0,
        widget: Widget::Media(MediaWidget::expanding_to("vlc-media-overlay")),
    }];
    vlc_cells.extend(vlc_secondary()?);
    let vlc_layer = FunctionLayer::from_cells(vlc_cells).context("building the vlc layer")?;
    // The scrubber in place of the compact well; × where the art was.
    let mut vlc_overlay_cells = vec![
        close_cell()?,
        Cell { stretch: 9, fixed: 0, widget: Widget::Media(MediaWidget::scrubber_without_art()) },
    ];
    vlc_overlay_cells.extend(vlc_secondary()?);
    let vlc_media_overlay_layer =
        FunctionLayer::from_cells(vlc_overlay_cells).context("building the vlc-media-overlay layer")?;
    // Widths follow each name (icon + caption + an even inset), summing to
    // six LAUNCHER_KEY_PX keys, so the row's overall footprint is unchanged.
    let launch = |icon: &str, name: &str, cmd: &str| -> Result<Cell> {
        let width = match name {
            "Ghostty" | "T3 Code" => 160,
            "Chromium" => 178,
            "Telegram" => 176,
            "Zen" => 130,
            "Cider" => 136,
            _ => LAUNCHER_KEY_PX,
        };
        // Optical size: glyphs with lots of air inside their bitmap read
        // smaller than the rest at the same box.
        let icon_size = match name {
            "Ghostty" | "Zen" => 28.5,
            _ => 27.0,
        };
        // Fixed width so every launcher keeps its exact position (and its
        // title) whether or not the now-playing key takes room on the right.
        Ok(Cell {
            stretch: 0,
            fixed: width,
            widget: Widget::Button(Button::new(Box::new(
                KeyButton::new_launch_icon(icon, None::<&str>, cmd, 64, 64)?
                    .with_icon_size(icon_size)
                    .with_caption(name)
                    .with_caption_font(theme::size::SMALL - 1.0),
            ))),
        })
    };
    let app_launcher_layer = FunctionLayer::from_cells(vec![
        Cell {
            stretch: 0,
            fixed: 96,
            widget: Widget::Indicator(Box::new(HomeClock)),
        },
        // Passive readouts stand apart from the launch keys.
        group_gap(),
        launch(
            "/usr/share/icons/hicolor/128x128/apps/com.mitchellh.ghostty.png",
            "Ghostty",
            "ghostty",
        )?,
        launch(
            "/usr/share/icons/hicolor/128x128/apps/t3code.png",
            "T3 Code",
            "t3code",
        )?,
        launch(
            "/usr/share/icons/hicolor/64x64/apps/chromium.png",
            "Chromium",
            "chromium --remote-debugging-port=9223",
        )?,
        launch(
            "/usr/share/icons/hicolor/64x64/apps/zen-browser.png",
            "Zen",
            "zen-browser --remote-debugging-port=9222",
        )?,
        launch("/usr/share/pixmaps/cider.png", "Cider", "cider")?,
        launch(
            "/usr/share/icons/hicolor/128x128/apps/org.telegram.desktop.png",
            "Telegram",
            "Telegram",
        )?,
        // Right after the launchers, in every state.
        group_gap(),
        Cell {
            stretch: 0,
            fixed: 110,
            widget: Widget::Indicator(Box::new(HomeBattery::new())),
        },
        Cell {
            stretch: 1,
            fixed: 0,
            widget: Widget::Spacer,
        },
    ])
    .context("building the app-launcher layer")?;
    let global_right_tabs_layer =
        FunctionLayer::from_cells(vec![
            button_cell(TabsButton, 1),
            // Zero-width: a region-sized gap before volume, so Tabs sits
            // exactly where the browser row's all-tabs key does.
            Cell { stretch: 0, fixed: 0, widget: Widget::Spacer },
            volume(),
            brightness(),
        ])
            .context("building the global-right-tabs layer")?;
    let mut registry = HashMap::new();
    registry.insert("media".to_string(), media_layer);
    registry.insert("fkeys".to_string(), fkey_layer);
    registry.insert("global-left".to_string(), global_left_layer);
    registry.insert("global-right".to_string(), global_right_layer);
    registry.insert("global-right-media".to_string(), global_right_media_layer);
    registry.insert("global-right-tabs".to_string(), global_right_tabs_layer);
    registry.insert("media-active".to_string(), media_active_layer);
    registry.insert("browser-video".to_string(), browser_video_layer);
    registry.insert("media-overlay".to_string(), media_overlay_layer);
    registry.insert("vlc-media-overlay".to_string(), vlc_media_overlay_layer);
    registry.insert("browser-tabs".to_string(), browser_tabs_layer);
    registry.insert("terminal-nvim".to_string(), terminal_nvim_layer);
    registry.insert("terminal-nvim-debug".to_string(), terminal_nvim_debug_layer);
    registry.insert("terminal-nvim-test".to_string(), terminal_nvim_test_layer);
    registry.insert("terminal-nvim-db".to_string(), terminal_nvim_db_layer);
    registry.insert(
        "terminal-nvim-db-connections".to_string(),
        terminal_nvim_db_connections_layer,
    );
    registry.insert("terminal-pi".to_string(), terminal_pi_layer);
    registry.insert("app-launcher".to_string(), app_launcher_layer);
    registry.insert("vlc".to_string(), vlc_layer);
    registry.insert("t3code".to_string(), t3code_layer()?);
    registry.insert("t3code-keys".to_string(), t3code_keys_layer()?);
    // Permission chooser, least to most permissive.
    registry.insert(
        "t3code-runtime".to_string(),
        FunctionLayer::from_cells(vec![
            close_cell()?,
            button_cell(crate::widgets::t3code::T3RuntimeChoice::new("approval-required"), 1),
            button_cell(crate::widgets::t3code::T3RuntimeChoice::new("auto-accept-edits"), 1),
            button_cell(crate::widgets::t3code::T3RuntimeChoice::new("auto"), 1),
            button_cell(crate::widgets::t3code::T3RuntimeChoice::new("full-access"), 1),
        ])
        .context("building the t3code-runtime layer")?,
    );
    registry.insert(
        "t3code-usage".to_string(),
        FunctionLayer::from_cells(vec![
            close_cell()?,
            gauge_cell(T3GaugeSource::Context, 1),
            group_gap(),
            gauge_cell(T3GaugeSource::Limit(0), 1),
            group_gap(),
            gauge_cell(T3GaugeSource::Limit(1), 1),
        ])
        .context("building the t3code-usage layer")?,
    );
    registry.insert("t3code-approval".to_string(), t3code_approval_layer()?);
    registry.insert("t3code-question".to_string(), t3code_question_layer()?);
    registry.insert(
        "browser-tabs-overlay".to_string(),
        browser_tabs_overlay_layer,
    );
    canonicalize_app_layers(&mut base.app_layers);
    for (name, layer) in base.layers.take().unwrap_or_default() {
        registry.insert(
            name.clone(),
            FunctionLayer::with_config(layer.keys)
                .with_context(|| format!("building configured layer `{name}`"))?,
        );
    }
    // Built-in modal slider layers, entered via a button's `OpenLayer = "..."`.
    registry.insert(
        "brightness".to_string(),
        FunctionLayer::slider_layer(Box::new(BrightnessSlider)),
    );
    registry.insert(
        "kbd_illum".to_string(),
        FunctionLayer::slider_layer(Box::new(KbdIllumSlider)),
    );
    registry.insert(
        "volume".to_string(),
        FunctionLayer::slider_layer(Box::new(VolumeSlider)),
    );
    // base_order[0] = shown when Fn is not held; base_order[1] = shown while Fn held.
    let base_order = if require(base.media_layer_default, "MediaLayerDefault")? {
        ["media".to_string(), "fkeys".to_string()]
    } else {
        ["fkeys".to_string(), "media".to_string()]
    };
    for (class, layer) in base.app_layers.as_ref().into_iter().flatten() {
        if !registry.contains_key(layer) {
            return Err(anyhow!(
                "AppLayers maps class `{class}` to unknown layer `{layer}`"
            ));
        }
    }

    let cfg = Config {
        show_button_outlines: require(base.show_button_outlines, "ShowButtonOutlines")?,
        enable_pixel_shift: require(base.enable_pixel_shift, "EnablePixelShift")?,
        adaptive_brightness: require(base.adaptive_brightness, "AdaptiveBrightness")?,
        font_face: load_font(&require(base.font_template, "FontTemplate")?)?,
        active_brightness: require(base.active_brightness, "ActiveBrightness")?,
        double_press_switch_layers: require(
            base.double_press_switch_layers,
            "DoublePressSwitchLayers",
        )?,
        app_layers: base.app_layers.unwrap_or_default(),
    };
    Ok((
        cfg,
        LayerStore {
            registry,
            base_order,
        },
    ))
}

pub struct ConfigManager {
    inotify_fd: Inotify,
    watch_desc: Option<WatchDescriptor>,
}

fn arm_inotify(inotify_fd: &Inotify) -> Option<WatchDescriptor> {
    let path = user_cfg_path()?;
    let flags = AddWatchFlags::IN_MOVED_TO | AddWatchFlags::IN_CLOSE | AddWatchFlags::IN_ONESHOT;
    match inotify_fd.add_watch(&path, flags) {
        Ok(wd) => Some(wd),
        // The config file not existing yet is normal — there's just nothing to
        // watch. Any other error disables live reload rather than crashing.
        Err(Errno::ENOENT) => None,
        Err(e) => {
            eprintln!(
                "failed to watch {}, live config reload disabled: {e}",
                path.display()
            );
            None
        }
    }
}

impl ConfigManager {
    pub fn new() -> ConfigManager {
        let inotify_fd = Inotify::init(InitFlags::IN_NONBLOCK)
            .expect("failed to initialize inotify for config-file watching");
        let watch_desc = arm_inotify(&inotify_fd);
        ConfigManager {
            inotify_fd,
            watch_desc,
        }
    }
    pub fn load_config(&self) -> Result<(Config, LayerStore)> {
        load_config()
    }
    pub fn update_config(&mut self, cfg: &mut Config, store: &mut LayerStore) -> bool {
        if self.watch_desc.is_none() {
            self.watch_desc = arm_inotify(&self.inotify_fd);
            return false;
        }
        match self.inotify_fd.read_events() {
            Err(Errno::EAGAIN) => false,
            r => self.handle_events(cfg, store, r),
        }
    }
    #[cold]
    fn handle_events(
        &mut self,
        cfg: &mut Config,
        store: &mut LayerStore,
        evts: Result<Vec<InotifyEvent>, Errno>,
    ) -> bool {
        let evts = match evts {
            Ok(evts) => evts,
            Err(e) => {
                eprintln!("inotify read failed, skipping config reload: {e}");
                return false;
            }
        };
        let mut ret = false;
        for evt in evts {
            if Some(evt.wd) != self.watch_desc {
                continue;
            }
            match load_config() {
                Ok((new_cfg, new_store)) => {
                    *cfg = new_cfg;
                    *store = new_store;
                    ret = true;
                }
                Err(e) => {
                    eprintln!("config reload failed, keeping the previous config: {e:#}");
                }
            }
            // Re-arm AFTER the load: load_config reads (opens+closes) the watched
            // file, and the watch includes IN_CLOSE — re-arming beforehand would
            // catch that close and spin an endless reload loop. IN_ONESHOT already
            // consumed the firing watch, so re-arm unconditionally (even on a failed
            // load) so a later fixing edit still triggers a reload.
            self.watch_desc = arm_inotify(&self.inotify_fd);
        }
        ret
    }
    pub fn fd(&self) -> &impl AsFd {
        &self.inotify_fd
    }
}

#[cfg(test)]
mod tests {
    use super::{canonicalize_app_layers, ButtonConfig};
    use std::collections::HashMap;

    #[test]
    fn canonicalizes_legacy_browser_app_layers() {
        let mut layers = Some(HashMap::from([
            ("chromium".to_string(), "chromium-tabs".to_string()),
            ("cider".to_string(), "media-active".to_string()),
        ]));
        canonicalize_app_layers(&mut layers);
        let layers = layers.unwrap();
        assert_eq!(
            layers.get("chromium").map(String::as_str),
            Some("browser-tabs")
        );
        assert_eq!(
            layers.get("cider").map(String::as_str),
            Some("media-active")
        );
    }

    #[test]
    fn accepts_generic_and_legacy_browser_tab_keys() {
        let generic: ButtonConfig = toml::from_str("BrowserTabs = \"active\"").unwrap();
        let legacy: ButtonConfig = toml::from_str("ChromiumTabs = \"active\"").unwrap();
        assert_eq!(generic.browser_tabs.as_deref(), Some("active"));
        assert_eq!(legacy.browser_tabs.as_deref(), Some("active"));
    }
}

/// Renders the T3 Code layers to PNGs for a visual check:
/// `TINY_DFR_PREVIEW_DIR=/some/dir cargo test t3code_layer_preview -- --ignored`.
/// Output is the raw (rotated) framebuffer orientation, 60 px wide.
#[cfg(test)]
mod t3code_preview {
    use super::*;
    use crate::function_layer::LayerArea;
    use crate::store::{key, Store, Value};
    use cairo::{Format, ImageSurface};

    const BAR_LENGTH: i32 = 2170;
    const BAR_HEIGHT: i32 = 60;
    // Center width with 2 / 3 global-right buttons (the 3rd appears while media plays).
    const CENTER_WIDTHS: [i32; 2] = [1672, 1506];

    fn store(approval_kind: &str, running: bool) -> Store {
        let mut s = Store::new();
        let now = chrono::Utc::now().timestamp_millis() as f64;
        let text = |s: &mut Store, k: &str, v: &str| s.set(k, Value::Text(v.into())).unwrap();
        s.set(key::T3_CONNECTED, Value::Bool(true)).unwrap();
        text(&mut s, key::T3_THREAD_ID, "t");
        text(
            &mut s,
            key::T3_THREAD_STATUS,
            if running { "running" } else { "completed" },
        );
        s.set(key::T3_THREAD_RUNNING, Value::Bool(running)).unwrap();
        text(&mut s, key::T3_RUNTIME_MODE, "auto-accept-edits");
        text(&mut s, key::T3_INTERACTION_MODE, "plan");
        text(&mut s, key::T3_MODEL, "Claude Opus 5.5");
        s.set(key::T3_CONTEXT_USED, Value::Number(744_674.0))
            .unwrap();
        s.set(key::T3_CONTEXT_MAX, Value::Number(1_000_000.0))
            .unwrap();
        for (slot, (label, pct)) in [("Weekly", 8.0), ("Weekly · Fable", 91.0)]
            .iter()
            .enumerate()
        {
            text(&mut s, &key::t3_limit(slot, "label"), label);
            s.set(key::t3_limit(slot, "percent"), Value::Number(*pct))
                .unwrap();
            s.set(
                key::t3_limit(slot, "resets_at_ms"),
                Value::Number(now + 3.6e8),
            )
            .unwrap();
        }
        text(&mut s, key::T3_APPROVAL_REQUEST_ID, "r");
        text(&mut s, key::T3_APPROVAL_THREAD_ID, "t");
        text(
            &mut s,
            key::T3_APPROVAL_THREAD_TITLE,
            "Add T3 Code to Homebar",
        );
        text(&mut s, key::T3_APPROVAL_KIND, approval_kind);
        s.set(key::T3_APPROVAL_COUNT, Value::Number(2.0)).unwrap();
        s
    }

    fn render(layer: &mut FunctionLayer, store: &Store, width: i32, path: &std::path::Path) {
        let cfg = Config {
            show_button_outlines: true,
            enable_pixel_shift: false,
            font_face: load_font(":bold").unwrap(),
            adaptive_brightness: false,
            active_brightness: 128,
            double_press_switch_layers: 0,
            app_layers: HashMap::new(),
        };
        let surface = ImageSurface::create(Format::ARgb32, BAR_HEIGHT, BAR_LENGTH).unwrap();
        let area = LayerArea {
            left: 0.0,
            width,
            height: BAR_HEIGHT,
        };
        layer
            .draw_in(&cfg, area, &surface, (0.0, 0.0), store, true)
            .unwrap();
        let mut file = std::fs::File::create(path).unwrap();
        surface.write_to_png(&mut file).unwrap();
    }

    #[test]
    #[ignore]
    fn t3code_layer_preview() {
        let dir = std::path::PathBuf::from(
            std::env::var("TINY_DFR_PREVIEW_DIR").expect("set TINY_DFR_PREVIEW_DIR"),
        );
        for width in CENTER_WIDTHS {
            let out = |name: &str| dir.join(format!("{name}-{width}.png"));
            render(&mut t3code_layer().unwrap(), &store("command", true), width, &out("t3code-running"));
            render(&mut t3code_layer().unwrap(), &store("command", false), width, &out("t3code-idle"));
            render(&mut t3code_approval_layer().unwrap(), &store("command", true), width, &out("t3code-approval"));
            render(&mut t3code_approval_layer().unwrap(), &store("user_input", true), width, &out("t3code-question"));
            render(&mut t3code_keys_layer().unwrap(), &store("command", true), width, &out("t3code-keys"));
        }
    }

    /// Every registered layer, drawn with the user's real config and font.
    #[test]
    #[ignore]
    fn all_layers_preview() {
        let dir = std::path::PathBuf::from(
            std::env::var("TINY_DFR_PREVIEW_DIR").expect("set TINY_DFR_PREVIEW_DIR"),
        );
        let (cfg, mut layers) = load_config().unwrap();
        let store = store("command", true);
        for (name, layer) in layers.registry.iter_mut() {
            let surface = ImageSurface::create(Format::ARgb32, BAR_HEIGHT, BAR_LENGTH).unwrap();
            let area = LayerArea { left: 0.0, width: 1672, height: BAR_HEIGHT };
            if layer.draw_in(&cfg, area, &surface, (0.0, 0.0), &store, true).is_ok() {
                let mut file = std::fs::File::create(dir.join(format!("{name}.png"))).unwrap();
                surface.write_to_png(&mut file).unwrap();
            }
        }
    }
}
