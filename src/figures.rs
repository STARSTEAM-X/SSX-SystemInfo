//! Draws each device from its own values: what is lit is in use.

use eframe::egui::{
    self, Align2, Color32, FontId, Painter, Pos2, Rect, Role, Sense, Shape, Stroke, StrokeKind, Vec2, WidgetInfo, pos2, vec2,
};

use crate::info::bytes_text;
use crate::sensors::LiveRow;
use crate::{accent, icons, semibold};

pub enum Figure {
    /// One cell for each thread.
    Processor,
    Memory { slots: usize, modules: usize },
    /// Bytes of its own memory.
    Card { memory: Option<u64> },
    /// Free and total bytes of the volumes.
    Drive { space: Option<(u64, u64)> },
    Screen { width: u32, height: u32, rate: String },
    Network { connected: bool },
}

pub const WIDTH: f32 = 152.0;

struct Pen<'a> {
    painter: &'a Painter,
    lit: Color32,
    unlit: Color32,
    text: Color32,
    muted: Color32,
}

impl Figure {
    pub fn show(&self, ui: &mut egui::Ui, live: &[LiveRow]) {
        let height = match self {
            Figure::Processor | Figure::Card { .. } | Figure::Drive { .. } => WIDTH,
            Figure::Memory { slots, .. } => slots.clamp(&1, &8).to_owned() as f32 * 38.0 - 8.0,
            Figure::Screen { .. } => 118.0,
            Figure::Network { .. } => 56.0,
        };
        let (rect, response) = ui.allocate_exact_size(vec2(WIDTH, height), Sense::hover());
        let visuals = ui.visuals();
        let pen = Pen {
            painter: ui.painter(),
            lit: accent(ui),
            unlit: visuals.extreme_bg_color,
            text: visuals.text_color(),
            muted: visuals.weak_text_color(),
        };
        let number = |label| live.iter().find(|row| row.label == label).map_or(0.0, |row| row.value);
        let (part, meaning) = match self {
            Figure::Processor => {
                let threads = live.iter().find_map(|row| row.parts.as_deref()).unwrap_or(&[]);
                pen.processor(rect, threads);
                (number("Usage") as f32 / 100.0, "in use")
            }
            Figure::Memory { slots, modules } => {
                let used = number("In use") / 100.0;
                pen.memory(rect, *slots, *modules, used as f32);
                (used as f32, "in use")
            }
            Figure::Card { memory } => {
                let share = memory.filter(|total| *total > 0).map_or(0.0, |total| number("Memory in use") / total as f64);
                pen.card(rect, number("Usage") as f32 / 100.0, share as f32);
                (number("Usage") as f32 / 100.0, "in use")
            }
            Figure::Drive { space } => {
                let used = space.map(|(free, total)| ((total - free) as f64 / total as f64) as f32);
                pen.drive(rect, space.map(|(free, _)| free), used.unwrap_or(0.0));
                (used.unwrap_or(0.0), "full")
            }
            Figure::Screen { width, height, rate } => {
                pen.screen(rect, *width as f32 / *height as f32, rate);
                (1.0, "of the screen")
            }
            Figure::Network { connected } => {
                pen.network(rect, *connected);
                (f32::from(u8::from(*connected)), "connected")
            }
        };
        response.widget_info(|| WidgetInfo::labeled(Role::Label, true, format!("{:.0} % {meaning}", part * 100.0)));
    }
}

