//! The outbound half of the widget model: a touch produces an `Action` that the
//! App applies against the world (emit a key, set brightness, open/close a modal
//! layer). Widgets are fire-and-forget — a backend can only *return* an `Action`,
//! so the App stays the single effectful place.
use input_linux::Key;

use crate::t3code::T3Command;

/// Whether a key event is the press (down) or release (up) edge.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edge {
    Press,
    Release,
}

/// The effect a widget asks the App to perform. Applied centrally in `apply`.
pub(crate) enum Action {
    /// Several effects, in order (e.g. a tap's press then release).
    Sequence(Vec<Action>),
    /// A Neovim bridge action with params, such as the buffer and DB
    /// connection a query must still target when it runs.
    NvimBridgeWith(String, serde_json::Map<String, serde_json::Value>),
    /// Emit the given keys at the given edge.
    Key(Vec<Key>, Edge),
    /// Set the display backlight to `level` (0.0..=1.0).
    SetBrightness(f64),
    /// Set the keyboard backlight to `level` (0.0..=1.0).
    SetKbdIllum(f64),
    /// Set the default PipeWire sink volume to `level` (0.0..=1.0).
    SetVolume(f64),
    /// Send the active MPRIS player to the previous track.
    MediaPrevious,
    /// Toggle play/pause on the active MPRIS player.
    MediaPlayPause,
    /// Send the active MPRIS player to the next track.
    MediaNext,
    /// Seek the active MPRIS player to an absolute position in microseconds.
    MediaSeek(f64),
    /// Seek the active MPRIS player relative to its position, in microseconds.
    MediaSeekBy(f64),
    /// Step the active MPRIS player's playback rate to the next preset.
    MediaCycleRate,
    /// Activate a browser tab through the currently selected protocol backend.
    BrowserActivateTab(String),
    /// Launch an app command through the compositor.
    LaunchApp(String),
    /// Send a JSONL action to the selected local Neovim tiny-dfr bridge.
    NvimBridge(String),
    /// Connect/open a DBUI query buffer for the configured DB key.
    NvimDbConnect(String),
    /// Send a protocol action to the selected app bridge, with optional key fallback.
    AppBridge {
        app: String,
        action: String,
        fallback_keys: Vec<Key>,
        edge: Edge,
    },
    /// Send a command to the T3 Code server (approve, change mode, run a project script).
    T3(T3Command),
    /// Bring T3 Code forward on the given thread (`t3code://` deep link).
    T3OpenThread(String),
    /// Open a Slack conversation directly (a `slack://` link from Slack's
    /// local cache); never types into Slack.
    SlackOpen { name: String, channel: bool, workspace: String },
    /// Open a named layer as a full-bar transient overlay.
    PushLayer(String),
    /// Close the current transient layer and return to the previous bar state.
    PopLayer,
    /// Enter the named layer as a momentary modal (e.g. a slider).
    OpenModal(String),
    /// Leave the current modal layer.
    CloseModal,
}
