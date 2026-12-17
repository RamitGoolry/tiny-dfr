use anyhow::{Context as AnyhowContext, Result};
use cairo::{Context, Format, ImageSurface};
use drm::control::ClipRect;
use image::{imageops::FilterType, ImageReader};
use serde::Deserialize;
use std::{
    collections::HashMap,
    io::{Cursor, Read},
};

use crate::action::Action;
use crate::config::Config;
use crate::store::{key, Store};
use crate::theme;
use crate::widgets::Region;

const CHIP_GAP: f64 = 12.0;
/// The overlay to open from the "+N" chip.
const OVERLAY_LAYER: &str = "browser-tabs-overlay";

#[derive(Debug, Deserialize)]
struct BrowserTab {
    id: String,
    title: String,
    url: String,
    favicon_url: String,
    active: bool,
}

/// One chip on the strip: a tab, or the "+N more" chip that opens the
/// all-tabs overlay.
#[derive(Clone, Copy)]
enum Chip {
    Tab(usize),
    More,
    /// Overlay paging: show the tabs before / after this window.
    PagePrev(usize),
    PageNext(usize),
}

pub(crate) struct BrowserTabsWidget {
    changed: bool,
    favicons: HashMap<String, Option<ImageSurface>>,
    /// The all-tabs overlay: narrower chips, and paging instead of "+N".
    overlay: bool,
    /// The overlay's first shown tab, once paged (else centred on active).
    page_start: Option<usize>,
    /// The strip's first shown tab: kept while the active tab stays in view,
    /// so switching between neighbours doesn't move the keys.
    strip_start: std::cell::Cell<Option<usize>>,
    /// Tabs per page at the last layout.
    page_size: std::cell::Cell<usize>,
    /// Where the finger is down, so the touched chip lights at once (the
    /// browser's own selection update can take a moment).
    pressed_x: Option<f64>,
}

impl BrowserTabsWidget {
    /// Opened afresh: show the active tab's page again.
    pub(crate) fn on_enter(&mut self) {
        self.page_start = None;
        self.changed = true;
    }

    pub(crate) fn new() -> BrowserTabsWidget {
        BrowserTabsWidget {
            changed: true,
            favicons: HashMap::new(),
            overlay: false,
            page_start: None,
            strip_start: std::cell::Cell::new(None),
            page_size: std::cell::Cell::new(1),
            pressed_x: None,
        }
    }

    pub(crate) fn overlay() -> BrowserTabsWidget {
        BrowserTabsWidget {
            overlay: true,
            ..BrowserTabsWidget::new()
        }
    }

    fn min_chip_width(&self) -> f64 {
        if self.overlay {
            // The overview is for finding a tab: more, narrower chips.
            240.0
        } else {
            300.0
        }
    }

    pub(crate) fn needs_redraw(&self, store: &Store) -> bool {
        self.changed
            || store.is_dirty(key::BROWSER_TABS_AVAILABLE).unwrap_or(false)
            || store.is_dirty(key::BROWSER_TABS_JSON).unwrap_or(false)
            || store
                .is_dirty(key::BROWSER_TABS_ACTIVE_INDEX)
                .unwrap_or(false)
    }

    pub(crate) fn on_release(&mut self) {
        if self.pressed_x.take().is_some() {
            self.changed = true;
        }
    }

