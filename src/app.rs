//! The application hub: owns the reactive Store, layer resolution, redraw/dispatch
//! bookkeeping, and the single effectful site (`apply`). `real_main` owns epoll and
//! source-specific polling, then feeds normalized [`AppEvent`]s into `App`.
use ::input::event::{
    keyboard::{KeyState, KeyboardEvent, KeyboardEventTrait},
    Event,
};
use anyhow::{anyhow, Context as AnyhowContext, Result};
use cairo::{Context, Format, ImageSurface};
use chrono::{Local, Timelike};
use input_linux::{uinput::UInputHandle, EventKind, Key};
use input_linux_sys::{input_id, uinput_setup};
use libc::c_char;
use std::{
    cmp::min,
    collections::HashMap,
    fs::File,
    process::Command,
    time::{Duration, Instant},
};

use crate::action::{Action, Edge};
use crate::backlight::BacklightManager;
use crate::browser::{BrowserClient, BrowserKind, BrowserMediaTiming, BrowserTabsState};
use crate::config::{Config, ConfigManager};
use crate::display::DrmBackend;
use crate::event::AppEvent;
use crate::function_layer::LayerArea;
use crate::input::toggle_keys;
use crate::kbd_backlight::KbdBacklight;
use crate::layer::{LayerStore, ResolverState, TouchTarget};
use crate::mpris::{MediaState, MprisClient};
use crate::nvim_bridge::{NvimBridgeClient, NvimBridgeSnapshot};
use crate::pi_state::{PiState, PiStateClient};
use crate::pixel_shift::PixelShiftManager;
use crate::store::{key, StateKey, Store, Value};
use crate::t3code::{approval_kind_is_answerable, T3Client, T3State};
use crate::terminal::{TerminalApp, TerminalContextClient, TerminalState};
use crate::touch::{TouchPhase, TouchSample};
use crate::volume::VolumeMixer;
use crate::{dbg_ts, BUTTON_SPACING_PX, TIMEOUT_MS, TOUCH_ACTIVE_POLL_MS};

const GLOBAL_LEFT_LAYER: &str = "global-left";
const GLOBAL_RIGHT_LAYER: &str = "global-right";
const GLOBAL_RIGHT_MEDIA_LAYER: &str = "global-right-media";
const GLOBAL_RIGHT_TABS_LAYER: &str = "global-right-tabs";
const MEDIA_ACTIVE_LAYER: &str = "media-active";
const MEDIA_OVERLAY_LAYER: &str = "media-overlay";
const BROWSER_TABS_LAYER: &str = "browser-tabs";
const BROWSER_VIDEO_LAYER: &str = "browser-video";
const TERMINAL_NVIM_LAYER: &str = "terminal-nvim";
const TERMINAL_NVIM_DEBUG_LAYER: &str = "terminal-nvim-debug";
const TERMINAL_NVIM_TEST_LAYER: &str = "terminal-nvim-test";
const TERMINAL_NVIM_DB_LAYER: &str = "terminal-nvim-db";
const TERMINAL_NVIM_DB_CONNECTIONS_LAYER: &str = "terminal-nvim-db-connections";
const TERMINAL_PI_LAYER: &str = "terminal-pi";
const APP_LAUNCHER_LAYER: &str = "app-launcher";
const VLC_LAYER: &str = "vlc";
const T3_LAYER: &str = "t3code";
const T3_APPROVAL_LAYER: &str = "t3code-approval";
const T3_QUESTION_LAYER: &str = "t3code-question";
/// Hyprland window class of the T3 Code desktop app (lowercased).
const T3_WINDOW_CLASS: &str = "com.t3tools.t3code";
const VLC_MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.vlc";
/// Playback rates the VLC speed button steps through.
const MEDIA_RATES: [f64; 5] = [1.0, 1.25, 1.5, 1.75, 2.0];

pub(crate) struct AppGeometry {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) db_width: u32,
    pub(crate) db_height: u32,
}

/// Owns the application state, the render target, and the event dispatch. The I/O
/// that drives it (drm, epoll, libinput, udev, the digitizer reader, the config
/// manager) stays in `real_main`.
pub(crate) struct App {
    store: LayerStore,
    runtime: Store,
    rstate: ResolverState,
    touches: HashMap<i32, TouchTarget>,
    /// Keys sent down and not yet up.
    held_keys: Vec<Key>,
    /// Hyprland address of the focused window.
    focused_window: String,
    backlight: BacklightManager,
    /// Keyboard backlight LED, driven by the keyboard-illumination slider.
    kbd: KbdBacklight,
    /// PipeWire default sink volume, driven by the volume slider.
    volume: VolumeMixer,
    mpris: MprisClient,
    browser: BrowserClient,
    terminal: TerminalContextClient,
    nvim: NvimBridgeClient,
    pi_state: PiStateClient,
    t3: T3Client,
    uinput: UInputHandle<File>,
    cfg: Config,
    width: u16,
    height: u16,
    pixel_shift: PixelShiftManager,
    /// The render target the active layer draws into; copied into the drm fb.
    surface: ImageSurface,
    screenshot_requested: bool,
    needs_complete_redraw: bool,
    /// Last resolved layer name, for the `LAYER {} -> {}` transition log.
    prev_active: String,
    /// Last terminal context signature, for focused Ghostty/tmux diagnostics.
    prev_terminal: String,
    /// The time-display redraw throttle: the last second/minute we redrew at.
    last_redraw_ts: u32,
    /// Timestamp of the last Fn press, for the double-press layer-swap timing.
    last: Instant,
}

fn media_is_browser(player: &str) -> bool {
    let player = player.to_ascii_lowercase();
    player.contains("chromium")
        || player.contains("chrome")
        || player.contains("firefox")
        || player.contains("zen")
}

/// The preset after `rate`, wrapping to the first; an off-preset rate snaps to
/// the next preset above it.
fn next_media_rate(rate: f64) -> f64 {
    MEDIA_RATES
        .iter()
        .copied()
        .find(|preset| *preset > rate + 0.01)
        .unwrap_or(MEDIA_RATES[0])
}

fn supplement_media_timing(media: &mut MediaState, timing: Option<BrowserMediaTiming>) {
    let Some(timing) = timing else {
        return;
    };
    if timing.length_us > 0.0 {
        media.length_us = timing.length_us;
    }
    if timing.position_us >= 0.0 {
        media.position_us = timing.position_us;
    }
}

fn titles_probably_match(media_title: &str, focused_title: &str) -> bool {
    let media = normalize_media_title(media_title);
    let focused = normalize_media_title(focused_title);
    !media.is_empty()
        && !focused.is_empty()
        && (focused.contains(&media) || media.contains(&focused))
}

fn initial_terminal_values() -> Vec<(&'static str, Value)> {
    vec![
        (key::PI_MODEL, Value::Text(String::new())),
        (key::PI_PROVIDER, Value::Text(String::new())),
        (key::PI_THINKING, Value::Text(String::new())),
        (key::PI_WORKFLOW_MODE, Value::Text(String::new())),
        (key::PI_MODEL_NAME, Value::Text(String::new())),
        (key::PI_RUNNING, Value::Bool(false)),
        (key::PI_CONTEXT_PERCENT, Value::Number(-1.0)),
        (key::PI_CONTEXT_TOKENS, Value::Number(0.0)),
        (key::TERMINAL_AVAILABLE, Value::Bool(false)),
        (key::TERMINAL_NAME, Value::Text(String::new())),
        (key::TERMINAL_KIND, Value::Text(String::new())),
        (key::TERMINAL_ROOT_PID, Value::Number(0.0)),
        (key::TERMINAL_COMMAND, Value::Text(String::new())),
        (key::TERMINAL_CWD, Value::Text(String::new())),
        (key::TERMINAL_APP, Value::Text(String::new())),
        (key::TERMINAL_APP_PID, Value::Number(0.0)),
        (key::TERMINAL_NVIM_PID, Value::Number(0.0)),
        (key::TERMINAL_TMUX_CLIENT_PID, Value::Number(0.0)),
        (key::TERMINAL_TMUX_CLIENT_TTY, Value::Text(String::new())),
        (key::TERMINAL_TMUX_SESSION, Value::Text(String::new())),
        (key::TERMINAL_TMUX_WINDOW, Value::Text(String::new())),
        (key::TERMINAL_TMUX_PANE_INDEX, Value::Text(String::new())),
        (key::TERMINAL_TMUX_PANE_ID, Value::Text(String::new())),
        (key::TERMINAL_TMUX_PANE_PID, Value::Number(0.0)),
        (key::TERMINAL_TMUX_PANE_COMMAND, Value::Text(String::new())),
        (key::TERMINAL_TMUX_PANE_PATH, Value::Text(String::new())),
        (key::TERMINAL_TMUX_PANE_TITLE, Value::Text(String::new())),
    ]
}

fn normalize_media_title(title: &str) -> String {
    let mut title = title.trim();
    // Chromium titles often start with notification counts like "(695) YouTube".
    if let Some(rest) = title.strip_prefix('(') {
        if let Some((digits, after)) = rest.split_once(')') {
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                title = after.trim_start();
            }
        }
    }
    title
        .trim_end_matches(" - YouTube")
        .trim_end_matches(" – YouTube")
        .trim_end_matches(" — YouTube")
        .to_ascii_lowercase()
}

/// Flatten the T3 worker's state into `t3.*` Store keys.
/// Left / center / right areas of the bar. The always-global edge controls are
/// compact; the app-control center gets the remaining width. `right_layer`
/// is the global-right layer shown, or `None` to hide that cluster.
/// Gap between the bar's three regions (esc / app / system keys), wider
/// than the gap between keys so the regions read as groups (Apple used 32 px).
const REGION_GAP_PX: i32 = 32;

