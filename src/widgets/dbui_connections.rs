use anyhow::Result;
use cairo::Context;
use drm::control::ClipRect;
use serde::Deserialize;

use crate::action::Action;
use crate::config::Config;
use crate::store::{key, Store};
use crate::theme;
use crate::widgets::status::db_env_color;
use crate::widgets::Region;

const CHIP_GAP: f64 = 12.0;
const MIN_CHIP_WIDTH: f64 = 200.0;
/// Paging keys when there are more connections than fit, as in the
/// browser's tab overview.
const PAGE_W: f64 = 106.0;

#[derive(Debug, Deserialize)]
struct DbConnection {
    name: String,
    key_name: String,
    is_connected: bool,
    /// Where this buffer's queries go (set after reading; not from JSON).
    #[serde(skip)]
    selected: bool,
}

pub(crate) struct DbuiConnectionsWidget {
    changed: bool,
    /// First connection shown, once paged (else the connected one's page).
    page_start: Option<usize>,
}

enum Chip {
    Db(usize),
    Page(usize),
}

impl DbuiConnectionsWidget {
    pub(crate) fn new() -> DbuiConnectionsWidget {
        DbuiConnectionsWidget { changed: true, page_start: None }
    }

    /// Opened afresh: show the connected database's page again.
    pub(crate) fn on_enter(&mut self) {
        self.page_start = None;
        self.changed = true;
    }

    /// The first connection on the shown page: where it was paged to, else
    /// the page with the connected database.
    fn first_shown(&self, region: &Region, connections: &[DbConnection]) -> usize {
        let slots = page_slots(region);
        let last_page = connections.len().saturating_sub(1) / slots * slots;
        let connected = connections.iter().position(|db| db.selected).unwrap_or(0);
        // Snap to a page boundary (the width, and so the page size, can change).
        (self.page_start.unwrap_or(connected) / slots * slots).min(last_page)
    }

    /// The chips to show: connection chips for one page, with previous /
    /// next page keys either side when they don't all fit.
    fn chips(&self, region: &Region, connections: &[DbConnection]) -> Vec<(Chip, (f64, f64), bool)> {
        let count = connections.len();
        if count == 0 {
            return Vec::new();
        }
        let fit = |w: f64| ((w + CHIP_GAP) / (MIN_CHIP_WIDTH + CHIP_GAP)).floor().max(1.0) as usize;
        if fit(region.width) >= count {
            return chip_bounds(region.left, region.width, count)
                .into_iter()
                .enumerate()
                .map(|(i, span)| (Chip::Db(i), span, true))
                .collect();
        }
        let inner_left = region.left + PAGE_W + CHIP_GAP;
        let inner_w = region.width - 2.0 * (PAGE_W + CHIP_GAP);
        let slots = page_slots(region);
        let last_page = (count - 1) / slots * slots;
        let start = self.first_shown(region, connections);
        let shown = slots.min(count - start);
        let mut out = vec![(
            Chip::Page(start.saturating_sub(slots)),
            (region.left, region.left + PAGE_W),
            start > 0,
        )];
        // Chips keep full-page widths on a short last page.
        for (i, span) in chip_bounds(inner_left, inner_w, slots).into_iter().take(shown).enumerate() {
            out.push((Chip::Db(start + i), span, true));
        }
        out.push((
            Chip::Page((start + slots).min(last_page)),
            (region.left + region.width - PAGE_W, region.left + region.width),
            start < last_page,
        ));
        out
    }

    pub(crate) fn needs_redraw(&self, store: &Store) -> bool {
        self.changed
            || store.is_dirty(key::NVIM_DBUI_AVAILABLE).unwrap_or(false)
            || store
                .is_dirty(key::NVIM_DBUI_CONNECTIONS_JSON)
                .unwrap_or(false)
            || store.is_dirty(key::NVIM_EXTRAS_JSON).unwrap_or(false)
    }

