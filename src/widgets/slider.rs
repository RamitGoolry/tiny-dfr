use crate::action::Action;
use crate::store::{key, StateKey};
use crate::theme::{self, color, size, Align};
use crate::widgets::button::{draw_image, try_load_image, ButtonImage};
use crate::widgets::{Region, SliderBackend};
use cairo::Context;
use drm::control::ClipRect;
use std::time::{Duration, Instant};

/// The slider track occupies this band of the bar's long axis (fractions). A
/// short, right-of-centre strip rather than the whole bar, so a full traverse of
/// the visible track covers the full 0.0..=1.0 range — drastic changes need only
/// a short swipe.
const SLIDER_TRACK_START: f64 = 0.60;
const SLIDER_TRACK_END: f64 = 0.90;

/// Where the track is drawn: exactly the drag band, so the knob stays under
/// the finger (a wider drawn track made the knob outrun it).
const DRAW_TRACK_START: f64 = SLIDER_TRACK_START;
const DRAW_TRACK_END: f64 = SLIDER_TRACK_END;
/// The small low/high icons at the track ends.
const END_ICON: f64 = 36.0;
/// The low-end mark is drawn smaller, so the two ends differ at a glance.
const END_ICON_LOW: f64 = 28.0;
/// Room for the value, left of the track.
const VALUE_W: f64 = 96.0;

/// Brightness slider effect: pushes the level to the display backlight and binds
/// its initial value to the App-owned Store on grab.
pub(crate) struct BrightnessSlider;

impl SliderBackend for BrightnessSlider {
    fn key(&self) -> StateKey {
        StateKey::new(key::HARDWARE_BRIGHTNESS).expect("built-in Store key must be valid")
    }
    fn apply(&self, level: f64) -> Action {
        Action::SetBrightness(level)
    }
    fn title(&self) -> &'static str {
        "Brightness"
    }
    fn end_icons(&self) -> (&'static str, &'static str) {
        ("brightness_low", "brightness_high")
    }
}

/// Keyboard-illumination slider effect: pushes the level to the keyboard
/// backlight LED and binds its current value through the Store on grab.
pub(crate) struct KbdIllumSlider;

impl SliderBackend for KbdIllumSlider {
    fn key(&self) -> StateKey {
        StateKey::new(key::HARDWARE_KBD_ILLUM).expect("built-in Store key must be valid")
    }
    fn apply(&self, level: f64) -> Action {
        Action::SetKbdIllum(level)
    }
    fn title(&self) -> &'static str {
        "Keyboard"
    }
    fn end_icons(&self) -> (&'static str, &'static str) {
        ("backlight_low", "backlight_high")
    }
}

/// Volume slider effect: pushes the level to PipeWire and binds its current value
/// through the Store on grab.
pub(crate) struct VolumeSlider;

impl SliderBackend for VolumeSlider {
    fn key(&self) -> StateKey {
        StateKey::new(key::AUDIO_VOLUME).expect("built-in Store key must be valid")
    }
    fn apply(&self, level: f64) -> Action {
        Action::SetVolume(level)
    }
    fn title(&self) -> &'static str {
        "Volume"
    }
    fn end_icons(&self) -> (&'static str, &'static str) {
        ("volume_off", "volume_up")
    }
}

/// A full-bar slider widget: tap-and-hold a trigger button to expand into it,
/// drag to set, release to collapse. Holds the shared drag UI only — the touch
/// The level for a finger at `x` after grabbing at `grab_x` with `grab_level`.
///
/// A full track-band swipe spans the whole range. But the grab usually starts
/// on the volume/brightness key near the right edge, with little bar left to
/// the right: so each direction's gain rises as needed for the bar's edge to
/// reach 100% (right) or the band's far side to reach 0% (left).
fn drag_level(grab_x: f64, grab_level: f64, x: f64, width: f64) -> f64 {
    const EDGE_MARGIN: f64 = 12.0;
    // A finger settling on the glass doesn't move the level.
    const DEAD_ZONE: f64 = 5.0;
    let band_w = width * (SLIDER_TRACK_END - SLIDER_TRACK_START);
    let raw = x - grab_x;
    // A deliberate push into the bar's last few pixels means "all the way",
    // however little room the grab left.
    if raw > DEAD_ZONE && x >= width - EDGE_MARGIN {
        return 1.0;
    }
    let dx = raw.signum() * (raw.abs() - DEAD_ZONE).max(0.0);
    let gain = if dx >= 0.0 {
        let room = (width - EDGE_MARGIN - grab_x - DEAD_ZONE).max(20.0);
        (1.0 / band_w).max((1.0 - grab_level) / room)
    } else {
        let room = (grab_x - width * SLIDER_TRACK_START + EDGE_MARGIN - DEAD_ZONE).max(20.0);
        (1.0 / band_w).max(grab_level / room)
    };
    (grab_level + dx * gain).clamp(0.0, 1.0)
}

