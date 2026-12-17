use anyhow::Result;
use cairo::{Context, ImageSurface};
use drm::control::ClipRect;
use image::{imageops::FilterType, ImageReader};

use crate::action::Action;
use crate::config::Config;
use crate::store::{key, Store};
use crate::theme::{self, color, size, Align};
use crate::widgets::browser_tabs::rgba_to_cairo_surface;
use crate::widgets::button::{draw_image, try_load_image, ButtonImage};
use crate::widgets::Region;

const GAP: f64 = 12.0;
/// Width of one transport segment.
const SEGMENT_W: f64 = 96.0;
/// Album art is decoded once per URL and downscaled to this edge length.
const ART_CACHE_PX: u32 = 128;
/// Skip distance for video transport, µs.
const SKIP_US: f64 = 10_000_000.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum MediaPress {
    Previous,
    SkipBack,
    PlayPause,
    SkipForward,
    Next,
    Scrubber,
}

pub(crate) struct MediaWidget {
    pub(crate) changed: bool,
    active: Option<MediaPress>,
    /// The art URL last decoded, and its surface (None when it failed to load).
    art: Option<(String, Option<ImageSurface>)>,
    /// When set, touching the scrubber opens this layer (the scrub overlay)
    /// instead of seeking in place. Without it the widget *is* the scrubber.
    expand_layer: Option<String>,
    skip_icons: Option<(ButtonImage, ButtonImage)>,
    /// Width of the scrubber's time labels as last drawn: drawing and
    /// seeking share it, so the touch maps exactly onto the drawn rail.
    label_w: std::cell::Cell<(f64, f64)>,
    /// Draw the art tile. Off where it would only take rail from the scrubber.
    show_art: bool,
    /// A drag that began on the thumb: (finger x, media position) at the
    /// grab. It seeks relative to the grab, finely, instead of absolutely.
    fine: Option<(f64, f64)>,
    /// A touch in the band just outside the thumb's grab zone: a still tap
    /// jumps there (shown as an absolute preview), a drag scrubs finely.
    tap_pending: bool,
    /// When that touch landed: on long media a near-thumb jump needs a
    /// deliberate hold (TAP_DWELL) before release commits it.
    tap_since: Option<std::time::Instant>,
    /// Whether the pending jump was last drawn armed (repaint when it arms).
    tap_drawn_armed: std::cell::Cell<bool>,
    /// An absolute scrub's target, shown under the finger and committed on
    /// release, so a touch that lands off target can be corrected first.
    preview: Option<f64>,
    /// Player and track when the scrub began; a release after either
    /// changed seeks nothing.
    grab_media: Option<String>,
}

/// How long a near-thumb touch on long media must rest before its jump
/// will commit on release.
const TAP_DWELL: std::time::Duration = std::time::Duration::from_millis(300);

/// Fine scrubbing: microseconds of media per pixel of finger travel.
const FINE_US_PER_PX: f64 = 1_000_000.0;
/// The thumb and elapsed time while fine scrubbing.
const FINE_TINT: crate::theme::Rgb = crate::theme::rgb(0xa5, 0xd6, 0xff);
/// How far past the scrubber's well a finger may stray before the scrub is
/// abandoned.
const SLIDE_OFF_PX: f64 = 16.0;
/// Finger travel before a fine scrub has anything to commit.
const FINE_START_PX: f64 = 4.0;
/// How close to the thumb a touch must land to start a fine scrub.
const FINE_GRAB_PX: f64 = 32.0;

impl MediaWidget {
    pub(crate) fn new() -> MediaWidget {
        MediaWidget {
            changed: true,
            active: None,
            art: None,
            expand_layer: None,
            skip_icons: try_load_image("replay_10", None::<&str>, 36, 36)
                .and_then(|back| {
                    Ok((back, try_load_image("forward_10", None::<&str>, 36, 36)?))
                })
                .ok(),
            label_w: std::cell::Cell::new((80.0, 80.0)),
            show_art: true,
            fine: None,
            tap_pending: false,
            tap_since: None,
            tap_drawn_armed: std::cell::Cell::new(false),
            preview: None,
            grab_media: None,
        }
    }

    /// The scrubber alone, without the art tile: for long video, every pixel
    /// of rail counts.
    pub(crate) fn scrubber_without_art() -> MediaWidget {
        MediaWidget {
            show_art: false,
            ..MediaWidget::new()
        }
    }

    /// A compact widget whose scrubber opens `layer` rather than seeking.
    pub(crate) fn expanding_to(layer: impl Into<String>) -> MediaWidget {
        MediaWidget {
            expand_layer: Some(layer.into()),
            ..MediaWidget::new()
        }
    }

    fn scrub_mode(&self) -> bool {
        self.expand_layer.is_none()
    }