impl Pen<'_> {
    /// Fills a cell from the bottom.
    fn cell(&self, rect: Rect, share: f32, radius: f32) {
        self.painter.rect_filled(rect, radius, self.unlit);
        let share = share.clamp(0.0, 1.0);
        if share > 0.0 {
            let level = rect.with_min_y(rect.bottom() - (rect.height() * share).max(2.0));
            self.painter.rect_filled(level, radius.min(level.height() / 2.0), self.lit);
        }
    }

    /// The pins on all four sides of a chip.
    fn pins(&self, body: Rect, count: usize) {
        let step = body.width() / count as f32;
        for index in 0..count {
            let offset = body.left() - body.center().x + (index as f32 + 0.5) * step;
            for (x, y) in [(0.0, -1.0), (0.0, 1.0), (-1.0, 0.0), (1.0, 0.0)] {
                let side = vec2(x, y) * (body.width() / 2.0 + 8.0);
                let along = if x == 0.0 { vec2(offset, 0.0) } else { vec2(0.0, offset) };
                let size = if x == 0.0 { vec2(5.0, 8.0) } else { vec2(8.0, 5.0) };
                self.painter.rect_filled(Rect::from_center_size(body.center() + side + along, size), 2.0, self.unlit);
            }
        }
    }

    fn processor(&self, rect: Rect, threads: &[f64]) {
        let body = rect.shrink(12.0);
        self.pins(body, 8);
        self.painter.rect_stroke(body, 10.0, Stroke::new(3.0, self.unlit), StrokeKind::Inside);
        let (columns, rows) = grid(threads.len().max(1));
        let inner = body.shrink(11.0);
        let gap = if columns > 8 { 2.0 } else { 4.0 };
        let size = vec2((inner.width() + gap) / columns as f32 - gap, (inner.height() + gap) / rows as f32 - gap);
        for (index, usage) in threads.iter().enumerate() {
            let (column, row) = ((index % columns) as f32, (index / columns) as f32);
            let corner = inner.min + vec2(column * (size.x + gap), row * (size.y + gap));
            self.cell(Rect::from_min_size(corner, size), *usage as f32 / 100.0, 3.0);
        }
    }

    fn memory(&self, rect: Rect, slots: usize, modules: usize, used: f32) {
        const CHIPS: usize = 8;
        let slots = slots.clamp(1, 8);
        // The same on every module, because the computer spreads its data over all of them.
        let lit = lit_parts(used, CHIPS);
        for slot in 0..slots {
            let stick = Rect::from_min_size(rect.min + vec2(0.0, slot as f32 * 38.0), vec2(rect.width(), 30.0));
            self.painter.rect_stroke(stick, 4.0, Stroke::new(2.0, self.unlit), StrokeKind::Inside);
            if slot >= modules {
                continue; // An empty slot stays an outline.
            }
            let step = (stick.width() - 14.0) / CHIPS as f32;
            for chip in 0..CHIPS {
                let corner = stick.min + vec2(8.0 + chip as f32 * step, 7.0);
                let color = if chip < lit { self.lit } else { self.unlit };
                self.painter.rect_filled(Rect::from_min_size(corner, vec2(step - 4.0, 16.0)), 2.0, color);
            }
        }
    }

    /// The chip in the middle shows the usage, the memory around it how full it is.
    fn card(&self, rect: Rect, usage: f32, memory: f32) {
        let body = Rect::from_center_size(rect.center(), Vec2::splat(72.0));
        self.painter.rect_stroke(body.expand(8.0), 10.0, Stroke::new(3.0, self.unlit), StrokeKind::Inside);
        self.cell(body, usage, 5.0);
        const SIDE: usize = 3;
        let lit = lit_parts(memory, 4 * SIDE);
        for index in 0..4 * SIDE {
            let along = (index % SIDE) as f32 * 32.0 - 32.0;
            let distance = rect.width() / 2.0 - 10.0;
            // Clockwise from the top.
            let (place, size) = match index / SIDE {
                0 => (vec2(along, -distance), vec2(24.0, 16.0)),
                1 => (vec2(distance, along), vec2(16.0, 24.0)),
                2 => (vec2(-along, distance), vec2(24.0, 16.0)),
                _ => (vec2(-distance, -along), vec2(16.0, 24.0)),
            };
            let color = if index < lit { self.lit } else { self.unlit };
            self.painter.rect_filled(Rect::from_center_size(rect.center() + place, size), 3.0, color);
        }
    }

    /// The platter of SSX DiskInfo.
    fn drive(&self, rect: Rect, free: Option<u64>, used: f32) {
        const SECTORS: usize = 36;
        let (outer, inner) = (rect.width() / 2.0, rect.width() / 2.0 - 16.0);
        let step = std::f32::consts::TAU / SECTORS as f32;
        let lit = lit_parts(used, SECTORS);
        for sector in 0..SECTORS {
            let start = sector as f32 * step - std::f32::consts::FRAC_PI_2;
            let point = |radius: f32, angle: f32| -> Pos2 { rect.center() + radius * Vec2::angled(angle) };
            // The gap has the same width at both edges.
            let (gap_outer, gap_inner) = (1.25 / outer, 1.25 / inner);
            let corners = vec![
                point(outer, start + gap_outer),
                point(outer, start + step - gap_outer),
                point(inner, start + step - gap_inner),
                point(inner, start + gap_inner),
            ];
            let color = if sector < lit { self.lit } else { self.unlit };
            self.painter.add(Shape::convex_polygon(corners, color, Stroke::NONE));
        }
        let (title, detail) = match free {
            Some(free) => (bytes_text(free), "free"),
            None => ("No volume".into(), "to show"),
        };
        self.label(rect.center() - vec2(0.0, 8.0), &title, 19.0, self.text);
        self.label(rect.center() + vec2(0.0, 13.0), detail, 13.0, self.muted);
    }

    fn screen(&self, rect: Rect, aspect: f32, rate: &str) {
        let space = vec2(rect.width(), rect.height() - 22.0);
        let size = if aspect > space.x / space.y { vec2(space.x, space.x / aspect) } else { vec2(space.y * aspect, space.y) };
        let screen = Rect::from_center_size(pos2(rect.center().x, rect.top() + space.y / 2.0), size);
        self.painter.rect_filled(screen, 6.0, self.unlit);
        self.painter.rect_filled(screen.shrink(5.0), 3.0, self.lit.gamma_multiply(0.28));
        let foot = pos2(screen.center().x, screen.bottom());
        self.painter.rect_filled(Rect::from_center_size(foot + vec2(0.0, 6.0), vec2(12.0, 12.0)), 0.0, self.unlit);
        self.painter.rect_filled(Rect::from_center_size(foot + vec2(0.0, 14.0), vec2(56.0, 5.0)), 2.0, self.unlit);
        self.label(screen.center(), rate, 19.0, self.text);
    }

    /// This computer, the line, and the network.
    fn network(&self, rect: Rect, connected: bool) {
        let color = if connected { self.lit } else { self.muted };
        let (left, right) = (rect.left() + 20.0, rect.right() - 20.0);
        for (x, glyph) in [(left, "\u{E7F8}"), (right, "\u{E774}")] {
            self.painter.text(pos2(x, rect.center().y), Align2::CENTER_CENTER, glyph, FontId::new(30.0, icons()), color);
        }
        let (start, end, middle) = (left + 26.0, right - 26.0, rect.center().x);
        let stroke = Stroke::new(3.0, if connected { self.lit } else { self.unlit });
        if connected {
            self.painter.hline(start..=end, rect.center().y, stroke);
        } else {
            self.painter.hline(start..=middle - 9.0, rect.center().y, stroke);
            self.painter.hline(middle + 9.0..=end, rect.center().y, stroke);
        }
    }

    fn label(&self, center: Pos2, text: &str, size: f32, color: Color32) {
        self.painter.text(center, Align2::CENTER_CENTER, text, FontId::new(size, semibold()), color);
    }
}

