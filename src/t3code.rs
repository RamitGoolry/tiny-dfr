//! T3 Code integration: a background WebSocket client for the T3 Code desktop
//! app's local server (`~/.t3/userdata/server-runtime.json`, usually
//! `127.0.0.1:3773`).
//!
//! The worker thread holds one `/ws` connection with three streams open:
//! `orchestration.subscribeShell` for thread status, modes and pending approvals,
//! `subscribeServerConfig` for provider usage limits and model names, and
//! `orchestration.subscribeThread` on the thread matching the desktop title,
//! for its context-window usage. It publishes a flat [`T3State`] and wakes the
//! main loop through a socketpair.
//! Commands (approve, change mode) go back as
//! `orchestration.dispatchCommand`.
//!
//! Auth: a scoped bearer token minted once with T3's own CLI (`t3 auth session
//! issue`), cached in `$XDG_STATE_HOME/tiny-dfr/t3code-token`, and re-minted
//! when it is old or the server rejects it. tiny-dfr never reads T3's secrets.
//!
//! Protocol notes (T3 Code 0.1.7, orchestration protocol v2): one JSON object per
//! text frame, Effect-RPC framing (`Request` / `Chunk` / `Ack` / `Exit` /
//! `Interrupt`), and every `Chunk` must be `Ack`ed or the stream stalls. These
//! are internal to T3, so parsing here is deliberately tolerant: unknown kinds
//! and missing fields are ignored rather than treated as errors.
mod desktop;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value as JsonValue};
use std::{
    collections::HashMap,
    env, fs,
    io::{ErrorKind, Read},
    net::TcpStream,
    os::{
        fd::{AsFd, BorrowedFd},
        unix::{fs::OpenOptionsExt, net::UnixStream},
    },
    path::PathBuf,
    process::Command,
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime},
};
use tungstenite::{
    client::IntoClientRequest, http::HeaderValue, stream::MaybeTlsStream, Message, WebSocket,
};

/// Polling granularity of the worker: how long a socket read blocks before the
/// worker checks for queued commands again.
const READ_POLL: Duration = Duration::from_millis(50);
/// The server writes a heartbeat after 20 s of silence; treat 70 s without any
/// frame as a dead connection.
const IDLE_LIMIT: Duration = Duration::from_secs(70);
const RETRY_MIN: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(15);
/// Tokens are minted for 30 days; re-mint a little early so a long-running
/// daemon never holds one that is about to expire.
const TOKEN_TTL: &str = "30d";
const TOKEN_REFRESH_AGE: Duration = Duration::from_secs(25 * 24 * 60 * 60);

const THREAD_RESUBSCRIBE: Duration = Duration::from_secs(5);
/// How often the followed thread's working-tree diff is recounted.
const GIT_DIFF_INTERVAL: Duration = Duration::from_secs(3);

const REQ_SHELL: &str = "1";
const REQ_CONFIG: &str = "2";
const REQ_TERMINALS: &str = "3";

/// Approval decisions T3 accepts for a pending runtime request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum T3Decision {
    Accept,
    AcceptForSession,
    Decline,
}

impl T3Decision {
    fn wire(self) -> &'static str {
        match self {
            T3Decision::Accept => "accept",
            T3Decision::AcceptForSession => "acceptForSession",
            T3Decision::Decline => "decline",
        }
    }
}

/// A command for the T3 server. Widgets read the ids from the Store at press
/// time, so the command acts on what the bar showed when it was touched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum T3Command {
    SetInteractionMode {
        thread_id: String,
        mode: String,
    },
    Respond {
        thread_id: String,
        request_id: String,
        decision: T3Decision,
    },
    /// Run one of the thread's project scripts in its own T3 terminal, as
    /// T3's script menu does. The command line is looked up again when the
    /// command runs, so a script edited since the press still runs as saved.
    RunScript {
        thread_id: String,
        script_id: String,
    },
}

impl T3Command {
    /// The `orchestration.dispatchCommand` payload; `None` for commands that
    /// use other RPCs.
    fn payload(&self, command_id: &str) -> Option<JsonValue> {
        Some(match self {
            T3Command::SetInteractionMode { thread_id, mode } => json!({
                "type": "thread.interaction-mode.set",
                "commandId": command_id,
                "threadId": thread_id,
                "interactionMode": mode,
            }),
            T3Command::Respond {
                thread_id,
                request_id,
                decision,
            } => json!({
                "type": "runtime-request.respond",
                "commandId": command_id,
                "threadId": thread_id,
                "requestId": request_id,
                "decision": decision.wire(),
            }),
            T3Command::RunScript { .. } => return None,
        })
    }
}

/// A project script, as T3's script menu lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct T3Script {
    pub(crate) id: String,
    pub(crate) name: String,
    /// One of T3's script icons: play, test, lint, configure, build, debug.
    pub(crate) icon: String,
    /// A run the bar started is still going.
    pub(crate) running: bool,
    /// The script T3's header button shows (and the bar's Scripts key).
    pub(crate) primary: bool,
}

/// The script T3's header button runs, as its index in `scripts`: the one last
/// run from T3 in this project, else the first that runs neither when a
/// worktree is created nor on settle, else the first that doesn't run on
/// settle, else the first.
fn primary_script(scripts: &[JsonValue], last_invoked: Option<&str>) -> Option<usize> {
    let flag = |s: &JsonValue, key: &str| s.get(key).and_then(JsonValue::as_bool) == Some(true);
    last_invoked
        .and_then(|id| scripts.iter().position(|s| s.get("id").and_then(JsonValue::as_str) == Some(id)))
        .or_else(|| scripts.iter().position(|s| !flag(s, "runOnWorktreeCreate") && !flag(s, "runOnSettle")))
        .or_else(|| scripts.iter().position(|s| !flag(s, "runOnSettle")))
        .or_else(|| (!scripts.is_empty()).then_some(0))
}

/// T3's desktop app remembers, per project, the script last run from its UI,
/// in its own localStorage (`t3code:last-invoked-script-by-project`, a JSON
/// object of project id -> script id). That's Chromium's LevelDB in the app's
/// data directory; the bar reads the one key straight from the files.
/// Matched by its tail: LevelDB tables store each key without the prefix it
/// shares with the key before it (here `_file://…t3code:last-`).
const LAST_INVOKED_KEY: &[u8] = b"invoked-script-by-project";

fn t3_local_storage_dir() -> Option<PathBuf> {
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    ["t3code-v2", "T3 Code (Alpha)"]
        .iter()
        .map(|name| config.join(name).join("Local Storage/leveldb"))
        .find(|dir| dir.is_dir())
}

/// The LevelDB tables and logs by descending file number, with their sizes
/// and modification times: a cheap signature of whether to re-read.
fn local_storage_files(dir: &std::path::Path) -> Vec<(u64, PathBuf, u64, SystemTime)> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let ext = path.extension()?.to_str()?;
            if ext != "log" && ext != "ldb" {
                return None;
            }
            let number = path.file_stem()?.to_str()?.parse::<u64>().ok()?;
            let meta = entry.metadata().ok()?;
            Some((number, path, meta.len(), meta.modified().ok()?))
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files
}

/// The newest stored value of the last-invoked map in one LevelDB file:
/// `None` when the file doesn't hold the key, an empty map for a deletion.
/// Values are Chromium's localStorage encoding: Latin-1, or UTF-16LE.
fn parse_last_invoked(bytes: &[u8]) -> Option<HashMap<String, String>> {
    let at = bytes
        .windows(LAST_INVOKED_KEY.len())
        .rposition(|w| w == LAST_INVOKED_KEY)?;
    let rest = &bytes[at + LAST_INVOKED_KEY.len()..];
    // The value follows within a few bytes (record framing / sequence number).
    let Some(open) = rest.iter().take(24).position(|&b| b == b'{') else {
        return Some(HashMap::new());
    };
    let body = &rest[open..];
    let text: String = if body.get(1) == Some(&0) {
        let units: Vec<u16> = body
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != u16::from(b'}'))
            .chain(std::iter::once(u16::from(b'}')))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        let end = body.iter().position(|&b| b == b'}')?;
        body[..=end].iter().map(|&b| b as char).collect()
    };
    let map: serde_json::Map<String, JsonValue> = serde_json::from_str(&text).ok()?;
    Some(
        map.into_iter()
            .filter_map(|(project, script)| Some((project, script.as_str()?.to_string())))
            .collect(),
    )
}

/// The sequence number of a table entry: the 8 bytes after its user key
/// hold `sequence << 8 | type`, little-endian.
fn table_entry_sequence(bytes: &[u8]) -> Option<u64> {
    let at = bytes
        .windows(LAST_INVOKED_KEY.len())
        .rposition(|w| w == LAST_INVOKED_KEY)?;
    let trailer = bytes.get(at + LAST_INVOKED_KEY.len()..at + LAST_INVOKED_KEY.len() + 8)?;
    Some(u64::from_le_bytes(trailer.try_into().ok()?) >> 8)
}

/// The newest value across the files. Logs hold writes not yet flushed to a
/// table, so they are newer than every table whatever their file numbers
/// (LevelDB numbers a new log before the table its old one flushes into);
/// among logs, the higher number is newer, and within one the last record.
/// Among tables, the entry with the highest sequence number wins.
fn read_last_invoked(files: &[(u64, PathBuf, u64, SystemTime)]) -> HashMap<String, String> {
    let is_log = |path: &PathBuf| path.extension().is_some_and(|ext| ext == "log");
    let from_log = files
        .iter()
        .filter(|(_, path, _, _)| is_log(path))
        .find_map(|(_, path, _, _)| parse_last_invoked(&fs::read(path).ok()?));
    if let Some(map) = from_log {
        return map;
    }
    files
        .iter()
        .filter(|(_, path, _, _)| !is_log(path))
        .filter_map(|(_, path, _, _)| {
            let bytes = fs::read(path).ok()?;
            let map = parse_last_invoked(&bytes)?;
            Some((table_entry_sequence(&bytes).unwrap_or(0), map))
        })
        .max_by_key(|(sequence, _)| *sequence)
        .map(|(_, map)| map)
        .unwrap_or_default()
}

/// Polls T3's localStorage for the last-invoked map; re-reads only when the
/// files change.
#[derive(Default)]
struct LastInvokedWatch {
    checked: Option<Instant>,
    signature: Vec<(u64, u64, SystemTime)>,
}

impl LastInvokedWatch {
    /// Only file metadata is read between changes, so this can be short.
    const INTERVAL: Duration = Duration::from_millis(250);

    /// The map, when it may have changed since the last call.
    fn poll(&mut self) -> Option<HashMap<String, String>> {
        if self.checked.is_some_and(|at| at.elapsed() < Self::INTERVAL) {
            return None;
        }
        self.checked = Some(Instant::now());
        let files = t3_local_storage_dir()
            .map(|dir| local_storage_files(&dir))
            .unwrap_or_default();
        let signature: Vec<_> = files.iter().map(|(n, _, len, at)| (*n, *len, *at)).collect();
        if signature == self.signature && !signature.is_empty() {
            return None;
        }
        self.signature = signature;
        Some(read_last_invoked(&files))
    }
}

/// A terminal of a thread, from T3's terminal metadata.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TerminalInfo {
    /// The shell is up (not exited).
    alive: bool,
    /// Something is running in it besides the shell.
    busy: bool,
    /// The shell's process id.
    pid: Option<u32>,
}

/// T3 saves which script was last run some seconds after the run (Chromium
/// batches localStorage writes), so the bar also watches for a project
/// script's command starting in one of the focused thread's terminals and
/// shows it as the primary script at once. The saved value takes over as
/// soon as it changes; a hint it never confirms (the command was typed by
/// hand, not run from T3's script button) lapses after this long.
const SCRIPT_HINT_TTL: Duration = Duration::from_secs(12);

#[derive(Debug)]
struct ScriptHint {
    project_id: String,
    script_id: String,
    at: Instant,
}