    pub(crate) fn needs_redraw(&self, store: &Store) -> bool {
        self.changed
            || (self.tap_pending && self.tap_armed() != self.tap_drawn_armed.get())
            || store.is_dirty(key::MEDIA_ACTIVE_TITLE).unwrap_or(false)
            || store.is_dirty(key::MEDIA_ACTIVE_ARTIST).unwrap_or(false)
            || store.is_dirty(key::MEDIA_ACTIVE_ART_URL).unwrap_or(false)
            || store.is_dirty(key::MEDIA_ACTIVE_POSITION).unwrap_or(false)
            || store.is_dirty(key::MEDIA_ACTIVE_LENGTH).unwrap_or(false)
            || store.is_dirty(key::MEDIA_ACTIVE_TRACK_ID).unwrap_or(false)
            || store.is_dirty(key::MEDIA_ACTIVE_STATUS).unwrap_or(false)
            || store.is_dirty(key::BROWSER_MEDIA_ACTIVE).unwrap_or(false)
    }

    /// Whether seeking can work: a known length and a track id (MPRIS
    /// seeks address the track by id).
    pub(crate) fn seekable(store: &Store) -> bool {
        store.number(key::MEDIA_ACTIVE_LENGTH).unwrap_or(0.0) > 0.0
            && !store.text(key::MEDIA_ACTIVE_TRACK_ID).unwrap_or("").is_empty()
    }

    fn media_identity(store: &Store) -> String {
        format!(
            "{}\u{1f}{}",
            store.text(key::MEDIA_ACTIVE_PLAYER).unwrap_or(""),
            store.text(key::MEDIA_ACTIVE_TRACK_ID).unwrap_or("")
        )
    }

    pub(crate) fn on_press(&mut self, x: f64, region: &Region, store: &Store) -> Option<Action> {
        // A new touch starts clean, whatever the last one left behind.
        self.fine = None;
        self.tap_pending = false;
        self.preview = None;
        self.grab_media = Some(Self::media_identity(store));
        let (_, (left, right), _) = self.layout(region, store);
        if let Some(layer) = &self.expand_layer {
            // The art tile and the title well both open the overlay, when
            // there's something to scrub.
            if x >= region.left && x <= right && Self::seekable(store) {
                return Some(Action::PushLayer(layer.clone()));
            }
        } else if self.show_art && x < left {
            // In the expanded view the art tile goes back, like ×.
            return Some(Action::PopLayer);
        } else if x >= left && x <= right && Self::seekable(store) {
            // Only a touch on (or just beside) the rail seeks; the time
            // labels at either end are not part of it.
            let (tl, tr) = self.track_span((left, right));
            if x < tl - 24.0 || x > tr + 24.0 {
                return None;
            }
            // On the thumb: a fine, relative scrub from where it is.
            let length = store.number(key::MEDIA_ACTIVE_LENGTH).unwrap_or(0.0);
            let pos = store.number(key::MEDIA_ACTIVE_POSITION).unwrap_or(0.0);
            if length > 0.0 {
                let thumb = tl + (tr - tl) * (pos / length).clamp(0.0, 1.0);
                // On a long film each rail pixel is many seconds: a narrow
                // grab zone, so a touch a little away from the thumb still
                // jumps there.
                let us_per_px = length / (tr - tl).max(1.0);
                let grab = if us_per_px > 4_000_000.0 { FINE_GRAB_PX / 2.0 } else { FINE_GRAB_PX };
                if (x - thumb).abs() <= grab {
                    // Nothing to commit until the finger deliberately moves:
                    // a still hold on the thumb must not rewind playback.
                    self.fine = Some((x, pos));
                    self.tap_pending = false;
                    self.preview = None;
                    self.active = Some(MediaPress::Scrubber);
                    self.changed = true;
                    return None;
                }
                // Just outside it (long media only, where a pixel is many
                // seconds): a still tap jumps to the spot, but any deliberate
                // drag becomes a fine scrub from the thumb, so a near miss
                // never forces a big jump.
                if grab < FINE_GRAB_PX && (x - thumb).abs() <= FINE_GRAB_PX * 1.5 {
                    if let Some(seek) = self.seek_from_x(x, region, store) {
                        self.fine = Some((x, pos));
                        self.tap_pending = true;
                        self.tap_since = Some(std::time::Instant::now());
                        self.preview = Some(seek);
                        self.active = Some(MediaPress::Scrubber);
                        self.changed = true;
                        return None;
                    }
                }
            }
            if let Some(seek) = self.seek_from_x(x, region, store) {
                self.active = Some(MediaPress::Scrubber);
                self.preview = Some(seek);
                self.changed = true;
                return None;
            }
        }
        let press = self.hit_control(x, region, store)?;
        self.active = Some(press);
        self.changed = true;
        Some(match press {
            MediaPress::Previous => Action::MediaPrevious,
            MediaPress::SkipBack => Action::MediaSeekBy(-SKIP_US),
            MediaPress::PlayPause => Action::MediaPlayPause,
            MediaPress::SkipForward => Action::MediaSeekBy(SKIP_US),
            MediaPress::Next => Action::MediaNext,
            MediaPress::Scrubber => unreachable!(),
        })
    }

