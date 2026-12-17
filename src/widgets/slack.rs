//! Slack widgets: the latest notification, and frecent conversations. They
//! read the `slack.feed` JSON published by [`crate::slack`]. Keys open
//! conversations by `slack://` link, on release inside the key, and only if
//! it still shows what it showed at touch-down.
use cairo::Context;
use input_linux::Key;
use serde_json::Value as JsonValue;

use crate::action::{Action, Edge};
use crate::store::{key, Store};
use crate::theme::{self, color, size, Align, Chrome, Rgb};
use crate::widgets::{ButtonBackend, Region};

fn feed(store: &Store) -> std::rc::Rc<JsonValue> {
    store.json(key::SLACK_FEED_JSON)
}

fn str_at<'a>(v: &'a JsonValue, path: &str) -> &'a str {
    v.pointer(path).and_then(JsonValue::as_str).unwrap_or("")
}

/// All unreads (Slack's own shortcut), when there's nothing to jump to.
const UNREADS_KEYS: [Key; 3] = [Key::LeftCtrl, Key::LeftShift, Key::A];

/// Where a tap goes: the conversation exactly as shown.
#[derive(Clone, Debug, PartialEq)]
struct Destination {
    name: String,
    channel: bool,
    workspace: String,
}

impl Destination {
    fn action(self) -> Action {
        Action::SlackOpen { name: self.name, channel: self.channel, workspace: self.workspace }
    }
}

/// A conversation's name as drawn: "# general" for channels.
fn draw_conversation(c: &Context, r: &Region, x: f64, name: &str, channel: bool, tint: Rgb, room: f64) -> f64 {
    let mut x = x;
    let mut room = room;
    if channel {
        let hash_w = theme::text_width(c, "#") + 4.0;
        theme::draw_text(c, r, x, hash_w, "#", color::TEXT_DIM, Align::Left);
        x += hash_w;
        room -= hash_w;
    }
    let name = crate::widgets::dbui_connections::segment_middle_ellipsize(c, name, room.max(0.0));
    let w = theme::text_width(c, &name);
    theme::draw_text(c, r, x, w, &name, tint, Align::Left);
    x + w
}

/// The newest Slack notification: who and where on top, the message below,
/// and how many more are waiting. Tap to open that conversation; with none,
/// it shows unread and mention counts and opens All unreads.
pub(crate) struct SlackFeedKey {
    /// What was shown at touch-down (inner None: the unreads face).
    pressed: Option<Option<Destination>>,
}

impl SlackFeedKey {
    pub(crate) fn new() -> SlackFeedKey {
        SlackFeedKey { pressed: None }
    }

    fn shown(store: &Store) -> Option<Destination> {
        let f = feed(store);
        let c = str_at(&f, "/notifications/0/conversation");
        (!c.is_empty()).then(|| Destination {
            name: c.to_string(),
            channel: f.pointer("/notifications/0/channel").and_then(JsonValue::as_bool).unwrap_or(false),
            // Notifications don't say which workspace: the one in front.
            workspace: str_at(&f, "/workspace").to_string(),
        })
    }
}

