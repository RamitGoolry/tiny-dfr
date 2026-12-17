//! T3 Code integration: a background WebSocket client for the T3 Code desktop
//! app's local server (`~/.t3/userdata/server-runtime.json`, usually
//! `127.0.0.1:3773`).
//!
//! The worker thread holds one `/ws` connection with three streams open:
//! `orchestration.subscribeShell` for thread status, modes and pending approvals,
//! `subscribeServerConfig` for provider usage limits and model names, and
//! `orchestration.subscribeThread` on the thread that is most likely on screen,
//! for its context-window usage. It publishes a flat [`T3State`] and wakes the
//! main loop through a socketpair.
//! Commands (stop, approve, change mode) go back as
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
    Stop {
        thread_id: String,
    },
    SetInteractionMode {
        thread_id: String,
        mode: String,
    },
    SetRuntimeMode {
        thread_id: String,
        mode: String,
    },
    Respond {
        thread_id: String,
        request_id: String,
        decision: T3Decision,
    },
}

impl T3Command {
    fn payload(&self, command_id: &str) -> JsonValue {
        match self {
            T3Command::Stop { thread_id } => json!({
                "type": "thread.stop",
                "commandId": command_id,
                "threadId": thread_id,
            }),
            T3Command::SetInteractionMode { thread_id, mode } => json!({
                "type": "thread.interaction-mode.set",
                "commandId": command_id,
                "threadId": thread_id,
                "interactionMode": mode,
            }),
            T3Command::SetRuntimeMode { thread_id, mode } => json!({
                "type": "thread.runtime-mode.set",
                "commandId": command_id,
                "threadId": thread_id,
                "runtimeMode": mode,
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
        }
    }
}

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
    /// Lines added / removed across the thread's checkpoints.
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
    providers: HashMap<String, ProviderInfo>,
    /// Thread the detail subscription follows, with its latest context usage.
    context_thread: String,
    context_used: f64,
    context_max: f64,
    /// The followed thread's checkpoints: id -> (added, removed).
    checkpoints: HashMap<String, (f64, f64)>,
    /// The followed thread's root checkpoint scope: (cwd, first checkpoint ref).
    /// T3's diff panel compares the working tree against this ref.
    baseline: Option<(String, String)>,
    /// Live `git diff` of `baseline` against the working tree: (ref, added, removed).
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
            _ => {}
        }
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
            self.checkpoints.clear();
            self.baseline = None;
        }
    }

    /// The root scope's working directory and its earliest ready checkpoint.
    fn apply_baseline(&mut self, projection: &JsonValue) {
        let str_of = |v: &JsonValue, k: &str| v.get(k).and_then(JsonValue::as_str).map(str::to_string);
        let Some((scope_id, cwd)) = projection
            .get("checkpointScopes")
            .and_then(JsonValue::as_array)
            .into_iter()
            .flatten()
            .filter(|s| s.get("parentScopeId").map_or(true, JsonValue::is_null))
            .find_map(|s| Some((str_of(s, "id")?, str_of(s, "cwd")?)))
        else {
            return;
        };
        let first = projection
            .get("checkpoints")
            .and_then(JsonValue::as_array)
            .into_iter()
            .flatten()
            .filter(|c| str_of(c, "scopeId").as_deref() == Some(scope_id.as_str()))
            .filter(|c| str_of(c, "status").map_or(true, |s| s == "ready"))
            .filter_map(|c| {
                let ordinal = c.get("ordinalWithinScope")?.as_f64()?;
                Some((ordinal, str_of(c, "ref")?))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((_, reference)) = first {
            self.baseline = Some((cwd, reference));
        }
    }

    /// Record one checkpoint's line counts (conversation-only ones change no
    /// files). `filesTotal` covers the whole list when `files` is truncated.
    fn apply_checkpoint(&mut self, checkpoint: &JsonValue) {
        let Some(id) = checkpoint.get("id").and_then(JsonValue::as_str) else {
            return;
        };
        if checkpoint.get("conversationOnly").and_then(JsonValue::as_bool) == Some(true) {
            return;
        }
        let num = |v: &JsonValue, k: &str| v.get(k).and_then(JsonValue::as_f64).unwrap_or(0.0);
        let counts = match checkpoint.get("filesTotal").filter(|t| t.is_object()) {
            Some(total) => (num(total, "additions"), num(total, "deletions")),
            None => checkpoint
                .get("files")
                .and_then(JsonValue::as_array)
                .map(|files| {
                    files.iter().fold((0.0, 0.0), |(a, d), f| {
                        (a + num(f, "additions"), d + num(f, "deletions"))
                    })
                })
                .unwrap_or((0.0, 0.0)),
        };
        self.checkpoints.insert(id.to_string(), counts);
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
                self.checkpoints.clear();
                for checkpoint in projection
                    .get("checkpoints")
                    .and_then(JsonValue::as_array)
                    .into_iter()
                    .flatten()
                {
                    self.apply_checkpoint(checkpoint);
                }
                self.apply_baseline(projection);
            }
            Some("event") => {
                let Some(event) = item.get("event") else {
                    return;
                };
                let payload = event.get("payload");
                if event.get("type").and_then(JsonValue::as_str) == Some("checkpoint.captured") {
                    if let Some(checkpoint) = payload {
                        self.apply_checkpoint(checkpoint);
                    }
                }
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

    /// The thread most likely on screen: the one the T3 UI opened or visited
    /// last. T3 has no "focused thread" API, so this is a heuristic; the bar
    /// shows the thread's title so a mismatch is visible.
    fn focused_thread_id(&self) -> Option<&str> {
        self.threads
            .iter()
            .max_by_key(|(_, thread)| thread_seen_ms(thread))
            .map(|(id, _)| id.as_str())
    }

    fn derive(&self, connected: bool) -> T3State {
        let mut state = T3State {
            connected,
            environment_id: self.environment_id.clone(),
            ..T3State::default()
        };

        if let Some(id) = self.focused_thread_id() {
            let thread = &self.threads[id];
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
            if self.context_thread == id {
                state.context_used = self.context_used;
                state.context_max = self.context_max;
                let live = match (&self.baseline, &self.git_diff) {
                    (Some((_, base)), Some((at, a, r))) if base == at => Some((*a, *r)),
                    _ => None,
                };
                let (added, removed) = live.unwrap_or_else(|| {
                    self.checkpoints
                        .values()
                        .fold((0.0, 0.0), |(a, r), (ca, cr)| (a + ca, r + cr))
                });
                state.diff_added = added;
                state.diff_removed = removed;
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

fn token_path() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("XDG_STATE_HOME") {
        return Some(PathBuf::from(dir).join("tiny-dfr/t3code-token"));
    }
    env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state/tiny-dfr/t3code-token"))
}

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

/// Mint a bearer token with T3's own CLI and cache it (mode 0600). Only the two
/// orchestration scopes the bar needs are requested.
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

/// Counts T3's thread diff off the socket thread: `git diff` from the thread's
/// first checkpoint to the working tree, untracked files included, the same
/// comparison T3's diff panel shows. Checkpoint totals alone miss the turn in
/// progress.
#[derive(Default)]
struct GitDiffJob {
    result: Arc<Mutex<Option<(String, f64, f64)>>>,
    running: Option<thread::JoinHandle<()>>,
    started: Option<Instant>,
}

impl GitDiffJob {
    /// Collects a finished count and starts the next when one is due.
    fn poll(&mut self, baseline: Option<&(String, String)>) -> Option<(String, f64, f64)> {
        if self.running.as_ref().is_some_and(|h| h.is_finished()) {
            self.running = None;
        }
        let done = self.result.lock().ok().and_then(|mut r| r.take());
        let due = self.started.map_or(true, |t| t.elapsed() >= GIT_DIFF_INTERVAL);
        if let (Some((cwd, reference)), None, true) = (baseline, &self.running, due) {
            let (cwd, reference) = (cwd.clone(), reference.clone());
            let result = Arc::clone(&self.result);
            self.started = Some(Instant::now());
            self.running = Some(thread::spawn(move || {
                if let Some((added, removed)) = git_numstat(&cwd, &reference) {
                    if let Ok(mut slot) = result.lock() {
                        *slot = Some((reference, added, removed));
                    }
                }
            }));
        }
        done
    }
}

/// Lines added/removed between `reference` and the working tree of `cwd`,
/// staging into a scratch copy of the index so the user's index is untouched.
fn git_numstat(cwd: &str, reference: &str) -> Option<(f64, f64)> {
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
    let real_index = git(None, &["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
    let dir = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    let index = dir.join(format!("tiny-dfr-t3-index-{}", std::process::id()));
    // Copying keeps the stat cache, so `add -A` only rehashes changed files.
    let _ = fs::copy(real_index.trim(), &index);
    let counted = git(Some(&index), &["add", "-A"])
        .and_then(|_| git(Some(&index), &["diff", "--cached", "--numstat", reference]));
    let _ = fs::remove_file(&index);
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

    let mut model = T3Model::default();
    let mut next_id: u64 = 3;
    let mut thread_request: Option<String> = None;
    // A second thread subscription, on the thread with the pending approval
    // (when it isn't the focused one), to read what the request asks.
    let mut detail_request: Option<(String, String)> = None;
    let mut pending: HashMap<String, T3Command> = HashMap::new();
    let mut last_frame = Instant::now();
    let mut last_thread_subscribe = Instant::now() - THREAD_RESUBSCRIBE;
    let mut git_diff = GitDiffJob::default();

    loop {
        if let Some(result) = git_diff.poll(model.baseline.as_ref()) {
            if model.git_diff.as_ref() != Some(&result) {
                model.git_diff = Some(result);
                publish(shared, wake, model.derive(true));
            }
        }
        while let Ok(command) = commands.try_recv() {
            let id = next_id.to_string();
            next_id += 1;
            let command_id = format!("tiny-dfr-{}-{id}", std::process::id());
            request(
                &mut socket,
                &id,
                "orchestration.dispatchCommand",
                command.payload(&command_id),
            )?;
            pending.insert(id, command);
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
                if thread_request.as_deref() == Some(request_id.as_str()) {
                    thread_request = None;
                }
                if detail_request.as_ref().is_some_and(|(id, _)| *id == request_id) {
                    detail_request = None;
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

        // Keep the context-usage subscription on the focused thread. A failed
        // subscription is retried, but not more than every few seconds.
        let focused = model.focused_thread_id().map(str::to_string);
        let moved = focused.as_deref() != Some(model.context_thread.as_str());
        let retry = thread_request.is_none()
            && focused.is_some()
            && last_thread_subscribe.elapsed() > THREAD_RESUBSCRIBE;
        if moved || retry {
            last_thread_subscribe = Instant::now();
            if let Some(old) = thread_request.take() {
                send(&mut socket, json!({"_tag": "Interrupt", "requestId": old}))?;
            }
            if let Some(thread_id) = focused {
                let id = next_id.to_string();
                next_id += 1;
                request(
                    &mut socket,
                    &id,
                    "orchestration.subscribeThread",
                    json!({"threadId": thread_id}),
                )?;
                model.follow_thread(&thread_id);
                thread_request = Some(id);
            }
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
    fn baseline_is_the_root_scopes_first_checkpoint() {
        let mut model = T3Model::default();
        model.apply_thread_item(&json!({
            "kind": "snapshot",
            "projection": {
                "checkpointScopes": [
                    {"id": "child", "parentScopeId": "root", "cwd": "/other"},
                    {"id": "root", "parentScopeId": null, "cwd": "/repo"},
                ],
                "checkpoints": [
                    {"id": "c1", "scopeId": "root", "ordinalWithinScope": 1, "ref": "r1", "status": "ready"},
                    {"id": "c0", "scopeId": "root", "ordinalWithinScope": 0, "ref": "r0", "status": "ready"},
                    {"id": "x0", "scopeId": "child", "ordinalWithinScope": 0, "ref": "x0", "status": "ready"},
                ],
            },
        }));
        assert_eq!(model.baseline, Some(("/repo".into(), "r0".into())));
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
    fn commands_serialize_to_t3_dispatch_payloads() {
        let payload = T3Command::Respond {
            thread_id: "t".into(),
            request_id: "r".into(),
            decision: T3Decision::AcceptForSession,
        }
        .payload("c");
        assert_eq!(
            payload,
            json!({"type": "runtime-request.respond", "commandId": "c",
                   "threadId": "t", "requestId": "r", "decision": "acceptForSession"})
        );
        let payload = T3Command::SetRuntimeMode {
            thread_id: "t".into(),
            mode: "auto".into(),
        }
        .payload("c");
        assert_eq!(payload["type"], "thread.runtime-mode.set");
        assert_eq!(payload["runtimeMode"], "auto");
    }
}

/// Live check against a running T3 Code: `cargo test t3code_live -- --ignored --nocapture`.
#[cfg(test)]
mod live {
    use super::*;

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