    pub(crate) fn on_press(&mut self, x: f64, region: &Region, store: &Store) -> Option<Action> {
        let connections = read_connections(store);
        if connections.is_empty() {
            return None;
        }
        let hit = self
            .chips(region, &connections)
            .into_iter()
            .find(|(_, (left, right), _)| x >= *left && x <= *right)?;
        match hit {
            (Chip::Db(idx), _, _) => {
                // Next time, open on the newly connected database's page.
                self.page_start = None;
                self.changed = true;
                connections.get(idx).map(|db| Action::NvimDbConnect(db.key_name.clone()))
            }
            (Chip::Page(start), _, true) => {
                self.page_start = Some(start);
                self.changed = true;
                None
            }
            _ => None,
        }
    }

    pub(crate) fn draw(
        &mut self,
        c: &Context,
        cfg: &Config,
        region: &Region,
        store: &Store,
        complete_redraw: bool,
    ) -> Result<Vec<ClipRect>> {
        let radius = 8.0f64;
        let top = region.height as f64 * 0.15;
        let bot = region.height as f64 * 0.85;
        if !complete_redraw {
            c.set_source_rgb(0.0, 0.0, 0.0);
            c.rectangle(
                region.left,
                top - radius,
                region.width,
                bot - top + radius * 2.0,
            );
            c.fill()?;
        }

        if !store.bool(key::NVIM_DBUI_AVAILABLE).unwrap_or(false) {
            theme::label(c, region, "Database UI not running", theme::color::TEXT_FAINT, theme::size::SMALL);
            self.changed = false;
            return Ok(damage(region, complete_redraw, top, bot, radius));
        }

        let connections = read_connections(store);
        if connections.is_empty() {
            theme::label(c, region, "No connections configured", theme::color::TEXT_FAINT, theme::size::SMALL);
            self.changed = false;
            return Ok(damage(region, complete_redraw, top, bot, radius));
        }

        c.set_font_face(&cfg.font_face);
        let count = connections.len();
        for (chip, (left, right), enabled) in self.chips(region, &connections) {
            match chip {
                Chip::Db(i) => draw_db_chip(c, region, &connections[i], left, right)?,
                Chip::Page(_) => {
                    let forward = right >= region.left + region.width - 1.0;
                    // "2/3" beside the next-page chevron, as in the tab overview.
                    let caption = forward.then(|| {
                        let slots = page_slots(region);
                        let first = self.first_shown(region, &connections);
                        format!("{}/{}", first / slots + 1, count.div_ceil(slots))
                    });
                    crate::widgets::browser_tabs::draw_page_chip(
                        c,
                        region,
                        if forward { 1.0 } else { -1.0 },
                        left,
                        right,
                        enabled,
                        caption.as_deref(),
                        false,
                    );
                }
            }
        }
        self.changed = false;
        Ok(damage(region, complete_redraw, top, bot, radius))
    }

}

/// Connections per page when paging (between the two page keys).
fn page_slots(region: &Region) -> usize {
    let inner_w = region.width - 2.0 * (PAGE_W + CHIP_GAP);
    ((inner_w + CHIP_GAP) / (MIN_CHIP_WIDTH + CHIP_GAP)).floor().max(1.0) as usize
}

fn chip_bounds(left0: f64, width: f64, count: usize) -> Vec<(f64, f64)> {
    if count == 0 {
        return Vec::new();
    }
    let total_gap = CHIP_GAP * (count.saturating_sub(1) as f64);
    let chip_w = ((width - total_gap) / count as f64).max(1.0);
    (0..count)
        .map(|idx| {
            let left = left0 + idx as f64 * (chip_w + CHIP_GAP);
            (left, left + chip_w)
        })
        .collect()
}