    pub(crate) fn on_drag(&mut self, x: f64, region: &Region, store: &Store) -> Option<Action> {
        if matches!(self.active, Some(MediaPress::Scrubber)) {
            if self.grab_media.as_deref() != Some(Self::media_identity(store).as_str()) {
                // The track changed under the finger: stop scrubbing it.
                self.cancel();
                return None;
            }
            self.changed = true;
            let (_, well, _) = self.layout(region, store);
            if x < well.0 - SLIDE_OFF_PX || x > well.1 + SLIDE_OFF_PX {
                // Slid off onto × or the transport: abandon the scrub, and
                // the thumb returns to where playback is.
                self.cancel();
                return None;
            }
            if let Some((grab_x, grab_pos)) = self.fine {
                let still = (x - grab_x).abs() < FINE_START_PX;
                if still && (self.preview.is_none() || self.tap_pending) {
                    return None;
                }
                self.tap_pending = false;
                let length = store.number(key::MEDIA_ACTIVE_LENGTH).unwrap_or(0.0);
                // At most 1 s/px, and never coarser than half the rail's own
                // resolution (a short song's rail is already fine).
                let (tl, tr) = self.track_span(well);
                let gain = FINE_US_PER_PX.min(length / (tr - tl).max(1.0) * 0.5);
                // Previewed like an absolute scrub, committed on release, so
                // cancelling really leaves playback untouched.
                self.preview = Some((grab_pos + (x - grab_x) * gain).clamp(0.0, length.max(0.0)));
                return None;
            }
            self.preview = self.seek_from_x(x, region, store).or(self.preview);
            None
        } else {
            None
        }
    }

    /// Where the thumb is drawn (previews script touches relative to it).
    #[cfg(test)]
    pub(crate) fn thumb_x(&self, region: &Region, store: &Store) -> Option<f64> {
        let length = store.number(key::MEDIA_ACTIVE_LENGTH).ok().filter(|l| *l > 0.0)?;
        let pos = store.number(key::MEDIA_ACTIVE_POSITION).unwrap_or(0.0);
        let (_, well, _) = self.layout(region, store);
        let (tl, tr) = self.track_span(well);
        Some(tl + (tr - tl) * (pos / length).clamp(0.0, 1.0))
    }

    /// Whether a touch is scrubbing (absolutely or finely) right now.
    pub(crate) fn scrubbing(&self) -> bool {
        matches!(self.active, Some(MediaPress::Scrubber))
    }

    /// End a scrub without seeking: the scrubber left the bar, or the media
    /// changed under the finger.
    pub(crate) fn cancel(&mut self) {
        self.fine = None;
        self.tap_pending = false;
        self.preview = None;
        self.grab_media = None;
        if self.active.take().is_some() {
            self.changed = true;
        }
    }

    /// A pending near-thumb jump has been held long enough to commit.
    fn tap_armed(&self) -> bool {
        self.tap_since.is_some_and(|t| t.elapsed() >= TAP_DWELL)
    }

    pub(crate) fn on_release(&mut self, store: &Store) -> Option<Action> {
        let same_media = self.grab_media.take().as_deref() == Some(Self::media_identity(store).as_str());
        self.fine = None;
        if self.tap_pending && !self.tap_armed() {
            // A quick brush beside the thumb: too easy to mean nothing.
            self.preview = None;
        }
        self.tap_pending = false;
        if self.active.take().is_some() {
            self.changed = true;
        }
        // An absolute scrub lands where the finger lifted, if it's still the
        // same player and track.
        self.preview
            .take()
            .filter(|_| same_media && Self::seekable(store))
            .map(Action::MediaSeek)
    }

    /// Video (a browser tab, or a video player) gets ±10 s instead of
    /// previous / next.
    fn is_video(store: &Store) -> bool {
        store.bool(key::BROWSER_MEDIA_ACTIVE).unwrap_or(false)
            || ["vlc", "mpv", "celluloid"].iter().any(|p| {
                store
                    .text(key::MEDIA_ACTIVE_PLAYER)
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains(p)
            })
    }

