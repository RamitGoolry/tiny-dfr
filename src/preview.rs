//! Offline renders of every bar state, for design review.
//!
//! `just preview` draws each scene through the same layer code the daemon uses,
//! with the user's real config and font, and writes one landscape PNG per scene
//! (2170x60, like the device) plus `index.txt` describing them.

use crate::app::bar_layout;
use crate::config::{load_config, Config};
use crate::layer::LayerStore;
use crate::store::{key, Store, Value};
use cairo::{Context, Format, ImageSurface};
use std::path::{Path, PathBuf};

const BAR_LENGTH: i32 = 2170;
const BAR_HEIGHT: i32 = 60;

/// What the bar shows in one situation.
struct Scene {
    name: &'static str,
    caption: &'static str,
    /// Center layer; `None` leaves the middle empty, as for apps with no layer.
    center: Option<&'static str>,
    /// Global-right layer name.
    right: &'static str,
    /// A modal (full-bar) layer drawn instead of left/center/right.
    modal: Option<&'static str>,
    setup: fn(&mut Store, &Path),
    /// A scripted touch on the center layer's scrubber, relative to its
    /// thumb: (press offset, drag offset), in px.
    touch: Option<(f64, f64)>,
}

fn text(s: &mut Store, k: &str, v: &str) {
    s.set(k, Value::Text(v.into())).unwrap();
}
fn num(s: &mut Store, k: &str, v: f64) {
    s.set(k, Value::Number(v)).unwrap();
}
fn flag(s: &mut Store, k: &str, v: bool) {
    s.set(k, Value::Bool(v)).unwrap();
}

/// Data every scene shares: hardware levels, and nothing playing.
fn base(s: &mut Store, _assets: &Path) {
    s.set(key::BATTERY, Value::Battery(82, crate::battery::BatteryState::Charging)).unwrap();
    num(s, key::HARDWARE_BRIGHTNESS, 0.62);
    num(s, key::HARDWARE_KBD_ILLUM, 0.3);
    num(s, key::AUDIO_VOLUME, 0.45);
    num(s, key::MEDIA_ACTIVE_RATE, 1.0);
    text(s, key::T3_THREAD_STATUS, "");
}

fn media_playing(s: &mut Store, assets: &Path) {
    text(s, key::MEDIA_ACTIVE_PLAYER, "cider");
    text(s, key::MEDIA_ACTIVE_STATUS, "Playing");
    text(s, key::MEDIA_ACTIVE_TRACK_ID, "/org/mpris/MediaPlayer2/Track/1");
    text(s, key::MEDIA_ACTIVE_TITLE, "Midnight City");
    text(s, key::MEDIA_ACTIVE_ARTIST, "M83");
    text(
        s,
        key::MEDIA_ACTIVE_ART_URL,
        &format!("file://{}", assets.join("art.png").display()),
    );
    num(s, key::MEDIA_ACTIVE_LENGTH, 243_000_000.0);
    num(s, key::MEDIA_ACTIVE_POSITION, 97_000_000.0);
}

fn video_playing(s: &mut Store, assets: &Path) {
    media_playing(s, assets);
    text(s, key::MEDIA_ACTIVE_PLAYER, "vlc");
    text(s, key::MEDIA_ACTIVE_TITLE, "Interstellar (2014).mkv");
    text(s, key::MEDIA_ACTIVE_ARTIST, "");
    text(s, key::MEDIA_ACTIVE_ART_URL, "");
    num(s, key::MEDIA_ACTIVE_LENGTH, 10_140_000_000.0);
    num(s, key::MEDIA_ACTIVE_POSITION, 3_912_000_000.0);
}

fn browser_video(s: &mut Store, assets: &Path) {
    media_playing(s, assets);
    text(s, key::MEDIA_ACTIVE_PLAYER, "chromium");
    text(s, key::MEDIA_ACTIVE_TITLE, "Rust in 100 Seconds — YouTube");
    text(s, key::MEDIA_ACTIVE_ARTIST, "Fireship");
    text(s, key::MEDIA_ACTIVE_ART_URL, "");
    num(s, key::MEDIA_ACTIVE_LENGTH, 158_000_000.0);
    num(s, key::MEDIA_ACTIVE_POSITION, 41_000_000.0);
    browser_tabs(s, assets);
    flag(s, key::BROWSER_MEDIA_ACTIVE, true);
}