fn read_connections(store: &Store) -> Vec<DbConnection> {
    let json = store.text(key::NVIM_DBUI_CONNECTIONS_JSON).unwrap_or("[]");
    let mut connections: Vec<DbConnection> = serde_json::from_str(json).unwrap_or_default();
    // Selected is the buffer's own connection when the editor reports one
    // (an unbound buffer selects nothing); without that, the connected one.
    let extras: serde_json::Value =
        serde_json::from_str(store.text(key::NVIM_EXTRAS_JSON).unwrap_or("")).unwrap_or_default();
    match extras.pointer("/db").filter(|d| !d.is_null()) {
        Some(db) => {
            let bound = db.get("key").and_then(|k| k.as_str()).unwrap_or("");
            for c in connections.iter_mut() {
                c.selected = !bound.is_empty() && c.key_name == bound;
            }
        }
        None => {
            if let Some(c) = connections.iter_mut().find(|c| c.is_connected) {
                c.selected = true;
            }
        }
    }
    connections
}

fn draw_db_chip(
    c: &Context,
    region: &Region,
    db: &DbConnection,
    left: f64,
    right: f64,
) -> Result<()> {
    let chip = Region {
        left,
        width: (right - left).max(1.0),
        height: region.height,
        y_shift: region.y_shift,
    };
    let env = db_env_color(&db.name);
    let chrome = if db.selected {
        theme::Chrome::On
    } else {
        theme::Chrome::Key
    };
    theme::chrome(c, &chip, chrome, false, true);
    c.save()?;
    // Selection is the key's shade; a coloured mark only flags a risky
    // environment (production). The source ("env"/"file") is noise here.
    let risky = env == theme::color::RED;
    let mark_w = if risky { 22.0 } else { 0.0 };
    // Shrink a little to fit whole; past that, cut the middle so the
    // distinguishing end ("prod-replica-2") survives.
    let room = chip.width - theme::PAD * 2.0 - mark_w;
    c.set_font_size(theme::size::LABEL - 2.0);
    let name = if theme::text_width(c, &db.name) <= room {
        db.name.clone()
    } else {
        // Whole at a smaller size if at all possible: a cut name can hide
        // which production database this is.
        let whole = [theme::size::SMALL, theme::size::CAPTION + 1.0, theme::size::CAPTION]
            .into_iter()
            .find(|size| {
                c.set_font_size(*size);
                theme::text_width(c, &db.name) <= room
            });
        match whole {
            Some(_) => db.name.clone(),
            None => segment_middle_ellipsize(c, &db.name, room),
        }
    };
    let name_w = theme::text_width(c, &name);
    let total = mark_w + name_w;
    let x = left + ((chip.width - total) / 2.0).round();
    if risky {
        theme::toggle_dot(c, x + 6.0, region.y_shift + region.height as f64 / 2.0, true, env);
    }
    theme::draw_text(c, &chip, x + mark_w, name_w, &name, theme::color::TEXT, theme::Align::Left);
    if db.is_connected && !db.selected {
        // Open, but not this buffer's: a quiet dot under the name.
        theme::set(c, theme::color::TEXT_DIM);
        c.arc(left + chip.width / 2.0, region.y_shift + region.height as f64 - 13.0, 2.5, 0.0, std::f64::consts::TAU);
        c.fill()?;
    }
    c.restore()?;
    Ok(())
}