impl ButtonBackend for SlackFeedKey {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let f = feed(store);
        let notes = f.get("notifications").and_then(JsonValue::as_array).map(Vec::as_slice).unwrap_or_default();
        let x = r.left + theme::PAD + 4.0;
        let right = r.left + r.width - theme::PAD - 4.0;
        c.save().unwrap();
        let Some(first) = notes.first() else {
            let unreads = f.get("unreads").and_then(JsonValue::as_u64).unwrap_or(0);
            let mentions = f.get("mentions").and_then(JsonValue::as_u64).unwrap_or(0);
            c.set_font_size(size::SMALL + 1.0);
            let mut parts: Vec<(String, Rgb)> = Vec::new();
            if mentions > 0 {
                parts.push((format!("{mentions} mention{}", if mentions == 1 { "" } else { "s" }), color::RED_TEXT));
            }
            if unreads > 0 {
                let sep = if parts.is_empty() { "" } else { "  ·  " };
                parts.push((format!("{sep}{unreads} unread"), color::TEXT_2));
            }
            if parts.is_empty() {
                parts.push(("No new messages".to_string(), color::TEXT_DIM));
            }
            let total: f64 = parts.iter().map(|(t, _)| theme::text_width(c, t)).sum();
            let mut px = r.left + ((r.width - total) / 2.0).round();
            if mentions > 0 {
                theme::toggle_dot(c, px - 14.0, r.y_shift + r.height as f64 / 2.0, true, color::RED);
            }
            for (text, tint) in parts {
                let w = theme::text_width(c, &text);
                theme::draw_text(c, r, px, w, &text, tint, Align::Left);
                px += w;
            }
            c.restore().unwrap();
            return;
        };
        // "+2" for the rest, at the right.
        let more = notes.len().saturating_sub(1);
        let mut text_right = right;
        if more > 0 {
            c.set_font_size(size::SMALL);
            let label = format!("+{more}");
            let w = theme::text_width(c, &label) + 18.0;
            let (bx, by, bh) = (right - w, r.y_shift + r.height as f64 / 2.0 - 14.0, 28.0);
            theme::set(c, color::ACCENT_FILL);
            theme::rounded_rect(c, bx, by, w, bh, bh / 2.0);
            c.fill().unwrap();
            let pill = Region { left: bx, width: w, height: r.height, y_shift: r.y_shift };
            theme::draw_text(c, &pill, bx + 9.0, w - 18.0, &label, color::TEXT, Align::Left);
            text_right = bx - 12.0;
        }
        let room = (text_right - x).max(0.0);
        let top = Region { left: r.left, width: r.width, height: 26, y_shift: r.y_shift + 4.0 };
        let bottom = Region { left: r.left, width: r.width, height: 28, y_shift: r.y_shift + 29.0 };
        // Top: who, then where.
        c.set_font_size(size::CAPTION + 1.0);
        let who = str_at(first, "/who");
        let conversation = str_at(first, "/conversation");
        let channel = first.get("channel").and_then(JsonValue::as_bool).unwrap_or(false);
        let mut tx = x;
        if !who.is_empty() && (channel || who != conversation) {
            let who_text = theme::ellipsize(c, who, room * 0.5);
            let w = theme::text_width(c, &who_text);
            theme::draw_text(c, &top, tx, w, &who_text, color::TEXT, Align::Left);
            tx += w;
            if channel {
                let sep = "  in  ";
                let sw = theme::text_width(c, sep);
                theme::draw_text(c, &top, tx, sw, sep, color::TEXT_DIM, Align::Left);
                tx += sw;
            }
        }
        if channel || who.is_empty() || who == conversation {
            let tint = if channel { color::TEXT_2 } else { color::TEXT };
            draw_conversation(c, &top, tx, conversation, channel, tint, x + room - tx);
        }
        // Bottom: the message.
        c.set_font_size(size::SMALL);
        let body = theme::ellipsize(c, str_at(first, "/text"), room);
        theme::draw_text(c, &bottom, x, room, &body, color::TEXT_2, Align::Left);
        c.restore().unwrap();
    }

    fn on_press(&mut self, store: &Store) -> Option<Action> {
        self.pressed = Some(Self::shown(store));
        None
    }

    /// Acts on release inside the key, and only on what it showed at
    /// touch-down.
    fn on_release(&mut self, store: &Store) -> Option<Action> {
        let pressed = self.pressed.take()?;
        if pressed != Self::shown(store) {
            return None;
        }
        Some(match pressed {
            None => Action::Sequence(vec![
                Action::Key(UNREADS_KEYS.to_vec(), Edge::Press),
                Action::Key(UNREADS_KEYS.to_vec(), Edge::Release),
            ]),
            Some(dest) => dest.action(),
        })
    }

    fn on_cancel(&mut self, _store: &Store) -> Option<Action> {
        self.pressed = None;
        None
    }
}

/// One of the most frecent conversations (other than the open one), best
/// first: tap to switch to it. A blue dot marks one with new notifications.
pub(crate) struct SlackConversationKey {
    slot: usize,
    pressed: Option<Destination>,
}

impl SlackConversationKey {
    pub(crate) fn new(slot: usize) -> SlackConversationKey {
        SlackConversationKey { slot, pressed: None }
    }

    /// The conversation in this slot, and whether it has notifications.
    fn entry(&self, store: &Store) -> Option<(Destination, bool)> {
        let f = feed(store);
        let e = f.pointer(&format!("/ranked/{}", self.slot))?;
        Some((
            Destination {
                name: e.get("name")?.as_str()?.to_string(),
                channel: e.get("channel").and_then(JsonValue::as_bool).unwrap_or(false),
                workspace: e.get("workspace").and_then(JsonValue::as_str).unwrap_or("").to_string(),
            },
            e.get("pending").and_then(JsonValue::as_bool).unwrap_or(false),
        ))
    }
}

impl ButtonBackend for SlackConversationKey {
    fn chrome(&self, store: &Store) -> Chrome {
        if self.entry(store).is_some() { Chrome::Key } else { Chrome::Filled(color::WELL) }
    }

    fn shows_pressed(&self, store: &Store) -> bool {
        self.entry(store).is_some()
    }

    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let Some((Destination { name, channel, .. }, pending)) = self.entry(store) else { return };
        c.save().unwrap();
        let dot_w = if pending { 18.0 } else { 0.0 };
        let room = r.width - theme::PAD * 2.0 - dot_w;
        // Whole at a smaller size before cutting the name.
        let full = |c: &Context| theme::text_width(c, &name) + if channel { theme::text_width(c, "#") + 4.0 } else { 0.0 };
        let font = [size::LABEL - 2.0, size::SMALL, size::CAPTION + 1.0]
            .into_iter()
            .find(|f| {
                c.set_font_size(*f);
                full(c) <= room
            })
            .unwrap_or(size::CAPTION + 1.0);
        c.set_font_size(font);
        let w = full(c).min(room) + dot_w;
        let x = r.left + ((r.width - w) / 2.0).round();
        if pending {
            theme::toggle_dot(c, x + 5.0, r.y_shift + r.height as f64 / 2.0, true, color::ACCENT);
        }
        draw_conversation(c, r, x + dot_w, &name, channel, color::TEXT, room);
        c.restore().unwrap();
    }

    fn on_press(&mut self, store: &Store) -> Option<Action> {
        self.pressed = self.entry(store).map(|(dest, _)| dest);
        None
    }

    fn on_release(&mut self, store: &Store) -> Option<Action> {
        let pressed = self.pressed.take()?;
        let now = self.entry(store).map(|(dest, _)| dest);
        (now.as_ref() == Some(&pressed)).then(|| pressed.action())
    }

    fn on_cancel(&mut self, _store: &Store) -> Option<Action> {
        self.pressed = None;
        None
    }
}