/// The command lines (argv joined by spaces) of every process below `pid`.
fn descendant_command_lines(pid: u32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut stack = vec![pid];
    while let Some(pid) = stack.pop() {
        if lines.len() > 64 {
            break;
        }
        // Children are listed per thread of the parent.
        let children: Vec<u32> = fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|task| fs::read_to_string(task.path().join("children")).ok())
            .flat_map(|list| {
                list.split_whitespace().filter_map(|c| c.parse::<u32>().ok()).collect::<Vec<_>>()
            })
            .collect();
        for child in children {
            if let Ok(raw) = fs::read(format!("/proc/{child}/cmdline")) {
                let argv: Vec<String> = raw
                    .split(|&b| b == 0)
                    .filter(|a| !a.is_empty())
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect();
                lines.push(argv.join(" "));
            }
            stack.push(child);
        }
    }
    lines
}

/// Whitespace-normalized, for comparing a script's command with a process's
/// argv (a simple command runs with exactly its words as argv).
fn normalize_command(command: &str) -> String {
    command.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A script run the bar started: where, and whether T3 has reported it busy.
#[derive(Debug)]
struct ScriptRun {
    terminal_id: String,
    started: Instant,
    seen_busy: bool,
}

/// How long a started script may go unreported as busy before the bar stops
/// showing it as running (a command that finished at once, or failed to start).
const SCRIPT_START_GRACE: Duration = Duration::from_secs(5);

/// Where a script's command goes.
#[derive(Debug, PartialEq, Eq)]
enum ScriptTarget {
    /// An idle terminal the thread already has: type it there, as T3's own
    /// script button does, so it runs where the user is looking.
    Reuse(String),
    /// No idle terminal: a fresh one of the script's own.
    Fresh,
}

/// T3's terminal for a script. One per script, so pressing a script again
/// restarts it rather than piling up terminals.
fn script_terminal_id(script_id: &str) -> String {
    format!("script-{script_id}")
}

/// A script run in flight, when it needs a terminal of its own: any old one
/// is closed, a new one opened, and the command typed into it, each step on
/// the previous one's reply. (Interrupting a live shell with Ctrl-C and typing
/// after it is unreliable: zsh drops input that arrives before its prompt is
/// back.)
enum ScriptStep {
    /// `terminal.close` sent; next, open with this payload.
    Closing { open: JsonValue, line: String },
    /// `terminal.open` sent; next, type the command.
    Opening { thread_id: String, terminal_id: String, line: String },
    /// `terminal.write` sent.
    Typing,
}
/// A new script terminal's size until T3 attaches and resizes it (T3's own).
const SCRIPT_TERMINAL_COLS: u64 = 120;
const SCRIPT_TERMINAL_ROWS: u64 = 30;

/// One usage-limit window of a provider, e.g. "Weekly 8%".
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct T3LimitWindow {
    pub(crate) label: String,
    pub(crate) used_percent: f64,
    /// Reset time in epoch milliseconds, 0 when unknown.
    pub(crate) resets_at_ms: f64,
}

/// What the bar shows, derived from the three streams.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct T3State {
    pub(crate) connected: bool,
    pub(crate) remote: bool,
    pub(crate) environment_id: String,
    pub(crate) thread_id: String,
    pub(crate) thread_title: String,
    pub(crate) thread_status: String,
    pub(crate) thread_running: bool,
    pub(crate) runtime_mode: String,
    pub(crate) interaction_mode: String,
    /// Comma-separated runtime modes the thread's provider supports, in T3's
    /// own menu order.
    pub(crate) runtime_modes: String,
    pub(crate) model: String,
    /// "<driver>/<model slug>", e.g. "codex/gpt-6.3-astra".
    pub(crate) provider: String,
    pub(crate) context_used: f64,
    pub(crate) context_max: f64,
    /// Working tree changes against the repository default branch.
    pub(crate) diff_added: f64,
    pub(crate) diff_removed: f64,
    pub(crate) limits: Vec<T3LimitWindow>,
    pub(crate) approval_request_id: String,
    pub(crate) approval_thread_id: String,
    pub(crate) approval_thread_title: String,
    pub(crate) approval_kind: String,
    /// What is being asked: the command, file, or question text, when known.
    pub(crate) approval_detail: String,
    pub(crate) approval_count: usize,
    /// The focused thread's project scripts, in T3's menu order.
    pub(crate) scripts: Vec<T3Script>,
}

/// The runtime-request kinds a tap can answer with allow / deny. Other kinds
/// (`user_input`, `dynamic_tool_call`, `auth_refresh`) need the app itself.
pub(crate) fn approval_kind_is_answerable(kind: &str) -> bool {
    matches!(
        kind,
        "command" | "file-read" | "file-change" | "permission" | "mcp-elicitation"
    )
}

/// T3's permission modes in its menu order, used when a provider does not list
/// the ones it supports.
const RUNTIME_MODES: [&str; 4] = [
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];

#[derive(Clone, Debug, Default)]
struct ProviderInfo {
    /// The provider's driver kind, when the server says (else the instance id).
    driver: String,
    models: HashMap<String, String>,
    runtime_modes: Vec<String>,
    limits: Vec<T3LimitWindow>,
}

/// The worker's view of the server, fed by stream items. Pure (no I/O) so the
/// parsing and the focus heuristic are unit-testable.
#[derive(Debug, Default)]
struct T3Model {
    environment_id: String,
    threads: HashMap<String, JsonValue>,
    projects: HashMap<String, JsonValue>,
    /// (thread id, terminal id) -> state, from the terminal metadata stream.
    terminals: HashMap<(String, String), TerminalInfo>,
    /// (thread id, script id) -> the run the bar started and still shows.
    script_runs: HashMap<(String, String), ScriptRun>,
    /// The server's settings (`config.settings`): project script lists live here.
    settings: JsonValue,
    /// Project id -> the script last run from T3's UI in that project.
    last_invoked: HashMap<String, String>,
    /// A script seen starting in the focused thread, ahead of T3 saving it.
    script_hint: Option<ScriptHint>,
    providers: HashMap<String, ProviderInfo>,
    /// Thread the detail subscription follows, with its latest context usage.
    context_thread: String,
    context_used: f64,
    context_max: f64,
    window_title: Option<String>,
    remote_titles: HashMap<String, Option<T3State>>,
    git_diff: Option<(String, f64, f64)>,
    /// Request id -> what it asks (command, path, question), from thread items.
    approval_details: HashMap<String, String>,
}

