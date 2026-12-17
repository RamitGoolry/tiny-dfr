//! The always-visible edge keys: system levels, now playing, tabs.
use cairo::{Context, ImageSurface};

use crate::action::Action;
use crate::store::{key, Store};
use crate::theme::{self, color, size, Align};
use crate::widgets::button::{draw_image, try_load_image, ButtonImage};
use crate::widgets::{ButtonBackend, Region};

/// An icon key that opens a level slider, with the level as a number.
pub(crate) struct LevelButton {
    icon: Option<ButtonImage>,
    level_key: &'static str,
    slider: &'static str,
}

impl LevelButton {
    pub(crate) fn new(icon: &str, level_key: &'static str, slider: &'static str) -> LevelButton {
        LevelButton {
            icon: try_load_image(icon, None::<&str>, 36, 36)
                .inspect_err(|err| eprintln!("level button icon: {err:#}"))
                .ok(),
            level_key,
            slider,
        }
    }
}

impl ButtonBackend for LevelButton {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let icon = 30.0;
        let gap = 8.0;
        c.save().unwrap();
        c.set_font_size(size::LABEL - 2.0);
        let value = store
            .number(self.level_key)
            .map(|l| format!("{:.0}", (l.clamp(0.0, 1.0) * 100.0).round()))
            .unwrap_or_default();
        // Size the group for "100" so the icon doesn't shift as the level moves.
        let value_w = theme::text_width(c, "100");
        let total = icon + if value.is_empty() { 0.0 } else { gap + value_w };
        let x = r.left + ((r.width - total) / 2.0).round();
        let y = r.y_shift + ((r.height as f64 - icon) / 2.0).round();
        if let Some(image) = &self.icon {
            draw_image(c, image, x, y, icon, icon);
        }
        if !value.is_empty() {
            // Centred in the three-digit column, so "45" isn't left-heavy.
            theme::draw_text(c, r, x + icon + gap, value_w, &value, color::TEXT, Align::Center);
        }
        c.restore().unwrap();
    }

    fn on_press(&mut self, _store: &Store) -> Option<Action> {
        Some(Action::OpenModal(self.slider.to_string()))
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        store.is_dirty(self.level_key).unwrap_or(false)
    }
}

/// Now playing, from anywhere: art and title; opens the media
/// overlay.
pub(crate) struct NowPlayingButton {
    art: std::cell::RefCell<Option<(String, Option<ImageSurface>)>>,
}

impl NowPlayingButton {
    pub(crate) fn new() -> NowPlayingButton {
        NowPlayingButton {
            art: std::cell::RefCell::new(None),
        }
    }
}

impl ButtonBackend for NowPlayingButton {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let url = store.text(key::MEDIA_ACTIVE_ART_URL).unwrap_or("");
        let mut art = self.art.borrow_mut();
        if art.as_ref().map(|(u, _)| u.as_str()) != Some(url) {
            *art = Some((url.to_string(), crate::widgets::media::load_art_url(url)));
        }
        let edge = 30.0;
        let x = r.left + 8.0;
        let y = r.y_shift + ((r.height as f64 - edge) / 2.0).round();
        match art.as_ref().and_then(|(_, s)| s.as_ref()) {
            Some(surface) => {
                c.save().unwrap();
                theme::rounded_rect(c, x, y, edge, edge, 6.0);
                c.clip();
                c.translate(x, y);
                c.scale(edge / surface.width() as f64, edge / surface.height() as f64);
                c.set_source_surface(surface, 0.0, 0.0).unwrap();
                c.paint().unwrap();
                c.restore().unwrap();
            }
            None => {
                theme::set(c, color::TRACK);
                theme::rounded_rect(c, x, y, edge, edge, 6.0);
                c.fill().unwrap();
            }
        }
        // Title after the art; play/pause is its own key beside this one.
        let tx = x + edge + 10.0;
        // A disclosure chevron: this key opens the media overlay.
        let cy = r.y_shift + r.height as f64 / 2.0;
        crate::widgets::t3code::chevron(c, r.left + r.width - 16.0, cy, color::TEXT_2);
        let room = r.left + r.width - 34.0 - tx;
        let title = crate::widgets::media::clean_media_title(store.text(key::MEDIA_ACTIVE_TITLE).unwrap_or(""));
        let title = title.as_str();
        if room > 30.0 && !title.is_empty() {
            c.save().unwrap();
            // Shrink a little to fit whole, but never below 22 px.
            c.set_font_size(size::SMALL);
            let title = if theme::text_width(c, title) <= room {
                title.to_string()
            } else {
                // Shrink toward 21 px to fit whole; below that, ellipsize.
                let shrunk = (size::SMALL * room / theme::text_width(c, title)).floor().max(size::CAPTION + 1.0);
                theme::clamp(c, title, room, shrunk)
            };
            theme::draw_text(c, r, tx, room, &title, color::TEXT, Align::Left);
            c.restore().unwrap();
        }
    }

    fn on_press(&mut self, _store: &Store) -> Option<Action> {
        Some(Action::PushLayer("media-overlay".to_string()))
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        store.is_dirty(key::MEDIA_ACTIVE_STATUS).unwrap_or(false)
            || store.is_dirty(key::MEDIA_ACTIVE_ART_URL).unwrap_or(false)
            || store.is_dirty(key::MEDIA_ACTIVE_TITLE).unwrap_or(false)
    }
}

/// A stacked-tabs glyph with the open-tab count; opens the all-tabs overlay.
pub(crate) struct TabsButton;

impl ButtonBackend for TabsButton {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let count = store.number(key::BROWSER_TABS_COUNT).unwrap_or(0.0) as usize;
        let count = if count > 0 { count.to_string() } else { String::new() };
        crate::widgets::browser_tabs::draw_tabs_count(c, r, &count);
    }

    fn on_press(&mut self, _store: &Store) -> Option<Action> {
        Some(Action::PushLayer("browser-tabs-overlay".to_string()))
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        store.is_dirty(key::BROWSER_TABS_COUNT).unwrap_or(false)
    }
}

/// Play / pause for whatever is playing, beside the now-playing key.
pub(crate) struct MediaPlayPauseButton;

impl ButtonBackend for MediaPlayPauseButton {
    fn draw_content(&self, c: &Context, r: &Region, store: &Store) {
        let playing = store.text(key::MEDIA_ACTIVE_STATUS).unwrap_or("") == "Playing";
        let (glyph_w, gh) = (18.0, 20.0);
        let gx = r.left + ((r.width - glyph_w) / 2.0).round();
        let cy = r.y_shift + r.height as f64 / 2.0;
        theme::set(c, color::TEXT);
        if playing {
            let bar = 6.0;
            theme::rounded_rect(c, gx, cy - gh / 2.0, bar, gh, 1.5);
            theme::rounded_rect(c, gx + glyph_w - bar, cy - gh / 2.0, bar, gh, 1.5);
        } else {
            c.move_to(gx + 1.0, cy - gh / 2.0);
            c.line_to(gx + 1.0, cy + gh / 2.0);
            c.line_to(gx + glyph_w + 1.0, cy);
            c.close_path();
        }
        c.fill().unwrap();
    }

    fn on_press(&mut self, _store: &Store) -> Option<Action> {
        Some(Action::MediaPlayPause)
    }

    fn on_release(&mut self, _store: &Store) -> Option<Action> {
        None
    }

    fn needs_redraw(&self, store: &Store) -> bool {
        store.is_dirty(key::MEDIA_ACTIVE_STATUS).unwrap_or(false)
    }
}