    pub(crate) fn on_press(&mut self, x: f64, region: &Region, store: &Store) -> Option<Action> {
        let tabs = read_tabs(store);
        let chips = self.chips(region, &tabs);
        let (chip, _) = chips.iter().find(|(_, (l, r))| x >= *l && x <= *r)?;
        self.changed = true;
        // Light the touched chip until release. Not the all-tabs chip: it
        // hands off to the overlay, so its release never comes back here.
        self.pressed_x = (!matches!(chip, Chip::More)).then_some(x);
        match *chip {
            Chip::Tab(i) => {
                // Next time the overlay opens, it centres on the active tab.
                self.page_start = None;
                tabs.get(i)
                    .map(|tab| Action::BrowserActivateTab(tab.id.clone()))
            }
            Chip::More => Some(Action::PushLayer(OVERLAY_LAYER.to_string())),
            Chip::PagePrev(start) | Chip::PageNext(start) => {
                self.page_start = Some(start);
                None
            }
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
        if !complete_redraw {
            c.set_source_rgb(0.0, 0.0, 0.0);
            c.rectangle(region.left, 0.0, region.width, region.height as f64);
            c.fill()?;
        }
        let damage = damage(region, complete_redraw);
        if store.is_dirty(key::BROWSER_TABS_ACTIVE_INDEX).unwrap_or(false) {
            self.page_start = None;
        }

        if !store.bool(key::BROWSER_TABS_AVAILABLE).unwrap_or(false) {
            theme::label(
                c,
                region,
                "Tabs unavailable — start the browser with remote debugging",
                theme::color::TEXT_FAINT,
                theme::size::SMALL,
            );
            self.changed = false;
            return Ok(damage);
        }

        let tabs = read_tabs(store);
        if tabs.is_empty() {
            theme::label(c, region, "No tabs", theme::color::TEXT_FAINT, theme::size::SMALL);
            self.changed = false;
            return Ok(damage);
        }

        c.set_font_face(&cfg.font_face);
        let size = if self.overlay {
            theme::size::SMALL + 0.5
        } else {
            theme::size::SMALL + 1.0
        };
        let chips = self.chips(region, &tabs);
        let shown: Vec<usize> = chips
            .iter()
            .filter_map(|(chip, _)| if let Chip::Tab(i) = chip { Some(*i) } else { None })
            .collect();
        // Fixed pages, as many tabs as the layout fits per page.
        let per_page = self.page_size.get().max(1);
        let pages = tabs.len().div_ceil(per_page);
        let page_of = |first: usize| first / per_page + 1;
        for (chip, (left, right)) in chips {
            let pressed = self.pressed_x.is_some_and(|x| x >= left && x <= right);
            match chip {
                Chip::Tab(i) => {
                    draw_tab_chip(&mut self.favicons, c, region, &tabs[i], left, right, size, pressed)?
                }
                Chip::More => draw_more_chip(c, region, &tabs.len().to_string(), left, right, pressed)?,
                // An arrow whose page is the one on screen is dimmed.
                Chip::PagePrev(to) => draw_page_chip(
                    c, region, -1.0, left, right, shown.first() != Some(&to), None, pressed,
                ),
                Chip::PageNext(to) => {
                    let page = format!("{}/{}", page_of(shown.first().copied().unwrap_or(0)), pages);
                    draw_page_chip(c, region, 1.0, left, right, shown.first() != Some(&to), Some(&page), pressed)
                }
            }
        }
        self.changed = false;
        Ok(damage)
    }

    /// Lay out the strip: as many tabs as fit at the minimum width, a window
    /// around the active tab, and a "+N" chip for the rest. The active tab
    /// gets extra width so its title is the one that reads in full.
    fn chips(&self, region: &Region, tabs: &[BrowserTab]) -> Vec<(Chip, (f64, f64))> {
        if tabs.is_empty() {
            return Vec::new();
        }
        // The all-tabs key: the same width as the global Tabs key.
        let more_w = 150.0;
        let page_w = 106.0;
        let fit = |w: f64| ((w + CHIP_GAP) / (self.min_chip_width() + CHIP_GAP)).floor().max(1.0) as usize;
        let mut slots = fit(region.width).min(tabs.len());
        let overflow = slots < tabs.len();
        let active = tabs.iter().position(|t| t.active).unwrap_or(0);
        let (lead, trail) = if !overflow {
            (0.0, 0.0)
        } else if self.overlay {
            slots = fit(region.width - 2.0 * (page_w + CHIP_GAP)).min(tabs.len());
            (page_w + CHIP_GAP, page_w + CHIP_GAP)
        } else {
            slots = fit(region.width - more_w - CHIP_GAP).min(tabs.len());
            (0.0, more_w + CHIP_GAP)
        };
        self.page_size.set(slots);
        let max_start = tabs.len().saturating_sub(slots);
        // The window: where the overlay was paged to, else around the active tab.
        let centred = active.saturating_sub(slots / 2).min(max_start);
        // The overlay pages on fixed boundaries, so paging back retraces the
        // same pages; the last one may be short.
        let last_page = (tabs.len() - 1) / slots * slots;
        let start = match (self.overlay, self.page_start) {
            // Snap: the page size changes with the width.
            (true, Some(start)) => (start / slots * slots).min(last_page),
            (true, None) => active / slots * slots,
            (false, _) => match self.strip_start.get() {
                Some(start) if start <= max_start && (start..start + slots).contains(&active) => start,
                _ => centred,
            },
        };
        if !self.overlay {
            self.strip_start.set(Some(start));
        }
        let shown: Vec<usize> = (start..(start + slots).min(tabs.len())).collect();

        let strip_w = region.width - lead - trail;
        let gaps = CHIP_GAP * (slots.saturating_sub(1) as f64);
        // Equal widths: selection is shown by the key's shade alone, and
        // keys never change size under the finger.
        let weight = |_: usize| 1.0;
        // Width per slot, not per shown tab: a short last page keeps key sizes.
        let total: f64 = slots as f64;
        let unit = (strip_w - gaps).max(1.0) / total;
        let mut left = region.left + lead;
        let mut out: Vec<(Chip, (f64, f64))> = shown
            .into_iter()
            .map(|i| {
                let w = (unit * weight(i)).floor();
                let span = (left, left + w);
                left += w + CHIP_GAP;
                (Chip::Tab(i), span)
            })
            .collect();
        let right = region.left + region.width;
        if overflow && self.overlay {
            out.insert(
                0,
                (Chip::PagePrev(start.saturating_sub(slots)), (region.left, region.left + page_w)),
            );
            out.push((Chip::PageNext((start + slots).min(last_page)), (right - page_w, right)));
        } else if overflow {
            out.push((Chip::More, (right - more_w, right)));
        }
        out
    }
}

fn read_tabs(store: &Store) -> Vec<BrowserTab> {
    let json = store.text(key::BROWSER_TABS_JSON).unwrap_or("[]");
    serde_json::from_str(json).unwrap_or_default()
}

/// "+N": the tabs that didn't fit, opening the all-tabs overlay.
fn draw_more_chip(c: &Context, region: &Region, text: &str, left: f64, right: f64, pressed: bool) -> Result<()> {
    let chip = Region {
        left,
        width: right - left,
        height: region.height,
        y_shift: region.y_shift,
    };
    theme::chrome(c, &chip, theme::Chrome::Key, pressed, true);
    draw_tabs_count(c, &chip, text);
    Ok(())
}

/// The all-tabs entry point everywhere: a stacked-tabs glyph and the count.
pub(crate) fn draw_tabs_count(c: &Context, r: &Region, count: &str) {
    c.save().unwrap();
    c.set_font_size(theme::size::LABEL - 2.0);
    let glyph = 24.0;
    let gap = 8.0;
    let tw = theme::text_width(c, count);
    let total = glyph + if count.is_empty() { 0.0 } else { gap + tw };
    let x = r.left + ((r.width - total) / 2.0).round();
    let cy = r.y_shift + r.height as f64 / 2.0;
    // Two offset rounded sheets: the front one outlined, the back peeking out.
    c.set_line_width(2.2);
    theme::set(c, theme::color::TEXT_2);
    theme::rounded_rect(c, x + 6.0, cy - 10.0, 18.0, 14.0, 3.0);
    c.stroke().unwrap();
    theme::set(c, theme::color::KEY);
    theme::rounded_rect(c, x, cy - 5.0, 18.0, 14.0, 3.0);
    c.fill().unwrap();
    theme::set(c, theme::color::TEXT);
    theme::rounded_rect(c, x + 1.1, cy - 3.9, 15.8, 11.8, 2.5);
    c.stroke().unwrap();
    if !count.is_empty() {
        theme::draw_text(c, r, x + glyph + gap, tw, count, theme::color::TEXT, theme::Align::Left);
    }
    c.restore().unwrap();
}

/// A paging key: a bold drawn chevron (`dir` -1 left, 1 right).
pub(crate) fn draw_page_chip(
    c: &Context,
    region: &Region,
    dir: f64,
    left: f64,
    right: f64,
    enabled: bool,
    caption: Option<&str>,
    pressed: bool,
) {
    let chip = Region {
        left,
        width: right - left,
        height: region.height,
        y_shift: region.y_shift,
    };
    if enabled {
        theme::chrome(c, &chip, theme::Chrome::Key, pressed, true);
    } else {
        theme::fill_key(c, &chip, theme::color::WELL);
    }
    let cx = left + (right - left) / 2.0;
    let cy = region.y_shift + region.height as f64 / 2.0;
    let (w, h) = (13.0, 11.0);
    let mut cx = cx;
    if let Some(caption) = caption {
        // The page position beside the chevron, both centred as a group.
        c.save().unwrap();
        c.set_font_size(theme::size::CAPTION + 2.0);
        let tw = theme::text_width(c, caption);
        let group = tw + 12.0 + w;
        let tx = left + ((right - left) - group) / 2.0;
        theme::draw_text(c, &chip, tx, tw, caption, theme::color::TEXT_2, theme::Align::Left);
        c.restore().unwrap();
        cx = tx + tw + 12.0 + w / 2.0;
    }
    theme::set(c, if enabled { theme::color::TEXT } else { theme::color::TEXT_FAINT });
    c.set_line_width(3.0);
    c.set_line_cap(cairo::LineCap::Round);
    c.set_line_join(cairo::LineJoin::Round);
    c.move_to(cx - dir * w / 2.0, cy - h);
    c.line_to(cx + dir * w / 2.0, cy);
    c.line_to(cx - dir * w / 2.0, cy + h);
    c.stroke().unwrap();
}

fn draw_tab_chip(
    favicons: &mut HashMap<String, Option<ImageSurface>>,
    c: &Context,
    region: &Region,
    tab: &BrowserTab,
    left: f64,
    right: f64,
    size: f64,
    pressed: bool,
) -> Result<()> {
    let chip = Region {
        left,
        width: (right - left).max(1.0),
        height: region.height,
        y_shift: region.y_shift,
    };
    let chrome = if tab.active {
        theme::Chrome::On
    } else {
        theme::Chrome::Key
    };
    if tab.active && !pressed {
        // The current tab stands out more than a lit key does: inactive
        // titles are bright, so selection is carried by the fill.
        theme::fill_key(c, &chip, theme::rgb(0x66, 0x66, 0x6d));
    } else {
        theme::chrome(c, &chip, chrome, pressed, true);
    }

    let title = display_title(&tab.title, &tab.url);
    let title = title.as_str();
    // The overlay's tighter type gets a smaller favicon, so titles fit.
    let (icon_size, icon_gap) = if size < theme::size::SMALL + 1.0 { (24.0, 8.0) } else { (24.0, 10.0) };
    c.save()?;
    let room = chip.width - icon_size - icon_gap - theme::PAD * 2.0;
    // The overlay is for finding a tab: keep both ends of a long title, since
    // the end often tells similar tabs apart.
    let label = if size < theme::size::SMALL + 1.0 {
        c.set_font_size(size);
        // Whole at a slightly smaller size beats abbreviated.
        c.set_font_size(theme::size::CAPTION + 2.0);
        if theme::text_width(c, title) <= room {
            title.to_string()
        } else {
            c.set_font_size(size);
            // Keep the start and the end, cut at word or path boundaries:
            // "Touch Bar…notes", "…mpsc::Sender". The end is often what tells
            // sibling tabs (docs pages, issues) apart.
            crate::widgets::dbui_connections::segment_ellipsize(c, title, room, true)
        }
    } else {
        theme::clamp(c, title, room, size)
    };
    let label_w = theme::text_width(c, &label);
    let group_w = icon_size + icon_gap + label_w;
    let group_left = left + ((chip.width - group_w) / 2.0).max(theme::PAD).round();
    let icon_y = region.y_shift + (region.height as f64 / 2.0 - icon_size / 2.0).round();
    if let Some(surface) = favicon_surface(favicons, &tab.favicon_url) {
        draw_favicon(c, surface, group_left, icon_y, icon_size)?;
    } else {
        draw_tab_icon(c, group_left, icon_y, icon_size, tab.active)?;
    }
    let tint = if tab.active {
        theme::color::TEXT
    } else {
        theme::rgb(0xda, 0xda, 0xdd)
    };
    theme::draw_text(
        c,
        &chip,
        group_left + icon_size + icon_gap,
        label_w,
        &label,
        tint,
        theme::Align::Left,
    );
    c.restore()?;
    Ok(())
}

/// A tab title without the site-name segment ("Rust in 100 Seconds —
/// YouTube" -> "Rust in 100 Seconds"), which the favicon already says.
pub(crate) fn display_title(title: &str, url: &str) -> String {
    let title = title.trim();
    if title.is_empty() {
        return url.to_string();
    }
    let host = url
        .split("://")
        .nth(1)
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or("")
        .to_lowercase();
    let host_words: Vec<&str> = host
        .split('.')
        .filter(|w| !matches!(*w, "www" | "com" | "org" | "net" | "io" | "rs" | "dev" | "co"))
        .collect();
    let names_site = |segment: &str| {
        let words: Vec<String> = segment
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        !words.is_empty()
            && words.len() <= 3
            && words.iter().all(|w| host_words.iter().any(|h| h.contains(w.as_str()) || w.contains(h)))
    };
    let mut normalized = title.to_string();
    for sep in [" — ", " – ", " - ", " | "] {
        normalized = normalized.replace(sep, " · ");
    }
    let mut segments: Vec<&str> = normalized
        .split(" · ")
        .map(str::trim)
        .filter(|seg| !seg.is_empty())
        .collect();
    while segments.len() > 1 && names_site(segments[segments.len() - 1]) {
        segments.pop();
    }
    while segments.len() > 1 && names_site(segments[0]) {
        segments.remove(0);
    }
    // Re-join with the original separator style when something remains split.
    segments.join(" · ")
}

fn favicon_surface<'a>(
    favicons: &'a mut HashMap<String, Option<ImageSurface>>,
    url: &str,
) -> Option<&'a ImageSurface> {
    if url.trim().is_empty() {
        return None;
    }
    if !favicons.contains_key(url) {
        let surface = fetch_favicon(url)
            .inspect_err(|err| eprintln!("browser favicon: {url}: {err:#}"))
            .ok();
        favicons.insert(url.to_string(), surface);
    }
    favicons.get(url).and_then(Option::as_ref)
}