fn damage(
    region: &Region,
    complete_redraw: bool,
    top: f64,
    bot: f64,
    radius: f64,
) -> Vec<ClipRect> {
    if complete_redraw {
        vec![]
    } else {
        vec![ClipRect::new(
            region.height as u16 - bot as u16 - radius as u16,
            region.left as u16,
            region.height as u16 - top as u16 + radius as u16,
            region.left as u16 + region.width as u16,
        )]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_when_connections_overflow() {
        let connections: Vec<DbConnection> = (0..12)
            .map(|i| DbConnection { name: format!("db{i}"), key_name: format!("k{i}"), is_connected: i == 9, selected: i == 9 })
            .collect();
        let region = Region { left: 0.0, width: 1400.0, height: 60, y_shift: 0.0 };
        let mut widget = DbuiConnectionsWidget::new();
        let chips = widget.chips(&region, &connections);
        // Opens on the connected database's page, with both page keys.
        assert!(matches!(chips.first(), Some((Chip::Page(_), _, true))));
        assert!(chips.iter().any(|(c, _, _)| matches!(c, Chip::Db(9))));
        // Every connection is reachable by paging.
        let mut seen = std::collections::HashSet::new();
        widget.page_start = Some(0);
        for _ in 0..12 {
            let chips = widget.chips(&region, &connections);
            for (c, _, _) in &chips {
                if let Chip::Db(i) = c {
                    seen.insert(*i);
                }
            }
            if let Some((Chip::Page(next), _, true)) = chips.last() {
                widget.page_start = Some(*next);
            }
        }
        assert_eq!(seen.len(), 12);
    }
}

/// Shorten a database name to `max_w` by dropping whole segments from the
/// middle ("analytics-prod-replica-2" → "analytics…replica-2"), splitting at
/// `-`, `_`, `.`, `:`, `/` and spaces. Prefers keeping the end, which is usually what
/// tells sibling databases apart; falls back to a character cut.
pub(crate) fn segment_middle_ellipsize(c: &Context, text: &str, max_w: f64) -> String {
    segment_ellipsize(c, text, max_w, false)
}

/// As `segment_middle_ellipsize`; with `lead`, the start may go entirely
/// ("…mpsc::Sender") when siblings share it and the end is what differs.
pub(crate) fn segment_ellipsize(c: &Context, text: &str, max_w: f64, lead: bool) -> String {
    if theme::text_width(c, text) <= max_w {
        return text.to_string();
    }
    const SEPS: [char; 6] = ['-', '_', '.', ' ', ':', '/'];
    // Segment boundaries: byte offsets just after each separator.
    let cuts: Vec<usize> = text
        .char_indices()
        .filter(|(_, ch)| SEPS.contains(ch))
        .map(|(i, ch)| i + ch.len_utf8())
        .collect();
    // Most of the end first (it tells siblings apart), then most kept.
    let mut best = None;
    type Best = Option<((usize, usize), String)>;
    let consider = |best: &mut Best, candidate: String, head: usize, tail: usize| {
        let rank = (tail, head + tail);
        if theme::text_width(c, &candidate) <= max_w && best.as_ref().is_none_or(|(r, _)| rank > *r) {
            *best = Some((rank, candidate));
        }
    };
    for (hi, &h) in cuts.iter().enumerate() {
        let head = text[..h].trim_end_matches(SEPS);
        for &t in cuts.iter().skip(hi + 1) {
            let tail = text[t..].trim_start_matches(SEPS);
            if !head.is_empty() && !tail.is_empty() {
                consider(&mut best, format!("{head}…{tail}"), head.len(), tail.len());
            }
        }
    }
    // Only for identifiers ("std::sync::mpsc::Sender"): prose keeps its
    // opening words.
    if lead && !text.contains(' ') {
        // Prefer a head when it costs no tail: only take "…tail" if it keeps
        // more of the end than any head…tail candidate.
        for &t in &cuts {
            let tail = text[t..].trim_start_matches(SEPS);
            if !tail.is_empty() {
                consider(&mut best, format!("…{tail}"), 0, tail.len());
            }
        }
    }
    if best.is_none() {
        // Keep the last segment whole and as much of the start as fits:
        // "analyt…warehouse".
        if let Some(&last) = cuts.last() {
            let tail = text[last..].trim_start_matches(SEPS);
            let starts: Vec<usize> = text.char_indices().map(|(i, _)| i).filter(|i| *i > 0 && *i < last).collect();
            for &i in starts.iter().rev() {
                let head = text[..i].trim_end_matches(SEPS);
                if head.chars().count() >= 3 && !tail.is_empty() {
                    consider(&mut best, format!("{head}…{tail}"), head.len(), tail.len());
                    if best.is_some() {
                        break;
                    }
                }
            }
        }
    }
    best.map(|(_, s)| s)
        .unwrap_or_else(|| crate::widgets::t3code::middle_ellipsize(c, text, max_w))
}