pub(crate) fn bar_layout(
    width: i32,
    height: i32,
    right_layer: Option<&str>,
) -> (LayerArea, LayerArea, LayerArea) {
    let global_button_width = ((height as f64) * 2.5).round() as i32;
    let global_button_width = global_button_width.clamp(120, 190);
    let left_width = global_button_width;
    // (key widths in global-button units, key count). Now playing is a
    // double-width key so it can show the track.
    // The extra px give the now-playing title room for a short track name.
    let (units, keys, extra) = match right_layer {
        None => (0, 0, 0),
        // Now playing, play/pause, volume, brightness.
        Some(GLOBAL_RIGHT_MEDIA_LAYER) => (4, 4, 28),
        // Tabs, a zero-width spacer (a region-sized gap), volume, brightness.
        Some(GLOBAL_RIGHT_TABS_LAYER) => (3, 4, 0),
        Some(_) => (2, 2, 0),
    };
    // No right cluster: the center runs to the edge.
    let (right_width, right_gap) = if keys > 0 {
        (
            global_button_width * units + BUTTON_SPACING_PX * (keys - 1) + extra,
            REGION_GAP_PX,
        )
    } else {
        (0, 0)
    };
    let center_left = left_width as f64 + REGION_GAP_PX as f64;
    let center_width = (width - left_width - right_width - REGION_GAP_PX - right_gap).max(1);
    let right_left = (width - right_width) as f64;
    (
        LayerArea {
            left: 0.0,
            width: left_width,
            height,
        },
        LayerArea {
            left: center_left,
            width: center_width,
            height,
        },
        LayerArea {
            left: right_left,
            width: right_width,
            height,
        },
    )
}

fn store_t3_values(runtime: &mut Store, state: T3State) -> Result<()> {
    runtime.set(key::T3_CONNECTED, Value::Bool(state.connected))?;
    runtime.set(key::T3_ENV_ID, Value::Text(state.environment_id))?;
    runtime.set(key::T3_THREAD_ID, Value::Text(state.thread_id))?;
    runtime.set(key::T3_THREAD_TITLE, Value::Text(state.thread_title))?;
    runtime.set(key::T3_THREAD_STATUS, Value::Text(state.thread_status))?;
    runtime.set(key::T3_THREAD_RUNNING, Value::Bool(state.thread_running))?;
    runtime.set(key::T3_RUNTIME_MODE, Value::Text(state.runtime_mode))?;
    runtime.set(key::T3_RUNTIME_MODES, Value::Text(state.runtime_modes))?;
    runtime.set(
        key::T3_INTERACTION_MODE,
        Value::Text(state.interaction_mode),
    )?;
    runtime.set(key::T3_MODEL, Value::Text(state.model))?;
    runtime.set(key::T3_PROVIDER, Value::Text(state.provider))?;
    runtime.set(key::T3_CONTEXT_USED, Value::Number(state.context_used))?;
    runtime.set(key::T3_CONTEXT_MAX, Value::Number(state.context_max))?;
    runtime.set(key::T3_DIFF_ADDED, Value::Number(state.diff_added))?;
    runtime.set(key::T3_DIFF_REMOVED, Value::Number(state.diff_removed))?;
    for slot in 0..key::T3_LIMIT_SLOTS {
        let window = state.limits.get(slot);
        runtime.set(
            key::t3_limit(slot, "label"),
            Value::Text(window.map(|w| w.label.clone()).unwrap_or_default()),
        )?;
        runtime.set(
            key::t3_limit(slot, "percent"),
            Value::Number(window.map(|w| w.used_percent).unwrap_or(-1.0)),
        )?;
        runtime.set(
            key::t3_limit(slot, "resets_at_ms"),
            Value::Number(window.map(|w| w.resets_at_ms).unwrap_or(0.0)),
        )?;
    }
    runtime.set(
        key::T3_APPROVAL_REQUEST_ID,
        Value::Text(state.approval_request_id),
    )?;
    runtime.set(
        key::T3_APPROVAL_THREAD_ID,
        Value::Text(state.approval_thread_id),
    )?;
    runtime.set(
        key::T3_APPROVAL_THREAD_TITLE,
        Value::Text(state.approval_thread_title),
    )?;
    runtime.set(key::T3_APPROVAL_KIND, Value::Text(state.approval_kind))?;
    runtime.set(key::T3_APPROVAL_DETAIL, Value::Text(state.approval_detail))?;
    runtime.set(
        key::T3_APPROVAL_COUNT,
        Value::Number(state.approval_count as f64),
    )?;
    Ok(())
}