/// dispatch anchors the grab, feeds drag deltas in, and pushes the level to the
/// backend (which decides the effect).
pub(crate) struct Slider {
    pub(crate) backend: Box<dyn SliderBackend>,
    ends: Option<(ButtonImage, ButtonImage)>,
    /// Current level, 0.0..=1.0.
    level: f64,
    /// (grab_x in device coords, grab_level) recorded on entry; None when idle.
    grab: Option<(f64, f64)>,
    pub(crate) changed: bool,
    /// Level at the last draw, so a partial redraw only damages the strip the
    /// fill edge moved across (full-panel damage is ~1s on appletbdrm; small ~1ms).
    drawn_level: f64,
    /// Time of the last repaint, to throttle the fill to ~30fps — the device can't
    /// take a push per drag sample.
    last_draw: Instant,
    /// A level change the throttle held back; drawn at the next frame
    /// deadline even if the finger stops moving.
    pending: bool,
}

impl Slider {
    pub(crate) fn new(backend: Box<dyn SliderBackend>) -> Slider {
        let (low, high) = backend.end_icons();
        let ends = try_load_image(low, None::<&str>, END_ICON as i32, END_ICON as i32)
            .and_then(|l| {
                Ok((l, try_load_image(high, None::<&str>, END_ICON as i32, END_ICON as i32)?))
            })
            .ok();
        Slider {
            backend,
            ends,
            level: 0.0,
            grab: None,
            changed: true,
            drawn_level: 0.0,
            last_draw: Instant::now(),
            pending: false,
        }
    }
    /// Begin a drag: anchor at the current touch x and the current level so the
    /// fill tracks relative to where you grabbed (no jump to the finger).
    pub(crate) fn grab(&mut self, x: f64, level: f64) {
        self.grab = Some((x, level));
        self.level = level;
        self.changed = true;
    }
    /// Update from the current touch x; returns the new level so the caller can
    /// push it to the backend. `width` is the bar's long-axis length.
    pub(crate) fn drag(&mut self, x: f64, width: f64) -> f64 {
        if let Some((gx, gl)) = self.grab {
            // Divide the finger offset by the band width (not the full bar) so a
            // full-band swipe spans the whole range — the sensitivity win.
            let new = drag_level(gx, gl, x, width);
            if (new - self.level).abs() > f64::EPSILON {
                self.level = new;
                // Throttle repaints to ~30fps; brightness still updates every frame
                // (the caller applies `level` directly), only the fill is limited.
                if self.last_draw.elapsed() >= Duration::from_millis(33) {
                    self.changed = true;
                } else {
                    self.pending = true;
                }
            }
        }
        self.level
    }
    /// Whether a repaint is due: a change, or a held-back one whose frame
    /// deadline has passed.
    pub(crate) fn needs_paint(&self) -> bool {
        self.changed || (self.pending && self.last_draw.elapsed() >= Duration::from_millis(33))
    }

    pub(crate) fn release(&mut self) {
        self.grab = None;
    }
    /// The level to draw: the live drag level, else the backend's stored one.
    pub(crate) fn sync_level(&mut self, level: f64) {
        if self.grab.is_none() && (level - self.level).abs() > f64::EPSILON {
            self.level = level.clamp(0.0, 1.0);
            self.changed = true;
        }
    }

