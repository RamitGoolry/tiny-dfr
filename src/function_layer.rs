use anyhow::{anyhow, Result};
use cairo::{Context, Surface};
use drm::control::ClipRect;

use crate::action::Action;
use crate::config::{ButtonConfig, Config};
use crate::pixel_shift::PIXEL_SHIFT_WIDTH_PX;
use crate::store::{StateKey, Store};
use crate::widgets::{Cell, Region, Slider, SliderBackend, Widget};
use crate::{dbg_ts, BUTTON_SPACING_PX};

/// The divider between the keys of a segmented control.
const JOINT_DIVIDER_PX: f64 = 0.0;

#[derive(Clone, Copy)]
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
    displays_time: bool,
    pub(crate) cells: Vec<Cell>,
    faster_refresh: bool,
    /// Pixel shift at the last draw: (x offset, width taken off). Touch
    /// mapping uses the same, so targets match what's on screen.
    drawn_shift: std::cell::Cell<(f64, f64)>,
}

impl FunctionLayer {
    /// Each cell's `(left, width)` within a strip `width` px wide. Fixed cells
    /// take their width; the rest is shared out by stretch. Cells are
    /// separated by `BUTTON_SPACING_PX`.
    fn spans(&self, width: f64) -> Vec<(f64, f64)> {
        // The space after cell i: half a divider on each side of a joint.
        let gap_after = |i: usize| -> f64 {
            if self.cells[i].widget.is_joint() || self.cells.get(i + 1).is_some_and(|c| c.widget.is_joint()) {
                JOINT_DIVIDER_PX / 2.0
            } else {
                BUTTON_SPACING_PX as f64
            }
        };
        let gaps: f64 = (0..self.cells.len().saturating_sub(1)).map(gap_after).sum();
        let fixed: f64 = self.cells.iter().map(|c| c.fixed as f64).sum();
        let stretch: usize = self
            .cells
            .iter()
            .filter(|c| c.fixed == 0)
            .map(|c| c.stretch)
            .sum();
        let unit = ((width - gaps - fixed).max(1.0)) / stretch.max(1) as f64;
        let mut left: f64 = 0.0;
        self.cells
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let w = if c.fixed != 0 {
                    c.fixed as f64
                } else {
                    unit * c.stretch as f64
                };
                let span = (left.floor(), (left + w).floor() - left.floor());
                left += w + gap_after(i);
                span
            })
            .collect()
    }

    /// The layer was just opened afresh: widgets drop transient state
    /// (such as a page they were left on).
    pub(crate) fn on_enter(&mut self) {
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
        let displays_time = cells.iter().any(|c| c.widget.is_clock());
        let faster_refresh = cells.iter().any(|c| c.widget.needs_faster_refresh());
        Ok(FunctionLayer {
            displays_time,
            cells,
            faster_refresh,
            drawn_shift: Default::default(),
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
            displays_time: false,
            cells: vec![Cell {
                stretch: 1,
                fixed: 0,
                widget: Widget::Slider(Slider::new(backend)),
            }],
            faster_refresh: false,
            drawn_shift: Default::default(),
        }
    }
    pub(crate) fn faster_refresh(&self) -> bool {
        self.faster_refresh
    }
    pub(crate) fn displays_time(&self) -> bool {
        self.displays_time
    }
    /// Whether anything in this layer needs repainting given the current state.
    pub(crate) fn needs_redraw(&self, store: &Store) -> bool {
        self.cells.iter().any(|c| c.widget.changed(store))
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
        match self.cells.get_mut(i).map(|c| &mut c.widget) {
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
        match self.cells.get_mut(i).map(|c| &mut c.widget) {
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
        match self.cells.get_mut(i).map(|c| &mut c.widget) {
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
        self.cells.iter().enumerate().find_map(|(i, c)| match &c.widget {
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
    pub(crate) fn on_cancel_at(&mut self, i: usize, store: &Store, area: LayerArea) -> Option<Action> {
        // Geometry isn't needed to end a touch: it must end even if the
        // layer left the bar meanwhile.
        let _ = area;
        match self.cells.get_mut(i).map(|c| &mut c.widget) {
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
        for cell in &mut self.cells {
            if let Widget::Slider(sl) = &mut cell.widget {
                sl.grab(x, level);
                return;
            }
        }
    }
    /// Feed a drag sample to this layer's slider, returning the backend effect.
    pub(crate) fn drag_slider(&mut self, x: f64, width: f64) -> Option<Action> {
        for cell in &mut self.cells {
            if let Widget::Slider(sl) = &mut cell.widget {
                let level = sl.drag(x, width);
                eprintln!("[dbg {:.6}] DRAG x={x:.0} level={level:.2}", dbg_ts());
                return Some(sl.backend.apply(level));
            }
        }
        None
    }
    /// Release this layer's slider (end of a drag).
    pub(crate) fn release_slider(&mut self) {
        for cell in &mut self.cells {
            if let Widget::Slider(sl) = &mut cell.widget {
                sl.release();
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
        let pixel_shift_width = if config.enable_pixel_shift {
            PIXEL_SHIFT_WIDTH_PX
        } else {
            0
        };
        let (pixel_shift_x, pixel_shift_y) = pixel_shift;

        if complete_redraw {
            c.set_source_rgb(0.0, 0.0, 0.0);
            c.rectangle(area.left, 0.0, area.width as f64, area.height as f64);
            c.fill().unwrap();
        }
        c.set_font_face(&config.font_face);
        c.set_font_size(32.0);

        let spans = self.spans((area.width - pixel_shift_width as i32) as f64);
        self.drawn_shift
            .set((pixel_shift_x + (pixel_shift_width / 2) as f64, pixel_shift_width as f64));
        let joins: Vec<(bool, bool)> = (0..self.cells.len()).map(|i| self.joined(i)).collect();
        for ((cell, (left, width)), joined) in self.cells.iter_mut().zip(spans).zip(joins) {
            if !cell.widget.changed(store) && !complete_redraw {
                continue;
            };
            let _segment = crate::theme::Segment::enter(joined);
            let region = Region {
                left: area.left + left + pixel_shift_x + (pixel_shift_width / 2) as f64,
                width,
                height: area.height,
                y_shift: pixel_shift_y,
            };
            modified_regions.extend(cell.widget.draw(
                &c,
                config,
                &region,
                store,
                area.width,
                complete_redraw,
            )?);
        }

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
        let (dx, taken) = self.drawn_shift.get();
        let (left, width) = *self.spans(area.width as f64 - taken).get(i)?;
        Some(Region {
            left: area.left + dx + left,
            width,
            height: area.height,
            y_shift: 0.0,
        })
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
        let (dx, taken) = self.drawn_shift.get();
        let local_x = x - area.left - dx;
        let spans = self.spans(area.width as f64 - taken);
        // A touch in a gap belongs to the cell on its left.
        let i = i.unwrap_or_else(|| {
            spans
                .iter()
                .rposition(|(left, _)| *left <= local_x)
                .unwrap_or(0)
        });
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