/// The human-readable ask of an `approval_request` / `user_input_request`
/// turn item, keyed by its request id.
fn request_detail(item: &JsonValue) -> Option<(String, String)> {
    let request_id = item.get("requestId")?.as_str()?.to_string();
    let text = |v: Option<&JsonValue>| {
        v.and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let detail = match item.get("type")?.as_str()? {
        "approval_request" => text(item.get("prompt"))
            .or_else(|| text(item.get("reason")))
            .or_else(|| text(item.get("title")))
            .or_else(|| text(item.get("appName"))),
        "user_input_request" => text(item.pointer("/questions/0/question"))
            .or_else(|| text(item.pointer("/questions/0/header")))
            .or_else(|| text(item.get("title"))),
        _ => None,
    }?;
    // Kept verbatim: the bar decides whether it can show it faithfully.
    Some((request_id, detail))
}

impl T3Model {
    /// Collect request details from any thread-stream item: snapshot turn items,
    /// or an event that carries a turn item.
    fn apply_request_details(&mut self, item: &JsonValue) {
        let mut record = |candidate: &JsonValue| {
            if let Some((id, detail)) = request_detail(candidate) {
                self.approval_details.insert(id, detail);
            }
        };
        if let Some(items) = item.pointer("/projection/turnItems").and_then(JsonValue::as_array) {
            items.iter().for_each(&mut record);
        }
        if let Some(payload) = item.pointer("/event/payload") {
            record(payload);
            if let Some(inner) = payload.get("item") {
                record(inner);
            }
        }
    }

    fn apply_shell_item(&mut self, item: &JsonValue) {
        match item.get("kind").and_then(JsonValue::as_str) {
            Some("snapshot") => {
                // Follow-up snapshots that carry `resolvedRepositoryIdentityRoots`
                // only enrich project identities (T3's own client treats them as
                // non-authoritative); only a plain snapshot replaces the list.
                if item.get("resolvedRepositoryIdentityRoots").is_none() {
                    self.threads.clear();
                    self.projects.clear();
                }
                let projects = item
                    .pointer("/snapshot/projects")
                    .and_then(JsonValue::as_array);
                for project in projects.into_iter().flatten() {
                    self.upsert_project(project);
                }
                let threads = item
                    .pointer("/snapshot/threads")
                    .and_then(JsonValue::as_array);
                for thread in threads.into_iter().flatten() {
                    self.upsert_thread(thread, "active");
                }
            }
            Some("thread.updated") => {
                if let Some(thread) = item.get("thread") {
                    let location = item
                        .get("location")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("active");
                    self.upsert_thread(thread, location);
                }
            }
            Some("thread.removed") => {
                if let Some(id) = item.get("threadId").and_then(JsonValue::as_str) {
                    self.threads.remove(id);
                }
            }
            Some("project.updated") => {
                if let Some(project) = item.get("project") {
                    self.upsert_project(project);
                }
            }
            Some("project.removed") => {
                if let Some(id) = item.get("projectId").and_then(JsonValue::as_str) {
                    self.projects.remove(id);
                }
            }
            _ => {}
        }
    }

    fn upsert_project(&mut self, project: &JsonValue) {
        let Some(id) = project.get("id").and_then(JsonValue::as_str) else {
            return;
        };
        if project.get("deletedAt").is_some_and(|v| !v.is_null()) {
            self.projects.remove(id);
        } else {
            self.projects.insert(id.to_string(), project.clone());
        }
    }

    /// The scripts T3 lists for a project. Mirrors T3's resolver: a
    /// per-project settings override, then (once settings are folded) the
    /// global default list, then the legacy per-project override (`null`
    /// meaning "use the default"), then the project's own scripts, and the
    /// global default list last.
    fn project_scripts(&self, project: &JsonValue) -> Vec<JsonValue> {
        let list = |v: Option<&JsonValue>| v.and_then(JsonValue::as_array).cloned();
        let settings = &self.settings;
        let defaults = || list(settings.get("defaultProjectScripts")).unwrap_or_default();
        let Some(id) = project.get("id").and_then(JsonValue::as_str) else {
            return Vec::new();
        };
        if let Some(scripts) = settings
            .get("projectSettingsOverrides")
            .and_then(|o| o.get(id))
            .and_then(|o| o.get("defaultProjectScripts"))
            .and_then(JsonValue::as_array)
        {
            return scripts.clone();
        }
        if settings.get("projectSettingsFolded").and_then(JsonValue::as_bool) == Some(true) {
            return defaults();
        }
        match settings.get("projectScriptOverrides").and_then(|o| o.get(id)) {
            Some(JsonValue::Null) => return defaults(),
            Some(legacy) => {
                if let Some(scripts) = legacy.as_array() {
                    return scripts.clone();
                }
            }
            None => {}
        }
        match list(project.get("scripts")) {
            Some(scripts) if !scripts.is_empty() => scripts,
            _ => defaults(),
        }
    }

    fn apply_terminal_item(&mut self, item: &JsonValue) {
        fn parse(terminal: &JsonValue) -> Option<((String, String), TerminalInfo)> {
            let text = |k: &str| terminal.get(k).and_then(JsonValue::as_str).unwrap_or("").to_string();
            let key = (text("threadId"), text("terminalId"));
            (!key.0.is_empty() && !key.1.is_empty()).then(|| {
                let busy = terminal.get("hasRunningSubprocess").and_then(JsonValue::as_bool) == Some(true);
                let pid = terminal.get("pid").and_then(JsonValue::as_u64).and_then(|p| u32::try_from(p).ok());
                (key, TerminalInfo { alive: text("status") == "running", busy, pid })
            })
        }
        match item.get("type").and_then(JsonValue::as_str) {
            Some("snapshot") => {
                let list = item.get("terminals").and_then(JsonValue::as_array);
                self.terminals = list.into_iter().flatten().filter_map(parse).collect();
            }
            Some("upsert") => {
                if let Some((key, info)) = item.get("terminal").and_then(parse) {
                    self.terminals.insert(key, info);
                }
            }
            Some("remove") => {
                let text = |k: &str| item.get(k).and_then(JsonValue::as_str).unwrap_or("").to_string();
                self.terminals.remove(&(text("threadId"), text("terminalId")));
            }
            _ => {}
        }
    }

    /// A focused-thread terminal just turned busy: if what it runs is one of
    /// the project's scripts, show that script as primary until T3's saved
    /// value catches up. True when the hint changed.
    fn detect_script_hint(&mut self, thread_id: &str, shell_pid: u32) -> bool {
        if self.focused_thread_id() != Some(thread_id) {
            return false;
        }
        let Some((_, project, scripts)) = self.thread_scripts(thread_id) else {
            return false;
        };
        let project_id = project.get("id").and_then(JsonValue::as_str).unwrap_or("").to_string();
        let running = descendant_command_lines(shell_pid);
        let found = scripts.iter().find_map(|s| {
            let command = normalize_command(s.get("command").and_then(JsonValue::as_str)?);
            let id = s.get("id").and_then(JsonValue::as_str)?;
            (!command.is_empty() && running.iter().any(|line| *line == command)).then(|| id.to_string())
        });
        let Some(script_id) = found else {
            return false;
        };
        self.script_hint = Some(ScriptHint { project_id, script_id, at: Instant::now() });
        true
    }

    /// Where a script should run: the thread's first idle terminal (the
    /// user's own before a script's), unless another script was just typed
    /// into it and hasn't shown up as busy yet.
    fn script_target(&self, thread_id: &str) -> ScriptTarget {
        let claimed = |terminal: &str| {
            self.script_runs
                .iter()
                .any(|((thread, _), run)| thread == thread_id && run.terminal_id == terminal)
        };
        self.terminals
            .iter()
            .filter(|((thread, terminal), info)| {
                thread == thread_id && info.alive && !info.busy && !claimed(terminal)
            })
            .map(|((_, terminal), _)| terminal.as_str())
            .min_by_key(|terminal| (terminal.starts_with("script-"), terminal.len(), *terminal))
            .map_or(ScriptTarget::Fresh, |terminal| ScriptTarget::Reuse(terminal.to_string()))
    }

    /// Drop script runs that have finished: busy was seen and is gone, or it
    /// never showed within the grace period. True when the set changed.
    fn settle_script_runs(&mut self, now: Instant) -> bool {
        let before = self.script_runs.len();
        let terminals = &self.terminals;
        self.script_runs.retain(|(thread, _), run| {
            let busy = terminals
                .get(&(thread.clone(), run.terminal_id.clone()))
                .is_some_and(|info| info.alive && info.busy);
            if busy {
                run.seen_busy = true;
                return true;
            }
            !run.seen_busy && now.duration_since(run.started) < SCRIPT_START_GRACE
        });
        self.script_runs.len() != before
    }

    /// The focused thread's project and its scripts.
    fn thread_scripts(&self, thread_id: &str) -> Option<(&JsonValue, &JsonValue, Vec<JsonValue>)> {
        let thread = self.threads.get(thread_id)?;
        let project = self
            .projects
            .get(thread.get("projectId").and_then(JsonValue::as_str)?)?;
        Some((thread, project, self.project_scripts(project)))
    }

    /// The `terminal.open` payload and the text to type for a script, or
    /// `None` when the thread, its project or the script is gone.
    fn script_launch(&self, thread_id: &str, script_id: &str) -> Option<(JsonValue, String)> {
        let (thread, project, scripts) = self.thread_scripts(thread_id)?;
        let script = scripts
            .iter()
            .find(|s| s.get("id").and_then(JsonValue::as_str) == Some(script_id))?;
        let command = script.get("command").and_then(JsonValue::as_str)?.trim();
        let root = project.get("workspaceRoot").and_then(JsonValue::as_str)?;
        let worktree = thread
            .get("worktreePath")
            .and_then(JsonValue::as_str)
            .filter(|p| !p.is_empty());
        if command.is_empty() {
            return None;
        }
        // T3's script environment: the project root, plus the worktree when
        // the thread has one.
        let mut env = serde_json::Map::new();
        env.insert("T3CODE_PROJECT_ROOT".into(), json!(root));
        if let Some(worktree) = worktree {
            env.insert("T3CODE_WORKTREE_PATH".into(), json!(worktree));
        }
        let open = json!({
            "threadId": thread_id,
            "terminalId": script_terminal_id(script_id),
            "cwd": worktree.unwrap_or(root),
            "worktreePath": worktree,
            "cols": SCRIPT_TERMINAL_COLS,
            "rows": SCRIPT_TERMINAL_ROWS,
            "env": env,
        });
        // The leading space keeps the command out of shell history, as T3 does.
        Some((open, format!(" {command}\r")))
    }

    fn upsert_thread(&mut self, thread: &JsonValue, location: &str) {
        let Some(id) = thread.get("id").and_then(JsonValue::as_str) else {
            return;
        };
        let deleted = thread.get("deletedAt").is_some_and(|v| !v.is_null());
        if location != "active" || deleted {
            self.threads.remove(id);
        } else {
            self.threads.insert(id.to_string(), thread.clone());
        }
    }

    fn apply_config_item(&mut self, item: &JsonValue) {
        match item.get("type").and_then(JsonValue::as_str) {
            Some("snapshot") => {
                if let Some(env) = item
                    .pointer("/config/environment/environmentId")
                    .and_then(JsonValue::as_str)
                {
                    self.environment_id = env.to_string();
                }
                if let Some(providers) = item
                    .pointer("/config/providers")
                    .and_then(JsonValue::as_array)
                {
                    self.providers.clear();
                    self.merge_providers(providers);
                }
                if let Some(settings) = item.pointer("/config/settings") {
                    self.settings = settings.clone();
                }
            }
            Some("settingsUpdated") => {
                if let Some(settings) = item.pointer("/payload/settings") {
                    self.settings = settings.clone();
                }
            }
            // Full provider lists. Deltas are opt-in and tiny-dfr does not opt
            // in, but a delta that carries whole fields merges the same way.
            Some("providerStatuses") | Some("providerStatusDeltas") => {
                if let Some(providers) = item
                    .pointer("/payload/providers")
                    .and_then(JsonValue::as_array)
                {
                    self.merge_providers(providers);
                }
            }
            _ => {}
        }
    }

    fn merge_providers(&mut self, providers: &[JsonValue]) {
        for provider in providers {
            let Some(id) = provider.get("instanceId").and_then(JsonValue::as_str) else {
                continue;
            };
            let info = self.providers.entry(id.to_string()).or_default();
            if let Some(driver) = provider.get("driver").and_then(JsonValue::as_str) {
                info.driver = driver.to_string();
            }
            if let Some(models) = provider.get("models").and_then(JsonValue::as_array) {
                info.models = models
                    .iter()
                    .filter_map(|model| {
                        let slug = model.get("slug")?.as_str()?;
                        let name = model
                            .get("name")
                            .and_then(JsonValue::as_str)
                            .unwrap_or(slug);
                        Some((slug.to_string(), name.to_string()))
                    })
                    .collect();
            }
            if let Some(modes) = provider
                .get("supportedRuntimeModes")
                .and_then(JsonValue::as_array)
            {
                info.runtime_modes = modes
                    .iter()
                    .filter_map(|m| m.as_str().map(str::to_string))
                    .collect();
            }
            if let Some(windows) = provider
                .pointer("/usageLimits/windows")
                .and_then(JsonValue::as_array)
            {
                info.limits = windows
                    .iter()
                    .filter(|w| !is_hidden_limit(w))
                    .filter_map(parse_limit_window)
                    .collect();
            }
        }
    }

    /// Reset context usage when the detail subscription moves to another thread.
    fn follow_thread(&mut self, thread_id: &str) {
        if self.context_thread != thread_id {
            self.context_thread = thread_id.to_string();
            self.context_used = 0.0;
            self.context_max = 0.0;
        }
    }

    fn diff_root(&self) -> Option<&str> {
        let thread = self.threads.get(self.focused_thread_id()?)?;
        thread["worktreePath"].as_str().filter(|path| !path.is_empty()).or_else(|| {
            self.projects.get(thread["projectId"].as_str()?)?["workspaceRoot"].as_str()
        })
    }

    fn apply_thread_item(&mut self, item: &JsonValue) {
        self.apply_request_details(item);
        match item.get("kind").and_then(JsonValue::as_str) {
            Some("snapshot") => {
                let Some(projection) = item.get("projection") else {
                    return;
                };
                // The latest provider turn carries the freshest usage; fall back
                // to the provider thread's own context snapshot.
                let from_turns = projection
                    .get("providerTurns")
                    .and_then(JsonValue::as_array)
                    .and_then(|turns| {
                        turns
                            .iter()
                            .rev()
                            .find_map(|turn| parse_usage(turn.get("tokenUsage")?))
                    });
                let from_threads = || {
                    projection
                        .get("providerThreads")
                        .and_then(JsonValue::as_array)
                        .and_then(|threads| {
                            threads
                                .iter()
                                .rev()
                                .find_map(|t| parse_usage(t.get("contextUsage")?))
                        })
                };
                if let Some((used, max)) = from_turns.or_else(from_threads) {
                    self.context_used = used;
                    self.context_max = max;
                }
            }
            Some("event") => {
                let Some(event) = item.get("event") else {
                    return;
                };
                let payload = event.get("payload");
                let usage = match event.get("type").and_then(JsonValue::as_str) {
                    Some("provider-turn.updated") => {
                        payload.and_then(|p| parse_usage(p.get("tokenUsage")?))
                    }
                    Some("provider-thread.updated") => {
                        payload.and_then(|p| parse_usage(p.get("contextUsage")?))
                    }
                    _ => None,
                };
                if let Some((used, max)) = usage {
                    self.context_used = used;
                    self.context_max = max;
                }
            }
            _ => {}
        }
    }

    /// T3 desktop sets document.title to "project / thread". Match the
    /// composed string so slashes inside either name are unambiguous.
    fn focused_thread_id(&self) -> Option<&str> {
        if let Some(title) = self.window_title.as_deref() {
            if self.remote_titles.contains_key(title) {
                return None;
            }
            let mut matches = self.threads.iter().filter_map(|(id, thread)| {
                let name = thread["title"].as_str()?.trim();
                let project = self.projects.get(thread["projectId"].as_str()?)?["title"].as_str()?.trim();
                let suffix = title.strip_prefix(project)?.strip_prefix(" / ")?;
                (suffix == name).then_some(id.as_str())
            });
            let id = matches.next()?;
            // A remote thread or duplicate title must not borrow another
            // local thread's model, terminal or actions.
            return matches.next().is_none().then_some(id);
        }
        // Headless clients have no compositor.
        self.threads
            .iter()
            .max_by_key(|(_, thread)| thread_seen_ms(thread))
            .map(|(id, _)| id.as_str())
    }

    fn desktop_title(&self, thread: &JsonValue) -> Option<String> {
        let name = thread["title"].as_str()?.trim();
        let project = self.projects.get(thread["projectId"].as_str()?)?["title"].as_str()?.trim();
        Some(format!("{project} / {name}"))
    }

    fn update_remotes(&mut self, environments: Vec<T3Model>) {
        self.remote_titles.clear();
        for remote in environments {
            for (id, thread) in &remote.threads {
                let Some(title) = remote.desktop_title(thread) else { continue };
                let mut state = T3State { remote: true, ..T3State::default() };
                remote.fill_thread(&mut state, id, thread);
                if remote.context_thread == *id {
                    state.context_used = remote.context_used;
                    state.context_max = remote.context_max;
                }
                self.remote_titles.entry(title)
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(state));
            }
        }
    }

    fn fill_thread(&self, state: &mut T3State, id: &str, thread: &JsonValue) {
        let text = |key: &str| {
            thread
                .get(key)
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_string()
        };
        let instance = thread
            .pointer("/modelSelection/instanceId")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let model_slug = thread
            .pointer("/modelSelection/model")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let provider = self.providers.get(instance);
        state.thread_id = id.to_string();
        state.thread_title = text("title");
        state.thread_status = text("status");
        state.thread_running = thread.get("activeRunId").is_some_and(|v| !v.is_null());
        state.runtime_mode = text("runtimeMode");
        state.interaction_mode = text("interactionMode");
        let driver = provider
            .map(|p| p.driver.as_str())
            .filter(|d| !d.is_empty())
            .unwrap_or(instance);
        state.provider = format!("{driver}/{model_slug}");
        state.model = provider
            .and_then(|p| p.models.get(model_slug))
            .cloned()
            .unwrap_or_else(|| model_slug.to_string());
        let modes: Vec<&str> = match provider {
            Some(p) if !p.runtime_modes.is_empty() => RUNTIME_MODES
                .iter()
                .copied()
                .filter(|m| p.runtime_modes.iter().any(|s| s == m))
                .collect(),
            _ => RUNTIME_MODES.to_vec(),
        };
        state.runtime_modes = modes.join(",");
        state.limits = provider.map(|p| p.limits.clone()).unwrap_or_default();
    }

    fn derive(&self, connected: bool) -> T3State {
        let mut state = T3State {
            connected,
            environment_id: self.environment_id.clone(),
            ..T3State::default()
        };

        if let Some(id) = self.focused_thread_id() {
            let thread = &self.threads[id];
            self.fill_thread(&mut state, id, thread);
            if self.context_thread == id {
                state.context_used = self.context_used;
                state.context_max = self.context_max;
                if let Some((root, added, removed)) = &self.git_diff {
                    if Some(root.as_str()) == self.diff_root() {
                        state.diff_added = *added;
                        state.diff_removed = *removed;
                    }
                }
            }
        }

        // Connect snapshots are display-only. Never send a remote ID or
        // filesystem path to the local server. Approvals remain local.
        if let Some(title) = &self.window_title {
            if let Some(Some(remote)) = self.remote_titles.get(title) {
                if !self.threads.values().any(|t| self.desktop_title(t).as_ref() == Some(title)) {
                    // T3_ENV_ID routes approval deep links, so keep it local.
                    state = T3State {
                        connected,
                        environment_id: self.environment_id.clone(),
                        ..remote.clone()
                    };
                }
            }
        }

        // Pending approvals: the focused thread's first, then the oldest.
        let mut pending: Vec<(&String, &JsonValue, &JsonValue)> = self
            .threads
            .iter()
            .filter_map(|(id, thread)| {
                let request = thread.get("pendingRuntimeRequest")?;
                (!request.is_null()).then_some((id, thread, request))
            })
            .collect();
        pending.sort_by(|a, b| {
            let a_focused = *a.0 == state.thread_id;
            let b_focused = *b.0 == state.thread_id;
            b_focused.cmp(&a_focused).then_with(|| {
                let created = |r: &JsonValue| {
                    r.get("createdAt")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("")
                        .to_string()
                };
                created(a.2).cmp(&created(b.2))
            })
        });
        state.approval_count = pending.len();
        if let Some((id, thread, request)) = pending.first() {
            state.approval_thread_id = id.to_string();
            state.approval_thread_title = thread
                .get("title")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_string();
            state.approval_request_id = request
                .get("id")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_string();
            state.approval_kind = request
                .get("kind")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_string();
            state.approval_detail = self
                .approval_details
                .get(&state.approval_request_id)
                .cloned()
                .unwrap_or_default();
        }
        if let Some((_, project, scripts)) = self
            .focused_thread_id()
            .and_then(|id| self.thread_scripts(id))
        {
            let text = |s: &JsonValue, key: &str| {
                s.get(key).and_then(JsonValue::as_str).unwrap_or("").trim().to_string()
            };
            let scripts: Vec<JsonValue> = scripts
                .into_iter()
                .filter(|s| !text(s, "id").is_empty() && !text(s, "name").is_empty())
                .collect();
            let project_id = project.get("id").and_then(JsonValue::as_str).unwrap_or("");
            let hint = self
                .script_hint
                .as_ref()
                .filter(|h| h.project_id == project_id && h.at.elapsed() < SCRIPT_HINT_TTL)
                .map(|h| h.script_id.as_str());
            let last = hint.or_else(|| self.last_invoked.get(project_id).map(String::as_str));
            let primary = primary_script(&scripts, last);
            let focused = self.focused_thread_id().unwrap_or("").to_string();
            state.scripts = scripts
                .iter()
                .enumerate()
                .map(|(i, s)| T3Script {
                    id: text(s, "id"),
                    name: text(s, "name"),
                    icon: text(s, "icon"),
                    running: self.script_runs.contains_key(&(focused.clone(), text(s, "id"))),
                    primary: primary == Some(i),
                })
                .collect();
        }
        state
    }
}