    /// Draw into the already-rotated layer context: icon and name on the
    /// left, a wide track with a white fill and round knob, and the value as a
    /// percentage on the right. Drag frames repaint only the track band.
    pub(crate) fn draw(
        &mut self,
        c: &Context,
        width: i32,
        height: i32,
        complete_redraw: bool,
    ) -> Vec<ClipRect> {
        let w = width as f64;
        let h = height as f64;
        let tx = w * DRAW_TRACK_START;
        let track_w = w * (DRAW_TRACK_END - DRAW_TRACK_START);
        let track_h = 8.0;
        let ty = (h - track_h) / 2.0;
        let knob_r = 17.0;
        let fill_w = (track_w * self.level).clamp(0.0, track_w);
        let region = Region {
            left: 0.0,
            width: w,
            height,
            y_shift: 0.0,
        };

        if complete_redraw {
            c.set_source_rgb(0.0, 0.0, 0.0);
            c.paint().unwrap();
            // Icon + name, just left of the track so the control reads as
            // one group. The track sits at the right on purpose: it starts
            // under the key the finger pressed, so a drag stays short.
            c.save().unwrap();
            c.set_font_size(size::LABEL);
            let title = self.backend.title();
            // The value box is right-aligned; leave ~36 px between title and
            // the widest value ("100%").
            let group_end = tx - knob_r - 14.0 - END_ICON - 24.0 - VALUE_W - 36.0 + 30.0;
            let title_x = group_end - theme::text_width(c, title);
            theme::draw_text(c, &region, title_x, 0.0, title, color::TEXT, Align::Left);
            c.restore().unwrap();
            // Dim low / high marks just outside the track ends.
            if let Some((low, high)) = &self.ends {
                c.push_group();
                draw_image(
                    c,
                    low,
                    tx - knob_r - 14.0 - (END_ICON + END_ICON_LOW) / 2.0,
                    (h - END_ICON_LOW) / 2.0,
                    END_ICON_LOW,
                    END_ICON_LOW,
                );
                draw_image(c, high, tx + track_w + knob_r + 14.0, (h - END_ICON) / 2.0, END_ICON, END_ICON);
                c.pop_group_to_source().unwrap();
                c.paint_with_alpha(0.9).unwrap();
            }
        } else {
            // Clear the track band and the value.
            c.set_source_rgb(0.0, 0.0, 0.0);
            c.rectangle(tx - knob_r - 4.0, 0.0, track_w + 2.0 * knob_r + 8.0, h);
            c.rectangle(value_x(tx, knob_r), 0.0, VALUE_W, h);
            c.fill().unwrap();
        }
        // Track, fill, knob.
        theme::set(c, color::TRACK);
        theme::rounded_rect(c, tx, ty, track_w, track_h, track_h / 2.0);
        c.fill().unwrap();
        if fill_w > 0.0 {
            theme::set(c, color::TEXT);
            theme::rounded_rect(c, tx, ty, fill_w.max(track_h), track_h, track_h / 2.0);
            c.fill().unwrap();
        }
        let kx = tx + fill_w;
        c.new_sub_path();
        c.arc(kx, h / 2.0, knob_r + 2.0, 0.0, std::f64::consts::TAU);
        c.set_source_rgb(0.0, 0.0, 0.0);
        c.fill().unwrap();
        c.new_sub_path();
        c.arc(kx, h / 2.0, knob_r, 0.0, std::f64::consts::TAU);
        theme::set(c, color::TEXT);
        c.fill().unwrap();
        // Value.
        c.save().unwrap();
        theme::use_mono(c);
        c.set_font_size(size::LABEL);
        let value = format!("{:.0}%", self.level * 100.0);
        // Left of the track, where the dragging finger never covers it.
        theme::draw_text(c, &region, value_x(tx, knob_r), VALUE_W, &value, color::TEXT, Align::Right);
        c.restore().unwrap();

        let clips = if complete_redraw {
            vec![ClipRect::new(0, 0, height as u16, width as u16)]
        } else {
            let lo = value_x(tx, knob_r).max(0.0);
            vec![ClipRect::new(0, lo as u16, height as u16, width as u16)]
        };
        self.drawn_level = self.level;
        self.changed = false;
        self.last_draw = Instant::now();
        self.pending = false;
        clips
    }
}

/// Left edge of the value box: just left of the low-end mark.
fn value_x(track_left: f64, knob_r: f64) -> f64 {
    track_left - knob_r - 14.0 - END_ICON - 24.0 - VALUE_W
}

#[cfg(test)]
mod tests {
    use super::drag_level;

    #[test]
    fn drag_reaches_both_ends_from_a_key_near_the_edge() {
        let w = 2170.0;
        // Grabbed on the brightness key (x 2095) at 62%.
        assert!((drag_level(2095.0, 0.62, w - 12.0, w) - 1.0).abs() < 1e-9);
        assert!(drag_level(2095.0, 0.62, w * 0.60 - 12.0, w) <= 1e-9);
        // With plenty of room, the normal band sensitivity applies.
        let band = w * 0.30;
        // (past the 5 px dead zone)
        assert!((drag_level(1400.0, 0.2, 1405.0 + band * 0.1, w) - 0.3).abs() < 1e-9);
        assert_eq!(drag_level(1400.0, 0.2, 1404.0, w), 0.2);
        // Grabbed at the very edge: pushing into the last pixels still hits 100%.
        assert_eq!(drag_level(2155.0, 0.4, 2163.0, w), 1.0);
    }
}