fn fetch_favicon(url: &str) -> Result<ImageSurface> {
    if url.starts_with("data:") {
        return Err(anyhow::anyhow!("data URI favicons are not supported yet"));
    }
    let bytes = if let Some(path) = url.strip_prefix("file://") {
        std::fs::read(path).with_context(|| format!("reading favicon {path}"))?
    } else {
        fetch_url(url)?
    };
    let image = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .context("guessing favicon format")?
        .decode()
        .context("decoding favicon")?
        .resize_exact(32, 32, FilterType::Lanczos3)
        .into_rgba8();
    rgba_to_cairo_surface(image.as_raw(), image.width(), image.height())
}

fn fetch_url(url: &str) -> Result<Vec<u8>> {
    let mut response = ureq::get(url)
        .call()
        .with_context(|| format!("fetching favicon from {url}"))?;
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .read_to_end(&mut bytes)
        .context("reading favicon response")?;
    Ok(bytes)
}

pub(crate) fn rgba_to_cairo_surface(rgba: &[u8], width: u32, height: u32) -> Result<ImageSurface> {
    let mut surface = ImageSurface::create(Format::ARgb32, width as i32, height as i32)
        .context("creating favicon surface")?;
    let stride = surface.stride() as usize;
    {
        let mut data = surface.data().context("mapping favicon surface")?;
        for y in 0..height as usize {
            for x in 0..width as usize {
                let src = (y * width as usize + x) * 4;
                let dst = y * stride + x * 4;
                let r = rgba[src] as u16;
                let g = rgba[src + 1] as u16;
                let b = rgba[src + 2] as u16;
                let a = rgba[src + 3] as u16;
                data[dst] = ((b * a + 127) / 255) as u8;
                data[dst + 1] = ((g * a + 127) / 255) as u8;
                data[dst + 2] = ((r * a + 127) / 255) as u8;
                data[dst + 3] = a as u8;
            }
        }
    }
    Ok(surface)
}

