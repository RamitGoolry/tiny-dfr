//! Slack: what the bar knows about it, without any Slack API or token.
//!
//! - Notifications: a session-bus monitor watches `Notify` calls to the
//!   desktop notification server and keeps the ones Slack sends.
//! - Where you are: the Slack window title ("general (Channel) - Sabi -
//!   1 new item - Slack") names the open conversation.
//! - Frecency: every conversation opened is recorded with its visit times
//!   (`$XDG_STATE_HOME/tiny-dfr/slack-frecency.json`) and ranked by how
//!   often and how recently it was used.
//! - Unread and mention counts: Slack's own `root-state.json`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};

/// Notifications older than this are dropped from the bar.
const NOTIFICATION_TTL_S: u64 = 12 * 3600;
/// Most notifications kept.
const MAX_NOTIFICATIONS: usize = 20;
/// Visits kept per conversation (older ones stop counting).
const MAX_VISITS: usize = 24;
/// Conversations offered on the bar.
pub(crate) const RANKED_SLOTS: usize = 4;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SlackNotification {
    /// Who wrote it, when the notification says.
    pub(crate) who: String,
    /// The conversation to jump to ("general", "Alice Smith").
    pub(crate) conversation: String,
    pub(crate) is_channel: bool,
    pub(crate) text: String,
    pub(crate) at: u64,
}

/// The open conversation, from the Slack window title.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SlackTitle {
    pub(crate) conversation: String,
    /// "Channel", "DM", "Group DM", … (whatever Slack puts in parentheses).
    pub(crate) kind: String,
    pub(crate) workspace: String,
    pub(crate) new_items: u64,
}

/// "general (Channel) - Sabi - 1 new item - Slack". Views that aren't a
/// conversation ("Threads - Sabi - Slack") carry no "(kind)" and give None.
pub(crate) fn parse_title(title: &str) -> Option<SlackTitle> {
    let title = title.trim().trim_start_matches(['!', '*', ' ']);
    let parts: Vec<&str> = title.split(" - ").collect();
    if parts.len() < 3 || parts.last().map(|s| s.trim()) != Some("Slack") {
        return None;
    }
    let head = parts[0].trim();
    let open = head.rfind(" (")?;
    let kind = head[open + 2..].strip_suffix(')')?.to_string();
    let conversation = head[..open].trim().to_string();
    if conversation.is_empty() {
        return None;
    }
    let new_items = parts[2..parts.len() - 1]
        .iter()
        .find_map(|p| {
            let p = p.trim();
            p.strip_suffix(" new items")
                .or_else(|| p.strip_suffix(" new item"))
                .and_then(|n| n.trim().parse().ok())
        })
        .unwrap_or(0);
    Some(SlackTitle { conversation, kind, workspace: parts[1].trim().to_string(), new_items })
}

/// Where a Slack notification's conversation is, from its title and body.
/// Channel messages name "#channel" somewhere in the title; otherwise the
/// title is the person (a DM).
pub(crate) fn parse_notification(summary: &str, body: &str, at: u64) -> SlackNotification {
    let summary = strip_markup(summary);
    let body = strip_markup(body);
    let channel = summary
        .split(|c: char| c.is_whitespace() || c == '(' || c == ')')
        .find_map(|w| w.strip_prefix('#'))
        .map(|c| c.trim_end_matches([',', ':', '.']).to_string())
        .filter(|c| !c.is_empty());
    let summary_person = summary
        .trim_start_matches("New message from ")
        .split(" in #")
        .next()
        .unwrap_or("")
        .split(" (")
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    match channel {
        Some(channel) => {
            // "#general" titles put the author in the body: "Alice: hi".
            let (who, text) = match body.split_once(": ") {
                Some((who, text)) if !who.contains(' ') || who.split(' ').count() <= 3 => {
                    (who.to_string(), text.to_string())
                }
                _ => (
                    if summary_person.starts_with('#') { String::new() } else { summary_person },
                    body.clone(),
                ),
            };
            SlackNotification { who, conversation: channel, is_channel: true, text, at }
        }
        None => SlackNotification {
            who: summary_person.clone(),
            conversation: summary_person,
            is_channel: false,
            text: body,
            at,
        },
    }
}