fn parse_usage(usage: &JsonValue) -> Option<(f64, f64)> {
    let used = usage.get("usedTokens")?.as_f64()?;
    let max = usage
        .get("maxTokens")
        .and_then(JsonValue::as_f64)
        .unwrap_or(0.0);
    Some((used, max))
}

/// Model-specific sub-limits (Claude's separate Fable window) are noise next
/// to the provider's own limit; leave them out.
fn is_hidden_limit(window: &JsonValue) -> bool {
    ["id", "label"].iter().any(|k| {
        window
            .get(*k)
            .and_then(JsonValue::as_str)
            .is_some_and(|v| v.to_ascii_lowercase().contains("fable"))
    })
}

fn parse_limit_window(window: &JsonValue) -> Option<T3LimitWindow> {
    Some(T3LimitWindow {
        label: window
            .get("label")
            .and_then(JsonValue::as_str)
            .unwrap_or("Limit")
            .to_string(),
        used_percent: window.get("usedPercent")?.as_f64()?,
        resets_at_ms: window
            .get("resetsAt")
            .and_then(JsonValue::as_str)
            .and_then(iso_to_ms)
            .unwrap_or(0.0),
    })
}

fn iso_to_ms(iso: &str) -> Option<f64> {
    chrono::DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|t| t.timestamp_millis() as f64)
}

/// When the T3 UI last showed this thread: the later of `opens.openedAt`
/// (epoch ms) and `lastVisitedAt` (ISO).
fn thread_seen_ms(thread: &JsonValue) -> i64 {
    let iso = |key: &str| {
        thread
            .get(key)
            .and_then(JsonValue::as_str)
            .and_then(iso_to_ms)
            .unwrap_or(0.0)
    };
    // Signals that come from the person: visiting a thread, writing in it,
    // creating it. Agent-spawned threads (subagents) are "opened" by the
    // agent, so their open time does not count as focus.
    let by_user = thread.get("createdBy").and_then(JsonValue::as_str) != Some("agent");
    let opened = if by_user {
        thread
            .pointer("/opens/openedAt")
            .and_then(JsonValue::as_f64)
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let created = if by_user { iso("createdAt") } else { 0.0 };
    [opened, created, iso("lastVisitedAt"), iso("latestUserAuthoredMessageAt")]
        .into_iter()
        .fold(0.0, f64::max) as i64
}

fn t3_home() -> Option<PathBuf> {
    if let Some(home) = env::var_os("T3CODE_HOME") {
        return Some(PathBuf::from(home));
    }
    env::var_os("HOME").map(|home| PathBuf::from(home).join(".t3"))
}

fn state_dir() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("XDG_STATE_HOME") {
        return Some(PathBuf::from(dir).join("tiny-dfr"));
    }
    env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state/tiny-dfr"))
}

/// The cached token. The name carries the scope set: when the bar needs a new
/// scope, a new name makes it mint a token that has it.
fn token_path() -> Option<PathBuf> {
    state_dir().map(|dir| dir.join(TOKEN_FILE))
}

const TOKEN_FILE: &str = "t3code-token-v3";
/// Token files of earlier scope sets, removed once a new token is minted.
const OLD_TOKEN_FILES: [&str; 2] = ["t3code-token", "t3code-token-v2"];

/// The cached token, unless it is missing or old enough to re-mint.
fn cached_token() -> Option<String> {
    let path = token_path()?;
    let age = fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())?;
    if age > TOKEN_REFRESH_AGE {
        return None;
    }
    let token = fs::read_to_string(&path).ok()?.trim().to_string();
    (!token.is_empty()).then_some(token)
}

/// Mint a bearer token with T3's own CLI and cache it (mode 0600). Only the
/// scopes the bar needs are requested: orchestration read / operate, and
/// terminal read / operate for project scripts.
fn mint_token() -> Result<String> {
    let cli = t3_home()
        .map(|home| home.join("bin/t3"))
        .ok_or_else(|| anyhow!("cannot locate the T3 Code home directory"))?;
    let output = Command::new(&cli)
        .args([
            "auth",
            "session",
            "issue",
            "--scope",
            "orchestration:read",
            "--scope",
            "orchestration:operate",
            "--scope",
            "terminal:read",
            "--scope",
            "terminal:operate",
            "--ttl",
            TOKEN_TTL,
            "--label",
            "tiny-dfr",
            "--token-only",
        ])
        .output()
        .with_context(|| format!("running {}", cli.display()))?;
    if !output.status.success() {
        return Err(anyhow!(
            "`t3 auth session issue` failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let token = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .ok_or_else(|| anyhow!("`t3 auth session issue` printed no token"))?
        .to_string();
    if let Some(path) = token_path() {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("writing {}", path.display()))?;
        std::io::Write::write_all(&mut file, token.as_bytes())?;
        if let Some(dir) = state_dir() {
            for old in OLD_TOKEN_FILES {
                let _ = fs::remove_file(dir.join(old));
            }
        }
    }
    Ok(token)
}

/// `host:port` of the running T3 server, from the file it writes on start.
fn server_address() -> Result<String> {
    let path = t3_home()
        .map(|home| home.join("userdata/server-runtime.json"))
        .ok_or_else(|| anyhow!("cannot locate the T3 Code home directory"))?;
    let text = fs::read_to_string(&path).map_err(|_| anyhow!("T3 Code is not running"))?;
    let runtime: JsonValue =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    if let Some(pid) = runtime.get("pid").and_then(JsonValue::as_i64) {
        // A stale file from a crashed server: the process is gone.
        if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            return Err(anyhow!("T3 Code is not running"));
        }
    }
    let host = runtime
        .get("host")
        .and_then(JsonValue::as_str)
        .unwrap_or("127.0.0.1");
    let port = runtime
        .get("port")
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| anyhow!("{} has no port", path.display()))?;
    Ok(format!("{host}:{port}"))
}

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

enum ConnectError {
    Unauthorized,
    Other(anyhow::Error),
}

fn connect(address: &str, token: &str) -> std::result::Result<Socket, ConnectError> {
    let url = format!("ws://{address}/ws?orchestrationProtocol=2");
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|e| ConnectError::Other(e.into()))?;
    let auth = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|e| ConnectError::Other(e.into()))?;
    request.headers_mut().insert("Authorization", auth);
    match tungstenite::connect(request) {
        Ok((mut socket, _)) => {
            if let MaybeTlsStream::Plain(stream) = socket.get_mut() {
                stream
                    .set_read_timeout(Some(READ_POLL))
                    .map_err(|e| ConnectError::Other(e.into()))?;
            }
            Ok(socket)
        }
        Err(tungstenite::Error::Http(response))
            if matches!(response.status().as_u16(), 401 | 403) =>
        {
            Err(ConnectError::Unauthorized)
        }
        Err(err) => Err(ConnectError::Other(
            anyhow::Error::from(err).context(format!("connecting to {url}")),
        )),
    }
}

fn send(socket: &mut Socket, frame: JsonValue) -> Result<()> {
    socket
        .send(Message::Text(frame.to_string().into()))
        .context("writing to the T3 Code socket")
}

fn request(socket: &mut Socket, id: &str, tag: &str, payload: JsonValue) -> Result<()> {
    send(
        socket,
        json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
    )
}

#[derive(Default)]
struct Shared {
    window_title: Option<String>,
    state: T3State,
}

/// Main-thread handle: reads the published state and queues commands.
pub(crate) struct T3Client {
    wake_reader: Option<UnixStream>,
    shared: Arc<Mutex<Shared>>,
    command_tx: mpsc::Sender<T3Command>,
}