fn draw_favicon(c: &Context, surface: &ImageSurface, x: f64, y: f64, size: f64) -> Result<()> {
    c.save()?;
    c.translate(x, y);
    c.scale(
        size / surface.width() as f64,
        size / surface.height() as f64,
    );
    c.set_source_surface(surface, 0.0, 0.0)?;
    c.paint()?;
    c.restore()?;
    Ok(())
}

fn draw_tab_icon(c: &Context, x: f64, y: f64, size: f64, active: bool) -> Result<()> {
    c.save()?;
    let radius = 4.0;
    if active {
        c.set_source_rgb(0.86, 0.86, 0.90);
    } else {
        c.set_source_rgb(0.66, 0.66, 0.70);
    }
    c.set_line_width(2.0);
    rounded_rect(c, x, y + size * 0.18, size, size * 0.66, radius);
    c.stroke()?;
    c.move_to(x + size * 0.22, y + size * 0.40);
    c.line_to(x + size * 0.78, y + size * 0.40);
    c.stroke()?;
    c.restore()?;
    Ok(())
}

fn rounded_rect(c: &Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0);
    c.new_sub_path();
    c.arc(
        x + w - r,
        y + r,
        r,
        (-90.0f64).to_radians(),
        0.0f64.to_radians(),
    );
    c.arc(
        x + w - r,
        y + h - r,
        r,
        0.0f64.to_radians(),
        90.0f64.to_radians(),
    );
    c.arc(
        x + r,
        y + h - r,
        r,
        90.0f64.to_radians(),
        180.0f64.to_radians(),
    );
    c.arc(
        x + r,
        y + r,
        r,
        180.0f64.to_radians(),
        270.0f64.to_radians(),
    );
    c.close_path();
}