fn strip_markup(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct FrecencyFile {
    conversations: HashMap<String, Visited>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Visited {
    kind: String,
    /// Workspace display name ("Sabi"); conversations are per workspace.
    #[serde(default)]
    workspace: String,
    /// The conversation's name (the map key also includes the workspace).
    #[serde(default)]
    name: String,
    visits: Vec<u64>,
}

/// A ranked conversation: (name, is_channel, workspace).
pub(crate) type Ranked = (String, bool, String);

/// Weight of one visit by its age (Firefox-style buckets).
fn visit_weight(age_s: u64) -> f64 {
    match age_s {
        a if a < 4 * 3600 => 100.0,
        a if a < 24 * 3600 => 70.0,
        a if a < 3 * 86_400 => 50.0,
        a if a < 7 * 86_400 => 30.0,
        a if a < 30 * 86_400 => 10.0,
        _ => 0.0,
    }
}

#[derive(Debug, Default)]
pub(crate) struct Frecency {
    file: FrecencyFile,
    path: Option<PathBuf>,
}

impl Frecency {
    pub(crate) fn load() -> Frecency {
        let path = state_dir().map(|d| d.join("slack-frecency.json"));
        let file = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Frecency { file, path }
    }

    pub(crate) fn visit(&mut self, conversation: &str, kind: &str, workspace: &str, now: u64) {
        let key = format!("{workspace}\u{1f}{conversation}");
        let entry = self.file.conversations.entry(key).or_default();
        entry.kind = kind.to_string();
        entry.workspace = workspace.to_string();
        entry.name = conversation.to_string();
        entry.visits.push(now);
        let excess = entry.visits.len().saturating_sub(MAX_VISITS);
        entry.visits.drain(..excess);
        self.save();
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string(&self.file) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }

    /// Conversations by frecency, best first, without `exclude` (the open
    /// one, as (workspace, name)).
    pub(crate) fn ranked(&self, now: u64, exclude: Option<(&str, &str)>) -> Vec<Ranked> {
        let mut scored: Vec<(f64, u64, &String, &Visited)> = self
            .file
            .conversations
            .values()
            // Entries from before workspaces were recorded can't be opened.
            .filter(|v| !v.name.is_empty())
            .filter(|v| Some((v.workspace.as_str(), v.name.as_str())) != exclude)
            .map(|v| (&v.name, v))
            .map(|(name, v)| {
                let score: f64 = v.visits.iter().map(|t| visit_weight(now.saturating_sub(*t))).sum();
                (score, v.visits.last().copied().unwrap_or(0), name, v)
            })
            .filter(|(score, ..)| *score > 0.0)
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(b.2)));
        scored
            .into_iter()
            .map(|(_, _, name, v)| (name.clone(), is_channel_kind(&v.kind), v.workspace.clone()))
            .collect()
    }
}

fn is_channel_kind(kind: &str) -> bool {
    kind.to_ascii_lowercase().contains("channel")
}

fn state_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME") {
        return Some(PathBuf::from(dir).join("tiny-dfr"));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state/tiny-dfr"))
}

fn now_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Watches the session bus for Slack's notifications on its own thread.
fn spawn_watcher(sink: Arc<Mutex<Vec<SlackNotification>>>, changed: Arc<AtomicBool>) {
    let spawned = std::thread::Builder::new().name("slack-notify".into()).spawn(move || {
        // The bus can go away (session restart): keep coming back.
        let mut backoff = Duration::from_secs(2);
        loop {
            if let Err(err) = watch(&sink, &changed) {
                eprintln!("slack: notification watcher stopped: {err:#}");
            }
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
    });
    if let Err(err) = spawned {
        eprintln!("slack: could not start the notification watcher: {err}");
    }
}

fn watch(sink: &Mutex<Vec<SlackNotification>>, changed: &AtomicBool) -> anyhow::Result<()> {
    use zbus::blocking::{Connection, MessageIterator, Proxy};
    use zbus::zvariant::OwnedValue;
    let conn = Connection::session()?;
    // A second connection to ask who sent a notification (a monitoring
    // connection can't make calls).
    let lookup = Connection::session()?;
    let dbus = zbus::blocking::fdo::DBusProxy::new(&lookup)?;
    let mut from_slack: HashMap<String, bool> = HashMap::new();
    let monitoring = Proxy::new(
        &conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus.Monitoring",
    )?;
    let rule = "type='method_call',interface='org.freedesktop.Notifications',member='Notify'";
    monitoring.call_method("BecomeMonitor", &(vec![rule], 0u32))?;
    for message in MessageIterator::from(&conn) {
        let Ok(message) = message else { continue };
        let header = message.header();
        if header.member().map(|m| m.as_str()) != Some("Notify") {
            continue;
        }
        type Notify = (String, u32, String, String, String, Vec<String>, HashMap<String, OwnedValue>, i32);
        let Ok((app, _, _, summary, body, _, hints, _)) = message.body().deserialize::<Notify>() else {
            continue;
        };
        let entry = hints
            .get("desktop-entry")
            .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
            .unwrap_or_default();
        if !app.to_ascii_lowercase().contains("slack") && !entry.to_ascii_lowercase().contains("slack") {
            continue;
        }
        // Only the real Slack app: any program could call itself "Slack".
        let Some(sender) = header.sender().map(|s| s.to_string()) else { continue };
        let genuine = *from_slack.entry(sender.clone()).or_insert_with(|| {
            let bus_name = zbus::names::BusName::try_from(sender.as_str()).ok();
            bus_name
                .and_then(|n| dbus.get_connection_unix_process_id(n).ok())
                .is_some_and(is_slack_process)
        });
        if !genuine {
            continue;
        }
        let notification = parse_notification(&summary, &body, now_s());
        if notification.conversation.is_empty() {
            continue;
        }
        if let Ok(mut list) = sink.lock() {
            list.insert(0, notification);
            list.truncate(MAX_NOTIFICATIONS);
        }
        changed.store(true, Ordering::Relaxed);
    }
    Ok(())
}

/// Whether `pid` is the Slack desktop app (its executable lives in Slack's
/// install directory).
fn is_slack_process(pid: u32) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .map(|exe| {
            let exe = exe.to_string_lossy().to_ascii_lowercase();
            exe.ends_with("/slack") || exe.contains("/slack/")
        })
        .unwrap_or(false)
}