impl T3Client {
    pub(crate) fn new() -> T3Client {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (command_tx, command_rx) = mpsc::channel();
        let (wake_reader, wake_writer) = match UnixStream::pair() {
            Ok((reader, writer)) => {
                let _ = reader.set_nonblocking(true);
                (Some(reader), Some(writer))
            }
            Err(err) => {
                eprintln!("t3code: wake socket failed: {err}");
                (None, None)
            }
        };
        if let Some(wake_writer) = wake_writer {
            let thread_shared = Arc::clone(&shared);
            if let Err(err) = thread::Builder::new()
                .name("tiny-dfr-t3code".to_string())
                .spawn(move || worker(thread_shared, command_rx, wake_writer))
            {
                eprintln!("t3code: spawning the worker failed: {err}");
            }
        }
        T3Client {
            wake_reader,
            shared,
            command_tx,
        }
    }

    pub(crate) fn set_window_title(&self, title: &str) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.window_title = Some(title.to_owned());
        }
    }

    pub(crate) fn wake_fd(&self) -> Option<BorrowedFd<'_>> {
        self.wake_reader.as_ref().map(|reader| reader.as_fd())
    }

    /// Drain wake bytes; true when the worker published something.
    pub(crate) fn drain_wake(&mut self) -> bool {
        let Some(reader) = &mut self.wake_reader else {
            return false;
        };
        let mut drained = false;
        let mut buf = [0_u8; 64];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => drained = true,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        drained
    }

    pub(crate) fn state(&self) -> T3State {
        self.shared
            .lock()
            .map(|shared| shared.state.clone())
            .unwrap_or_default()
    }

    pub(crate) fn send(&self, command: T3Command) -> Result<()> {
        self.command_tx
            .send(command)
            .map_err(|_| anyhow!("the T3 Code worker has stopped"))
    }
}

fn publish(shared: &Arc<Mutex<Shared>>, wake: &mut UnixStream, state: T3State) {
    let changed = match shared.lock() {
        Ok(mut shared) if shared.state != state => {
            shared.state = state;
            true
        }
        _ => false,
    };
    if changed {
        let _ = std::io::Write::write(wake, &[1]);
    }
}

fn worker(shared: Arc<Mutex<Shared>>, commands: mpsc::Receiver<T3Command>, mut wake: UnixStream) {
    let mut backoff = RETRY_MIN;
    let mut last_error = String::new();
    loop {
        let started = Instant::now();
        let result = run_session(&shared, &commands, &mut wake);
        publish(&shared, &mut wake, T3State::default());
        if let Err(err) = result {
            // Log state changes only: "not running" would otherwise repeat
            // every few seconds for as long as T3 is closed.
            let message = format!("{err:#}");
            if message != last_error {
                eprintln!("t3code: {message}");
                last_error = message;
            }
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = RETRY_MIN;
        }
        // Commands queued while disconnected would act on stale ids; drop them.
        while commands.try_recv().is_ok() {}
        thread::sleep(backoff);
        backoff = (backoff * 2).min(RETRY_MAX);
    }
}

/// Keep git off the socket thread. A switch schedules an immediate recount,
/// and a completed job is only valid for the checkout it inspected.
#[derive(Default)]
struct GitDiffJob {
    running: Option<thread::JoinHandle<Option<(f64, f64)>>>,
    root: String,
    started: Option<Instant>,
}

impl GitDiffJob {
    fn poll(&mut self, cwd: Option<&str>, counts: &mut Option<(String, f64, f64)>) -> bool {
        let old = counts.clone();
        if counts.as_ref().is_some_and(|(root, _, _)| Some(root.as_str()) != cwd) {
            *counts = None;
        }
        if self.running.as_ref().is_some_and(|h| h.is_finished()) {
            let result = self.running.take().unwrap().join().ok().flatten();
            if Some(self.root.as_str()) == cwd {
                *counts = result.map(|(a, d)| (self.root.clone(), a, d));
            }
        }
        if cwd.is_none() { self.started = None; }
        if let Some(root) = cwd {
            if self.running.is_none() && (self.root != root || self.started.map_or(true, |t| t.elapsed() >= GIT_DIFF_INTERVAL)) {
                self.root = root.to_owned();
                let path = self.root.clone();
                self.started = Some(Instant::now());
                self.running = Some(thread::spawn(move || git_numstat(&path)));
            }
        }
        old != *counts
    }
}