    fn controls(&self, store: &Store) -> &'static [MediaPress] {
        if Self::is_video(store) && self.skip_icons.is_some() {
            &[MediaPress::SkipBack, MediaPress::PlayPause, MediaPress::SkipForward]
        } else {
            &[MediaPress::Previous, MediaPress::PlayPause, MediaPress::Next]
        }
    }

    fn hit_control(&self, x: f64, region: &Region, store: &Store) -> Option<MediaPress> {
        let (_, _, controls) = self.layout(region, store);
        controls
            .into_iter()
            .zip(self.controls(store))
            .find(|((left, right), _)| x >= *left && x <= *right)
            .map(|(_, press)| *press)
    }

    /// (art size, scrubber well span, one span per transport segment).
    fn layout(&self, region: &Region, store: &Store) -> (f64, (f64, f64), Vec<(f64, f64)>) {
        let (_, _, _, art_size) = theme::key_bounds(region);
        let art_size = if self.show_art { art_size } else { -GAP };
        let n = self.controls(store).len() as f64;
        let seg_w = SEGMENT_W.min(region.width * 0.12);
        let controls_start = region.left + region.width - seg_w * n;
        let scrub_left = region.left + art_size + GAP;
        let scrub_right = (controls_start - GAP).max(scrub_left + 1.0);
        let controls = (0..self.controls(store).len())
            .map(|i| {
                let left = controls_start + seg_w * i as f64;
                (left, left + seg_w)
            })
            .collect();
        (art_size, (scrub_left, scrub_right), controls)
    }

    /// Scrub mode's track inside the well, between the two times.
    /// The scrub rail between the two time labels.
    fn track_span(&self, (left, right): (f64, f64)) -> (f64, f64) {
        let (left_w, right_w) = self.label_w.get();
        // Room for the enlarged fine thumb at either end, clear of the labels.
        (left + 14.0 + left_w + 22.0, right - 14.0 - right_w - 22.0)
    }

    fn seek_from_x(&self, x: f64, region: &Region, store: &Store) -> Option<f64> {
        let length = store.number(key::MEDIA_ACTIVE_LENGTH).ok()?;
        if length <= 0.0 {
            return None;
        }
        let (_, well, _) = self.layout(region, store);
        let (left, right) = self.track_span(well);
        if right <= left {
            return None;
        }
        // Absolute finger position maps to media position, clamped at the ends.
        let pct = ((x - left) / (right - left)).clamp(0.0, 1.0);
        Some(length * pct)
    }

    pub(crate) fn draw(
        &mut self,
        c: &Context,
        _cfg: &Config,
        region: &Region,
        store: &Store,
        complete_redraw: bool,
    ) -> Result<Vec<ClipRect>> {
        if !complete_redraw {
            c.set_source_rgb(0.0, 0.0, 0.0);
            c.rectangle(region.left, 0.0, region.width.ceil(), region.height as f64);
            c.fill()?;
        }
        let (art_size, scrub, controls) = self.layout(region, store);
        if self.show_art {
            self.draw_art(c, region, art_size, store)?;
        }
        if self.scrub_mode() {
            self.draw_scrubber(c, region, scrub, store)?;
        } else {
            self.draw_progress(c, region, scrub, store)?;
        }
        self.draw_controls(c, region, &controls, store)?;
        self.changed = false;

        if complete_redraw {
            Ok(vec![])
        } else {
            Ok(vec![ClipRect::new(
                0,
                region.left as u16,
                region.height as u16,
                (region.left + region.width) as u16,
            )])
        }
    }

    fn draw_art(
        &mut self,
        c: &Context,
        region: &Region,
        art_size: f64,
        store: &Store,
    ) -> Result<()> {
        let (x, y, _, _) = theme::key_bounds(region);
        let url = store.text(key::MEDIA_ACTIVE_ART_URL).unwrap_or("");
        if self.art.as_ref().map(|(cached, _)| cached.as_str()) != Some(url) {
            let surface = file_url_to_path(url).and_then(|path| load_art(&path).ok());
            self.art = Some((url.to_string(), surface));
        }
        if let Some((_, Some(surface))) = &self.art {
            c.save()?;
            theme::rounded_rect(c, x, y, art_size, art_size, theme::RADIUS);
            c.clip();
            c.translate(x, y);
            c.scale(
                art_size / surface.width() as f64,
                art_size / surface.height() as f64,
            );
            c.set_source_surface(surface, 0.0, 0.0)?;
            c.paint()?;
            c.restore()?;
            return Ok(());
        }
        // No art: a neutral tile with a note, or a screen for video.
        theme::set(c, color::KEY);
        theme::rounded_rect(c, x, y, art_size, art_size, theme::RADIUS);
        c.fill()?;
        let (cx, cy) = (x + art_size / 2.0, y + art_size / 2.0);
        if Self::is_video(store) {
            draw_screen(c, cx, cy, art_size * 0.5);
        } else {
            draw_note(c, cx, cy, art_size * 0.5);
        }
        Ok(())
    }

    /// Compact: title and times in a key-shaped well, with a thin progress
    /// line along its bottom. Tapping it opens the scrub overlay.
    fn draw_progress(
        &self,
        c: &Context,
        region: &Region,
        (left, right): (f64, f64),
        store: &Store,
    ) -> Result<()> {
        let length = store.number(key::MEDIA_ACTIVE_LENGTH).unwrap_or(0.0);
        let pos = store.number(key::MEDIA_ACTIVE_POSITION).unwrap_or(0.0);
        let pct = if length > 0.0 {
            (pos / length).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let well = Region {
            left,
            width: right - left,
            height: region.height,
            y_shift: region.y_shift,
        };
        let (x, y, w, h) = theme::key_bounds(&well);
        theme::fill_key(c, &well, color::KEY);

        // Progress line: 4 px, inset, under the text, quieter than the
        // expanded scrubber's rail (this one opens it rather than seeking).
        let (px, pw) = (x + 16.0, w - 32.0);
        let py = y + h - 12.0;
        theme::set(c, theme::mix(color::KEY, color::TEXT, 0.32));
        theme::rounded_rect(c, px, py, pw, 4.0, 2.0);
        c.fill()?;
        if pct > 0.0 {
            theme::set(c, theme::mix(color::KEY, color::TEXT, 0.8));
            theme::rounded_rect(c, px, py, (pw * pct).max(4.0), 4.0, 2.0);
            c.fill()?;
        }

        // Text sits in the band above the line.
        let text_band = Region {
            left: well.left,
            width: well.width,
            height: (well.height as f64 - 10.0) as i32,
            y_shift: well.y_shift,
        };
        c.save()?;
        theme::use_mono(c);
        c.set_font_size(size::SMALL);
        let times = if length > 0.0 {
            format_time_pair(pos, length)
        } else {
            String::new()
        };
        // A disclosure chevron says the well opens the scrubber rather than
        // seeking where it's touched.
        let disclose = if self.expand_layer.is_some() && Self::seekable(store) { 28.0 } else { 0.0 };
        let times_w = theme::text_width(c, &times);
        theme::draw_text(c, &text_band, px, pw - disclose, &times, color::TEXT_2, Align::Right);
        c.restore()?;
        if disclose > 0.0 {
            let cy = text_band.y_shift + text_band.height as f64 / 2.0;
            crate::widgets::t3code::chevron(c, px + pw - 8.0, cy, color::TEXT_2);
        }

        let title = clean_media_title(store.text(key::MEDIA_ACTIVE_TITLE).unwrap_or(""));
        let title = title.as_str();
        let title = if title.is_empty() { "Nothing playing" } else { title };
        c.save()?;
        let room = (pw - disclose - times_w - 24.0).max(1.0);
        let title = theme::clamp(c, title, room, size::LABEL - 2.0);
        theme::draw_text(c, &text_band, px, room, &title, color::TEXT, Align::Left);
        // The artist after a middle dot, dropped first when space runs out.
        let artist = store.text(key::MEDIA_ACTIVE_ARTIST).unwrap_or("").trim();
        let title_w = theme::text_width(c, &title);
        if !artist.is_empty() && !title.ends_with('…') {
            c.set_font_size(size::SMALL + 1.0);
            let artist = format!("  ·  {artist}");
            let left = room - title_w;
            if theme::text_width(c, &artist) <= left {
                theme::draw_text(c, &text_band, px + title_w, left, &artist, color::TEXT_2, Align::Left);
            }
        }
        c.restore()?;
        Ok(())
    }

    /// Scrub overlay: the well becomes a slider — elapsed time, a thick track
    /// with a round thumb under the finger, and the total.
    fn draw_scrubber(
        &self,
        c: &Context,
        region: &Region,
        well_span: (f64, f64),
        store: &Store,
    ) -> Result<()> {
        let length = store.number(key::MEDIA_ACTIVE_LENGTH).unwrap_or(0.0);
        let pos = self
            .preview
            .unwrap_or_else(|| store.number(key::MEDIA_ACTIVE_POSITION).unwrap_or(0.0));
        let pct = if length > 0.0 {
            (pos / length).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let well = Region {
            left: well_span.0,
            width: well_span.1 - well_span.0,
            height: region.height,
            y_shift: region.y_shift,
        };
        let (x, y, w, h) = theme::key_bounds(&well);
        theme::fill_key(c, &well, color::WELL);
        theme::set(c, color::KEY);
        c.set_line_width(1.5);
        theme::rounded_rect(c, x + 0.75, y + 0.75, w - 1.5, h - 1.5, theme::RADIUS);
        c.stroke()?;

        let with_hours = length >= 3.6e9;
        let secs = |us: f64| (us / 1_000_000.0).max(0.0).round() as u64;
        c.save()?;
        theme::use_mono(c);
        c.set_font_size(size::SMALL);
        // Sized to this media's own duration format ("4:03" vs "2:49:00"),
        // The right label also fits a fine scrub's signed offset ("+0:12"),
        // so it never crowds the rail; the elapsed side needs no sign.
        let left_w = theme::text_width(c, &format_time(secs(length), with_hours)).ceil();
        let right_w = left_w
            .max(theme::text_width(c, &format!("+{}", format_time(secs(length), with_hours))).ceil());
        self.label_w.set((left_w, right_w));
        // A pending tap previews like an absolute scrub until it moves.
        let fine_state = self.fine.filter(|_| !self.tap_pending);
        let elapsed_tint = if fine_state.is_some() { FINE_TINT } else { color::TEXT };
        theme::draw_text(c, &well, x + 14.0, left_w, &format_time(secs(pos), with_hours), elapsed_tint, Align::Left);
        // While fine scrubbing, the duration gives way to how far this grab
        // has moved, in the fine tint: "+0:12".
        let (right_text, right_tint) = match fine_state {
            Some((_, grab_pos)) => {
                let delta = pos - grab_pos;
                let sign = if delta < 0.0 { "−" } else { "+" };
                (format!("{sign}{}", format_time(secs(delta.abs()), secs(delta.abs()) >= 3600)), FINE_TINT)
            }
            // An absolute scrub shows the jump it would make, so a long
            // seek is explicit before release (neutral, unlike fine blue).
            None => match self.preview {
                Some(target) if matches!(self.active, Some(MediaPress::Scrubber)) => {
                    let delta = target - store.number(key::MEDIA_ACTIVE_POSITION).unwrap_or(0.0);
                    let sign = if delta < 0.0 { "−" } else { "+" };
                    // A near-thumb jump not yet held long enough: dim.
                    let tint = if self.tap_pending && !self.tap_armed() { color::TEXT_DIM } else { color::TEXT };
                    (format!("{sign}{}", format_time(secs(delta.abs()), secs(delta.abs()) >= 3600)), tint)
                }
                _ => (format_time(secs(length), with_hours), color::TEXT_2),
            },
        };
        theme::draw_text(c, &well, x + w - 14.0 - right_w, right_w, &right_text, right_tint, Align::Right);
        c.restore()?;

        let (tl, tr) = self.track_span(well_span);
        let cy = y + h / 2.0;
        let th = 8.0;
        theme::set(c, color::TRACK);
        theme::rounded_rect(c, tl, cy - th / 2.0, tr - tl, th, th / 2.0);
        c.fill()?;
        let knob_x = tl + (tr - tl) * pct;
        theme::set(c, color::TEXT);
        theme::rounded_rect(c, tl, cy - th / 2.0, (knob_x - tl).max(th), th, th / 2.0);
        c.fill()?;
        if !Self::seekable(store) {
            // Progress only: no thumb to grab when seeking can't work.
            return Ok(());
        }
        let scrubbing = matches!(self.active, Some(MediaPress::Scrubber));
        // Fine scrubbing: a larger, pale-blue thumb says the drag is precise.
        let fine = self.fine.is_some() && !self.tap_pending;
        let r = if fine { 18.0 } else if scrubbing { 15.0 } else { 13.0 };
        // Long media: a faint halo marks the thumb's fine-grab zone, since
        // each rail pixel there is many seconds.
        let us_per_px = length / (tr - tl).max(1.0);
        if let (true, Some((_, from))) = (self.tap_pending, self.fine) {
            // A pending tap-to-jump: a hollow ghost where playback is, so it
            // reads as "jump from here to there", not a drag in progress.
            let ghost_x = tl + (tr - tl) * (from / length.max(1.0)).clamp(0.0, 1.0);
            theme::set(c, theme::mix(color::WELL, color::TEXT, 0.55));
            c.set_line_width(2.0);
            c.new_sub_path();
            c.arc(ghost_x, cy, 11.0, 0.0, std::f64::consts::TAU);
            c.stroke()?;
        }
        c.arc(knob_x, cy, r + 2.0, 0.0, std::f64::consts::TAU);
        c.set_source_rgb(0.0, 0.0, 0.0);
        c.fill()?;
        theme::set(c, if fine { FINE_TINT } else { color::TEXT });
        c.arc(knob_x, cy, r, 0.0, std::f64::consts::TAU);
        c.fill()?;
        let armed = self.tap_armed();
        self.tap_drawn_armed.set(armed);
        if self.tap_pending && !armed {
            // Not yet held long enough to jump: a hollow target thumb.
            c.set_source_rgb(0.0, 0.0, 0.0);
            c.arc(knob_x, cy, r - 4.0, 0.0, std::f64::consts::TAU);
            c.fill()?;
        }
        if !scrubbing && us_per_px > 4_000_000.0 {
            // Its outer edge is exactly where fine grabbing stops.
            theme::set(c, theme::mix(color::WELL, FINE_TINT, 0.45));
            c.set_line_width(1.5);
            c.new_sub_path();
            c.arc(knob_x, cy, FINE_GRAB_PX / 2.0 - 0.75, 0.0, std::f64::consts::TAU);
            c.stroke()?;
        }
        Ok(())
    }

    /// Transport as one segmented control: a single key with hairline
    /// dividers, each segment lit while pressed.
    fn draw_controls(
        &self,
        c: &Context,
        region: &Region,
        controls: &[(f64, f64)],
        store: &Store,
    ) -> Result<()> {
        let (Some(first), Some(last)) = (controls.first(), controls.last()) else {
            return Ok(());
        };
        let group = Region {
            left: first.0,
            width: last.1 - first.0,
            height: region.height,
            y_shift: region.y_shift,
        };
        let (_, y, _, h) = theme::key_bounds(&group);
        theme::fill_key(c, &group, color::KEY);
        let playing = store.text(key::MEDIA_ACTIVE_STATUS).unwrap_or("") == "Playing";
        for (i, ((left, right), press)) in controls.iter().zip(self.controls(store)).enumerate() {
            if self.active == Some(*press) {
                c.save()?;
                let (gx, gy, gw, gh) = theme::key_bounds(&group);
                theme::rounded_rect(c, gx, gy, gw, gh, theme::RADIUS);
                c.clip();
                theme::set(c, color::KEY_PRESSED);
                c.rectangle(*left, y, right - left, h);
                c.fill()?;
                c.restore()?;
            }
            if i > 0 {
                theme::set(c, (0.0, 0.0, 0.0));
                c.rectangle(left - 1.0, y + 12.0, 2.0, h - 24.0);
                c.fill()?;
            }
            theme::set(c, color::TEXT);
            match (press, &self.skip_icons) {
                (MediaPress::SkipBack, Some((back, _))) | (MediaPress::SkipForward, Some((_, back))) => {
                    let icon = 36.0;
                    let ix = left + ((right - left - icon) / 2.0).round();
                    let iy = y + ((h - icon) / 2.0).round();
                    draw_image(c, back, ix, iy, icon, icon);
                }
                _ => {
                    let idx = match press {
                        MediaPress::Previous => 0,
                        MediaPress::PlayPause => 1,
                        _ => 2,
                    };
                    draw_media_icon(c, idx, playing, *left, y, right - left, h)?;
                }
            }
        }
        Ok(())
    }
}

/// A browser video's title without the site suffix ("… — YouTube").
pub(crate) fn clean_media_title(title: &str) -> String {
    // A file name as title ("Interstellar (2014).mkv"): drop the extension.
    const EXTENSIONS: [&str; 8] = [".mkv", ".mp4", ".avi", ".webm", ".mov", ".m4v", ".mp3", ".flac"];
    if let Some(ext) = EXTENSIONS.iter().find(|e| title.to_lowercase().ends_with(*e)) {
        return title[..title.len() - ext.len()].to_string();
    }
    const SITES: [&str; 5] = ["YouTube", "Vimeo", "Twitch", "Netflix", "Dailymotion"];
    for sep in [" — ", " – ", " - ", " | "] {
        if let Some((head, site)) = title.rsplit_once(sep) {
            if SITES.contains(&site.trim()) && !head.trim().is_empty() {
                return head.trim().to_string();
            }
        }
    }
    title.to_string()
}

/// A small screen with a play triangle: "video", for art-less video.
fn draw_screen(c: &Context, cx: f64, cy: f64, size: f64) {
    theme::set(c, color::TEXT);
    let (w, h) = (size * 1.1, size * 0.8);
    c.set_line_width(2.5);
    theme::rounded_rect(c, cx - w / 2.0, cy - h / 2.0, w, h, 4.0);
    c.stroke().unwrap();
    let t = size * 0.32;
    c.move_to(cx - t * 0.4, cy - t / 2.0);
    c.line_to(cx - t * 0.4, cy + t / 2.0);
    c.line_to(cx + t * 0.5, cy);
    c.close_path();
    c.fill().unwrap();
}

/// A beamed eighth note centred on (`cx`, `cy`), `size` px tall.
fn draw_note(c: &Context, cx: f64, cy: f64, size: f64) {
    theme::set(c, color::TEXT);
    let head_r = size * 0.16;
    let stem_x = cx + size * 0.12;
    let head_y = cy + size * 0.3;
    c.save().unwrap();
    c.translate(stem_x - head_r * 0.9, head_y);
    c.scale(1.25, 1.0);
    c.arc(0.0, 0.0, head_r, 0.0, std::f64::consts::TAU);
    c.restore().unwrap();
    c.fill().unwrap();
    c.rectangle(stem_x - 1.5, cy - size * 0.45, 3.0, size * 0.75);
    c.fill().unwrap();
    c.move_to(stem_x, cy - size * 0.45);
    c.line_to(stem_x + size * 0.3, cy - size * 0.25);
    c.line_to(stem_x + size * 0.3, cy - size * 0.12);
    c.line_to(stem_x, cy - size * 0.3);
    c.close_path();
    c.fill().unwrap();
}

fn draw_media_icon(
    c: &Context,
    idx: usize,
    playing: bool,
    left: f64,
    top: f64,
    width: f64,
    height: f64,
) -> Result<()> {
    let cx = left + width / 2.0;
    let cy = top + height / 2.0;
    let size = height * 0.40;
    match idx {
        // Previous / next track: a bar and a triangle (⏮ ⏭), distinct from
        // the circular ±10 s seek arrows used for video.
        0 => {
            let (bar, gap, tri) = (size * 0.16, size * 0.06, size * 0.8);
            let left = cx - (bar + gap + tri) / 2.0;
            theme::rounded_rect(c, left, cy - size / 2.0, bar, size, 1.5);
            c.fill()?;
            draw_triangle(c, left + bar + gap + tri, cy, -tri, size)?;
        }
        1 if playing => {
            let bar_w = size * 0.24;
            let gap = size * 0.2;
            let total = bar_w * 2.0 + gap;
            theme::rounded_rect(c, cx - total / 2.0, cy - size * 0.5, bar_w, size, 2.0);
            theme::rounded_rect(c, cx - total / 2.0 + bar_w + gap, cy - size * 0.5, bar_w, size, 2.0);
            c.fill()?;
        }
        1 => draw_triangle(c, cx - size * 0.36, cy, size * 0.84, size)?,
        _ => {
            let (bar, gap, tri) = (size * 0.16, size * 0.06, size * 0.8);
            let left = cx - (bar + gap + tri) / 2.0;
            draw_triangle(c, left, cy, tri, size)?;
            theme::rounded_rect(c, left + tri + gap, cy - size / 2.0, bar, size, 1.5);
            c.fill()?;
        }
    }
    Ok(())
}

fn draw_triangle(c: &Context, x: f64, y: f64, width: f64, height: f64) -> Result<()> {
    c.move_to(x, y - height / 2.0);
    c.line_to(x, y + height / 2.0);
    c.line_to(x + width, y);
    c.close_path();
    c.fill()?;
    Ok(())
}

fn format_time_pair(position_us: f64, length_us: f64) -> String {
    let position = (position_us / 1_000_000.0).max(0.0).round() as u64;
    let length = (length_us / 1_000_000.0).max(0.0).round() as u64;
    let with_hours = position >= 3600 || length >= 3600;
    format!(
        "{} / {}",
        format_time(position, with_hours),
        format_time(length, with_hours)
    )
}

fn format_time(seconds: u64, with_hours: bool) -> String {
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    let s = seconds % 60;
    if with_hours {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Decode the art behind a `file://` URL, if any.
pub(crate) fn load_art_url(url: &str) -> Option<ImageSurface> {
    file_url_to_path(url).and_then(|path| load_art(&path).ok())
}

/// `file://` URL to a filesystem path, percent-decoding escapes (VLC escapes
/// spaces and non-ASCII in its art cache paths).
fn file_url_to_path(url: &str) -> Option<String> {
    let encoded = url.strip_prefix("file://")?.as_bytes();
    let mut out = Vec::with_capacity(encoded.len());
    let mut i = 0;
    while i < encoded.len() {
        let hex = encoded
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (encoded[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Decode PNG/JPEG art and downscale it to the cache size.
fn load_art(path: &str) -> Result<ImageSurface> {
    let image = ImageReader::open(path)?
        .with_guessed_format()?
        .decode()?
        .resize(ART_CACHE_PX, ART_CACHE_PX, FilterType::Triangle)
        .into_rgba8();
    rgba_to_cairo_surface(image.as_raw(), image.width(), image.height())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_url_to_path_percent_decodes() {
        assert_eq!(
            file_url_to_path("file:///home/u/.cache/vlc/art/My%20Album/art.jpg").as_deref(),
            Some("/home/u/.cache/vlc/art/My Album/art.jpg")
        );
        assert_eq!(file_url_to_path("https://x/a.png"), None);
        assert_eq!(file_url_to_path("file:///a%2").as_deref(), Some("/a%2"));
    }
}