/// Columns and rows that hold this many cells, about as wide as high.
fn grid(cells: usize) -> (usize, usize) {
    let columns = (1..).find(|columns| columns * columns >= cells).unwrap_or(1);
    (columns, cells.div_ceil(columns))
}

/// Rounded up, so that a small part still shows. Less than one percent counts as nothing.
fn lit_parts(share: f32, parts: usize) -> usize {
    if share < 0.01 { 0 } else { (share.min(1.0) * parts as f32).ceil() as usize }
}

/// The last minute as a line. `fixed` is the scale of values that have one, others fill the height.
pub fn sparkline(ui: &mut egui::Ui, history: &[f64], fixed: Option<(f64, f64)>, size: Vec2) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.hline(rect.x_range(), rect.bottom(), Stroke::new(1.0, ui.visuals().extreme_bg_color));
    let (low, high) = fixed.unwrap_or_else(|| {
        let low = history.iter().copied().fold(f64::INFINITY, f64::min);
        let high = history.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        // Small changes stay small: the scale covers at least a tenth of the value.
        let room = ((high.abs() * 0.1) - (high - low)).max(0.0) / 2.0;
        (low - room, high + room)
    });
    let height = (high - low).max(f64::EPSILON);
    let step = rect.width() / (crate::sensors::HISTORY - 1) as f32;
    let first = rect.right() - step * history.len().saturating_sub(1) as f32;
    let points: Vec<Pos2> = history
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let share = ((value - low) / height).clamp(0.0, 1.0) as f32;
            pos2(first + index as f32 * step, rect.bottom() - 2.0 - share * (rect.height() - 4.0))
        })
        .collect();
    if let Some(last) = points.last() {
        painter.circle_filled(*last, 2.5, accent(ui));
    }
    painter.add(Shape::line(points, Stroke::new(1.5, accent(ui))));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_fit_every_number_of_threads() {
        assert_eq!([1, 4, 6, 8, 12, 16, 24, 32, 64, 192].map(grid), [
            (1, 1),
            (2, 2),
            (3, 2),
            (3, 3),
            (4, 3),
            (4, 4),
            (5, 5),
            (6, 6),
            (8, 8),
            (14, 14)
        ]);
    }

    #[test]
    fn a_small_part_still_shows() {
        assert_eq!([0.0, 0.001, 0.02, 0.5, 1.0, 7.0].map(|share| lit_parts(share, 16)), [0, 0, 1, 8, 16, 16]);
    }
}