/// Count tracked and untracked changes without modifying the user's index.
fn git_numstat(cwd: &str) -> Option<(f64, f64)> {
    let git = |index: Option<&PathBuf>, args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(cwd).args(args);
        if let Some(index) = index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        cmd.stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let reference = ["refs/remotes/origin/HEAD", "refs/remotes/origin/main",
        "refs/remotes/origin/master", "refs/heads/main", "refs/heads/master", "HEAD"]
        .into_iter().find_map(|name| git(None, &["rev-parse", "--verify", &format!("{name}^{{commit}}")]))?;
    let real_index = git(None, &["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
    let dir = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    let scratch = dir.join(format!("tiny-dfr-t3-{}-{}", std::process::id(),
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).ok()?.as_nanos()));
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(&scratch).ok()?;
    let index = scratch.join("index");
    // Intent-to-add includes untracked files without writing their contents
    // into the repository's object database on every refresh.
    let counted = fs::copy(real_index.trim(), &index).ok()
        .and_then(|_| git(Some(&index), &["add", "-N", "-A"]))
        .and_then(|_| git(Some(&index), &["diff", "--numstat", reference.trim(), "--"]));
    let _ = fs::remove_dir_all(&scratch);
    let mut totals = (0.0, 0.0);
    for line in counted?.lines() {
        let mut cols = line.split('\t');
        // Binary files report "-" for both counts.
        if let (Some(Ok(a)), Some(Ok(d))) = (
            cols.next().map(str::parse::<f64>),
            cols.next().map(str::parse::<f64>),
        ) {
            totals.0 += a;
            totals.1 += d;
        }
    }
    Some(totals)
}

fn open_socket(address: &str) -> Result<Socket> {
    let token = match cached_token() {
        Some(token) => token,
        None => mint_token()?,
    };
    match connect(address, &token) {
        Ok(socket) => Ok(socket),
        // Revoked or expired: mint once and retry.
        Err(ConnectError::Unauthorized) => match connect(address, &mint_token()?) {
            Ok(socket) => Ok(socket),
            Err(ConnectError::Unauthorized) => {
                Err(anyhow!("T3 Code rejected a freshly minted token"))
            }
            Err(ConnectError::Other(err)) => Err(err),
        },
        Err(ConnectError::Other(err)) => Err(err),
    }
}

fn run_session(
    shared: &Arc<Mutex<Shared>>,
    commands: &mpsc::Receiver<T3Command>,
    wake: &mut UnixStream,
) -> Result<()> {
    let address = server_address()?;
    let mut socket = open_socket(&address)?;
    eprintln!("t3code: connected to {address}");

    request(
        &mut socket,
        REQ_SHELL,
        "orchestration.subscribeShell",
        json!({}),
    )?;
    request(&mut socket, REQ_CONFIG, "subscribeServerConfig", json!({}))?;
    // Which terminals each thread has, and whether something runs in them.
    request(&mut socket, REQ_TERMINALS, "subscribeTerminalMetadata", json!({}))?;

    let mut model = T3Model::default();
    let mut next_id: u64 = 4;
    let mut thread_request: Option<String> = None;
    // A second thread subscription, on the thread with the pending approval
    // (when it isn't the focused one), to read what the request asks.
    let mut detail_request: Option<(String, String)> = None;
    let mut pending: HashMap<String, T3Command> = HashMap::new();
    // Script runs, by the request id of their current step.
    let mut script_steps: HashMap<String, ScriptStep> = HashMap::new();
    let mut last_frame = Instant::now();
    let mut last_thread_subscribe = Instant::now() - THREAD_RESUBSCRIBE;
    let mut git_diff = GitDiffJob::default();
    let mut last_invoked = LastInvokedWatch::default();
    let mut desktop = desktop::Reader::default();

    loop {
        // Reconcile on socket timeouts too: changing tabs need not generate
        // any server event.
        let title = shared.lock().ok().and_then(|s| s.window_title.clone());
        let remotes = desktop.poll(&model.environment_id, title.as_deref());
        let title_changed = title != model.window_title || remotes.is_some();
        if let Some(environments) = remotes { model.update_remotes(environments); }
        model.window_title = title;
        // Keep the context-usage subscription on the focused thread. A failed
        // subscription is retried, but not more than every few seconds.
        let focused = model.focused_thread_id().map(str::to_string);
        let moved = focused.as_deref().unwrap_or("") != model.context_thread;
        let retry = thread_request.is_none()
            && focused.is_some()
            && last_thread_subscribe.elapsed() > THREAD_RESUBSCRIBE;
        if moved || retry {
            last_thread_subscribe = Instant::now();
            if let Some(old) = thread_request.take() {
                send(&mut socket, json!({"_tag": "Interrupt", "requestId": old}))?;
            }
            model.follow_thread(focused.as_deref().unwrap_or(""));
            if let Some(thread_id) = focused {
                let id = next_id.to_string();
                next_id += 1;
                request(
                    &mut socket,
                    &id,
                    "orchestration.subscribeThread",
                    json!({"threadId": thread_id}),
                )?;
                thread_request = Some(id);
            }
        }

        let root = model.diff_root().map(str::to_owned);
        if git_diff.poll(root.as_deref(), &mut model.git_diff) || moved || title_changed {
            publish(shared, wake, model.derive(true));
        }
        if model.settle_script_runs(Instant::now()) {
            publish(shared, wake, model.derive(true));
        }
        if let Some(map) = last_invoked.poll() {
            if map != model.last_invoked {
                model.last_invoked = map;
                // T3's saved value has caught up: it is the truth again.
                model.script_hint = None;
                publish(shared, wake, model.derive(true));
            }
        }
        if model.script_hint.as_ref().is_some_and(|h| h.at.elapsed() >= SCRIPT_HINT_TTL) {
            model.script_hint = None;
            publish(shared, wake, model.derive(true));
        }
        while let Ok(command) = commands.try_recv() {
            match &command {
                T3Command::SetInteractionMode { thread_id, .. } | T3Command::RunScript { thread_id, .. }
                    if Some(thread_id.as_str()) != model.focused_thread_id() => continue,
                _ => {}
            }
            let id = next_id.to_string();
            next_id += 1;
            let command_id = format!("tiny-dfr-{}-{id}", std::process::id());
            if let Some(payload) = command.payload(&command_id) {
                request(&mut socket, &id, "orchestration.dispatchCommand", payload)?;
                pending.insert(id, command);
            } else if let T3Command::RunScript { thread_id, script_id } = &command {
                let run_key = (thread_id.clone(), script_id.clone());
                // Still running from an earlier tap: one run at a time.
                if model.script_runs.contains_key(&run_key) {
                    continue;
                }
                let Some((open, line)) = model.script_launch(thread_id, script_id) else {
                    eprintln!("t3code: script {script_id} is no longer in the thread's project");
                    continue;
                };
                let terminal_id = match model.script_target(thread_id) {
                    ScriptTarget::Reuse(terminal_id) => {
                        let write = json!({"threadId": thread_id, "terminalId": terminal_id, "data": line});
                        request(&mut socket, &id, "terminal.write", write)?;
                        script_steps.insert(id, ScriptStep::Typing);
                        terminal_id
                    }
                    ScriptTarget::Fresh => {
                        let terminal_id = script_terminal_id(script_id);
                        let close = json!({
                            "threadId": thread_id,
                            "terminalId": terminal_id,
                            "deleteHistory": true,
                        });
                        request(&mut socket, &id, "terminal.close", close)?;
                        script_steps.insert(id, ScriptStep::Closing { open, line });
                        terminal_id
                    }
                };
                eprintln!("t3code: running script {script_id} in terminal {terminal_id}");
                model.script_runs.insert(
                    run_key,
                    ScriptRun { terminal_id, started: Instant::now(), seen_busy: false },
                );
                publish(shared, wake, model.derive(true));
            }
        }

        let text = match socket.read() {
            Ok(Message::Text(text)) => text,
            Ok(Message::Close(_)) => return Err(anyhow!("T3 Code closed the connection")),
            Ok(_) => continue,
            Err(tungstenite::Error::Io(err))
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                if last_frame.elapsed() > IDLE_LIMIT {
                    return Err(anyhow!("T3 Code stopped responding"));
                }
                continue;
            }
            Err(err) => return Err(anyhow::Error::from(err).context("reading from T3 Code")),
        };
        last_frame = Instant::now();
        let frame: JsonValue = match serde_json::from_str(text.as_str()) {
            Ok(frame) => frame,
            Err(_) => continue,
        };
        let request_id = frame
            .get("requestId")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_string();

        match frame.get("_tag").and_then(JsonValue::as_str) {
            Some("Chunk") => {
                send(&mut socket, json!({"_tag": "Ack", "requestId": request_id}))?;
                let values = frame.get("values").and_then(JsonValue::as_array);
                for value in values.into_iter().flatten() {
                    if request_id == REQ_SHELL {
                        model.apply_shell_item(value);
                    } else if request_id == REQ_CONFIG {
                        model.apply_config_item(value);
                    } else if request_id == REQ_TERMINALS {
                        let before = model.terminals.clone();
                        model.apply_terminal_item(value);
                        let started: Vec<(String, u32)> = model
                            .terminals
                            .iter()
                            .filter(|(key, info)| {
                                info.busy && !before.get(*key).is_some_and(|old| old.busy)
                            })
                            .filter_map(|((thread, _), info)| Some((thread.clone(), info.pid?)))
                            .collect();
                        for (thread, pid) in started {
                            model.detect_script_hint(&thread, pid);
                        }
                    } else if thread_request.as_deref() == Some(request_id.as_str()) {
                        model.apply_thread_item(value);
                    } else if detail_request.as_ref().is_some_and(|(id, _)| *id == request_id) {
                        model.apply_request_details(value);
                    }
                }
            }
            Some("Exit") => {
                let ok = frame.pointer("/exit/_tag").and_then(JsonValue::as_str) == Some("Success");
                if request_id == REQ_SHELL || request_id == REQ_CONFIG {
                    return Err(anyhow!("T3 Code ended a subscription: {frame}"));
                }
                if request_id == REQ_TERMINALS {
                    // Scripts still run without it, each in its own terminal.
                    eprintln!("t3code: no terminal list ({})", frame.pointer("/exit/cause/0/error/message").and_then(JsonValue::as_str).unwrap_or("stream ended"));
                }
                if thread_request.as_deref() == Some(request_id.as_str()) {
                    thread_request = None;
                }
                if detail_request.as_ref().is_some_and(|(id, _)| *id == request_id) {
                    detail_request = None;
                }
                if let Some(step) = script_steps.remove(&request_id) {
                    let failure = || {
                        frame
                            .pointer("/exit/cause/0/error/message")
                            .and_then(JsonValue::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| frame.to_string())
                    };
                    let id = next_id.to_string();
                    match step {
                        // Closing a terminal that doesn't exist yet fails;
                        // either way there is no old run left.
                        ScriptStep::Closing { open, line } => {
                            next_id += 1;
                            let thread_id = open["threadId"].as_str().unwrap_or("").to_string();
                            let terminal_id = open["terminalId"].as_str().unwrap_or("").to_string();
                            request(&mut socket, &id, "terminal.open", open)?;
                            script_steps.insert(id, ScriptStep::Opening { thread_id, terminal_id, line });
                        }
                        ScriptStep::Opening { thread_id, terminal_id, line } if ok => {
                            next_id += 1;
                            let write = json!({"threadId": thread_id, "terminalId": terminal_id, "data": line});
                            request(&mut socket, &id, "terminal.write", write)?;
                            script_steps.insert(id, ScriptStep::Typing);
                        }
                        ScriptStep::Opening { terminal_id, .. } => {
                            eprintln!("t3code: opening {terminal_id} failed: {}", failure());
                        }
                        ScriptStep::Typing if !ok => {
                            eprintln!("t3code: running a script failed: {}", failure());
                        }
                        ScriptStep::Typing => {}
                    }
                }
                if let Some(command) = pending.remove(&request_id) {
                    if !ok {
                        let detail = frame
                            .pointer("/exit/cause/0/error/message")
                            .and_then(JsonValue::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| frame.to_string());
                        eprintln!("t3code: {command:?} failed: {detail}");
                    }
                }
            }
            _ => continue,
        }

        let state = model.derive(true);
        let wanted = (!state.approval_thread_id.is_empty()
            && state.approval_thread_id != model.context_thread)
            .then(|| state.approval_thread_id.clone());
        if wanted.as_deref() != detail_request.as_ref().map(|(_, t)| t.as_str()) {
            if let Some((old, _)) = detail_request.take() {
                send(&mut socket, json!({"_tag": "Interrupt", "requestId": old}))?;
            }
            if let Some(thread_id) = wanted {
                let id = next_id.to_string();
                next_id += 1;
                request(
                    &mut socket,
                    &id,
                    "orchestration.subscribeThread",
                    json!({"threadId": thread_id}),
                )?;
                detail_request = Some((id, thread_id));
            }
        }

        publish(shared, wake, state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell_thread(id: &str, visited: &str, extra: JsonValue) -> JsonValue {
        let mut thread = json!({
            "id": id,
            "title": format!("thread {id}"),
            "status": "idle",
            "activeRunId": null,
            "runtimeMode": "full-access",
            "interactionMode": "default",
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-opus-5-5"},
            "pendingRuntimeRequest": null,
            "lastVisitedAt": visited,
            "deletedAt": null,
        });
        if let (Some(base), Some(extra)) = (thread.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                base.insert(k.clone(), v.clone());
            }
        }
        thread
    }

    fn model_with(threads: Vec<JsonValue>) -> T3Model {
        let mut model = T3Model::default();
        model.apply_shell_item(&json!({"kind": "snapshot", "snapshot": {"threads": threads}}));
        model.apply_config_item(&json!({
            "type": "snapshot",
            "config": {
                "environment": {"environmentId": "env-1"},
                "providers": [{
                    "instanceId": "claudeAgent",
                    "models": [{"slug": "claude-opus-5-5", "name": "Claude Opus 5.5"}],
                    "usageLimits": {"windows": [
                        {"label": "Weekly", "usedPercent": 8, "resetsAt": "2026-12-19T00:00:00.361Z"},
                        {"label": "5-hour", "usedPercent": 13}
                    ]}
                }, {
                    "instanceId": "grok",
                    "supportedRuntimeModes": ["full-access", "approval-required"]
                }]
            }
        }));
        model
    }

    #[test]
    fn focuses_the_most_recently_visited_thread() {
        let model = model_with(vec![
            shell_thread("a", "2026-12-15T08:00:00Z", json!({})),
            shell_thread("b", "2026-12-15T09:00:00Z", json!({})),
            shell_thread(
                "c",
                "2026-12-15T07:00:00Z",
                json!({"opens": {"openedAt": 1897323152857_i64}}),
            ),
        ]);
        // `c` was visited earliest but opened (epoch ms) latest.
        assert_eq!(model.focused_thread_id(), Some("c"));
    }

    #[test]
    fn diff_includes_commits_and_untracked_files_without_staging_them() {
        let path = env::temp_dir().join(format!("tiny-dfr-git-test-{}-{}",
            std::process::id(), SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir(&path).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git").current_dir(&path)
                .args(["-c", "user.name=tiny-dfr", "-c", "user.email=test@example.invalid",
                    "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
                .args(args).output().unwrap();
            assert!(output.status.success(), "{args:?}");
            output.stdout
        };
        git(&["init", "-b", "main"]);
        fs::write(path.join("tracked"), "old\n").unwrap();
        git(&["add", "tracked"]);
        git(&["commit", "-m", "base"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        fs::write(path.join("tracked"), "new\n").unwrap();
        git(&["commit", "-am", "local"]);
        fs::write(path.join("tracked"), "new\nstaged\n").unwrap();
        git(&["add", "tracked"]);
        fs::write(path.join("tracked"), "new\nstaged\nworking\n").unwrap();
        fs::write(path.join("untracked"), "extra\n").unwrap();
        let before = git(&["status", "--porcelain"]);
        let totals = git_numstat(path.to_str().unwrap());
        assert_eq!(git(&["status", "--porcelain"]), before);
        fs::remove_dir_all(path).unwrap();
        assert_eq!(totals, Some((4., 1.)));
    }

    #[test]
    fn connect_threads_never_drive_local_git_scripts_or_approvals() {
        let environment = |id: &str| {
            let mut model = model_with(vec![shell_thread(id, "", json!({
                "projectId":"p", "title":"work", "worktreePath":"/untrusted",
                "pendingRuntimeRequest":{"id":"remote-request", "kind":"command"}
            }))]);
            model.upsert_project(&json!({"id":"p", "title":"repo",
                "scripts":[{"id":"run","name":"Run","command":"echo hi"}]}));
            model
        };
        let mut local = model_with(vec![]);
        local.window_title = Some("repo / work".into());
        local.update_remotes(vec![environment("remote")]);
        let state = local.derive(true);
        assert!(state.remote);
        assert_eq!(state.model, "Claude Opus 5.5");
        assert_eq!(state.limits.len(), 2);
        assert!(state.scripts.is_empty() && state.approval_request_id.is_empty());
        assert!(local.diff_root().is_none() && local.focused_thread_id().is_none());
        local.update_remotes(vec![environment("remote"), environment("other")]);
        assert!(local.derive(true).model.is_empty());
        let mut conflict = environment("local");
        conflict.window_title = local.window_title.clone();
        conflict.update_remotes(vec![environment("remote")]);
        assert!(conflict.derive(true).model.is_empty());
        assert!(conflict.diff_root().is_none());
        conflict.update_remotes(vec![]);
        assert_eq!(conflict.focused_thread_id(), Some("local"));
    }

    #[test]
    fn desktop_title_wins_over_activity_and_unknown_titles_clear_context() {
        let mut model = model_with(vec![
            shell_thread("a", "", json!({"projectId":"p","worktreePath":"/tree"})),
            shell_thread("b", "2026-12-15T09:00:00Z", json!({"projectId":"p"})),
        ]);
        model.upsert_project(&json!({"id":"p","title":"repo","workspaceRoot":"/repo"}));
        model.window_title = Some("repo / thread a".into());
        assert_eq!(model.focused_thread_id(), Some("a"));
        assert_eq!(model.diff_root(), Some("/tree"));
        model.window_title = Some("repo / thread b".into());
        assert_eq!(model.diff_root(), Some("/repo"));
        model.window_title = Some("remote / thread b".into());
        assert!(model.derive(true).model.is_empty());
        model.window_title = Some("repo / thread a".into());
        model.threads.get_mut("b").unwrap()["title"] = json!("thread a");
        assert_eq!(model.focused_thread_id(), None);
    }

    #[test]
    fn derives_controls_and_limits_for_the_focused_thread() {
        let mut model = model_with(vec![shell_thread(
            "a",
            "2026-12-15T08:00:00Z",
            json!({"activeRunId": "run-1", "status": "running"}),
        )]);
        model.follow_thread("a");
        model.apply_thread_item(&json!({
            "kind": "event",
            "event": {"type": "provider-turn.updated", "payload": {
                "tokenUsage": {"usedTokens": 145177, "maxTokens": 1000000}
            }}
        }));
        let state = model.derive(true);
        assert_eq!(state.environment_id, "env-1");
        assert_eq!(state.thread_id, "a");
        assert!(state.thread_running);
        assert_eq!(state.model, "Claude Opus 5.5");
        assert_eq!(
            state.runtime_modes,
            "approval-required,auto-accept-edits,auto,full-access"
        );
        assert_eq!(state.context_used, 145177.0);
        assert_eq!(state.context_max, 1000000.0);
        assert_eq!(state.limits.len(), 2);
        assert_eq!(state.limits[0].label, "Weekly");
        assert_eq!(state.limits[0].used_percent, 8.0);
        assert!(state.limits[0].resets_at_ms > 0.0);
        assert_eq!(state.limits[1].resets_at_ms, 0.0);
    }

    #[test]
    fn filters_runtime_modes_to_what_the_provider_supports() {
        let model = model_with(vec![shell_thread(
            "a",
            "2026-12-15T08:00:00Z",
            json!({"modelSelection": {"instanceId": "grok", "model": "grok-build"}}),
        )]);
        let state = model.derive(true);
        // T3's menu order, not the provider's list order.
        assert_eq!(state.runtime_modes, "approval-required,full-access");
        assert_eq!(state.model, "grok-build");
    }

    #[test]
    fn prefers_the_focused_threads_approval_then_the_oldest() {
        let request = |id: &str, created: &str| json!({"pendingRuntimeRequest": {"id": id, "kind": "command", "createdAt": created}});
        let model = model_with(vec![
            shell_thread(
                "old",
                "2026-12-15T07:00:00Z",
                request("r-old", "2026-12-15T07:00:00Z"),
            ),
            shell_thread(
                "older",
                "2026-12-15T06:00:00Z",
                request("r-older", "2026-12-15T06:00:00Z"),
            ),
            shell_thread("focused", "2026-12-15T09:00:00Z", json!({})),
        ]);
        let state = model.derive(true);
        assert_eq!(state.approval_count, 2);
        assert_eq!(state.approval_request_id, "r-older");
        assert_eq!(state.approval_thread_id, "older");

        let model = model_with(vec![
            shell_thread(
                "older",
                "2026-12-15T06:00:00Z",
                request("r-older", "2026-12-15T06:00:00Z"),
            ),
            shell_thread(
                "focused",
                "2026-12-15T09:00:00Z",
                request("r-focus", "2026-12-15T09:00:00Z"),
            ),
        ]);
        assert_eq!(model.derive(true).approval_request_id, "r-focus");
    }

    #[test]
    fn archived_and_removed_threads_drop_out() {
        let mut model = model_with(vec![
            shell_thread("a", "2026-12-15T08:00:00Z", json!({})),
            shell_thread("b", "2026-12-15T09:00:00Z", json!({})),
        ]);
        model.apply_shell_item(&json!({
            "kind": "thread.updated", "location": "archive",
            "thread": shell_thread("b", "2026-12-15T09:00:00Z", json!({}))
        }));
        assert_eq!(model.focused_thread_id(), Some("a"));
        // An enrichment snapshot with no threads must not wipe the list.
        model.apply_shell_item(&json!({
            "kind": "snapshot", "resolvedRepositoryIdentityRoots": [],
            "snapshot": {"threads": []}
        }));
        assert_eq!(model.focused_thread_id(), Some("a"));
        model.apply_shell_item(&json!({"kind": "thread.removed", "threadId": "a"}));
        assert_eq!(model.focused_thread_id(), None);
        assert_eq!(model.derive(true).thread_id, "");
    }

    #[test]
    fn context_usage_resets_when_following_another_thread() {
        let mut model = model_with(vec![shell_thread("a", "2026-12-15T08:00:00Z", json!({}))]);
        model.follow_thread("a");
        model.apply_thread_item(&json!({
            "kind": "snapshot",
            "projection": {
                "providerThreads": [{"contextUsage": {"usedTokens": 100, "maxTokens": 1000}}],
                "providerTurns": [
                    {"tokenUsage": {"usedTokens": 200, "maxTokens": 1000}},
                    {"tokenUsage": null}
                ]
            }
        }));
        assert_eq!(model.context_used, 200.0);
        model.follow_thread("b");
        assert_eq!(model.context_used, 0.0);
    }

    #[test]
    fn approval_detail_comes_from_the_request_turn_item() {
        let mut model = model_with(vec![shell_thread(
            "t1",
            "2026-01-01T00:00:00Z",
            json!({"pendingRuntimeRequest": {"id": "req-1", "kind": "command", "createdAt": "2026-01-01T00:00:00Z"}}),
        )]);
        model.apply_request_details(&json!({
            "kind": "snapshot",
            "projection": {"turnItems": [
                {"type": "approval_request", "requestId": "req-1", "requestKind": "command",
                 "prompt": "cargo build\n  --release"},
                {"type": "user_input_request", "requestId": "req-2",
                 "questions": [{"id": "q", "header": "Pick", "question": "Which branch?", "options": []}]}
            ]}
        }));
        let state = model.derive(true);
        // Kept verbatim; the bar decides whether it can show it faithfully.
        assert_eq!(state.approval_detail, "cargo build\n  --release");
        assert_eq!(model.approval_details["req-2"], "Which branch?");
    }

    #[test]
    fn project_scripts_follow_t3s_resolution_order() {
        let script = |id: &str| json!({"id": id, "name": id, "command": format!("run {id}"), "icon": "play"});
        let mut model = model_with(vec![shell_thread("t1", "2026-01-01T00:00:00Z", json!({"projectId": "p"}))]);
        model.projects.insert(
            "p".into(),
            json!({"id": "p", "workspaceRoot": "/repo", "scripts": [script("own")]}),
        );
        let names = |m: &T3Model| -> Vec<String> { m.derive(true).scripts.into_iter().map(|s| s.id).collect() };
        // The project's own scripts, with no settings at all.
        assert_eq!(names(&model), ["own"]);
        // Legacy override: a list wins, null falls back to the default list.
        model.settings = json!({"defaultProjectScripts": [script("default")],
                                "projectScriptOverrides": {"p": [script("legacy")]}});
        assert_eq!(names(&model), ["legacy"]);
        model.settings["projectScriptOverrides"]["p"] = JsonValue::Null;
        assert_eq!(names(&model), ["default"]);
        // Folded settings use the default list; a per-project override beats all.
        model.settings["projectSettingsFolded"] = json!(true);
        assert_eq!(names(&model), ["default"]);
        model.settings["projectSettingsOverrides"] = json!({"p": {"defaultProjectScripts": [script("override"), script("two")]}});
        assert_eq!(names(&model), ["override", "two"]);

        // Launch: the project root (no worktree), T3's env, a hidden history line.
        let (open, line) = model.script_launch("t1", "two").unwrap();
        assert_eq!(open["terminalId"], "script-two");
        assert_eq!(open["cwd"], "/repo");
        assert_eq!(open["env"]["T3CODE_PROJECT_ROOT"], "/repo");
        assert!(open["env"].get("T3CODE_WORKTREE_PATH").is_none());
        assert_eq!(line, " run two\r");
        assert!(model.script_launch("t1", "gone").is_none());
        // A worktree thread runs in its worktree.
        let mut thread = model.threads["t1"].clone();
        thread["worktreePath"] = json!("/wt");
        model.threads.insert("t1".into(), thread);
        let (open, _) = model.script_launch("t1", "two").unwrap();
        assert_eq!(open["cwd"], "/wt");
        assert_eq!(open["env"]["T3CODE_WORKTREE_PATH"], "/wt");
    }

    #[test]
    fn scripts_run_in_an_idle_terminal_and_show_until_done() {
        let mut model = T3Model::default();
        let terminal = |id: &str, busy: bool| {
            json!({"type": "upsert", "terminal": {"threadId": "t", "terminalId": id,
                   "status": "running", "hasRunningSubprocess": busy}})
        };
        // No terminals: a fresh one of the script's own.
        assert_eq!(model.script_target("t"), ScriptTarget::Fresh);
        // The user's idle terminal wins over an idle script terminal.
        model.apply_terminal_item(&terminal("script-install", false));
        model.apply_terminal_item(&terminal("term-2", false));
        model.apply_terminal_item(&terminal("term-1", true));
        assert_eq!(model.script_target("t"), ScriptTarget::Reuse("term-2".into()));
        // Another thread's terminals don't count.
        assert_eq!(model.script_target("other"), ScriptTarget::Fresh);

        // A run just typed into term-2 claims it and shows as running, even
        // before T3 reports the terminal busy.
        let start = Instant::now();
        model.script_runs.insert(
            ("t".into(), "install".into()),
            ScriptRun { terminal_id: "term-2".into(), started: start, seen_busy: false },
        );
        assert_eq!(model.script_target("t"), ScriptTarget::Reuse("script-install".into()));
        assert!(!model.settle_script_runs(start + Duration::from_secs(1)));
        // Busy, then idle again: the run is over.
        model.apply_terminal_item(&terminal("term-2", true));
        assert!(!model.settle_script_runs(start + Duration::from_secs(60)));
        model.apply_terminal_item(&terminal("term-2", false));
        assert!(model.settle_script_runs(start + Duration::from_secs(61)));
        assert!(model.script_runs.is_empty());

        // Never reported busy: dropped after the grace period.
        model.script_runs.insert(
            ("t".into(), "install".into()),
            ScriptRun { terminal_id: "term-2".into(), started: start, seen_busy: false },
        );
        assert!(model.settle_script_runs(start + SCRIPT_START_GRACE + Duration::from_secs(1)));

        // A closed terminal is gone from the list.
        model.apply_terminal_item(&json!({"type": "remove", "threadId": "t", "terminalId": "term-2"}));
        model.apply_terminal_item(&json!({"type": "remove", "threadId": "t", "terminalId": "script-install"}));
        assert_eq!(model.script_target("t"), ScriptTarget::Fresh);
    }

    #[test]
    fn primary_script_follows_t3s_header_button() {
        let s = |id: &str, create: bool, settle: bool| {
            json!({"id": id, "name": id, "command": "x", "runOnWorktreeCreate": create, "runOnSettle": settle})
        };
        let scripts = [s("setup", true, false), s("watch", false, true), s("test", false, false), s("dev", false, false)];
        // The last one run from T3 wins.
        assert_eq!(primary_script(&scripts, Some("dev")), Some(3));
        // Else the first that runs neither on worktree creation nor on settle.
        assert_eq!(primary_script(&scripts, None), Some(2));
        assert_eq!(primary_script(&scripts, Some("deleted")), Some(2));
        // Else the first not run on settle, else the first.
        assert_eq!(primary_script(&scripts[..2], None), Some(0));
        assert_eq!(primary_script(&scripts[1..2], None), Some(0));
        assert_eq!(primary_script(&[], None), None);
    }

    #[test]
    fn a_script_seen_running_becomes_primary_before_t3_saves_it() {
        let script = |id: &str, command: &str| json!({"id": id, "name": id, "command": command, "icon": "play"});
        let mut model = model_with(vec![shell_thread("t1", "2026-01-01T00:00:00Z", json!({"projectId": "p"}))]);
        model.projects.insert(
            "p".into(),
            json!({"id": "p", "workspaceRoot": "/repo",
                   "scripts": [script("install", "just install"), script("nap", "sleep   7.25")]}),
        );
        model.last_invoked.insert("p".into(), "install".into());
        let primary = |m: &T3Model| m.derive(true).scripts.into_iter().find(|s| s.primary).map(|s| s.id);
        assert_eq!(primary(&model).as_deref(), Some("install"));

        // "nap" starts below this process (standing in for a T3 shell).
        let mut child = Command::new("sleep").arg("7.25").spawn().unwrap();
        assert!(model.detect_script_hint("t1", std::process::id()));
        assert_eq!(primary(&model).as_deref(), Some("nap"));
        child.kill().unwrap();
        child.wait().unwrap();
        // Another thread's terminal is ignored.
        assert!(!model.detect_script_hint("elsewhere", std::process::id()));
        // A lapsed hint gives way to the saved value.
        model.script_hint.as_mut().unwrap().at = Instant::now() - SCRIPT_HINT_TTL;
        assert_eq!(primary(&model).as_deref(), Some("install"));
    }

    #[test]
    fn the_write_ahead_log_beats_newer_numbered_tables() {
        let dir = env::temp_dir().join(format!("tiny-dfr-leveldb-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let entry = |seq: u64, value: &str| {
            let mut bytes = b"\x2a\x1binvoked-script-by-project".to_vec();
            bytes.extend_from_slice(&((seq << 8) | 1).to_le_bytes());
            bytes.extend_from_slice(value.as_bytes());
            bytes
        };
        fs::write(dir.join("000021.ldb"), entry(700, r#"{"p":"lint"}"#)).unwrap();
        fs::write(dir.join("000023.ldb"), entry(651, r#"{"p":"test"}"#)).unwrap();
        // Tables alone: the higher sequence wins, not the higher file number.
        let files = local_storage_files(&dir);
        assert_eq!(read_last_invoked(&files)["p"], "lint");
        // The log, though numbered lower, holds the newest write.
        let mut log = b"\x01t3code:last-invoked-script-by-project\x01".to_vec();
        log.extend_from_slice(br#"{"p":"install"}"#);
        fs::write(dir.join("000022.log"), log).unwrap();
        let files = local_storage_files(&dir);
        assert_eq!(read_last_invoked(&files)["p"], "install");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reads_the_last_invoked_map_from_leveldb_bytes() {
        let key = "_file://\0\u{1}t3code:last-invoked-script-by-project";
        // A table entry: key, 8-byte sequence/type, value (Latin-1 marker 1).
        let mut latin = key.as_bytes().to_vec();
        latin.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0x17, 1]);
        latin.extend_from_slice(br#"{"p1":"test","p2":"dev"}"#);
        latin.extend_from_slice(b"\x05next-key");
        let map = parse_last_invoked(&latin).unwrap();
        assert_eq!(map.get("p1").map(String::as_str), Some("test"));
        assert_eq!(map.get("p2").map(String::as_str), Some("dev"));
        // The newest record in a file wins.
        let mut log = latin.clone();
        log.extend_from_slice(key.as_bytes());
        log.extend_from_slice(&[0x10, 1]);
        log.extend_from_slice(br#"{"p1":"lint"}"#);
        assert_eq!(parse_last_invoked(&log).unwrap()["p1"], "lint");
        // UTF-16LE values (marker 0).
        let mut wide = key.as_bytes().to_vec();
        wide.extend_from_slice(&[0x20, 0]);
        wide.extend(r#"{"p1":"build"}"#.encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(parse_last_invoked(&wide).unwrap()["p1"], "build");
        // A table entry whose key shares its start with the previous key.
        let mut shared = b"\x2a\x1binvoked-script-by-project".to_vec();
        shared.extend_from_slice(&[1, 0x8b, 2, 0, 0, 0, 0, 0, 1]);
        shared.extend_from_slice(br#"{"p1":"test"}"#);
        assert_eq!(parse_last_invoked(&shared).unwrap()["p1"], "test");
        // Not in this file.
        assert!(parse_last_invoked(b"other data").is_none());
    }

    #[test]
    fn commands_serialize_to_t3_dispatch_payloads() {
        let payload = T3Command::Respond {
            thread_id: "t".into(),
            request_id: "r".into(),
            decision: T3Decision::AcceptForSession,
        }
        .payload("c").unwrap();
        assert_eq!(
            payload,
            json!({"type": "runtime-request.respond", "commandId": "c",
                   "threadId": "t", "requestId": "r", "decision": "acceptForSession"})
        );
        let payload = T3Command::SetInteractionMode {
            thread_id: "t".into(),
            mode: "plan".into(),
        }
        .payload("c").unwrap();
        assert_eq!(payload["type"], "thread.interaction-mode.set");
        assert_eq!(payload["interactionMode"], "plan");
        let run = T3Command::RunScript { thread_id: "t".into(), script_id: "s".into() };
        assert!(run.payload("c").is_none());
    }
}

/// Live check against a running T3 Code: `cargo test t3code_live -- --ignored --nocapture`.
#[cfg(test)]
mod live {
    use super::*;

    #[test]
    #[ignore]
    fn t3code_window_live() {
        let client = T3Client::new();
        for title in env::var("T3_TEST_TITLES").unwrap().lines() {
            client.set_window_title(title);
            let start = Instant::now();
            loop {
                thread::sleep(Duration::from_millis(100));
                let state = client.state();
                if state.connected && !state.thread_title.is_empty()
                    && title.ends_with(&format!(" / {}", state.thread_title))
                    && state.context_used > 0.0 {
                    eprintln!("model={} remote={} context={} limits={} totals=+{} -{}", state.model, state.remote, state.context_used, state.limits.len(), state.diff_added, state.diff_removed);
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(10), "no matching context");
            }
        }
    }

    #[test]
    #[ignore]
    fn t3code_live() {
        let client = T3Client::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut state = client.state();
        while Instant::now() < deadline {
            state = client.state();
            if state.connected && state.context_used > 0.0 && !state.limits.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
        eprintln!("{state:#?}");
        assert!(state.connected, "never connected");
        assert!(!state.thread_id.is_empty(), "no focused thread");
    }
}

#[cfg(test)]
mod probe {
    use super::*;
    /// Runs `echo` twice in a throwaway terminal on the focused thread with
    /// the worker's close -> open -> write sequence, and checks T3's terminal
    /// log for each run's marker: `cargo test -- --ignored t3_probe_rerun --nocapture`.
    #[test]
    #[ignore]
    fn t3_probe_rerun() {
        let mut socket = open_socket(&server_address().unwrap()).unwrap();
        request(&mut socket, REQ_SHELL, "orchestration.subscribeShell", json!({})).unwrap();
        let mut model = T3Model::default();
        let mut next = 10;
        let mut call = |socket: &mut Socket, tag: &str, payload: JsonValue| -> bool {
            next += 1;
            let id = next.to_string();
            request(socket, &id, tag, payload).unwrap();
            let deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < deadline {
                let Ok(Message::Text(text)) = socket.read() else { continue };
                let Ok(frame) = serde_json::from_str::<JsonValue>(&text) else { continue };
                if frame["_tag"] == "Chunk" {
                    let _ = send(socket, json!({"_tag": "Ack", "requestId": frame["requestId"]}));
                }
                if frame["requestId"] == id.as_str() && frame["_tag"] == "Exit" {
                    return frame.pointer("/exit/_tag") == Some(&json!("Success"));
                }
            }
            false
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while model.threads.is_empty() && Instant::now() < deadline {
            let Ok(Message::Text(text)) = socket.read() else { continue };
            let frame: JsonValue = serde_json::from_str(&text).unwrap_or_default();
            if frame["_tag"] == "Chunk" {
                send(&mut socket, json!({"_tag": "Ack", "requestId": frame["requestId"]})).unwrap();
                for v in frame["values"].as_array().into_iter().flatten() { model.apply_shell_item(v); }
            }
        }
        let thread = model.focused_thread_id().unwrap().to_string();
        let project = &model.projects[model.threads[&thread]["projectId"].as_str().unwrap()];
        let cwd = project["workspaceRoot"].as_str().unwrap().to_string();
        let terminal = "tiny-dfr-rerun-probe";
        let b64 = |s: &str| {
            let table = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let bits: Vec<u8> = s.bytes().flat_map(|b| (0..8).rev().map(move |i| (b >> i) & 1)).collect();
            bits.chunks(6)
                .map(|c| table[(0..6).fold(0usize, |v, i| v << 1 | *c.get(i).unwrap_or(&0) as usize)] as char)
                .collect::<String>()
        };
        let log = t3_home().unwrap().join(format!("userdata/logs/terminals/terminal_{}_{}.log", b64(&thread), b64(terminal)));
        for run in 1..=3 {
            let closed = call(&mut socket, "terminal.close", json!({"threadId": thread, "terminalId": terminal, "deleteHistory": true}));
            let opened = call(&mut socket, "terminal.open", json!({"threadId": thread, "terminalId": terminal, "cwd": cwd, "cols": 120, "rows": 30}));
            let wrote = call(&mut socket, "terminal.write", json!({"threadId": thread, "terminalId": terminal, "data": format!(" echo rerun-probe-$((40+{run}))\r")}));
            std::thread::sleep(Duration::from_secs(4));
            let history = fs::read_to_string(&log).unwrap_or_default();
            eprintln!("run {run}: close {closed} open {opened} write {wrote}; log has run {run}: {}, has an earlier run: {}",
                history.contains(&format!("rerun-probe-{}", 40 + run)),
                (1..run).any(|r| history.contains(&format!("rerun-probe-{}", 40 + r))));
        }
        call(&mut socket, "terminal.close", json!({"threadId": thread, "terminalId": terminal, "deleteHistory": true}));
    }

    /// Lists terminals from `subscribeTerminalMetadata` (ids and flags only).
    #[test]
    #[ignore]
    fn t3_probe_terminals() {
        let mut socket = open_socket(&server_address().unwrap()).unwrap();
        request(&mut socket, "9", "subscribeTerminalMetadata", json!({})).unwrap();
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            let Ok(Message::Text(text)) = socket.read() else { continue };
            let frame: JsonValue = serde_json::from_str(&text).unwrap_or_default();
            if frame["requestId"] != "9" { continue }
            if frame["_tag"] == "Exit" { eprintln!("exit {}", frame["exit"]); break }
            send(&mut socket, json!({"_tag": "Ack", "requestId": "9"})).unwrap();
            for v in frame["values"].as_array().into_iter().flatten() {
                eprintln!("event {}", v["type"]);
                let one = v.get("terminal").cloned().into_iter();
                for t in v["terminals"].as_array().cloned().unwrap_or_default().into_iter().chain(one) {
                    eprintln!("  pid set {} thread {}… terminal {} status {} running {} label len {} updated {}", t["pid"].is_u64(),
                        &t["threadId"].as_str().unwrap_or("")[..8.min(t["threadId"].as_str().unwrap_or("").len())], t["terminalId"], t["status"], t["hasRunningSubprocess"],
                        t["label"].as_str().unwrap_or("").len(), t["updatedAt"]);
                }
            }
        }
    }

    /// Feeds the live shell snapshot and server config through `T3Model` and
    /// prints how many scripts each project resolves to (counts only):
    /// `cargo test -- --ignored t3_probe_scripts --nocapture`.
    #[test]
    #[ignore]
    fn t3_probe_scripts() {
        let mut socket = open_socket(&server_address().unwrap()).unwrap();
        request(&mut socket, REQ_SHELL, "orchestration.subscribeShell", json!({})).unwrap();
        request(&mut socket, REQ_CONFIG, "subscribeServerConfig", json!({})).unwrap();
        let mut model = T3Model::default();
        let (mut shell, mut config) = (false, false);
        let deadline = Instant::now() + Duration::from_secs(8);
        while !(shell && config) && Instant::now() < deadline {
            let Ok(Message::Text(text)) = socket.read() else { continue };
            let Ok(frame) = serde_json::from_str::<JsonValue>(&text) else { continue };
            let id = frame["requestId"].as_str().unwrap_or("").to_string();
            if frame["_tag"] != "Chunk" { continue }
            send(&mut socket, json!({"_tag": "Ack", "requestId": id})).unwrap();
            for value in frame["values"].as_array().into_iter().flatten() {
                if id == REQ_SHELL { model.apply_shell_item(value); shell = true; }
                if id == REQ_CONFIG { model.apply_config_item(value); config = true; }
            }
        }
        eprintln!("projects {}, settings keys present: {}", model.projects.len(), model.settings.is_object());
        for project in model.projects.values() {
            eprintln!("project {}…: {} scripts", &project["id"].as_str().unwrap_or("")[..8], model.project_scripts(project).len());
        }
        model.last_invoked = LastInvokedWatch::default().poll().unwrap_or_default();
        eprintln!("last-invoked entries: {}", model.last_invoked.len());
        let state = model.derive(true);
        eprintln!("focused thread scripts: {:?}", state.scripts.iter().map(|s| &s.id).collect::<Vec<_>>());
        eprintln!("primary: {:?}", state.scripts.iter().find(|s| s.primary).map(|s| &s.name));
        if let Some(id) = model.focused_thread_id() {
            for script in &state.scripts {
                let launch = model.script_launch(id, &script.id);
                eprintln!("launch {}: {}", script.id, launch.map(|(o, _)| format!("cwd set: {}, env keys: {:?}", o["cwd"].is_string(), o["env"].as_object().map(|e| e.keys().cloned().collect::<Vec<_>>()))).unwrap_or("none".into()));
            }
        }
    }
}