fn browser_tabs(s: &mut Store, assets: &Path) {
    let fav = |n: &str| format!("file://{}", assets.join(format!("fav-{n}.png")).display());
    let tabs = serde_json::json!([
        {"id":"1","title":"GitHub · tiny-dfr","url":"https://github.com","favicon_url":fav("gh"),"active":false},
        {"id":"2","title":"Touch Bar design notes — Google Docs","url":"https://docs.google.com","favicon_url":fav("docs"),"active":true},
        {"id":"3","title":"Rust std::sync::mpsc","url":"https://doc.rust-lang.org","favicon_url":fav("rust"),"active":false},
        {"id":"4","title":"Hacker News","url":"https://news.ycombinator.com","favicon_url":fav("hn"),"active":false},
        {"id":"5","title":"Gmail — Inbox (3)","url":"https://mail.google.com","favicon_url":fav("mail"),"active":false},
        {"id":"6","title":"Rust in 100 Seconds — YouTube","url":"https://youtube.com","favicon_url":fav("yt"),"active":false},
        {"id":"7","title":"tokio::sync::watch","url":"https://docs.rs","favicon_url":fav("rust"),"active":false},
        {"id":"8","title":"Pull requests · tiny-dfr","url":"https://github.com","favicon_url":fav("gh"),"active":false},
        {"id":"9","title":"Hyprland wiki — Dispatchers","url":"https://wiki.hyprland.org","favicon_url":fav("docs"),"active":false},
        {"id":"10","title":"Show HN: A Touch Bar daemon","url":"https://news.ycombinator.com","favicon_url":fav("hn"),"active":false},
        {"id":"11","title":"cairo-rs — Context","url":"https://docs.rs","favicon_url":fav("rust"),"active":false},
        {"id":"12","title":"Issues · hyprwm/Hyprland","url":"https://github.com","favicon_url":fav("gh"),"active":false},
    ]);
    flag(s, key::BROWSER_TABS_AVAILABLE, true);
    text(s, key::BROWSER_TABS_JSON, &tabs.to_string());
    num(s, key::BROWSER_TABS_COUNT, 12.0);
    num(s, key::BROWSER_TABS_ACTIVE_INDEX, 1.0);
}

fn browser_tabs_same_site(s: &mut Store, assets: &Path) {
    browser_tabs(s, assets);
    let fav = format!("file://{}", assets.join("fav-rust.png").display());
    let titles = [
        "std::sync::mpsc::Sender",
        "std::sync::mpsc::Receiver",
        "std::sync::Arc",
        "std::sync::Mutex",
        "std::sync::RwLock",
        "std::collections::HashMap",
    ];
    let tabs: Vec<_> = titles
        .iter()
        .enumerate()
        .map(|(i, t)| serde_json::json!({"id": (i + 1).to_string(), "title": t, "url": "https://doc.rust-lang.org", "favicon_url": fav, "active": i == 1}))
        .collect();
    text(s, key::BROWSER_TABS_JSON, &serde_json::Value::Array(tabs).to_string());
    num(s, key::BROWSER_TABS_COUNT, 6.0);
    num(s, key::BROWSER_TABS_ACTIVE_INDEX, 1.0);
}

fn nvim_db_crowded(s: &mut Store, assets: &Path) {
    nvim_db(s, assets);
    let names = [
        "local-dev", "staging-eu", "analytics-warehouse", "billing-service-primary",
        "prod-replica-eu-west-1", "prod-replica-eu-west-2", "prod-replica-us-east-1", "archive",
    ];
    let open = ["staging-eu", "prod-replica-eu-west-1", "prod-replica-eu-west-2"];
    let conns: Vec<_> = names
        .iter()
        .map(|n| serde_json::json!({"name": n, "source": "env", "key_name": n, "is_connected": open.contains(n)}))
        .collect();
    text(s, key::NVIM_DBUI_CONNECTIONS_JSON, &serde_json::Value::Array(conns).to_string());
    set_db_target(s, Some("prod-replica-eu-west-2"));
}

