//! Conversation IDs from Slack's own local cache, so the bar can open a
//! conversation with a `slack://` link instead of typing into Slack.
//!
//! Slack (Chromium) keeps its model in IndexedDB; larger values live as blob
//! files holding a Snappy-compressed V8 serialization. Channel, DM and user
//! records carry `id` followed by their fields (`name`, `real_name`,
//! `display_name`, `user`, `context_team_id`). Only IDs, names and team IDs
//! are kept; nothing else is read out of the records.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// One known conversation or person.
#[derive(Clone, Debug, Default, PartialEq)]
struct Entry {
    id: String,
    team: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct Directory {
    /// Channel name -> channel(s) with that name (one per workspace).
    channels: HashMap<String, Vec<Entry>>,
    /// Lowercased real or display name -> user(s).
    people: HashMap<String, Vec<Entry>>,
}

/// Where tapping a conversation should go.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Target {
    Channel { team: String, id: String },
    User { team: String, id: String },
}

impl Target {
    pub(crate) fn url(&self) -> String {
        match self {
            Target::Channel { team, id } => format!("slack://channel?team={team}&id={id}"),
            Target::User { team, id } => format!("slack://user?team={team}&id={id}"),
        }
    }
}

fn slack_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/Slack"))
}

/// Workspace display name -> team ID, from Slack's root-state.json.
pub(crate) fn workspace_teams() -> HashMap<String, String> {
    let Some(path) = slack_dir().map(|d| d.join("storage/root-state.json")) else {
        return HashMap::new();
    };
    let Some(state) = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
    else {
        return HashMap::new();
    };
    state
        .get("workspaces")
        .and_then(|w| w.as_object())
        .map(|w| {
            w.values()
                .filter_map(|ws| {
                    Some((ws.get("name")?.as_str()?.to_string(), ws.get("id")?.as_str()?.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

impl Directory {
    pub(crate) fn load() -> Directory {
        let mut dir = Directory::default();
        if let Some(root) =
            slack_dir().map(|d| d.join("IndexedDB/https_app.slack.com_0.indexeddb.blob"))
        {
            dir.scan(&root);
        }
        dir
    }

    fn scan(&mut self, path: &Path) {
        let Ok(entries) = std::fs::read_dir(path) else { return };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                self.scan(&p);
            } else if let Ok(data) = std::fs::read(&p) {
                // Chromium's IndexedDB value wrapper: version tag, then the
                // "compressed with Snappy" marker.
                if let Some(raw) = data.strip_prefix(&[0xff, 0x11, 0x02]).and_then(snappy) {
                    self.index(&raw);
                }
            }
        }
    }

    fn index(&mut self, raw: &[u8]) {
        let mut at = 0;
        while let Some(found) = find(&raw[at..], b"\x22\x02id") {
            let start = at + found + 4;
            at = start;
            let Some((id, after)) = read_string(raw, start) else { continue };
            if id.len() < 9 || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
                continue;
            }
            // The record's fields follow its id; stop at the next record.
            let end = find(&raw[after..], b"\x22\x02id").map_or(raw.len(), |n| after + n).min(after + 4096);
            let fields = &raw[after..end];
            let team = field(fields, "context_team_id").or_else(|| field(fields, "team_id"));
            let entry = Entry { id: id.clone(), team };
            match id.as_bytes()[0] {
                b'C' | b'G' => {
                    if let Some(name) = field(fields, "name") {
                        push(&mut self.channels, name, entry);
                    }
                }
                b'U' | b'W' => {
                    for key in ["real_name", "display_name"] {
                        if let Some(name) = field(fields, key).filter(|n| !n.is_empty()) {
                            push(&mut self.people, name.to_lowercase(), entry.clone());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Resolve a conversation as the Slack window title names it, within
    /// the workspace `team` when known. None when unknown or ambiguous.
    pub(crate) fn resolve(&self, name: &str, channel: bool, team: Option<&str>) -> Option<Target> {
        let pick = |list: Option<&Vec<Entry>>| -> Option<(String, String)> {
            let list = list?;
            let mut matches: Vec<&Entry> = list
                .iter()
                .filter(|e| match (team, &e.team) {
                    (Some(t), Some(et)) => t == et,
                    _ => true,
                })
                .collect();
            matches.dedup_by(|a, b| a.id == b.id);
            match matches.as_slice() {
                [one] => Some((one.team.clone().or(team.map(str::to_string))?, one.id.clone())),
                _ => None,
            }
        };
        if channel {
            pick(self.channels.get(name)).map(|(team, id)| Target::Channel { team, id })
        } else {
            pick(self.people.get(&name.to_lowercase())).map(|(team, id)| Target::User { team, id })
        }
    }
}

fn push(map: &mut HashMap<String, Vec<Entry>>, key: String, entry: Entry) {
    let list = map.entry(key).or_default();
    if !list.contains(&entry) {
        list.push(entry);
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The string value right after the key `key` in a record's bytes.
fn field(fields: &[u8], key: &str) -> Option<String> {
    let mut pat = vec![0x22, key.len() as u8];
    pat.extend_from_slice(key.as_bytes());
    let at = find(fields, &pat)? + pat.len();
    read_string(fields, at).map(|(s, _)| s)
}

fn read_varint(buf: &[u8], mut at: usize) -> Option<(usize, usize)> {
    let mut value = 0usize;
    let mut shift = 0;
    loop {
        let b = *buf.get(at)?;
        at += 1;
        value |= ((b & 0x7f) as usize) << shift;
        if b < 0x80 {
            return Some((value, at));
        }
        shift += 7;
        if shift > 35 {
            return None;
        }
    }
}

/// A V8-serialized string at `at`: one-byte (Latin-1), two-byte (UTF-16LE)
/// or UTF-8. Returns the string and the offset after it.
fn read_string(buf: &[u8], at: usize) -> Option<(String, usize)> {
    let tag = *buf.get(at)?;
    let (len, start) = read_varint(buf, at + 1)?;
    let bytes = buf.get(start..start + len)?;
    let s = match tag {
        0x22 => bytes.iter().map(|&b| b as char).collect(),
        0x53 => String::from_utf8(bytes.to_vec()).ok()?,
        0x63 => {
            let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            String::from_utf16(&units).ok()?
        }
        _ => return None,
    };
    Some((s, start + len))
}

/// Decode one raw Snappy block.
fn snappy(buf: &[u8]) -> Option<Vec<u8>> {
    let (len, mut i) = read_varint(buf, 0)?;
    if len > 64 << 20 {
        return None;
    }
    let mut out = Vec::with_capacity(len);
    while i < buf.len() {
        let tag = buf[i];
        i += 1;
        match tag & 3 {
            0 => {
                let mut n = (tag >> 2) as usize;
                if n >= 60 {
                    let k = n - 59;
                    let bytes = buf.get(i..i + k)?;
                    n = bytes.iter().rev().fold(0usize, |acc, &b| (acc << 8) | b as usize);
                    i += k;
                }
                n += 1;
                out.extend_from_slice(buf.get(i..i + n)?);
                i += n;
            }
            kind => {
                let (n, off) = match kind {
                    1 => {
                        let n = (((tag >> 2) & 7) + 4) as usize;
                        let off = (((tag >> 5) as usize) << 8) | *buf.get(i)? as usize;
                        i += 1;
                        (n, off)
                    }
                    2 => {
                        let off = u16::from_le_bytes([*buf.get(i)?, *buf.get(i + 1)?]) as usize;
                        i += 2;
                        (((tag >> 2) + 1) as usize, off)
                    }
                    _ => {
                        let b = buf.get(i..i + 4)?;
                        i += 4;
                        (((tag >> 2) + 1) as usize, u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
                    }
                };
                if off == 0 || off > out.len() {
                    return None;
                }
                for _ in 0..n {
                    out.push(out[out.len() - off]);
                }
            }
        }
    }
    (out.len() == len).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> Vec<u8> {
        let mut v = vec![0x22, text.len() as u8];
        v.extend_from_slice(text.as_bytes());
        v
    }

    #[test]
    fn indexes_channels_and_people() {
        let mut raw = Vec::new();
        for part in [s("id"), s("C07AXSWLA04"), s("name"), s("general"), s("context_team_id"), s("T07BJ6JC9DW")] {
            raw.extend(part);
        }
        for part in [s("id"), s("U01ABCDEFGH"), s("name"), s("aseth"), s("real_name"), s("Aryan Seth")] {
            raw.extend(part);
        }
        let mut dir = Directory::default();
        dir.index(&raw);
        assert_eq!(
            dir.resolve("general", true, Some("T07BJ6JC9DW")).map(|t| t.url()).as_deref(),
            Some("slack://channel?team=T07BJ6JC9DW&id=C07AXSWLA04")
        );
        assert_eq!(
            dir.resolve("Aryan Seth", false, Some("T07BJ6JC9DW")).map(|t| t.url()).as_deref(),
            Some("slack://user?team=T07BJ6JC9DW&id=U01ABCDEFGH")
        );
        // Unknown names, or a person in a workspace we can't place, go nowhere.
        assert_eq!(dir.resolve("random", true, Some("T07BJ6JC9DW")), None);
        assert_eq!(dir.resolve("Aryan Seth", false, None), None);
    }

    #[test]
    fn ambiguous_names_resolve_to_nothing() {
        let mut raw = Vec::new();
        for (id, team) in [("C0000000001", "T1"), ("C0000000002", "T2")] {
            for part in [s("id"), s(id), s("name"), s("general"), s("context_team_id"), s(team)] {
                raw.extend(part);
            }
        }
        let mut dir = Directory::default();
        dir.index(&raw);
        assert_eq!(dir.resolve("general", true, None), None);
        assert!(matches!(dir.resolve("general", true, Some("T2")), Some(Target::Channel { id, .. }) if id == "C0000000002"));
    }

    #[test]
    fn snappy_roundtrip_literal_and_copy() {
        // "abcabcabc": literal "abc" then copy(len 6, offset 3).
        let block = [9u8, 0b0000_1000, b'a', b'b', b'c', 0b0000_1001, 3];
        assert_eq!(snappy(&block).as_deref(), Some(&b"abcabcabc"[..]));
    }
}

#[cfg(test)]
mod live {
    /// Against this machine's Slack cache: `cargo test -- --ignored slack_live`.
    #[test]
    #[ignore]
    fn slack_live_resolves() {
        let dir = super::Directory::load();
        let teams = super::workspace_teams();
        let team = teams.get("Sabi").map(String::as_str);
        eprintln!("channels {} people {} team {}", dir.channels.len(), dir.people.len(), team.is_some());
        let general = dir.resolve("general", true, team).map(|t| t.url());
        let aryan = dir.resolve("Aryan Seth", false, team).map(|t| t.url());
        assert_eq!(general.as_deref(), Some("slack://channel?team=T07BJ6JC9DW&id=C07AXSWLA04"));
        assert!(aryan.is_some_and(|u| u.starts_with("slack://user?team=T07BJ6JC9DW&id=U")));
    }
}