impl App {
    /// Build the App. `uinput`, `backlight`, and `kbd` are opened in `real_main`
    /// and handed in; the daemon runs in the user session, so no privilege drop is
    /// involved (device access comes from group/udev rules — see the README).
    pub(crate) fn new(
        cfg_mgr: &ConfigManager,
        geometry: AppGeometry,
        uinput: UInputHandle<File>,
        backlight: BacklightManager,
        kbd: KbdBacklight,
    ) -> App {
        // Fatal at startup: an unloadable config means the daemon cannot run. This
        // runs under `real_main`'s catch_unwind, so the panic paints the crash bar.
        let (cfg, store) = cfg_mgr
            .load_config()
            .unwrap_or_else(|e| panic!("failed to load configuration: {e:#}"));
        let pixel_shift = PixelShiftManager::new();
        let last = Instant::now();
        // In-process PipeWire volume via wpctl (see volume.rs); spawns its apply thread.
        let volume = VolumeMixer::new();
        let mpris = MprisClient::new();
        let browser = BrowserClient::new();
        let terminal = TerminalContextClient::new();
        let nvim = NvimBridgeClient::new();
        let pi_state = PiStateClient::new();
        let t3 = T3Client::new();
        let mut runtime = Store::new();
        runtime
            .set(
                key::HARDWARE_BRIGHTNESS,
                Value::Number(backlight.display_level()),
            )
            .expect("built-in Store key must be valid");
        runtime
            .set(key::HARDWARE_KBD_ILLUM, Value::Number(kbd.level()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::CONTEXT_FOCUS_CLASS, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::CONTEXT_FOCUS_TITLE, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::MEDIA_ACTIVE_PLAYER, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::MEDIA_ACTIVE_TRACK_ID, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::MEDIA_ACTIVE_STATUS, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::MEDIA_ACTIVE_TITLE, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::MEDIA_ACTIVE_ARTIST, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::MEDIA_ACTIVE_ART_URL, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::MEDIA_ACTIVE_LENGTH, Value::Number(0.0))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::MEDIA_ACTIVE_POSITION, Value::Number(0.0))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::MEDIA_ACTIVE_RATE, Value::Number(1.0))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::BROWSER_MEDIA_ACTIVE, Value::Bool(false))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::BROWSER_TABS_AVAILABLE, Value::Bool(false))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::BROWSER_TABS_JSON, Value::Text("[]".to_string()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::BROWSER_TABS_COUNT, Value::Number(0.0))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::BROWSER_TABS_ACTIVE_INDEX, Value::Number(-1.0))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_BRIDGE_AVAILABLE, Value::Bool(false))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_BRIDGE_SOCKET, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_PID, Value::Number(0.0))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_CWD, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_FILE, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_FILETYPE, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_MODE, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_DAP_ACTIVE, Value::Bool(false))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_DAP_STATE, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_DAP_ADAPTER, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_DAP_SESSION, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_DAPUI_AVAILABLE, Value::Bool(false))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_DAPUI_VISIBLE, Value::Bool(false))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_NEOTEST_AVAILABLE, Value::Bool(false))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_NEOTEST_SUMMARY_VISIBLE, Value::Bool(false))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_NEOTEST_UPDATED_AT_MS, Value::Number(0.0))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_EXTRAS_JSON, Value::Text(String::new()))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_DBUI_AVAILABLE, Value::Bool(false))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_DBUI_VISIBLE, Value::Bool(false))
            .expect("built-in Store key must be valid");
        runtime
            .set(key::NVIM_DBUI_IN_BUFFER, Value::Bool(false))
            .expect("built-in Store key must be valid");
        runtime
            .set(
                key::NVIM_DBUI_CONNECTIONS_JSON,
                Value::Text("[]".to_string()),
            )
            .expect("built-in Store key must be valid");
        store_t3_values(&mut runtime, T3State::default())
            .expect("built-in Store key must be valid");
        for (key, value) in initial_terminal_values() {
            runtime
                .set(key, value)
                .expect("built-in Store key must be valid");
        }
        runtime.clear_dirty();

        // uinput virtual-device setup.
        uinput
            .set_evbit(EventKind::Key)
            .expect("failed to enable key events on the uinput device");
        for k in Key::iter() {
            uinput
                .set_keybit(k)
                .expect("failed to register a key on the uinput device");
        }
        let mut dev_name_c = [0 as c_char; 80];
        let dev_name = "Dynamic Function Row Virtual Input Device".as_bytes();
        for i in 0..dev_name.len() {
            dev_name_c[i] = dev_name[i] as c_char;
        }
        uinput
            .dev_setup(&uinput_setup {
                id: input_id {
                    bustype: 0x19,
                    vendor: 0x1209,
                    product: 0x316E,
                    version: 1,
                },
                ff_effects_max: 0,
                name: dev_name_c,
            })
            .expect("failed to configure the uinput device");
        uinput
            .dev_create()
            .expect("failed to create the uinput device");

        let surface = ImageSurface::create(
            Format::ARgb32,
            geometry.db_width as i32,
            geometry.db_height as i32,
        )
        .expect("failed to create the render surface");
        let rstate = ResolverState::default();
        let touches: HashMap<i32, TouchTarget> = HashMap::new();
        let last_redraw_ts = {
            let active = store.resolve(&rstate);
            if store.get(&active).faster_refresh() {
                Local::now().second()
            } else {
                Local::now().minute()
            }
        };
        App {
            store,
            runtime,
            rstate,
            touches,
            held_keys: Vec::new(),
            focused_window: String::new(),
            backlight,
            kbd,
            volume,
            mpris,
            browser,
            terminal,
            nvim,
            pi_state,
            t3,
            uinput,
            cfg,
            width: geometry.width,
            height: geometry.height,
            pixel_shift,
            surface,
            screenshot_requested: false,
            needs_complete_redraw: true,
            prev_active: String::new(),
            prev_terminal: String::new(),
            last_redraw_ts,
            last,
        }
    }

    /// Refresh cheap hardware sources into the Store before render.
    pub(crate) fn refresh_sources(&mut self) -> Result<()> {
        self.runtime.set(
            key::HARDWARE_BRIGHTNESS,
            Value::Number(self.backlight.display_level()),
        )?;
        self.runtime
            .set(key::HARDWARE_KBD_ILLUM, Value::Number(self.kbd.level()))?;
        let old_center = self.center_layer().map(str::to_string);
        let old_right = self.global_right_layer();
        self.refresh_browser_tabs(false)?;
        self.refresh_media()?;
        self.refresh_terminal()?;
        self.refresh_nvim_bridge()?;
        self.refresh_pi_state()?;
        if old_center.as_deref() != self.center_layer() || old_right != self.global_right_layer() {
            self.needs_complete_redraw = true;
        }
        Ok(())
    }

    fn refresh_media(&mut self) -> Result<()> {
        let identity = |rt: &Store| {
            (
                rt.text(key::MEDIA_ACTIVE_PLAYER).unwrap_or("").to_string(),
                rt.text(key::MEDIA_ACTIVE_TRACK_ID).unwrap_or("").to_string(),
                crate::widgets::media::MediaWidget::seekable(rt),
            )
        };
        let before = identity(&self.runtime);
        self.refresh_media_state()?;
        if identity(&self.runtime) != before {
            // The player or track changed under a scrubbing finger: end the
            // scrub now (no seek), even if the finger never moves again.
            let slots: Vec<i32> = self.touches.keys().copied().collect();
            for slot in slots {
                if let Some(TouchTarget::Media { layer, btn }) = self.touches.get(&slot) {
                    let (layer, btn) = (layer.clone(), *btn);
                    let full = LayerArea::full(self.width as i32, self.height as i32);
                    self.store.get_mut(&layer).on_cancel_at(btn, &self.runtime, full);
                    self.touches.insert(slot, TouchTarget::Button { layer, btn, inside: false });
                    self.needs_complete_redraw = true;
                }
            }
        }
        Ok(())
    }

    fn refresh_media_state(&mut self) -> Result<()> {
        let prefer = self.is_vlc_focused().then_some(VLC_MPRIS_PREFIX);
        if let Some(mut media) = self.mpris.refresh(prefer)? {
            if media_is_browser(&media.player) {
                let timing = self
                    .browser
                    .media_timing()
                    .inspect_err(|err| eprintln!("browser media timing: {err:#}"))
                    .ok()
                    .flatten();
                supplement_media_timing(&mut media, timing);
            }
            self.store_media(media)?;
        } else {
            self.runtime
                .set(key::MEDIA_ACTIVE_PLAYER, Value::Text(String::new()))?;
            self.runtime
                .set(key::MEDIA_ACTIVE_TRACK_ID, Value::Text(String::new()))?;
            self.runtime
                .set(key::MEDIA_ACTIVE_STATUS, Value::Text(String::new()))?;
            self.runtime
                .set(key::MEDIA_ACTIVE_TITLE, Value::Text(String::new()))?;
            self.runtime
                .set(key::MEDIA_ACTIVE_ARTIST, Value::Text(String::new()))?;
            self.runtime
                .set(key::MEDIA_ACTIVE_ART_URL, Value::Text(String::new()))?;
            self.runtime
                .set(key::MEDIA_ACTIVE_LENGTH, Value::Number(0.0))?;
            self.runtime
                .set(key::MEDIA_ACTIVE_POSITION, Value::Number(0.0))?;
            self.runtime
                .set(key::MEDIA_ACTIVE_RATE, Value::Number(1.0))?;
            self.runtime
                .set(key::BROWSER_MEDIA_ACTIVE, Value::Bool(false))?;
        }
        Ok(())
    }

    fn refresh_browser_tabs(&mut self, force: bool) -> Result<()> {
        let focused_title = self
            .runtime
            .text(key::CONTEXT_FOCUS_TITLE)
            .unwrap_or("")
            .to_string();
        let kind = self.focused_browser_kind();
        let state = match self.browser.refresh_tabs(kind, &focused_title, force) {
            Ok(state) => state,
            Err(err) => {
                eprintln!("browser ({}): {err:#}", self.browser.active_protocol_name());
                BrowserTabsState::unavailable()
            }
        };
        self.store_browser_tabs(state)
    }

    fn store_browser_tabs(&mut self, state: BrowserTabsState) -> Result<()> {
        self.runtime
            .set(key::BROWSER_TABS_AVAILABLE, Value::Bool(state.available))?;
        self.runtime
            .set(key::BROWSER_TABS_JSON, Value::Text(state.tabs_json))?;
        self.runtime
            .set(key::BROWSER_TABS_COUNT, Value::Number(state.count as f64))?;
        self.runtime.set(
            key::BROWSER_TABS_ACTIVE_INDEX,
            Value::Number(state.active_index.map(|idx| idx as f64).unwrap_or(-1.0)),
        )?;
        Ok(())
    }

    fn store_media(&mut self, media: MediaState) -> Result<()> {
        let browser_media_active = media_is_browser(&media.player);
        self.runtime
            .set(key::MEDIA_ACTIVE_PLAYER, Value::Text(media.player))?;
        self.runtime
            .set(key::MEDIA_ACTIVE_TRACK_ID, Value::Text(media.track_id))?;
        self.runtime
            .set(key::MEDIA_ACTIVE_STATUS, Value::Text(media.status))?;
        self.runtime
            .set(key::MEDIA_ACTIVE_TITLE, Value::Text(media.title))?;
        self.runtime
            .set(key::MEDIA_ACTIVE_ARTIST, Value::Text(media.artist))?;
        self.runtime
            .set(key::MEDIA_ACTIVE_ART_URL, Value::Text(media.art_url))?;
        self.runtime
            .set(key::MEDIA_ACTIVE_LENGTH, Value::Number(media.length_us))?;
        self.runtime
            .set(key::MEDIA_ACTIVE_POSITION, Value::Number(media.position_us))?;
        self.runtime
            .set(key::MEDIA_ACTIVE_RATE, Value::Number(media.rate))?;
        self.runtime
            .set(key::BROWSER_MEDIA_ACTIVE, Value::Bool(browser_media_active))?;
        Ok(())
    }

    fn refresh_terminal(&mut self) -> Result<()> {
        let focused_class = self
            .runtime
            .text(key::CONTEXT_FOCUS_CLASS)
            .unwrap_or("")
            .to_string();
        let state = self.terminal.refresh(&focused_class);
        self.store_terminal(state)
    }

    pub(crate) fn t3_wake_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        self.t3.wake_fd()
    }

    pub(crate) fn drain_t3_wake(&mut self) -> bool {
        self.t3.drain_wake()
    }

    fn on_t3_changed(&mut self) -> Result<()> {
        let old_center = self.center_layer().map(str::to_string);
        store_t3_values(&mut self.runtime, self.t3.state())?;
        if old_center.as_deref() != self.center_layer() {
            self.needs_complete_redraw = true;
        }
        Ok(())
    }

    fn t3_approval_pending(&self) -> bool {
        !self
            .runtime
            .text(key::T3_APPROVAL_REQUEST_ID)
            .unwrap_or("")
            .is_empty()
    }

    fn is_t3_focused(&self) -> bool {
        self.focused_class_lower() == T3_WINDOW_CLASS
    }

    fn store_terminal(&mut self, state: TerminalState) -> Result<()> {
        let signature = format!(
            "available={} terminal={} kind={} app={} cmd={} app_pid={:?} nvim_pid={:?} tmux_pane={} ghostty_pid_windows={} ambiguous={}",
            state.available,
            state.terminal,
            state.kind.as_str(),
            state.app.as_str(),
            state.command,
            state.app_pid,
            state.nvim_pid,
            state
                .tmux
                .as_ref()
                .map(|tmux| tmux.pane_id.as_str())
                .unwrap_or(""),
            state.ghostty_pid_window_count,
            state.ambiguous
        );
        if signature != self.prev_terminal {
            eprintln!("[dbg {:.6}] TERMINAL {signature}", dbg_ts());
            self.prev_terminal = signature;
        }

        self.runtime
            .set(key::TERMINAL_AVAILABLE, Value::Bool(state.available))?;
        self.runtime
            .set(key::TERMINAL_NAME, Value::Text(state.terminal))?;
        self.runtime.set(
            key::TERMINAL_KIND,
            Value::Text(state.kind.as_str().to_string()),
        )?;
        self.runtime.set(
            key::TERMINAL_ROOT_PID,
            Value::Number(state.root_pid.unwrap_or(0) as f64),
        )?;
        self.runtime
            .set(key::TERMINAL_COMMAND, Value::Text(state.command))?;
        self.runtime
            .set(key::TERMINAL_CWD, Value::Text(state.cwd))?;
        self.runtime.set(
            key::TERMINAL_APP,
            Value::Text(state.app.as_str().to_string()),
        )?;
        self.runtime.set(
            key::TERMINAL_APP_PID,
            Value::Number(state.app_pid.unwrap_or(0) as f64),
        )?;
        self.runtime.set(
            key::TERMINAL_NVIM_PID,
            Value::Number(state.nvim_pid.unwrap_or(0) as f64),
        )?;
        if let Some(tmux) = state.tmux {
            self.runtime.set(
                key::TERMINAL_TMUX_CLIENT_PID,
                Value::Number(tmux.client_pid.unwrap_or(0) as f64),
            )?;
            self.runtime
                .set(key::TERMINAL_TMUX_CLIENT_TTY, Value::Text(tmux.client_tty))?;
            self.runtime
                .set(key::TERMINAL_TMUX_SESSION, Value::Text(tmux.session))?;
            self.runtime
                .set(key::TERMINAL_TMUX_WINDOW, Value::Text(tmux.window))?;
            self.runtime
                .set(key::TERMINAL_TMUX_PANE_INDEX, Value::Text(tmux.pane_index))?;
            self.runtime
                .set(key::TERMINAL_TMUX_PANE_ID, Value::Text(tmux.pane_id))?;
            self.runtime.set(
                key::TERMINAL_TMUX_PANE_PID,
                Value::Number(tmux.pane_pid.unwrap_or(0) as f64),
            )?;
            self.runtime.set(
                key::TERMINAL_TMUX_PANE_COMMAND,
                Value::Text(tmux.pane_command),
            )?;
            self.runtime
                .set(key::TERMINAL_TMUX_PANE_PATH, Value::Text(tmux.pane_path))?;
            self.runtime
                .set(key::TERMINAL_TMUX_PANE_TITLE, Value::Text(tmux.pane_title))?;
        } else {
            self.runtime
                .set(key::TERMINAL_TMUX_CLIENT_PID, Value::Number(0.0))?;
            self.runtime
                .set(key::TERMINAL_TMUX_CLIENT_TTY, Value::Text(String::new()))?;
            self.runtime
                .set(key::TERMINAL_TMUX_SESSION, Value::Text(String::new()))?;
            self.runtime
                .set(key::TERMINAL_TMUX_WINDOW, Value::Text(String::new()))?;
            self.runtime
                .set(key::TERMINAL_TMUX_PANE_INDEX, Value::Text(String::new()))?;
            self.runtime
                .set(key::TERMINAL_TMUX_PANE_ID, Value::Text(String::new()))?;
            self.runtime
                .set(key::TERMINAL_TMUX_PANE_PID, Value::Number(0.0))?;
            self.runtime
                .set(key::TERMINAL_TMUX_PANE_COMMAND, Value::Text(String::new()))?;
            self.runtime
                .set(key::TERMINAL_TMUX_PANE_PATH, Value::Text(String::new()))?;
            self.runtime
                .set(key::TERMINAL_TMUX_PANE_TITLE, Value::Text(String::new()))?;
        }
        Ok(())
    }

    fn refresh_nvim_bridge(&mut self) -> Result<()> {
        let preferred_pid = self.terminal_nvim_pid();
        let snapshot = self.nvim.refresh(preferred_pid);
        self.store_nvim_bridge(snapshot)
    }

    fn refresh_pi_state(&mut self) -> Result<()> {
        let preferred_pid = self.runtime.number(key::TERMINAL_APP_PID).unwrap_or(0.0) as u32;
        let preferred_pid = (preferred_pid != 0).then_some(preferred_pid);
        let preferred_cwd = self
            .runtime
            .text(key::TERMINAL_CWD)
            .unwrap_or("")
            .to_string();
        let state = self.pi_state.refresh(
            preferred_pid,
            (!preferred_cwd.is_empty()).then_some(preferred_cwd.as_str()),
        );
        if state.is_none() && self.terminal_app_is(TerminalApp::Pi) {
            // Pi writes its lightweight state file cooperatively. If a write is
            // briefly missed/delayed, keep the last visible labels instead of
            // flickering back to blank while the focused app is still Pi.
            return Ok(());
        }
        self.store_pi_state(state)
    }

    fn store_pi_state(&mut self, state: Option<PiState>) -> Result<()> {
        if let Some(state) = state {
            self.runtime
                .set(key::PI_MODEL, Value::Text(state.model.unwrap_or_default()))?;
            self.runtime.set(
                key::PI_PROVIDER,
                Value::Text(state.provider.unwrap_or_default()),
            )?;
            self.runtime.set(
                key::PI_THINKING,
                Value::Text(state.thinking.unwrap_or_default()),
            )?;
            self.runtime.set(
                key::PI_WORKFLOW_MODE,
                Value::Text(state.workflow_mode.unwrap_or_default()),
            )?;
            self.runtime.set(
                key::PI_MODEL_NAME,
                Value::Text(state.model_name.unwrap_or_default()),
            )?;
            self.runtime.set(key::PI_RUNNING, Value::Bool(state.running))?;
            self.runtime.set(
                key::PI_CONTEXT_PERCENT,
                Value::Number(state.context_percent.unwrap_or(-1.0)),
            )?;
            self.runtime.set(
                key::PI_CONTEXT_TOKENS,
                Value::Number(state.context_tokens.unwrap_or(0.0)),
            )?;
        } else {
            self.runtime
                .set(key::PI_MODEL, Value::Text(String::new()))?;
            self.runtime
                .set(key::PI_PROVIDER, Value::Text(String::new()))?;
            self.runtime
                .set(key::PI_THINKING, Value::Text(String::new()))?;
            self.runtime
                .set(key::PI_WORKFLOW_MODE, Value::Text(String::new()))?;
            self.runtime
                .set(key::PI_MODEL_NAME, Value::Text(String::new()))?;
            self.runtime.set(key::PI_RUNNING, Value::Bool(false))?;
            self.runtime
                .set(key::PI_CONTEXT_PERCENT, Value::Number(-1.0))?;
        }
        Ok(())
    }

    fn store_nvim_bridge(&mut self, snapshot: NvimBridgeSnapshot) -> Result<()> {
        self.runtime
            .set(key::NVIM_BRIDGE_AVAILABLE, Value::Bool(snapshot.available))?;
        if let Some(state) = snapshot.selected {
            let db_surface_active = state.dbui.visible || state.dbui.in_buffer;
            self.runtime
                .set(key::NVIM_BRIDGE_SOCKET, Value::Text(state.socket))?;
            self.runtime
                .set(key::NVIM_PID, Value::Number(state.pid as f64))?;
            self.runtime
                .set(key::NVIM_CWD, Value::Text(state.cwd.unwrap_or_default()))?;
            self.runtime
                .set(key::NVIM_FILE, Value::Text(state.file.unwrap_or_default()))?;
            self.runtime.set(
                key::NVIM_FILETYPE,
                Value::Text(state.filetype.unwrap_or_default()),
            )?;
            self.runtime
                .set(key::NVIM_MODE, Value::Text(state.mode.unwrap_or_default()))?;
            self.runtime
                .set(key::NVIM_DAP_ACTIVE, Value::Bool(state.dap.active))?;
            self.runtime.set(
                key::NVIM_DAP_STATE,
                Value::Text(state.dap.state.unwrap_or_default()),
            )?;
            self.runtime.set(
                key::NVIM_DAP_ADAPTER,
                Value::Text(state.dap.adapter.unwrap_or_default()),
            )?;
            self.runtime.set(
                key::NVIM_DAP_SESSION,
                Value::Text(state.dap.session.unwrap_or_default()),
            )?;
            self.runtime.set(
                key::NVIM_DAPUI_AVAILABLE,
                Value::Bool(state.dapui.available),
            )?;
            self.runtime
                .set(key::NVIM_DAPUI_VISIBLE, Value::Bool(state.dapui.visible))?;
            self.runtime.set(
                key::NVIM_NEOTEST_AVAILABLE,
                Value::Bool(state.neotest.available),
            )?;
            self.runtime.set(
                key::NVIM_NEOTEST_SUMMARY_VISIBLE,
                Value::Bool(state.neotest.summary_visible),
            )?;
            self.runtime.set(
                key::NVIM_NEOTEST_UPDATED_AT_MS,
                Value::Number(state.neotest.updated_at_ms.unwrap_or(0) as f64),
            )?;
            self.runtime
                .set(key::NVIM_DBUI_AVAILABLE, Value::Bool(state.dbui.available))?;
            self.runtime
                .set(key::NVIM_DBUI_VISIBLE, Value::Bool(state.dbui.visible))?;
            self.runtime
                .set(key::NVIM_DBUI_IN_BUFFER, Value::Bool(state.dbui.in_buffer))?;
            self.runtime.set(
                key::NVIM_DBUI_CONNECTIONS_JSON,
                Value::Text(serde_json::to_string(&state.dbui.connections)?),
            )?;
            self.runtime
                .set(key::NVIM_EXTRAS_JSON, Value::Text(state.extras.to_string()))?;
            if !db_surface_active
                && self.rstate.modal.as_deref() == Some(TERMINAL_NVIM_DB_CONNECTIONS_LAYER)
            {
                self.rstate.modal = None;
                self.needs_complete_redraw = true;
            }
        } else {
            self.runtime
                .set(key::NVIM_BRIDGE_SOCKET, Value::Text(String::new()))?;
            self.runtime.set(key::NVIM_PID, Value::Number(0.0))?;
            self.runtime
                .set(key::NVIM_CWD, Value::Text(String::new()))?;
            self.runtime
                .set(key::NVIM_FILE, Value::Text(String::new()))?;
            self.runtime
                .set(key::NVIM_FILETYPE, Value::Text(String::new()))?;
            self.runtime
                .set(key::NVIM_MODE, Value::Text(String::new()))?;
            self.runtime.set(key::NVIM_DAP_ACTIVE, Value::Bool(false))?;
            self.runtime
                .set(key::NVIM_DAP_STATE, Value::Text(String::new()))?;
            self.runtime
                .set(key::NVIM_DAP_ADAPTER, Value::Text(String::new()))?;
            self.runtime
                .set(key::NVIM_DAP_SESSION, Value::Text(String::new()))?;
            self.runtime
                .set(key::NVIM_DAPUI_AVAILABLE, Value::Bool(false))?;
            self.runtime
                .set(key::NVIM_DAPUI_VISIBLE, Value::Bool(false))?;
            self.runtime
                .set(key::NVIM_NEOTEST_AVAILABLE, Value::Bool(false))?;
            self.runtime
                .set(key::NVIM_NEOTEST_SUMMARY_VISIBLE, Value::Bool(false))?;
            self.runtime
                .set(key::NVIM_NEOTEST_UPDATED_AT_MS, Value::Number(0.0))?;
            self.runtime
                .set(key::NVIM_EXTRAS_JSON, Value::Text(String::new()))?;
            self.runtime
                .set(key::NVIM_DBUI_AVAILABLE, Value::Bool(false))?;
            self.runtime
                .set(key::NVIM_DBUI_VISIBLE, Value::Bool(false))?;
            self.runtime
                .set(key::NVIM_DBUI_IN_BUFFER, Value::Bool(false))?;
            self.runtime.set(
                key::NVIM_DBUI_CONNECTIONS_JSON,
                Value::Text("[]".to_string()),
            )?;
            if self.rstate.modal.as_deref() == Some(TERMINAL_NVIM_DB_CONNECTIONS_LAYER) {
                self.rstate.modal = None;
                self.needs_complete_redraw = true;
            }
        }
        Ok(())
    }

    fn refresh_key(&mut self, key: &StateKey) -> Result<()> {
        match key.as_str() {
            key::HARDWARE_BRIGHTNESS => self.runtime.set(
                key::HARDWARE_BRIGHTNESS,
                Value::Number(self.backlight.display_level()),
            )?,
            key::HARDWARE_KBD_ILLUM => self
                .runtime
                .set(key::HARDWARE_KBD_ILLUM, Value::Number(self.kbd.level()))?,
            key::AUDIO_VOLUME => self.runtime.set(
                key::AUDIO_VOLUME,
                Value::Number(crate::volume::current_level()),
            )?,
            other => {
                return Err(anyhow!(
                    "no source refresh registered for Store key `{other}`"
                ))
            }
        }
        Ok(())
    }

    /// A Hyprland focus change: map the focused window class to a layer (via
    /// `app_layers` config) and let it take precedence over the base layers. An
    /// unmapped class clears `app`, falling back to the base layer.
    pub(crate) fn on_focus(&mut self, class: &str, title: &str, window: &str) {
        let old_center = self.center_layer().map(str::to_string);
        let old_right = self.global_right_layer();
        let old_class = self.runtime.text(key::CONTEXT_FOCUS_CLASS).unwrap_or("").to_string();
        let window_changed = !window.is_empty() && window != self.focused_window;
        self.focused_window = window.to_string();
        if old_class != class || window_changed {
            // An app's overlay sends keys to the focused window: once focus
            // moves, it would act on the wrong app. Close it (and any one a
            // slider gesture is covering). Sliders and the global media
            // overlay aren't tied to an app.
            let app_specific = |store: &LayerStore, layer: &Option<String>| {
                layer.as_deref().is_some_and(|l| {
                    l != MEDIA_OVERLAY_LAYER && store.get(l).slider_key().is_err()
                })
            };
            if app_specific(&self.store, &self.rstate.modal) {
                self.rstate.modal = None;
            }
            if app_specific(&self.store, &self.rstate.under_modal) {
                self.rstate.under_modal = None;
            }
        }
        self.runtime
            .set(key::CONTEXT_FOCUS_CLASS, Value::Text(class.to_string()))
            .expect("built-in Store key must be valid");
        self.runtime
            .set(key::CONTEXT_FOCUS_TITLE, Value::Text(title.to_string()))
            .expect("built-in Store key must be valid");
        let new_app = self.cfg.app_layers.get(class).cloned();
        if new_app != self.rstate.app {
            eprintln!(
                "[dbg {:.6}] FOCUS class={class:?} -> app_layer={new_app:?}",
                dbg_ts()
            );
            self.rstate.app = new_app;
        }
        if old_center.as_deref() != self.center_layer() || old_right != self.global_right_layer() {
            self.needs_complete_redraw = true;
        }
    }

    pub(crate) fn handle(&mut self, event: AppEvent, cfg_mgr: &mut ConfigManager) -> Result<()> {
        match event {
            AppEvent::Libinput(event) => self.on_libinput(event),
            AppEvent::Touch(sample) => self.on_touch(sample)?,
            AppEvent::FocusChanged { class, title, window } => self.on_focus(&class, &title, &window),
            AppEvent::Screenshot => self.screenshot_requested = true,
            AppEvent::T3Changed => self.on_t3_changed()?,
            AppEvent::ConfigReload => {
                self.reload_config(cfg_mgr)?;
            }
            AppEvent::Tick => self.tick(),
        }
        Ok(())
    }

    /// Pick up an inotify config reload: reset the resolver, drop in-flight touches,
    /// and force a full redraw. Returns whether a reload happened.
    pub(crate) fn reload_config(&mut self, cfg_mgr: &mut ConfigManager) -> Result<bool> {
        if cfg_mgr.update_config(&mut self.cfg, &mut self.store) {
            self.rstate = ResolverState::default();
            let class = self.runtime.text(key::CONTEXT_FOCUS_CLASS)?.to_string();
            self.rstate.app = self.cfg.app_layers.get(&class).cloned();
            self.touches.clear();
            // The widgets that would have sent the key-ups are gone.
            self.release_held_keys();
            self.needs_complete_redraw = true;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Resolve the active layer and log the transition when it changes.
    pub(crate) fn resolve_and_log(&mut self) {
        let active = self.store.resolve(&self.rstate);
        if active != self.prev_active {
            eprintln!(
                "[dbg {:.6}] LAYER {} -> {}",
                dbg_ts(),
                self.prev_active,
                active
            );
            self.prev_active = active;
        }
    }

    /// Compute the epoll wait: the time-to-next-minute, the pixel-shift cadence (whose
    /// `update` may also flag a redraw), and the fast poll while a touch is in flight.
    pub(crate) fn next_timeout(&mut self, touch_down: bool) -> i32 {
        let now = Local::now();
        let ms_left = ((60 - now.second()) * 1000) as i32;
        let mut next_timeout_ms = min(ms_left, TIMEOUT_MS);

        if self.cfg.enable_pixel_shift {
            let (pixel_shift_needs_redraw, pixel_shift_next_timeout_ms) = self.pixel_shift.update();
            if pixel_shift_needs_redraw {
                self.needs_complete_redraw = true;
            }
            next_timeout_ms = min(next_timeout_ms, pixel_shift_next_timeout_ms);
        }

        if self.frame_faster_refresh() {
            next_timeout_ms = min(next_timeout_ms, 1000);
        }

        if self.is_ghostty_focused()
            || self
                .runtime
                .bool(key::NVIM_BRIDGE_AVAILABLE)
                .unwrap_or(false)
        {
            next_timeout_ms = min(next_timeout_ms, 500);
        }

        // A touch awaiting release is on a timer, not an fd event — poll fast
        // enough to catch it, else the loop sleeps up to TIMEOUT_MS and the
        // release (and the key-up it sends) lags by seconds.
        // A pending approval arms after a delay: wake to repaint it armed.
        if !self.runtime.text(key::T3_APPROVAL_REQUEST_ID).unwrap_or("").is_empty() {
            next_timeout_ms = min(next_timeout_ms, 100);
        }

        if touch_down {
            next_timeout_ms = min(next_timeout_ms, TOUCH_ACTIVE_POLL_MS);
        }
        next_timeout_ms
    }

    fn frame_faster_refresh(&self) -> bool {
        self.rstate
            .modal
            .as_deref()
            .is_some_and(|layer| self.store.get(layer).faster_refresh())
            || self.store.get(GLOBAL_LEFT_LAYER).faster_refresh()
            || self
                .center_layer()
                .is_some_and(|layer| self.store.get(layer).faster_refresh())
            || self.store.get(self.global_right_layer()).faster_refresh()
    }

    /// Per-iteration time trigger: when the active layer shows the clock, force a full
    /// redraw on each second/minute boundary it cares about.
    pub(crate) fn tick(&mut self) {
        let active = self.store.resolve(&self.rstate);
        let current_ts = if self.store.get(&active).faster_refresh() {
            Local::now().second()
        } else {
            Local::now().minute()
        };
        if self.store.get(&active).displays_time() && (current_ts != self.last_redraw_ts) {
            self.needs_complete_redraw = true;
            self.last_redraw_ts = current_ts;
        }
    }

    /// Draw the active layer into `surface`, copy it into the drm fb, and push the
    /// damage.
    pub(crate) fn render(&mut self, drm: &mut DrmBackend) -> Result<()> {
        if let Err(err) = self.render_active(drm) {
            eprintln!("render failed: {err:#}");
            self.render_error(drm, &err)?;
        }
        self.runtime.clear_dirty();
        Ok(())
    }

    /// Saves the last frame, rotated to read left-to-right, for debugging.
    fn write_screenshot(&mut self) -> Result<()> {
        self.surface.flush();
        let (fb_w, fb_h) = (self.surface.width(), self.surface.height());
        let out = ImageSurface::create(Format::ARgb32, fb_h, fb_w)?;
        {
            let c = Context::new(&out)?;
            // The framebuffer is portrait; the bar's x runs down it.
            c.translate(0.0, fb_w as f64);
            c.rotate(-std::f64::consts::FRAC_PI_2);
            c.set_source_surface(&self.surface, 0.0, 0.0)?;
            c.paint()?;
        }
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("tiny-dfr");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("bar.png");
        out.write_to_png(&mut std::fs::File::create(&path)?)?;
        eprintln!("screenshot: wrote {}", path.display());
        Ok(())
    }

    fn render_active(&mut self, drm: &mut DrmBackend) -> Result<()> {
        let (height, width) = drm.mode().size();
        let (height_i, width_i) = (height as i32, width as i32);
        let modal = self.full_bar_modal();
        if std::mem::take(&mut self.screenshot_requested) {
            if let Err(err) = self.write_screenshot() {
                eprintln!("screenshot failed: {err:#}");
            }
        }
        let needs_redraw = if let Some(layer) = &modal {
            self.needs_complete_redraw || self.store.get(layer).needs_redraw(&self.runtime)
        } else {
            self.frame_needs_redraw(width_i, height_i)
        };
        if !needs_redraw {
            return Ok(());
        }

        let shift = if self.cfg.enable_pixel_shift {
            self.pixel_shift.get()
        } else {
            (0.0, 0.0)
        };
        let t_r = Instant::now();
        let clips = if let Some(layer) = modal {
            self.store.get_mut(&layer).draw(
                &self.cfg,
                width_i,
                height_i,
                &self.surface,
                shift,
                &self.runtime,
                self.needs_complete_redraw,
            )?
        } else {
            self.draw_frame(width_i, height_i, shift)?
        };
        let t_draw = t_r.elapsed();
        let data = self
            .surface
            .data()
            .context("render: borrowing cairo surface data")?;
        drm.map()
            .context("render: mapping DRM dumb buffer")?
            .as_mut()[..data.len()]
            .copy_from_slice(&data);
        // Partial (per-button) damage, as before; the probe times the push.
        // appletbdrm rejects an empty dirty-rect list with EINVAL; an empty list
        // simply means no framebuffer region needs to be pushed this frame.
        let t_d = Instant::now();
        if !clips.is_empty() {
            drm.dirty(&clips).with_context(|| {
                format!("render: dirty framebuffer mode=({height},{width}) clips={clips:?}")
            })?;
        }
        let t_dirty = t_d.elapsed();
        eprintln!(
            "[dbg {:.6}] REDRAW draw={}ms dirty={}ms clips={} complete={}",
            dbg_ts(),
            t_draw.as_millis(),
            t_dirty.as_millis(),
            clips.len(),
            self.needs_complete_redraw
        );
        self.needs_complete_redraw = false;
        Ok(())
    }

    fn bar_areas(&self, width: i32, height: i32) -> (LayerArea, LayerArea, LayerArea) {
        let right = (!self.right_hidden()).then(|| self.global_right_layer());
        bar_layout(width, height, right)
    }

    /// A modal that takes the whole bar: only sliders do. Other pushed
    /// layers (tab overview, usage, shortcuts, pickers) replace the app
    /// region and keep esc and the global keys in place.
    fn full_bar_modal(&self) -> Option<String> {
        self.rstate
            .modal
            .clone()
            .filter(|layer| self.store.registry.get(layer).is_some_and(|l| l.slider_key().is_ok()))
    }

    fn center_layer(&self) -> Option<&str> {
        self.rstate
            .modal
            .as_deref()
            .filter(|layer| {
                self.store.registry.get(*layer).is_some_and(|l| l.slider_key().is_err())
            })
            .or_else(|| self.rstate.substates.last().map(String::as_str))
            .filter(|layer| self.store.registry.contains_key(*layer))
            .or_else(|| self.fn_base_center_layer())
            .or_else(|| {
                // A pending agent approval takes the bar from any app.
                // Questions need typing, so they get a layer that opens T3.
                let layer = if approval_kind_is_answerable(
                    self.runtime.text(key::T3_APPROVAL_KIND).unwrap_or(""),
                ) {
                    T3_APPROVAL_LAYER
                } else {
                    T3_QUESTION_LAYER
                };
                (self.t3_approval_pending() && self.store.registry.contains_key(layer))
                    .then_some(layer)
            })
            .or_else(|| {
                if self.no_app_focused() {
                    self.store
                        .registry
                        .contains_key(APP_LAUNCHER_LAYER)
                        .then_some(APP_LAUNCHER_LAYER)
                } else if self.is_ghostty_focused() && self.nvim_debug_surface_active() {
                    self.store
                        .registry
                        .contains_key(TERMINAL_NVIM_DEBUG_LAYER)
                        .then_some(TERMINAL_NVIM_DEBUG_LAYER)
                } else if self.is_ghostty_focused() && self.nvim_test_surface_active() {
                    self.store
                        .registry
                        .contains_key(TERMINAL_NVIM_TEST_LAYER)
                        .then_some(TERMINAL_NVIM_TEST_LAYER)
                } else if self.is_ghostty_focused() && self.nvim_db_surface_active() {
                    self.store
                        .registry
                        .contains_key(TERMINAL_NVIM_DB_LAYER)
                        .then_some(TERMINAL_NVIM_DB_LAYER)
                } else if self.is_ghostty_focused()
                    && self.terminal_app_is(TerminalApp::Nvim)
                {
                    self.store
                        .registry
                        .contains_key(TERMINAL_NVIM_LAYER)
                        .then_some(TERMINAL_NVIM_LAYER)
                } else if self.is_ghostty_focused()
                    && self.terminal_app_is(TerminalApp::Pi)
                {
                    self.store
                        .registry
                        .contains_key(TERMINAL_PI_LAYER)
                        .then_some(TERMINAL_PI_LAYER)
                } else if self.is_t3_focused() {
                    self.store
                        .registry
                        .contains_key(T3_LAYER)
                        .then_some(T3_LAYER)
                } else if self.is_vlc_focused() {
                    self.store
                        .registry
                        .contains_key(VLC_LAYER)
                        .then_some(VLC_LAYER)
                } else if self.is_browser_focused() {
                    if self.browser_media_on_focused_tab() {
                        self.store
                            .registry
                            .contains_key(BROWSER_VIDEO_LAYER)
                            .then_some(BROWSER_VIDEO_LAYER)
                    } else {
                        self.store
                            .registry
                            .contains_key(BROWSER_TABS_LAYER)
                            .then_some(BROWSER_TABS_LAYER)
                    }
                } else {
                    // Apps without a layer of their own get the home bar
                    // rather than an empty strip.
                    self.rstate
                        .app
                        .as_deref()
                        .filter(|layer| self.store.registry.contains_key(*layer))
                        .or_else(|| {
                            self.store
                                .registry
                                .contains_key(APP_LAUNCHER_LAYER)
                                .then_some(APP_LAUNCHER_LAYER)
                        })
                }
            })
    }

    /// The Fn base layers (F-keys, media keys) already carry volume and
    /// brightness, so they take the whole bar and the right cluster hides.
    fn right_hidden(&self) -> bool {
        self.center_layer()
            .is_some_and(|layer| self.store.base_order.iter().any(|b| b == layer))
    }

    fn fn_base_center_layer(&self) -> Option<&str> {
        if !self.rstate.fn_pressed {
            return None;
        }
        let layer = self.store.base_order[self.rstate.fn_pressed as usize].as_str();
        self.store.registry.contains_key(layer).then_some(layer)
    }

    fn focused_class_lower(&self) -> String {
        self.runtime
            .text(key::CONTEXT_FOCUS_CLASS)
            .unwrap_or("")
            .to_ascii_lowercase()
    }

    fn no_app_focused(&self) -> bool {
        self.runtime
            .text(key::CONTEXT_FOCUS_CLASS)
            .unwrap_or("")
            .is_empty()
    }

    fn focused_browser_kind(&self) -> Option<BrowserKind> {
        BrowserKind::from_window_class(&self.focused_class_lower())
    }

    fn is_browser_focused(&self) -> bool {
        self.focused_browser_kind().is_some()
    }

    fn is_vlc_focused(&self) -> bool {
        self.focused_class_lower().contains("vlc")
    }

    fn is_ghostty_focused(&self) -> bool {
        self.focused_class_lower().contains("ghostty")
            || (self.runtime.bool(key::TERMINAL_AVAILABLE).unwrap_or(false)
                && self.runtime.text(key::TERMINAL_NAME).unwrap_or("") == "ghostty")
    }

    fn terminal_app_is(&self, app: TerminalApp) -> bool {
        self.runtime.text(key::TERMINAL_APP).unwrap_or("") == app.as_str()
    }

    fn terminal_nvim_pid(&self) -> Option<u32> {
        let pid = self.runtime.number(key::TERMINAL_NVIM_PID).unwrap_or(0.0) as u32;
        (pid != 0).then_some(pid)
    }

    fn terminal_app_pid(&self) -> Option<u32> {
        let pid = self.runtime.number(key::TERMINAL_APP_PID).unwrap_or(0.0) as u32;
        (pid != 0).then_some(pid)
    }

    fn terminal_cwd(&self) -> Option<String> {
        let cwd = self.runtime.text(key::TERMINAL_CWD).unwrap_or("");
        (!cwd.is_empty()).then(|| cwd.to_string())
    }

    fn nvim_debug_surface_active(&self) -> bool {
        self.terminal_app_is(TerminalApp::Nvim)
            && (self.runtime.bool(key::NVIM_DAP_ACTIVE).unwrap_or(false)
                || self.runtime.bool(key::NVIM_DAPUI_VISIBLE).unwrap_or(false))
    }

    fn nvim_test_surface_active(&self) -> bool {
        self.terminal_app_is(TerminalApp::Nvim)
            && self
                .runtime
                .bool(key::NVIM_NEOTEST_SUMMARY_VISIBLE)
                .unwrap_or(false)
    }

    fn nvim_db_surface_active(&self) -> bool {
        self.terminal_app_is(TerminalApp::Nvim)
            && (self.runtime.bool(key::NVIM_DBUI_VISIBLE).unwrap_or(false)
                || self.runtime.bool(key::NVIM_DBUI_IN_BUFFER).unwrap_or(false))
    }

    fn browser_media_active(&self) -> bool {
        self.runtime
            .bool(key::BROWSER_MEDIA_ACTIVE)
            .unwrap_or(false)
    }

    fn browser_media_on_focused_tab(&self) -> bool {
        if !self.is_browser_focused() || !self.browser_media_active() {
            return false;
        }
        let media_title = self.runtime.text(key::MEDIA_ACTIVE_TITLE).unwrap_or("");
        let focused_title = self.runtime.text(key::CONTEXT_FOCUS_TITLE).unwrap_or("");
        titles_probably_match(media_title, focused_title)
    }

    fn media_available(&self) -> bool {
        !self
            .runtime
            .text(key::MEDIA_ACTIVE_PLAYER)
            .unwrap_or("")
            .is_empty()
    }

    fn should_show_global_media_button(&self) -> bool {
        self.media_available()
            && !self.browser_media_on_focused_tab()
            && !matches!(
                self.center_layer(),
                Some(MEDIA_ACTIVE_LAYER) | Some(BROWSER_VIDEO_LAYER) | Some(MEDIA_OVERLAY_LAYER) | Some(VLC_LAYER) | Some("vlc-media-overlay")
                    // An approval needs the room to show the whole request;
                    // now playing returns once it's answered.
                    | Some(T3_APPROVAL_LAYER) | Some(T3_QUESTION_LAYER)
            )
    }

    fn global_right_layer(&self) -> &'static str {
        if self.is_browser_focused() && self.browser_media_on_focused_tab() {
            GLOBAL_RIGHT_TABS_LAYER
        } else if self.should_show_global_media_button() {
            GLOBAL_RIGHT_MEDIA_LAYER
        } else {
            GLOBAL_RIGHT_LAYER
        }
    }

    fn frame_needs_redraw(&self, width: i32, height: i32) -> bool {
        if self.needs_complete_redraw {
            return true;
        }
        let (_left, _center, _right) = self.bar_areas(width, height);
        self.store
            .get(GLOBAL_LEFT_LAYER)
            .needs_redraw(&self.runtime)
            || self
                .center_layer()
                .is_some_and(|layer| self.store.get(layer).needs_redraw(&self.runtime))
            || self
                .runtime
                .is_dirty(key::MEDIA_ACTIVE_PLAYER)
                .unwrap_or(false)
            || self
                .runtime
                .is_dirty(key::MEDIA_ACTIVE_TITLE)
                .unwrap_or(false)
            || self
                .runtime
                .is_dirty(key::CONTEXT_FOCUS_TITLE)
                .unwrap_or(false)
            || self
                .runtime
                .is_dirty(key::BROWSER_MEDIA_ACTIVE)
                .unwrap_or(false)
            || self.runtime.is_dirty(key::NVIM_DAP_ACTIVE).unwrap_or(false)
            || self.runtime.is_dirty(key::NVIM_DAP_STATE).unwrap_or(false)
            || self
                .runtime
                .is_dirty(key::NVIM_DAPUI_VISIBLE)
                .unwrap_or(false)
            || self
                .runtime
                .is_dirty(key::NVIM_NEOTEST_AVAILABLE)
                .unwrap_or(false)
            || self
                .runtime
                .is_dirty(key::NVIM_NEOTEST_SUMMARY_VISIBLE)
                .unwrap_or(false)
            || self
                .runtime
                .is_dirty(key::NVIM_DBUI_VISIBLE)
                .unwrap_or(false)
            || self
                .runtime
                .is_dirty(key::NVIM_DBUI_IN_BUFFER)
                .unwrap_or(false)
            || self
                .runtime
                .is_dirty(key::NVIM_DBUI_CONNECTIONS_JSON)
                .unwrap_or(false)
            || self.runtime.is_dirty(key::PI_MODEL).unwrap_or(false)
            || self.runtime.is_dirty(key::PI_THINKING).unwrap_or(false)
            || self.runtime.is_dirty(key::PI_MODEL_NAME).unwrap_or(false)
            || self.runtime.is_dirty(key::PI_RUNNING).unwrap_or(false)
            || self.runtime.is_dirty(key::PI_CONTEXT_PERCENT).unwrap_or(false)
            || self
                .runtime
                .is_dirty(key::PI_WORKFLOW_MODE)
                .unwrap_or(false)
            || self
                .store
                .get(self.global_right_layer())
                .needs_redraw(&self.runtime)
    }

    fn draw_frame(
        &mut self,
        width: i32,
        height: i32,
        shift: (f64, f64),
    ) -> Result<Vec<drm::control::ClipRect>> {
        let (left, center, right) = self.bar_areas(width, height);
        let mut clips = if self.needs_complete_redraw {
            let c = Context::new(&self.surface)?;
            c.set_source_rgb(0.0, 0.0, 0.0);
            c.paint()?;
            vec![drm::control::ClipRect::new(
                0,
                0,
                height as u16,
                width as u16,
            )]
        } else {
            Vec::new()
        };

        clips.extend(self.store.get_mut(GLOBAL_LEFT_LAYER).draw_in(
            &self.cfg,
            left,
            &self.surface,
            shift,
            &self.runtime,
            self.needs_complete_redraw,
        )?);
        if let Some(center_layer) = self.center_layer().map(str::to_string) {
            clips.extend(self.store.get_mut(&center_layer).draw_in(
                &self.cfg,
                center,
                &self.surface,
                shift,
                &self.runtime,
                self.needs_complete_redraw,
            )?);
        }
        if !self.right_hidden() {
            let right_layer = self.global_right_layer();
            clips.extend(self.store.get_mut(right_layer).draw_in(
                &self.cfg,
                right,
                &self.surface,
                shift,
                &self.runtime,
                self.needs_complete_redraw,
            )?);
        }
        Ok(clips)
    }

    pub(crate) fn render_error(&mut self, drm: &mut DrmBackend, err: &anyhow::Error) -> Result<()> {
        let (height, width) = drm.mode().size();
        let c = Context::new(&self.surface)?;
        c.set_source_rgb(0.0, 0.0, 0.0);
        c.paint()?;
        c.translate(height as f64, 0.0);
        c.rotate((90.0f64).to_radians());
        c.set_font_face(&self.cfg.font_face);
        c.set_source_rgb(0.95, 0.1, 0.1);
        c.set_font_size(30.0);
        c.move_to(24.0, height as f64 * 0.42);
        c.show_text("tiny-dfr error")?;
        c.set_source_rgb(1.0, 1.0, 1.0);
        c.set_font_size(22.0);
        let mut line = format!("{err:#}").replace('\n', " | ");
        line.truncate(160);
        c.move_to(24.0, height as f64 * 0.68);
        c.show_text(&line)?;

        drop(c);
        let data = self
            .surface
            .data()
            .context("render_error: borrowing cairo surface data")?;
        drm.map()
            .context("render_error: mapping DRM dumb buffer")?
            .as_mut()[..data.len()]
            .copy_from_slice(&data);
        let clips = [drm::control::ClipRect::new(0, 0, height, width)];
        drm.dirty(&clips).with_context(|| {
            format!("render_error: dirty framebuffer mode=({height},{width}) clips={clips:?}")
        })?;
        self.needs_complete_redraw = true;
        Ok(())
    }

    /// Handle one libinput event: feed the backlight idle timer, and on the Fn key do
    /// the double-press layer swap and the Fn-held layer toggle.
    pub(crate) fn on_libinput(&mut self, event: Event) {
        self.backlight.process_event(&event);
        if let Event::Keyboard(KeyboardEvent::Key(key)) = event {
            if key.key() == Key::Fn as u32 {
                if self.cfg.double_press_switch_layers > 0 && key.key_state() == KeyState::Pressed {
                    if self.last.elapsed()
                        < Duration::from_millis(self.cfg.double_press_switch_layers.into())
                    {
                        self.store.base_order.swap(0, 1);
                    }
                    self.last = Instant::now();
                }
                let fn_pressed = key.key_state() == KeyState::Pressed;
                if self.rstate.fn_pressed != fn_pressed {
                    self.rstate.fn_pressed = fn_pressed;
                    self.needs_complete_redraw = true;
                }
            }
        }
    }

    fn area_for_layer(&self, layer: &str) -> Option<LayerArea> {
        if self.full_bar_modal().as_deref() == Some(layer) {
            return Some(LayerArea::full(self.width as i32, self.height as i32));
        }
        let (left, center, right) = self.bar_areas(self.width as i32, self.height as i32);
        if layer == GLOBAL_LEFT_LAYER {
            Some(left)
        } else if layer == self.global_right_layer() && !self.right_hidden() {
            Some(right)
        } else if self.center_layer() == Some(layer) {
            Some(center)
        } else {
            None
        }
    }

    fn hit_layer(&self, layer: &str, x: f64, y: f64, i: Option<usize>) -> Option<usize> {
        let area = self.area_for_layer(layer)?;
        self.store.get(layer).hit_in(area, x, y, i)
    }

    fn hit_bar(&self, x: f64, y: f64) -> Option<(String, usize)> {
        if let Some(modal) = self.full_bar_modal() {
            return self
                .hit_layer(&modal, x, y, None)
                .map(|i| (modal.clone(), i));
        }
        for layer in [
            Some(GLOBAL_LEFT_LAYER),
            self.center_layer(),
            Some(self.global_right_layer()),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(i) = self.hit_layer(layer, x, y, None) {
                return Some((layer.to_string(), i));
            }
        }
        None
    }

    /// Dispatch one raw digitizer sample (Down/Motion/Up).
    pub(crate) fn on_touch(&mut self, s: TouchSample) -> Result<()> {
        self.backlight.wake(); // any digitizer touch keeps the bar lit
        let width = self.width;
        let (x, y) = (s.x, s.y);
        match s.phase {
            TouchPhase::Down => {
                if self.backlight.current_bl() == 0 {
                    return Ok(()); // bar is dark; the touch just woke it
                }
                let hit = self.hit_bar(x, y);
                eprintln!("[dbg {:.6}] DOWN x={x:.0} y={y:.0} hit={hit:?}", dbg_ts());
                if let Some((active, btn)) = hit {
                    let area = self
                        .area_for_layer(&active)
                        .ok_or_else(|| anyhow!("no area for active layer `{active}`"))?;
                    let action =
                        self.store
                            .get_mut(&active)
                            .on_press_at(btn, &self.runtime, area, x);
                    // Layer hand-offs and media scrub hand-offs manage their own
                    // lifecycle; everything else is a normal button press/release sequence.
                    // A scrub (including a fine grab on the thumb, which seeks
                    // nothing until it moves) tracks motion until release.
                    if matches!(action, Some(Action::MediaSeek(_)))
                        || self.store.get(&active).is_scrubbing(btn)
                    {
                        self.touches.insert(
                            0,
                            TouchTarget::Media {
                                layer: active.clone(),
                                btn,
                            },
                        );
                    } else if !matches!(
                        action,
                        Some(
                            Action::OpenModal(_)
                                | Action::PushLayer(_)
                                | Action::PopLayer
                                | Action::NvimBridge(_)
                                | Action::NvimDbConnect(_),
                        )
                    ) {
                        self.touches.insert(
                            0,
                            TouchTarget::Button {
                                layer: active.clone(),
                                btn,
                                inside: true,
                            },
                        );
                    }
                    self.apply(action, x)?;
                }
            }
            TouchPhase::Motion => match self.touches.get(&0) {
                Some(TouchTarget::Button { layer, btn, inside: true }) => {
                    let (layer, btn) = (layer.clone(), *btn);
                    // One press per touch: moving within the key does nothing;
                    // sliding off it releases (cancels) the press for good.
                    if self.hit_layer(&layer, x, y, Some(btn)).is_none() {
                        let area = self
                            .area_for_layer(&layer)
                            .unwrap_or_else(|| LayerArea::full(self.width as i32, self.height as i32));
                        let action = self
                            .store
                            .get_mut(&layer)
                            .on_cancel_at(btn, &self.runtime, area);
                        self.touches.insert(0, TouchTarget::Button { layer, btn, inside: false });
                        self.apply(action, x)?;
                    }
                }
                Some(TouchTarget::Button { inside: false, .. }) => {}
                Some(TouchTarget::Media { layer, btn }) => {
                    let (layer, btn) = (layer.clone(), *btn);
                    // The scrubber left the bar mid-drag: ignore the motion;
                    // the release still ends the touch.
                    let Some(area) = self.area_for_layer(&layer) else { return Ok(()) };
                    let action = self
                        .store
                        .get_mut(&layer)
                        .on_drag_at(btn, &self.runtime, area, x);
                    self.apply(action, x)?;
                }
                Some(TouchTarget::Slider { layer }) => {
                    let layer = layer.clone();
                    let action = self.store.get_mut(&layer).drag_slider(x, width as f64);
                    self.apply(action, x)?;
                }
                None => {}
            },
            TouchPhase::Up => {
                let removed = self.touches.remove(&0);
                eprintln!("[dbg {:.6}] UP removed={}", dbg_ts(), removed.is_some());
                let action = match removed {
                    // The key left the bar (layer change, Fn) under a still
                    // finger: cancel, never commit. Plain keys still get
                    // their key-up from on_cancel.
                    Some(TouchTarget::Button { layer, btn, inside: true })
                        if self.hit_layer(&layer, x, y, Some(btn)).is_none() =>
                    {
                        let area = self
                            .area_for_layer(&layer)
                            .unwrap_or_else(|| LayerArea::full(self.width as i32, self.height as i32));
                        self.store.get_mut(&layer).on_cancel_at(btn, &self.runtime, area)
                    }
                    Some(TouchTarget::Button { layer, btn, inside: true }) => {
                        let area = self
                            .area_for_layer(&layer)
                            .unwrap_or_else(|| LayerArea::full(self.width as i32, self.height as i32));
                        self.store
                            .get_mut(&layer)
                            .on_release_at(btn, &self.runtime, area)
                    }
                    Some(TouchTarget::Media { layer, btn }) => {
                        let area = self
                            .area_for_layer(&layer)
                            .unwrap_or_else(|| LayerArea::full(self.width as i32, self.height as i32));
                        self.store
                            .get_mut(&layer)
                            .on_release_at(btn, &self.runtime, area)
                    }
                    // Already released when the finger slid off.
                    Some(TouchTarget::Button { inside: false, .. }) => None,
                    Some(TouchTarget::Slider { .. }) => Some(Action::CloseModal),
                    None => None,
                };
                self.apply(action, x)?;
            }
        }
        Ok(())
    }

    /// Drive the backlight idle/dim state machine — called at the end of each loop
    /// iteration, after touch handling has had its chance to `wake` it.
    /// Touches whose key or scrubber has left the bar are cancelled at once,
    /// for good: a layer that comes back before the finger lifts must not
    /// receive a release (an approval would commit).
    pub(crate) fn drop_hidden_touches(&mut self) {
        let slots: Vec<i32> = self.touches.keys().copied().collect();
        for slot in slots {
            let (layer, btn) = match self.touches.get(&slot) {
                Some(TouchTarget::Button { layer, btn, inside: true }) => (layer.clone(), *btn),
                Some(TouchTarget::Media { layer, btn }) => (layer.clone(), *btn),
                _ => continue,
            };
            if self.area_for_layer(&layer).is_some() {
                continue;
            }
            let full = LayerArea::full(self.width as i32, self.height as i32);
            let action = self.store.get_mut(&layer).on_cancel_at(btn, &self.runtime, full);
            self.touches.insert(slot, TouchTarget::Button { layer, btn, inside: false });
            if let Err(err) = self.apply(action, 0.0) {
                eprintln!("cancelling a hidden touch: {err:#}");
            }
            self.needs_complete_redraw = true;
        }
    }

    /// Send keys down or up, remembering what's held so every key-down gets
    /// its key-up exactly once, whatever happens to the widget in between.
    fn emit_keys(&mut self, keys: &Vec<Key>, press: bool) {
        if press {
            toggle_keys(&mut self.uinput, keys, 1);
            self.held_keys.extend(keys.iter().copied());
        } else {
            let held: Vec<Key> = keys.iter().copied().filter(|k| self.held_keys.contains(k)).collect();
            for k in &held {
                if let Some(i) = self.held_keys.iter().position(|h| h == k) {
                    self.held_keys.remove(i);
                }
            }
            toggle_keys(&mut self.uinput, &held, 0);
        }
    }

    fn release_held_keys(&mut self) {
        let held = std::mem::take(&mut self.held_keys);
        toggle_keys(&mut self.uinput, &held, 0);
    }

    pub(crate) fn update_backlight(&mut self) {
        self.backlight.update_backlight(&self.cfg);
    }

    /// The single effectful site: turn an `Action` returned by a widget into a real
    /// effect (emit a key, set brightness, enter/leave a modal). `x` is the touch's
    /// long-axis position, used to anchor a slider grab on `OpenModal`.
    pub(crate) fn apply(&mut self, action: Option<Action>, x: f64) -> Result<()> {
        let Some(action) = action else { return Ok(()) };
        match action {
            Action::Sequence(actions) => {
                for action in actions {
                    self.apply(Some(action), x)?;
                }
            }
            Action::Key(keys, edge) => {
                self.emit_keys(&keys, edge == Edge::Press);
            }
            Action::SetBrightness(level) => {
                self.backlight.set_display_level(level);
                let key = StateKey::new(key::HARDWARE_BRIGHTNESS)?;
                self.refresh_key(&key)?;
            }
            Action::SetKbdIllum(level) => {
                self.kbd.set_level(level);
                let key = StateKey::new(key::HARDWARE_KBD_ILLUM)?;
                self.refresh_key(&key)?;
            }
            Action::SetVolume(level) => {
                self.volume.set_level(level);
                self.runtime.set(key::AUDIO_VOLUME, Value::Number(level))?;
            }
            Action::MediaPrevious => {
                self.mpris.previous()?;
                self.refresh_media()?;
            }
            Action::MediaPlayPause => {
                self.mpris.play_pause()?;
                self.refresh_media()?;
            }
            Action::MediaNext => {
                self.mpris.next()?;
                self.refresh_media()?;
            }
            Action::MediaSeek(position_us) => {
                // MPRIS seeks need the track's id; without one nothing moves,
                // so don't pretend it did.
                if !self.runtime.text(key::MEDIA_ACTIVE_TRACK_ID).unwrap_or("").is_empty() {
                    self.mpris.seek(position_us)?;
                    self.runtime
                        .set(key::MEDIA_ACTIVE_POSITION, Value::Number(position_us))?;
                }
            }
            Action::MediaSeekBy(offset_us) => {
                self.mpris.seek_by(offset_us)?;
                self.refresh_media()?;
            }
            Action::MediaCycleRate => {
                let rate = self.runtime.number(key::MEDIA_ACTIVE_RATE).unwrap_or(1.0);
                self.mpris.set_rate(next_media_rate(rate))?;
                self.refresh_media()?;
            }
            Action::BrowserActivateTab(id) => {
                self.browser.activate_tab(&id)?;
                self.refresh_browser_tabs(true)?;
                // Picking a tab from the overview closes it.
                if self.rstate.modal.as_deref() == Some("browser-tabs-overlay") {
                    self.rstate.modal = None;
                }
                self.needs_complete_redraw = true;
            }
            Action::LaunchApp(command) => {
                Command::new("hyprctl")
                    .args(["dispatch", "exec", &command])
                    .spawn()
                    .with_context(|| format!("launching app `{command}`"))?;
            }
            Action::NvimBridgeWith(action, params) => {
                // The bridge refuses (and nothing runs) if the target moved.
                if let Err(err) = self.nvim.send_action_with_params(&action, params, self.terminal_nvim_pid()) {
                    eprintln!("nvim bridge refused `{action}`: {err:#}");
                }
                self.refresh_nvim_bridge()?;
                self.needs_complete_redraw = true;
            }
            Action::NvimBridge(action) => {
                self.nvim.send_action(&action, self.terminal_nvim_pid())?;
                self.refresh_nvim_bridge()?;
                self.needs_complete_redraw = true;
            }
            Action::NvimDbConnect(db_key_name) => {
                self.nvim
                    .send_db_connect(&db_key_name, self.terminal_nvim_pid())?;
                self.refresh_nvim_bridge()?;
                self.rstate.modal = None;
                self.needs_complete_redraw = true;
            }
            Action::AppBridge {
                app,
                action,
                fallback_keys,
                edge,
            } => {
                // A release always lifts whatever this key pressed, even if
                // the bridge's state changed since (no stuck fallback keys).
                if edge == Edge::Release {
                    self.emit_keys(&fallback_keys, false);
                }
                if app == "pi" {
                    let preferred_pid = self.terminal_app_pid();
                    let preferred_cwd = self.terminal_cwd();
                    let can_send = self.pi_state.can_send_action(
                        &action,
                        preferred_pid,
                        preferred_cwd.as_deref(),
                    );
                    if can_send {
                        if edge == Edge::Press {
                            self.pi_state.send_action(
                                &action,
                                preferred_pid,
                                preferred_cwd.as_deref(),
                            )?;
                            self.refresh_pi_state()?;
                            self.needs_complete_redraw = true;
                        }
                    } else if !fallback_keys.is_empty() {
                        self.emit_keys(&fallback_keys, edge == Edge::Press);
                    }
                } else if !fallback_keys.is_empty() {
                    self.emit_keys(&fallback_keys, edge == Edge::Press);
                }
            }
            Action::T3(command) => {
                self.t3.send(command)?;
            }
            Action::T3OpenThread(thread_id) => {
                let env_id = self.runtime.text(key::T3_ENV_ID).unwrap_or("").to_string();
                if !env_id.is_empty() {
                    Command::new("xdg-open")
                        .arg(format!("t3code://threads/{env_id}/{thread_id}"))
                        .spawn()
                        .context("opening the T3 Code thread")?;
                }
                Command::new("hyprctl")
                    .args(["dispatch", "focuswindow", "class:com.t3tools.T3Code"])
                    .spawn()
                    .context("focusing T3 Code")?;
            }
            Action::PushLayer(layer) => {
                if let Some(entered) = self.store.registry.get_mut(&layer) {
                    entered.on_enter();
                }
                self.rstate.under_modal = None;
                self.rstate.modal = Some(layer);
                self.needs_complete_redraw = true;
            }
            Action::PopLayer => {
                if self.rstate.modal.is_some() {
                    self.rstate.modal = None;
                } else {
                    self.rstate.substates.pop();
                }
                self.needs_complete_redraw = true;
            }
            Action::OpenModal(target) => {
                let slider_key = self.store.get(&target).slider_key()?;
                self.refresh_key(&slider_key)?;
                let level = self.runtime.number(slider_key.as_str())?;
                // Keep any app overlay (scrubber, tabs, chooser) to return to.
                let covered = self.rstate.modal.replace(target.clone());
                if covered.as_deref().is_some_and(|l| self.store.get(l).slider_key().is_err()) {
                    self.rstate.under_modal = covered;
                }
                self.store.get_mut(&target).grab_slider(level, x);
                self.touches
                    .insert(0, TouchTarget::Slider { layer: target });
                self.needs_complete_redraw = true;
            }
            Action::CloseModal => {
                if let Some(layer) = self.rstate.modal.take() {
                    self.store.get_mut(&layer).release_slider();
                }
                self.rstate.modal = self.rstate.under_modal.take();
                self.needs_complete_redraw = true;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_rate_cycles_through_presets() {
        assert_eq!(next_media_rate(1.0), 1.25);
        assert_eq!(next_media_rate(1.5), 1.75);
        assert_eq!(next_media_rate(1.75), 2.0);
        assert_eq!(next_media_rate(2.0), 1.0);
        assert_eq!(next_media_rate(1.1), 1.25);
        assert_eq!(next_media_rate(3.0), 1.0);
    }
}