fn nvim(s: &mut Store, _assets: &Path) {
    flag(s, key::NVIM_BRIDGE_AVAILABLE, true);
    text(s, key::NVIM_FILE, "src/app.rs");
    text(s, key::NVIM_FILETYPE, "rust");
    text(s, key::NVIM_MODE, "n");
    let extras = serde_json::json!({
        "diagnostics": {"errors": 2, "warnings": 5},
        "git": {"branch": "master", "added": 12, "changed": 4, "removed": 3},
        "frame": {"file": "src/app.rs", "line": 412},
        "tests": {"passed": 27, "failed": 1, "skipped": 5, "running": 0},
    });
    text(s, key::NVIM_EXTRAS_JSON, &extras.to_string());
}

fn nvim_debug(s: &mut Store, assets: &Path) {
    nvim(s, assets);
    flag(s, key::NVIM_DAP_ACTIVE, true);
    text(s, key::NVIM_DAP_STATE, "stopped");
    text(s, key::NVIM_DAP_ADAPTER, "codelldb");
}

fn nvim_db(s: &mut Store, assets: &Path) {
    nvim(s, assets);
    flag(s, key::NVIM_DBUI_AVAILABLE, true);
    flag(s, key::NVIM_DBUI_VISIBLE, true);
    let conns = serde_json::json!([
        {"name":"local-dev","source":"env","key_name":"local-dev","is_connected":true},
        {"name":"staging","source":"env","key_name":"staging","is_connected":false},
        {"name":"analytics","source":"file","key_name":"analytics","is_connected":false},
    ]);
    text(s, key::NVIM_DBUI_CONNECTIONS_JSON, &conns.to_string());
    set_db_target(s, Some("local-dev"));
}

/// The query buffer's bound connection, as the editor bridge reports it.
fn set_db_target(s: &mut Store, key_name: Option<&str>) {
    let mut extras: serde_json::Value =
        serde_json::from_str(s.text(key::NVIM_EXTRAS_JSON).unwrap_or("{}")).unwrap_or_default();
    extras["db"] = serde_json::json!({"buffer": 4, "key": key_name});
    text(s, key::NVIM_EXTRAS_JSON, &extras.to_string());
}

fn nvim_db_unbound(s: &mut Store, assets: &Path) {
    nvim_db(s, assets);
    let conns = serde_json::json!([
        {"name":"local-dev","source":"env","key_name":"local-dev","is_connected":true},
        {"name":"prod-primary","source":"env","key_name":"prod-primary","is_connected":true},
    ]);
    text(s, key::NVIM_DBUI_CONNECTIONS_JSON, &conns.to_string());
    set_db_target(s, None);
}

fn pi(s: &mut Store, _assets: &Path) {
    text(s, key::PI_MODEL, "claude-opus-5-5");
    text(s, key::PI_PROVIDER, "anthropic");
    text(s, key::PI_THINKING, "high");
    text(s, key::PI_WORKFLOW_MODE, "build");
    text(s, key::PI_MODEL_NAME, "Claude Opus 5.5");
    flag(s, key::PI_RUNNING, true);
    s.set(key::PI_CONTEXT_PERCENT, Value::Number(31.0)).unwrap();
    s.set(key::PI_CONTEXT_TOKENS, Value::Number(62_000.0)).unwrap();
}

