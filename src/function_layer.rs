use anyhow::{anyhow, Result};
use cairo::{Context, Surface};
use drm::control::ClipRect;

use crate::action::Action;
use crate::config::{ButtonConfig, Config};
use crate::pixel_shift::PIXEL_SHIFT_WIDTH_PX;
use crate::store::{Dependencies, StateKey, Store};
use crate::widgets::{Cell, Region, Slider, SliderBackend, Widget};
use crate::{dbg_ts, BUTTON_SPACING_PX};

/// The divider between the keys of a segmented control.
const JOINT_DIVIDER_PX: f64 = 0.0;

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct LayerArea {
    pub(crate) left: f64,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

impl LayerArea {
    pub(crate) fn full(width: i32, height: i32) -> LayerArea {
        LayerArea {
            left: 0.0,
            width,
            height,
        }
    }
}

#[derive(Default)]
pub struct FunctionLayer {
    pub(crate) cells: Vec<Cell>,
    layout: Dependencies,
    paint: Vec<Dependencies>,
    drawn_hidden: Vec<bool>,
    drawn_spans: Vec<(f64, f64)>,
    drawn_shift: f64,
    drawn_geometry: Option<(LayerArea, (f64, f64), i32)>,
}

impl FunctionLayer {
    /// Each cell's `(left, width)` within a strip `width` px wide. Fixed cells
    /// take their width; the rest is shared out by stretch. Cells are
    /// separated by `BUTTON_SPACING_PX`. Hidden cells take no width and no
    /// gap (their span is empty, at where the next cell starts).
    fn spans(&self, width: f64, hidden: &[bool]) -> Vec<(f64, f64)> {
        let shown: Vec<usize> = (0..self.cells.len())
            .filter(|&i| !hidden.get(i).copied().unwrap_or(false))
            .collect();
        // The space after shown cell i (before the next shown one): half a
        // divider on each side of a joint.
        let gap_after = |i: usize, next: usize| -> f64 {
            if self.cells[i].widget.is_joint() || self.cells[next].widget.is_joint() {
                JOINT_DIVIDER_PX / 2.0
            } else {
                BUTTON_SPACING_PX as f64
            }
        };
        let gaps: f64 = shown.windows(2).map(|w| gap_after(w[0], w[1])).sum();
        let fixed: f64 = shown.iter().map(|&i| self.cells[i].fixed as f64).sum();
        let stretch: usize = shown
            .iter()
            .map(|&i| &self.cells[i])
            .filter(|c| c.fixed == 0)
            .map(|c| c.stretch)
            .sum();
        let unit = ((width - gaps - fixed).max(1.0)) / stretch.max(1) as f64;
        let mut spans = vec![(0.0, 0.0); self.cells.len()];
        let mut left: f64 = 0.0;
        for (k, &i) in shown.iter().enumerate() {
            let c = &self.cells[i];
            let w = if c.fixed != 0 {
                c.fixed as f64
            } else {
                unit * c.stretch as f64
            };
            spans[i] = (left.floor(), (left + w).floor() - left.floor());
            left += w + shown.get(k + 1).map_or(0.0, |&next| gap_after(i, next));
        }
        // Hidden cells sit, empty, where the next shown cell starts.
        let mut next_left = left.floor();
        for i in (0..self.cells.len()).rev() {
            if hidden.get(i).copied().unwrap_or(false) {
                spans[i] = (next_left, 0.0);
            } else {
                next_left = spans[i].0;
            }
        }
        spans
    }

    fn hidden_now(&self, store: &Store) -> Vec<bool> {
        self.cells.iter().map(|c| c.widget.hidden(store)).collect()
    }

    /// The layer was just opened afresh: widgets drop transient state
    /// (such as a page they were left on).
    pub(crate) fn on_enter(&mut self) {
        self.drawn_geometry = None;
        for cell in &mut self.cells {
            match &mut cell.widget {
                crate::widgets::Widget::DbuiConnections(dbs) => dbs.on_enter(),
                crate::widgets::Widget::BrowserTabs(tabs) => tabs.on_enter(),
                _ => {}
            }
        }
    }

    /// Whether cell i is fused to its (left, right) neighbour.
    fn joined(&self, i: usize) -> (bool, bool) {
        (
            i > 0 && self.cells[i - 1].widget.is_joint(),
            self.cells.get(i + 1).is_some_and(|c| c.widget.is_joint()),
        )
    }

    pub(crate) fn from_cells(cells: Vec<Cell>) -> Result<FunctionLayer> {
        if cells.is_empty() {
            return Err(anyhow!("layer has 0 buttons"));
        }
        Ok(FunctionLayer {
            cells,
            ..Default::default()
        })
    }

    pub(crate) fn with_config(cfg: Vec<ButtonConfig>) -> Result<FunctionLayer> {
        if cfg.is_empty() {
            return Err(anyhow!("layer has 0 buttons"));
        }

        let mut cells = Vec::with_capacity(cfg.len());
        for cfg in cfg {
            let mut stretch = cfg.stretch.unwrap_or(1);
            if stretch < 1 {
                println!("Stretch value must be at least 1, setting to 1.");
                stretch = 1;
            }
            cells.push(Cell {
                stretch,
                fixed: 0,
                widget: Widget::from_config(cfg)?,
            });
        }
        FunctionLayer::from_cells(cells)
    }
    /// A full-bar modal slider layer: one stretched `Slider` cell wrapping the
    /// given backend (brightness, keyboard illumination, volume, …).
    pub(crate) fn slider_layer(backend: Box<dyn SliderBackend>) -> FunctionLayer {
        FunctionLayer {
            cells: vec![Cell {
                stretch: 1,
                fixed: 0,
                widget: Widget::Slider(Slider::new(backend)),
            }],
            ..Default::default()
        }
    }
    /// Whether anything in this layer needs repainting given the current state.
    pub(crate) fn needs_redraw(&self, store: &Store) -> bool {
        self.drawn_geometry.is_none()
            || self.layout.stale(store)
            || self.paint.iter().any(|deps| deps.stale(store))
    }

    /// Input mutates widget-local state. Schedule its cell through the same
    /// deadline path as a timer, without touching adjacent cells.
    fn input_widget(&mut self, i: usize) -> Option<&mut Widget> {
        if let Some(deps) = self.paint.get_mut(i) {
            if !self.drawn_hidden[i] {
                deps.schedule(std::time::Instant::now());
            }
        }
        self.cells.get_mut(i).map(|cell| &mut cell.widget)
    }

    pub(crate) fn has_media(&self) -> bool {
        self.cells
            .iter()
            .any(|c| matches!(c.widget, Widget::Media(_)))
    }

    pub(crate) fn next_frame(&self) -> Option<std::time::Instant> {
        self.paint
            .iter()
            .chain([&self.layout])
            .filter_map(|deps| deps.deadline)
            .min()
    }
    /// Press the interactive widget in cell `i`, returning its effect (if any).
    pub(crate) fn on_press_at(
        &mut self,
        i: usize,
        store: &Store,
        area: LayerArea,
        x: f64,
    ) -> Option<Action> {
        let region = self.region_for(area, i)?;
        match self.input_widget(i) {
            Some(Widget::Button(b)) => b.on_press(store),
            Some(Widget::Media(m)) => m.on_press(x, &region, store),
            Some(Widget::BrowserTabs(t)) => t.on_press(x, &region, store),
            Some(Widget::DbuiConnections(dbs)) => dbs.on_press(x, &region, store),
            _ => None,
        }
    }
    pub(crate) fn on_drag_at(
        &mut self,
        i: usize,
        store: &Store,
        area: LayerArea,
        x: f64,
    ) -> Option<Action> {
        let region = self.region_for(area, i)?;
        match self.input_widget(i) {
            Some(Widget::Media(m)) => m.on_drag(x, &region, store),
            _ => None,
        }
    }

    /// Release the interactive widget in cell `i`, returning its effect (if any).
    pub(crate) fn on_release_at(
        &mut self,
        i: usize,
        store: &Store,
        area: LayerArea,
    ) -> Option<Action> {
        // Geometry isn't needed to end a touch: it must end even if the
        // layer left the bar meanwhile.
        let _ = area;
        match self.input_widget(i) {
            Some(Widget::Button(b)) => b.on_release(store),
            Some(Widget::Media(m)) => m.on_release(store),
            Some(Widget::BrowserTabs(t)) => {
                t.on_release();
                None
            }
            _ => None,
        }
    }
    /// Whether cell `i` is a media scrubber that the current touch is driving.
    /// The media scrubber's thumb x in the first media cell, if any.
    #[cfg(test)]
    pub(crate) fn media_thumb_x(&self, store: &Store, area: LayerArea) -> Option<(usize, f64)> {
        self.cells
            .iter()
            .enumerate()
            .find_map(|(i, c)| match &c.widget {
                Widget::Media(m) => {
                    let region = self.region_for(area, i)?;
                    Some((i, m.thumb_x(&region, store)?))
                }
                _ => None,
            })
    }

    pub(crate) fn is_scrubbing(&self, i: usize) -> bool {
        matches!(self.cells.get(i).map(|c| &c.widget), Some(Widget::Media(m)) if m.scrubbing())
    }

    /// The finger slid off the widget in cell `i`.
    pub(crate) fn on_cancel_at(
        &mut self,
        i: usize,
        store: &Store,
        area: LayerArea,
    ) -> Option<Action> {
        // Geometry isn't needed to end a touch: it must end even if the
        // layer left the bar meanwhile.
        let _ = area;
        match self.input_widget(i) {
            Some(Widget::Button(b)) => b.on_cancel(store),
            Some(Widget::Media(m)) => {
                m.cancel();
                None
            }
            Some(Widget::BrowserTabs(t)) => {
                t.on_release();
                None
            }
            _ => None,
        }
    }
    pub(crate) fn slider_key(&self) -> Result<StateKey> {
        self.cells
            .iter()
            .find_map(|cell| cell.widget.slider_key())
            .ok_or_else(|| anyhow!("layer has no slider"))
    }
    /// Anchor this layer's slider at the current touch.
    pub(crate) fn grab_slider(&mut self, level: f64, x: f64) {
        for (i, cell) in self.cells.iter_mut().enumerate() {
            if let Widget::Slider(sl) = &mut cell.widget {
                sl.grab(x, level);
                if let Some(deps) = self.paint.get_mut(i) {
                    deps.schedule(std::time::Instant::now());
                }
                return;
            }
        }
    }
    /// Feed a drag sample to this layer's slider, returning the backend effect.
    pub(crate) fn drag_slider(&mut self, x: f64, width: f64) -> Option<Action> {
        for (i, cell) in self.cells.iter_mut().enumerate() {
            if let Widget::Slider(sl) = &mut cell.widget {
                let level = sl.drag(x, width);
                if let Some(deps) = self.paint.get_mut(i) {
                    deps.schedule(sl.next_paint());
                }
                eprintln!("[dbg {:.6}] DRAG x={x:.0} level={level:.2}", dbg_ts());
                return Some(sl.backend.apply(level));
            }
        }
        None
    }
    /// Release this layer's slider (end of a drag).
    pub(crate) fn release_slider(&mut self) {
        for (i, cell) in self.cells.iter_mut().enumerate() {
            if let Widget::Slider(sl) = &mut cell.widget {
                sl.release();
                if let Some(deps) = self.paint.get_mut(i) {
                    deps.schedule(std::time::Instant::now());
                }
            }
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw(
        &mut self,
        config: &Config,
        width: i32,
        height: i32,
        surface: &Surface,
        pixel_shift: (f64, f64),
        store: &Store,
        complete_redraw: bool,
    ) -> Result<Vec<ClipRect>> {
        self.draw_in(
            config,
            LayerArea::full(width, height),
            surface,
            pixel_shift,
            store,
            complete_redraw,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_in(
        &mut self,
        config: &Config,
        area: LayerArea,
        surface: &Surface,
        pixel_shift: (f64, f64),
        store: &Store,
        complete_redraw: bool,
    ) -> Result<Vec<ClipRect>> {
        let pixel_shift_width = if config.enable_pixel_shift {
            PIXEL_SHIFT_WIDTH_PX as i32
        } else {
            0
        };
        let (pixel_shift_x, pixel_shift_y) = pixel_shift;
        let geometry = (area, pixel_shift, pixel_shift_width);
        let mut complete_redraw = complete_redraw || self.drawn_geometry != Some(geometry);
        if complete_redraw || self.layout.stale(store) {
            let (hidden, deps) = store.track(|| self.hidden_now(store));
            complete_redraw |= self.drawn_hidden != hidden;
            self.layout = deps;
            self.drawn_hidden = hidden;
        }
        if complete_redraw {
            self.drawn_spans =
                self.spans((area.width - pixel_shift_width) as f64, &self.drawn_hidden);
            self.drawn_shift = pixel_shift_x + (pixel_shift_width / 2) as f64;
            self.paint.clear();
            self.paint
                .resize_with(self.cells.len(), Dependencies::default);
        }
        let c = Context::new(surface)?;
        let mut modified_regions = if complete_redraw {
            vec![ClipRect::new(
                0,
                area.left as u16,
                area.height as u16,
                (area.left + area.width as f64) as u16,
            )]
        } else {
            Vec::new()
        };
        c.translate(area.height as f64, 0.0);
        c.rotate((90.0f64).to_radians());
        if complete_redraw {
            c.set_source_rgb(0.0, 0.0, 0.0);
            c.rectangle(area.left, 0.0, area.width as f64, area.height as f64);
            c.fill().unwrap();
        }
        c.set_font_face(&config.font_face);
        c.set_font_size(32.0);

        for i in 0..self.cells.len() {
            if self.drawn_hidden[i] || (!complete_redraw && !self.paint[i].stale(store)) {
                continue;
            }
            let _segment = crate::theme::Segment::enter(self.joined(i));
            let (left, width) = self.drawn_spans[i];
            let region = Region {
                left: area.left + left + self.drawn_shift,
                width,
                height: area.height,
                y_shift: pixel_shift_y,
            };
            let (damage, deps) = store.track(|| {
                self.cells[i]
                    .widget
                    .draw(&c, config, &region, store, area.width, complete_redraw)
            });
            modified_regions.extend(damage?);
            self.paint[i] = deps;
        }
        self.drawn_geometry = Some(geometry);

        Ok(modified_regions)
    }

    #[allow(dead_code)]
    pub(crate) fn hit(
        &self,
        width: u16,
        height: u16,
        x: f64,
        y: f64,
        i: Option<usize>,
    ) -> Option<usize> {
        self.hit_in(LayerArea::full(width as i32, height as i32), x, y, i)
    }

    fn region_for(&self, area: LayerArea, i: usize) -> Option<Region> {
        let dx = self.drawn_shift;
        let (left, width) = *self.touch_spans(area).get(i)?;
        if width <= 0.0 {
            return None;
        }
        Some(Region {
            left: area.left + dx + left,
            width,
            height: area.height,
            y_shift: 0.0,
        })
    }

    // Reuse the last painted geometry, even if state has changed since.
    fn touch_spans(&self, area: LayerArea) -> std::borrow::Cow<'_, [(f64, f64)]> {
        if self.drawn_geometry.is_some() {
            std::borrow::Cow::Borrowed(&self.drawn_spans)
        } else {
            std::borrow::Cow::Owned(self.spans(area.width as f64, &[]))
        }
    }

    pub(crate) fn hit_in(
        &self,
        area: LayerArea,
        x: f64,
        y: f64,
        i: Option<usize>,
    ) -> Option<usize> {
        if x < area.left || x > area.left + area.width as f64 {
            return None;
        }
        let local_x = x - area.left - self.drawn_shift;
        let hidden = &self.drawn_hidden;
        let spans = self.touch_spans(area);
        // A touch in a gap belongs to the cell on its left.
        let i = i.unwrap_or_else(|| {
            spans
                .iter()
                .enumerate()
                .rposition(|(i, (left, _))| {
                    *left <= local_x && !hidden.get(i).copied().unwrap_or(false)
                })
                .unwrap_or(0)
        });
        if hidden.get(i).copied().unwrap_or(false) {
            return None;
        }
        let (left_edge, button_width) = *spans.get(i)?;
        if local_x < left_edge
            || local_x > (left_edge + button_width)
            || y < 0.1 * area.height as f64
            || y > 0.9 * area.height as f64
        {
            return None;
        }

        // Indicators and spacers are passive: a touch on them is a miss.
        if !self.cells[i].widget.interactive() {
            return None;
        }

        Some(i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spacers(n: usize) -> FunctionLayer {
        let cells = (0..n)
            .map(|_| Cell {
                stretch: 1,
                fixed: 0,
                widget: Widget::Spacer,
            })
            .collect();
        FunctionLayer::from_cells(cells).unwrap()
    }

    #[test]
    fn hidden_cells_give_their_width_to_the_rest() {
        let layer = spacers(3);
        let gap = BUTTON_SPACING_PX as f64;
        let all = layer.spans(300.0 + 2.0 * gap, &[false; 3]);
        assert_eq!(
            all.iter().map(|s| s.1).collect::<Vec<_>>(),
            [100.0, 100.0, 100.0]
        );
        // The middle key leaves: two keys and one gap share the width.
        let spans = layer.spans(300.0 + 2.0 * gap, &[false, true, false]);
        assert_eq!(spans[0], (0.0, 150.0 + gap / 2.0));
        assert_eq!(spans[1].1, 0.0);
        assert_eq!(spans[2], (150.0 + gap * 1.5, 150.0 + gap / 2.0));
        // The last key leaves: no gap is left trailing.
        let spans = layer.spans(200.0 + gap, &[false, false, true]);
        assert_eq!(spans[1], (100.0 + gap, 100.0));
        assert_eq!(spans[2], (200.0 + gap, 0.0));
    }

    fn test_config() -> Config {
        Config {
            show_button_outlines: false,
            enable_pixel_shift: false,
            font_face: cairo::FontFace::toy_create(
                "Sans",
                cairo::FontSlant::Normal,
                cairo::FontWeight::Normal,
            )
            .unwrap(),
            adaptive_brightness: false,
            active_brightness: 0,
            double_press_switch_layers: 0,
            app_layers: Default::default(),
        }
    }

    #[test]
    fn clock_and_battery_have_independent_repaint_triggers() {
        use crate::battery::BatteryState;
        use crate::store::{key, Value};
        use crate::widgets::status::{HomeBattery, HomeClock};
        let mut layer = spacers(2);
        layer.cells[0].widget = Widget::Indicator(Box::new(HomeClock));
        layer.cells[1].widget = Widget::Indicator(Box::new(HomeBattery));
        let mut store = Store::new();
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 60, 600).unwrap();
        layer
            .draw(&test_config(), 600, 60, &surface, (0., 0.), &store, false)
            .unwrap();
        assert!(layer.paint[0].deadline.is_some());
        assert!(layer.paint[1].deadline.is_none());
        store
            .set(key::BATTERY, Value::Battery(80, BatteryState::Charging))
            .unwrap();
        assert!(layer.paint[1].stale(&store));
        layer
            .draw(&test_config(), 600, 60, &surface, (0., 0.), &store, false)
            .unwrap();
        store
            .set(key::BATTERY, Value::Battery(80, BatteryState::Charging))
            .unwrap();
        assert!(!layer.paint[1].stale(&store));
        store
            .set(key::BATTERY, Value::Battery(80, BatteryState::NotCharging))
            .unwrap();
        assert!(layer.paint[1].stale(&store));
    }

    #[test]
    fn slider_drag_coalesces_frames_and_resubscribes_on_release() {
        use crate::store::{key, Value};
        let mut layer = FunctionLayer::slider_layer(Box::new(crate::widgets::VolumeSlider));
        let mut store = Store::new();
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 60, 1200).unwrap();
        layer.grab_slider(0.5, 500.);
        layer
            .draw(&test_config(), 1200, 60, &surface, (0., 0.), &store, false)
            .unwrap();
        store.set(key::AUDIO_VOLUME, Value::Number(0.6)).unwrap();
        assert!(!layer.needs_redraw(&store));
        layer.drag_slider(520., 1200.);
        let at = layer.next_frame().unwrap();
        layer.drag_slider(540., 1200.);
        assert_eq!(layer.next_frame(), Some(at));
        layer.release_slider();
        assert!(layer.needs_redraw(&store));
        layer
            .draw(&test_config(), 1200, 60, &surface, (0., 0.), &store, false)
            .unwrap();
        assert_eq!(layer.next_frame(), None);
        store.set(key::AUDIO_VOLUME, Value::Number(0.7)).unwrap();
        assert!(layer.needs_redraw(&store));
    }

    #[test]
    fn incremental_script_reflow_keeps_touch_and_paint_together() {
        use crate::store::{key, Value};
        use crate::widgets::{global::TabsButton, t3code::T3ScriptsButton, Button};
        let cfg = test_config();
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 60, 600).unwrap();
        let mut layer = spacers(3);
        for i in [0, 2] {
            layer.cells[i].widget = Widget::Button(Button::new(Box::new(TabsButton)));
        }
        layer.cells[1].widget = Widget::Button(Button::new(Box::new(T3ScriptsButton::new())));
        let mut store = Store::new();
        let paint = |layer: &mut FunctionLayer, store: &Store| {
            let damage = layer
                .draw(&cfg, 600, 60, &surface, (0., 0.), store, false)
                .unwrap();
            assert!(!layer.needs_redraw(store));
            damage.len()
        };
        let hit = |layer: &FunctionLayer| layer.hit(600, 60, 250., 30., None);
        paint(&mut layer, &store);
        assert_eq!(hit(&layer), Some(0));
        let area = LayerArea::full(600, 60);
        layer.on_press_at(0, &store, area, 100.);
        assert!(layer.needs_redraw(&store));
        assert_eq!(paint(&mut layer, &store), 1);
        layer.on_release_at(0, &store, area);
        assert_eq!(paint(&mut layer, &store), 1);
        store.set("unrelated", Value::Bool(true)).unwrap();
        assert!(!layer.needs_redraw(&store));
        store
            .set(
                key::T3_SCRIPTS_JSON,
                Value::Text(r#"[{"id":"test","name":"Test"}]"#.into()),
            )
            .unwrap();
        assert!(layer.needs_redraw(&store));
        assert_eq!(hit(&layer), Some(0));
        paint(&mut layer, &store);
        assert_eq!(hit(&layer), Some(1));
        store
            .set(key::BROWSER_TABS_COUNT, Value::Number(4.))
            .unwrap();
        assert_eq!(paint(&mut layer, &store), 2);
        store
            .set(key::T3_SCRIPTS_JSON, Value::Text("[]".into()))
            .unwrap();
        assert!(layer.needs_redraw(&store));
        paint(&mut layer, &store);
        assert_eq!(hit(&layer), Some(0));
        assert_eq!(layer.hit(600, 60, 250., 30., Some(1)), None);
    }
}