/// Unread and mention counts for the workspace `team` (all workspaces when
/// unknown), from Slack's own state.
fn read_unreads(team: Option<&str>) -> Option<(u64, u64)> {
    let path = PathBuf::from(std::env::var_os("HOME")?).join(".config/Slack/storage/root-state.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let state: JsonValue = serde_json::from_str(&raw).ok()?;
    let teams = state.pointer("/webapp/teams")?.as_object()?;
    Some(teams.iter().filter(|(id, _)| team.is_none_or(|t| t == id.as_str())).map(|(_, v)| v).fold((0, 0), |(u, m), team| {
        (
            u + team.pointer("/unreads/unreads").and_then(JsonValue::as_u64).unwrap_or(0),
            m + team.pointer("/unreads/unreadHighlights").and_then(JsonValue::as_u64).unwrap_or(0),
        )
    }))
}

pub(crate) struct Slack {
    notifications: Arc<Mutex<Vec<SlackNotification>>>,
    changed: Arc<AtomicBool>,
    watching: bool,
    frecency: Frecency,
    current: Option<SlackTitle>,
    last_title: String,
    unreads: (u64, u64),
    unreads_checked: Option<Instant>,
}

impl Slack {
    pub(crate) fn new() -> Slack {
        Slack {
            notifications: Arc::new(Mutex::new(Vec::new())),
            changed: Arc::new(AtomicBool::new(true)),
            watching: false,
            frecency: Frecency::load(),
            current: None,
            last_title: String::new(),
            unreads: (0, 0),
            unreads_checked: None,
        }
    }

    /// Bring the state up to date; Some(feed JSON) when it changed.
    /// `focused_title` is the Slack window's title while Slack is focused.
    pub(crate) fn refresh(&mut self, slack_running: bool, focused_title: Option<&str>) -> Option<String> {
        if slack_running && !self.watching {
            self.watching = true;
            spawn_watcher(self.notifications.clone(), self.changed.clone());
        }
        let mut dirty = self.changed.swap(false, Ordering::Relaxed);
        if let Some(title) = focused_title.filter(|t| *t != self.last_title) {
            self.last_title = title.to_string();
            let parsed = parse_title(title);
            if let Some(t) = &parsed {
                let moved = self.current.as_ref().map(|c| &c.conversation) != Some(&t.conversation);
                if moved {
                    self.frecency.visit(&t.conversation, &t.kind, &t.workspace, now_s());
                }
                // Reading a conversation clears its notifications.
                if let Ok(mut list) = self.notifications.lock() {
                    list.retain(|n| !n.conversation.eq_ignore_ascii_case(&t.conversation));
                }
            }
            if parsed.is_some() || self.current.is_some() {
                self.current = parsed;
            }
            dirty = true;
        }
        if self.unreads_checked.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
            self.unreads_checked = Some(Instant::now());
            let team = self
                .current
                .as_ref()
                .and_then(|c| crate::slack_directory::workspace_teams().get(&c.workspace).cloned());
            // A failed read keeps the last counts rather than showing zero.
            if let Some(unreads) = read_unreads(team.as_deref()).filter(|u| *u != self.unreads) {
                self.unreads = unreads;
                dirty = true;
            }
            // Notifications age out on their own, not only on other changes.
            let now = now_s();
            if let Ok(mut list) = self.notifications.lock() {
                let before = list.len();
                list.retain(|n| now.saturating_sub(n.at) < NOTIFICATION_TTL_S);
                dirty |= list.len() != before;
            }
        }
        dirty.then(|| self.feed())
    }

    fn feed(&self) -> String {
        let now = now_s();
        let notifications: Vec<SlackNotification> = self
            .notifications
            .lock()
            .map(|list| list.iter().filter(|n| now.saturating_sub(n.at) < NOTIFICATION_TTL_S).cloned().collect())
            .unwrap_or_default();
        let current = self.current.as_ref().map(|c| c.conversation.as_str());
        let workspace = self.current.as_ref().map(|c| c.workspace.as_str()).unwrap_or("");
        let ranked: Vec<JsonValue> = self
            .frecency
            .ranked(now, self.current.as_ref().map(|c| (c.workspace.as_str(), c.conversation.as_str())))
            .into_iter()
            .take(RANKED_SLOTS)
            .map(|(name, channel, ws)| {
                let pending = notifications.iter().any(|n| n.conversation.eq_ignore_ascii_case(&name));
                json!({"name": name, "channel": channel, "workspace": ws, "pending": pending})
            })
            .collect();
        json!({
            "notifications": notifications.iter().map(|n| json!({
                "who": n.who, "conversation": n.conversation, "channel": n.is_channel, "text": n.text,
            })).collect::<Vec<_>>(),
            "ranked": ranked,
            "current": current,
            "workspace": workspace,
            "unreads": self.unreads.0,
            "mentions": self.unreads.1,
        })
        .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_slack_titles() {
        let t = parse_title("general (Channel) - Sabi - 1 new item - Slack").unwrap();
        assert_eq!((t.conversation.as_str(), t.kind.as_str(), t.workspace.as_str(), t.new_items), ("general", "Channel", "Sabi", 1));
        let t = parse_title("Alice Smith (DM) - Sabi - Slack").unwrap();
        assert_eq!((t.conversation.as_str(), t.new_items), ("Alice Smith", 0));
        let t = parse_title("* eng-infra (Channel) - Sabi - 12 new items - Slack").unwrap();
        assert_eq!((t.conversation.as_str(), t.new_items), ("eng-infra", 12));
        assert!(parse_title("Threads - Sabi - Slack").is_none());
        assert!(parse_title("Activity - Sabi - 3 new items - Slack").is_none());
        assert!(parse_title("general (Channel) - Chromium").is_none());
    }

    #[test]
    fn parses_notifications() {
        let n = parse_notification("#general", "Alice: lunch?", 1);
        assert_eq!((n.conversation.as_str(), n.is_channel, n.who.as_str(), n.text.as_str()), ("general", true, "Alice", "lunch?"));
        let n = parse_notification("Alice Smith in #eng-infra", "deploy is green", 1);
        assert_eq!((n.conversation.as_str(), n.who.as_str(), n.text.as_str()), ("eng-infra", "Alice Smith", "deploy is green"));
        let n = parse_notification("Bob Jones", "<b>see</b> this &amp; that", 1);
        assert_eq!((n.conversation.as_str(), n.is_channel, n.text.as_str()), ("Bob Jones", false, "see this & that"));
        let n = parse_notification("New message from Carol", "hey", 1);
        assert_eq!(n.conversation, "Carol");
    }

    #[test]
    fn ranks_by_frecency() {
        let mut f = Frecency::default();
        let now = 1_000_000_000;
        let v = |name: &str, kind: &str, ws: &str, visits: Vec<u64>| Visited {
            kind: kind.into(), workspace: ws.into(), name: name.into(), visits,
        };
        f.file.conversations.insert("a".into(), v("general", "Channel", "Sabi", vec![now - 10, now - 20, now - 30]));
        // Once, but just now.
        f.file.conversations.insert("b".into(), v("Alice", "DM", "Sabi", vec![now - 5]));
        // Often, but a month and more ago: no longer counts.
        f.file.conversations.insert("c".into(), v("old", "Channel", "Sabi", vec![now - 40 * 86_400; 10]));
        // The same name in another workspace is its own conversation.
        f.file.conversations.insert("d".into(), v("general", "Channel", "Other", vec![now - 7]));
        let ranked = f.ranked(now, None);
        assert_eq!(
            ranked,
            vec![
                ("general".into(), true, "Sabi".into()),
                ("Alice".into(), false, "Sabi".into()),
                ("general".into(), true, "Other".into()),
            ]
        );
        assert_eq!(f.ranked(now, Some(("Sabi", "general"))).len(), 2);
    }
}