fn damage(region: &Region, complete_redraw: bool) -> Vec<ClipRect> {
    if complete_redraw {
        vec![]
    } else {
        vec![ClipRect::new(
            0,
            region.left as u16,
            region.height as u16,
            (region.left + region.width) as u16,
        )]
    }
}

#[cfg(test)]
mod tests {
    use super::display_title;

    #[test]
    fn strips_site_names_from_titles() {
        assert_eq!(display_title("Rust in 100 Seconds — YouTube", "https://youtube.com/x"), "Rust in 100 Seconds");
        assert_eq!(display_title("Touch Bar design notes — Google Docs", "https://docs.google.com/d"), "Touch Bar design notes");
        assert_eq!(display_title("Gmail — Inbox (3)", "https://mail.google.com"), "Inbox (3)");
        assert_eq!(display_title("GitHub · tiny-dfr", "https://github.com"), "tiny-dfr");
        assert_eq!(display_title("Hacker News", "https://news.ycombinator.com"), "Hacker News");
        assert_eq!(display_title("Issues · hyprwm/Hyprland", "https://github.com"), "Issues · hyprwm/Hyprland");
        assert_eq!(display_title("", "https://a.b"), "https://a.b");
    }
}

/// Shorten `text` to `max_w` by dropping whole words from the middle, keeping
/// the first and last words ("Rust … mpsc"); falls back to a character cut.
pub(crate) fn word_middle_ellipsize(c: &Context, text: &str, max_w: f64) -> String {
    if theme::text_width(c, text) <= max_w {
        return text.to_string();
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut best: Option<(usize, String)> = None;
    for head in 1..words.len() {
        for tail in 1..words.len() - head + 1 {
            if head + tail >= words.len() {
                continue;
            }
            let candidate = format!("{} … {}", words[..head].join(" "), words[words.len() - tail..].join(" "));
            let kept = head + tail;
            if theme::text_width(c, &candidate) <= max_w && best.as_ref().is_none_or(|(k, _)| kept > *k) {
                best = Some((kept, candidate));
            }
        }
    }
    best.map(|(_, s)| s)
        .unwrap_or_else(|| crate::widgets::t3code::middle_ellipsize(c, text, max_w))
}