fn t3(s: &mut Store, running: bool) {
    let now = chrono::Utc::now().timestamp_millis() as f64;
    flag(s, key::T3_CONNECTED, true);
    text(s, key::T3_ENV_ID, "env");
    text(s, key::T3_THREAD_ID, "t");
    text(s, key::T3_THREAD_TITLE, "Add T3 Code to Homebar");
    text(
        s,
        key::T3_THREAD_STATUS,
        if running { "running" } else { "completed" },
    );
    flag(s, key::T3_THREAD_RUNNING, running);
    text(s, key::T3_RUNTIME_MODE, "full-access");
    text(
        s,
        key::T3_RUNTIME_MODES,
        "approval-required,auto-accept-edits,auto,full-access",
    );
    text(s, key::T3_INTERACTION_MODE, "default");
    text(s, key::T3_MODEL, "Claude Opus 5.5");
    text(s, key::T3_PROVIDER, "claudeAgent/claude-opus-5-5");
    num(s, key::T3_CONTEXT_USED, 244_674.0);
    num(s, key::T3_CONTEXT_MAX, 1_000_000.0);
    num(s, key::T3_DIFF_ADDED, 2361.0);
    num(s, key::T3_DIFF_REMOVED, 274.0);
    text(s, key::T3_SCRIPTS_JSON, r#"[{"id":"install","name":"Install","icon":"build"}]"#);
    for (slot, (label, pct, resets)) in [("5-hour", 41.0, 8.0e6), ("Weekly", 8.0, 3.6e8)]
        .into_iter()
        .enumerate()
    {
        text(s, &key::t3_limit(slot, "label"), label);
        num(s, &key::t3_limit(slot, "percent"), pct);
        num(s, &key::t3_limit(slot, "resets_at_ms"), now + resets);
    }
}

fn slack_busy(s: &mut Store, _assets: &Path) {
    let feed = serde_json::json!({
        "notifications": [
            {"who": "Priya Raman", "conversation": "eng-infra", "channel": true, "text": "Deploy to prod-eu is green — rolling the rest at 3pm unless anyone objects"},
            {"who": "Marcus Lee", "conversation": "Marcus Lee", "channel": false, "text": "can you look at the touch bar PR?"},
            {"who": "Dana", "conversation": "design-review", "channel": true, "text": "new mocks up"},
        ],
        "ranked": [
            {"name": "eng-infra", "channel": true, "pending": true},
            {"name": "Marcus Lee", "channel": false, "pending": true},
            {"name": "design-review", "channel": true, "pending": true},
            {"name": "random", "channel": true, "pending": false},
        ],
        "current": "general", "unreads": 7, "mentions": 2,
    });
    text(s, key::SLACK_FEED_JSON, &feed.to_string());
}

fn slack_quiet(s: &mut Store, _assets: &Path) {
    let feed = serde_json::json!({
        "notifications": [],
        "ranked": [
            {"name": "general", "channel": true, "pending": false},
            {"name": "Marcus Lee", "channel": false, "pending": false},
        ],
        "current": "eng-infra", "unreads": 3, "mentions": 0,
    });
    text(s, key::SLACK_FEED_JSON, &feed.to_string());
}

fn t3_pi_thread(s: &mut Store, _assets: &Path) {
    t3(s, false);
    // A project without scripts: the remaining keys share the row.
    text(s, key::T3_SCRIPTS_JSON, "[]");
    text(s, key::T3_MODEL, "vllm/pennyroyal");
    text(s, key::T3_PROVIDER, "pi/vllm/pennyroyal");
}

fn pi_antigravity(s: &mut Store, assets: &Path) {
    pi(s, assets);
    text(s, key::PI_MODEL, "gemini-3.5-pro");
    text(s, key::PI_MODEL_NAME, "Gemini 3.5 Pro");
    text(s, key::PI_PROVIDER, "google-antigravity");
}

fn t3_scripts(s: &mut Store, _assets: &Path) {
    t3(s, false);
    let scripts = serde_json::json!([
        {"id": "dev", "name": "Dev server", "icon": "play"},
        {"id": "test", "name": "Test", "icon": "test", "running": true, "primary": true},
        {"id": "lint", "name": "Lint", "icon": "lint"},
        {"id": "install", "name": "Install", "icon": "build"},
        {"id": "setup", "name": "Setup env", "icon": "configure"},
    ]);
    text(s, key::T3_SCRIPTS_JSON, &scripts.to_string());
}

fn t3_running(s: &mut Store, _assets: &Path) {
    t3(s, true);
}

fn t3_idle(s: &mut Store, _assets: &Path) {
    t3(s, false);
    // A Codex thread, so the renders cover the OpenAI mark too.
    text(s, key::T3_MODEL, "GPT-6.3 Astra");
    text(s, key::T3_PROVIDER, "codex/gpt-6.3-astra");
}

fn t3_approval(s: &mut Store, kind: &str) {
    t3(s, true);
    text(s, key::T3_APPROVAL_REQUEST_ID, "r");
    text(s, key::T3_APPROVAL_THREAD_ID, "t");
    text(s, key::T3_APPROVAL_THREAD_TITLE, "Add T3 Code to Homebar");
    text(s, key::T3_APPROVAL_KIND, kind);
    let detail = if kind == "command" {
        "cargo build --release && sudo install -Dm755 target/release/tiny-dfr /usr/bin/tiny-dfr"
    } else {
        "Should the shortcut overlay replace the whole bar, or keep esc and volume visible?"
    };
    text(s, key::T3_APPROVAL_DETAIL, detail);
    num(s, key::T3_APPROVAL_COUNT, 2.0);
}

fn t3_command_approval(s: &mut Store, _assets: &Path) {
    t3_approval(s, "command");
}

fn t3_question(s: &mut Store, _assets: &Path) {
    t3_approval(s, "user_input");
}

fn none(_s: &mut Store, _assets: &Path) {}

fn scenes() -> Vec<Scene> {
    let scene = |name, caption, center, right, setup| Scene {
        name,
        caption,
        center,
        right,
        modal: None,
        setup,
        touch: None,
    };
    let touched = |name, caption, center, right, setup, touch| Scene {
        name,
        caption,
        center: Some(center),
        right,
        modal: None,
        setup,
        touch: Some(touch),
    };
    vec![
        scene("home", "Desktop, no window focused (app launcher)", Some("app-launcher"), "global-right", none),
        scene("home-music", "Desktop while music plays in the background", Some("app-launcher"), "global-right-media", media_playing),
        scene("other-app", "An app with no dedicated layer (e.g. Telegram): falls back to the home bar", Some("app-launcher"), "global-right", none),
        scene("other-app-music", "An app with no layer, while music plays: home bar + now-playing key", Some("app-launcher"), "global-right-media", media_playing),
        scene("fn-media", "Fn held: media/system keys", Some("media"), "", none),
        scene("fn-fkeys", "Fn held (alternate): F-keys", Some("fkeys"), "", none),
        scene("music-app", "Cider (music app) focused, playing", Some("media-active"), "global-right", media_playing),
        scene("music-scrub", "Media overlay: scrubbing the track", Some("media-overlay"), "global-right", media_playing),
        scene("browser", "Browser focused: tab strip", Some("browser-tabs"), "global-right", browser_tabs),
        scene("browser-video", "Browser focused on a tab playing video (Back stays put)", Some("browser-video"), "global-right-tabs", browser_video),
        scene("browser-tabs-overlay", "Browser: all-tabs overlay", Some("browser-tabs-overlay"), "global-right", browser_tabs),
        scene("vlc", "VLC focused, playing a film", Some("vlc"), "global-right", video_playing),
        scene("vlc-scrub", "VLC: scrubber opened in place (controls stay put)", Some("vlc-media-overlay"), "global-right", video_playing),
        scene("ghostty-nvim", "Ghostty running Neovim", Some("terminal-nvim"), "global-right", nvim),
        scene("nvim-debug", "Neovim with a debugger session (stopped at breakpoint)", Some("terminal-nvim-debug"), "global-right", nvim_debug),
        scene("nvim-test", "Neovim test runner (neotest) panel", Some("terminal-nvim-test"), "global-right", nvim),
        scene("nvim-db", "Neovim database UI", Some("terminal-nvim-db"), "global-right", nvim_db),
        scene("nvim-db-connections", "Neovim: choose a database connection", Some("terminal-nvim-db-connections"), "global-right", nvim_db),
        scene("ghostty-pi", "Ghostty running the Pi coding agent", Some("terminal-pi"), "global-right", pi),
        scene("t3-running", "T3 Code focused, agent running", Some("t3code"), "global-right", t3_running),
        scene("t3-idle", "T3 Code focused, agent finished", Some("t3code"), "global-right", t3_idle),
        scene("t3-shortcuts", "T3 Code shortcut overlay (opened from •••)", Some("t3code-keys"), "global-right", t3_running),
        scene("t3-usage", "T3 Code usage popover (opened from the Usage key)", Some("t3code-usage"), "global-right", t3_running),
        scene("t3-approval", "Agent asks to run a command (shown over any app)", Some("t3code-approval"), "global-right", t3_command_approval),
        scene("t3-question", "Agent asks a question that needs typing", Some("t3code-question"), "global-right", t3_question),
        Scene {
            name: "volume",
            caption: "Volume slider (full-bar modal)",
            center: None,
            right: "global-right",
            modal: Some("volume"),
            setup: none,
            touch: None,
        },
        Scene {
            name: "brightness",
            caption: "Screen brightness slider (full-bar modal)",
            center: None,
            right: "global-right",
            modal: Some("brightness"),
            setup: none,
            touch: None,
        },
        // Harder states: less room (background media) and gestures mid-way.
        scene("nvim-debug-music", "Neovim debugger while music plays (now-playing key takes room)", Some("terminal-nvim-debug"), "global-right-media", nvim_debug_music),
        scene("nvim-test-music", "Neovim tests, a large suite, while music plays", Some("terminal-nvim-test"), "global-right-media", nvim_big_suite_music),
        scene("t3-running-music", "T3 Code running while music plays", Some("t3code"), "global-right-media", t3_running_music),
        scene("t3-approval-music", "Command approval while music plays (now playing steps aside until it's answered)", Some("t3code-approval"), "global-right", t3_command_approval_music),
        scene("nvim-db-connections-many", "DB chooser with 12 connections (pages; opens on the connected one's page)", Some("terminal-nvim-db-connections"), "global-right", nvim_db_many),
        touched("vlc-fine-scrub", "VLC: finger on the thumb, dragged 30 px right (fine scrub)", "vlc-media-overlay", "global-right", video_playing, (0.0, 30.0)),
        scene("nvim-test-running-music", "A busy suite still running, with failures, while music plays", Some("terminal-nvim-test"), "global-right-media", nvim_running_suite_music),
        scene("nvim-db-prod-names", "DB chooser with similarly named production databases", Some("terminal-nvim-db-connections"), "global-right", nvim_db_prod),
        touched("vlc-tap-near-thumb", "VLC: finger resting 20 px right of the thumb (just outside the fine zone: held ⅓ s, release would jump; this render is the moment of touch)", "vlc-media-overlay", "global-right", video_playing, (20.0, 20.0)),
        touched("vlc-absolute-scrub", "VLC: finger pressed 140 px right of the thumb (absolute jump preview)", "vlc-media-overlay", "global-right", video_playing, (140.0, 140.0)),
        scene("nvim-db-unbound", "DB layer: two connections open, this query buffer bound to neither", Some("terminal-nvim-db"), "global-right", nvim_db_unbound),
        scene("nvim-db-crowded", "DB chooser: three open, this buffer bound to prod-replica-eu-west-2 (page 2), long similar names", Some("terminal-nvim-db-connections"), "global-right", nvim_db_crowded),
        scene("t3-pi-thread", "T3 Code: a thread run by Pi", Some("t3code"), "global-right", t3_pi_thread),
        scene("t3-scripts", "T3 Code: five scripts, Test last run from T3 and still running", Some("t3code"), "global-right", t3_scripts),
        scene("ghostty-pi-antigravity", "Pi in Ghostty on a Google Antigravity model", Some("terminal-pi"), "global-right", pi_antigravity),
        scene("slack-busy", "Slack: three new notifications, frecent conversations", Some("slack"), "global-right", slack_busy),
        scene("slack-quiet", "Slack: nothing new, 3 unread, two frecent conversations", Some("slack"), "global-right", slack_quiet),
        scene("browser-tabs-same-site", "Tab overview: six docs pages from one site", Some("browser-tabs-overlay"), "global-right", browser_tabs_same_site),
    ]
}

fn nvim_debug_music(s: &mut Store, assets: &Path) {
    nvim_debug(s, assets);
    media_playing(s, assets);
}

fn nvim_big_suite_music(s: &mut Store, assets: &Path) {
    nvim(s, assets);
    media_playing(s, assets);
    let mut extras: serde_json::Value =
        serde_json::from_str(s.text(key::NVIM_EXTRAS_JSON).unwrap_or("{}")).unwrap_or_default();
    extras["tests"] = serde_json::json!({"passed": 127, "failed": 12, "skipped": 15, "running": 0});
    text(s, key::NVIM_EXTRAS_JSON, &extras.to_string());
}

fn nvim_running_suite_music(s: &mut Store, assets: &Path) {
    nvim(s, assets);
    media_playing(s, assets);
    let mut extras: serde_json::Value =
        serde_json::from_str(s.text(key::NVIM_EXTRAS_JSON).unwrap_or("{}")).unwrap_or_default();
    extras["tests"] = serde_json::json!({"passed": 1284, "failed": 37, "skipped": 112, "running": 64});
    text(s, key::NVIM_EXTRAS_JSON, &extras.to_string());
}

fn nvim_db_prod(s: &mut Store, assets: &Path) {
    nvim_db(s, assets);
    let names = ["local-dev", "staging", "prod-primary", "prod-replica-eu-1", "prod-replica-eu-2", "prod-replica-us-1"];
    let conns: Vec<_> = names
        .iter()
        .map(|n| serde_json::json!({"name": n, "source": "env", "key_name": n, "is_connected": *n == "staging"}))
        .collect();
    text(s, key::NVIM_DBUI_CONNECTIONS_JSON, &serde_json::Value::Array(conns).to_string());
    set_db_target(s, Some("staging"));
}

fn t3_running_music(s: &mut Store, assets: &Path) {
    t3_running(s, assets);
    media_playing(s, assets);
}

fn t3_command_approval_music(s: &mut Store, assets: &Path) {
    t3_command_approval(s, assets);
    media_playing(s, assets);
}

fn nvim_db_many(s: &mut Store, assets: &Path) {
    nvim_db(s, assets);
    let names = ["local-dev", "staging", "analytics", "billing", "auth", "search", "events", "reports", "ledger", "crm", "prod-replica", "archive"];
    let conns: Vec<_> = names
        .iter()
        .map(|n| serde_json::json!({"name": n, "source": "env", "key_name": n, "is_connected": *n == "reports"}))
        .collect();
    text(s, key::NVIM_DBUI_CONNECTIONS_JSON, &serde_json::Value::Array(conns).to_string());
    set_db_target(s, Some("reports"));
}

/// Placeholder album art and favicons, so image-bearing widgets render.
fn write_assets(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let art = ImageSurface::create(Format::ARgb32, 128, 128).unwrap();
    {
        let c = Context::new(&art).unwrap();
        let g = cairo::LinearGradient::new(0.0, 0.0, 128.0, 128.0);
        g.add_color_stop_rgb(0.0, 0.95, 0.35, 0.55);
        g.add_color_stop_rgb(1.0, 0.25, 0.2, 0.75);
        c.set_source(&g).unwrap();
        c.paint().unwrap();
    }
    art.write_to_png(&mut std::fs::File::create(dir.join("art.png")).unwrap())
        .unwrap();
    // Stand-ins shaped like real favicons: brand tile + white mark.
    for (name, (r, g, b), letter) in [
        ("gh", (0.92, 0.92, 0.93), "G"),
        ("docs", (0.26, 0.52, 0.96), "D"),
        ("rust", (0.87, 0.45, 0.2), "R"),
        ("hn", (1.0, 0.4, 0.0), "Y"),
        ("mail", (0.92, 0.26, 0.21), "M"),
        ("yt", (1.0, 0.0, 0.0), ""),
    ] {
        let fav = ImageSurface::create(Format::ARgb32, 32, 32).unwrap();
        {
            let c = Context::new(&fav).unwrap();
            c.set_source_rgb(r, g, b);
            let (x, y, w, h, rad) = if name == "yt" { (1.0, 5.0, 30.0, 22.0, 6.0) } else { (1.0, 1.0, 30.0, 30.0, 7.0) };
            c.new_sub_path();
            c.arc(x + w - rad, y + rad, rad, -std::f64::consts::FRAC_PI_2, 0.0);
            c.arc(x + w - rad, y + h - rad, rad, 0.0, std::f64::consts::FRAC_PI_2);
            c.arc(x + rad, y + h - rad, rad, std::f64::consts::FRAC_PI_2, std::f64::consts::PI);
            c.arc(x + rad, y + rad, rad, std::f64::consts::PI, 1.5 * std::f64::consts::PI);
            c.close_path();
            c.fill().unwrap();
            if name == "gh" {
                c.set_source_rgb(0.1, 0.1, 0.12);
            } else {
                c.set_source_rgb(1.0, 1.0, 1.0);
            }
            if name == "yt" {
                c.move_to(12.5, 10.5);
                c.line_to(21.5, 16.0);
                c.line_to(12.5, 21.5);
                c.close_path();
                c.fill().unwrap();
            } else {
                c.select_font_face("Adwaita Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
                c.set_font_size(19.0);
                let e = c.text_extents(letter).unwrap();
                c.move_to(16.0 - e.width() / 2.0 - e.x_bearing(), 16.0 - e.height() / 2.0 - e.y_bearing());
                c.show_text(letter).unwrap();
            }
        }
        fav.write_to_png(
            &mut std::fs::File::create(dir.join(format!("fav-{name}.png"))).unwrap(),
        )
        .unwrap();
    }
}

fn render_scene(cfg: &Config, layers: &mut LayerStore, scene: &Scene, assets: &Path) -> ImageSurface {
    let mut store = Store::new();
    base(&mut store, assets);
    (scene.setup)(&mut store, assets);
    // The daemon draws into a portrait framebuffer; the layers handle rotation.
    let portrait = ImageSurface::create(Format::ARgb32, BAR_HEIGHT, BAR_LENGTH).unwrap();
    {
        let c = Context::new(&portrait).unwrap();
        c.set_source_rgb(0.0, 0.0, 0.0);
        c.paint().unwrap();
    }
    // Draw twice: widgets that load images lazily settle on the second pass.
    for pass in 0..2 {
        // Approval keys arm a moment after a request appears; show them armed.
        if pass == 1 && scene.center.is_some_and(|c| c.starts_with("t3code-approval")) {
            std::thread::sleep(std::time::Duration::from_millis(700));
        }
        if let Some(modal) = scene.modal {
            layers
                .registry
                .get_mut(modal)
                .unwrap()
                .draw(cfg, BAR_LENGTH, BAR_HEIGHT, &portrait, (0.0, 0.0), &store, true)
                .unwrap();
            continue;
        }
        let right_layer = (!scene.right.is_empty()).then_some(scene.right);
        let (left, center, right) = bar_layout(BAR_LENGTH, BAR_HEIGHT, right_layer);
        if pass == 1 {
            // Scripted touch, once the first pass has settled the geometry.
            if let (Some(name), Some((press, drag))) = (scene.center, scene.touch) {
                let layer = layers.registry.get_mut(name).unwrap();
                if let Some((i, thumb)) = layer.media_thumb_x(&store, center) {
                    layer.on_press_at(i, &store, center, thumb + press);
                    layer.on_drag_at(i, &store, center, thumb + drag);
                }
            }
        }
        let mut draw = |name: &str, area| {
            layers
                .registry
                .get_mut(name)
                .unwrap_or_else(|| panic!("no layer `{name}`"))
                .draw_in(cfg, area, &portrait, (0.0, 0.0), &store, true)
                .unwrap();
        };
        draw("global-left", left);
        if let Some(name) = scene.center {
            draw(name, center);
        }
        if !scene.right.is_empty() {
            draw(scene.right, right);
        }
    }
    portrait.flush();
    let out = ImageSurface::create(Format::ARgb32, BAR_LENGTH, BAR_HEIGHT).unwrap();
    {
        let c = Context::new(&out).unwrap();
        c.translate(0.0, BAR_HEIGHT as f64);
        c.rotate(-std::f64::consts::FRAC_PI_2);
        c.set_source_surface(&portrait, 0.0, 0.0).unwrap();
        c.paint().unwrap();
    }
    out
}

#[test]
#[ignore]
fn render_all_scenes() {
    let dir = PathBuf::from(std::env::var("TINY_DFR_PREVIEW_DIR").expect("set TINY_DFR_PREVIEW_DIR"));
    std::fs::create_dir_all(&dir).unwrap();
    let assets = dir.join("assets");
    write_assets(&assets);
    let (cfg, mut layers) = load_config().unwrap();
    let mut index = String::new();
    for (i, scene) in scenes().iter().enumerate() {
        let out = render_scene(&cfg, &mut layers, scene, &assets);
        let file = format!("{:02}-{}.png", i + 1, scene.name);
        out.write_to_png(&mut std::fs::File::create(dir.join(&file)).unwrap())
            .unwrap();
        index.push_str(&format!("{file}\t{}\n", scene.caption));
    }
    std::fs::write(dir.join("index.txt"), index).unwrap();
}
