//! Sparklines for cells and history charts for popups.
//!
//! Both are canvases: a sparkline is a line with the area under it tinted,
//! interpolated between readings, so sixty readings in a cell forty device
//! pixels wide all count, and a gap (a slot with no reading, `NaN`) stays a
//! gap. The extension protocol's sparklines are drawn by [`sparkline`] too,
//! with `null` values as gaps, so a trend reads the same in either cell.
//!
//! Drawn through a [`Plot`]'s geometry cache, which the module owns next to
//! the history it draws and invalidates when a reading arrives. Every other frame (another module's update, the pointer moving
//! over the bar, a second output drawing the same cell) reuses the cached
//! geometry, and because the renderer compares cached geometry by identity, an
//! unchanged plot damages no pixels and is not rasterised again. A plot is
//! rebuilt once per reading, at most every two seconds.

use std::cell::Cell;

use cosmic::iced::widget::canvas::{self, Frame, LineDash, Path, Stroke};
use cosmic::iced::{Color, Length, Point, Rectangle, mouse};
use cosmic::widget;
use cosmic::{Apply, Element, Renderer, Theme};

use crate::bar::Message;
use crate::history::{LEN, PERIOD};
use crate::modules::Ctx;
use crate::popup;

/// Fill under an area line: enough to read as the line's body, not so much
/// that it competes with the line.
const CELL_FILL_ALPHA: f32 = 0.22;
const CHART_FILL_ALPHA: f32 = 0.16;
const CELL_STROKE: f32 = 1.3;
const CHART_STROKE: f32 = 1.5;
const DASHED_STROKE: f32 = 1.2;
const DASH: [f32; 2] = [3.0, 3.0];
const GRID_DASH: [f32; 2] = [2.0, 3.0];
const MARK_DASH: [f32; 2] = [1.5, 2.5];
const MARK_LABEL_SIZE: f32 = 10.0;
/// From the rule to its label.
const MARK_LABEL_GAP: f32 = 3.0;
/// Rows of mark labels a chart stacks before it drops one: a job that ended
/// as the next started puts two on one rule.
const MARK_ROWS: usize = 3;
/// A label's width per character, as a share of its size: a canvas cannot
/// measure text, and this errs wide for the digits and lower case it holds.
const MARK_CHAR_WIDTH: f32 = 0.6;

/// A plot's cached geometry, owned by the module that draws it.
#[derive(Debug, Default)]
pub struct Plot {
    cache: canvas::Cache<Renderer>,
    /// The colours the cache was drawn in. A palette change (the desktop
    /// switching to light) redraws the plot without waiting for a reading.
    colors: Cell<u64>,
}

impl Plot {
    /// The readings changed: the next frame rebuilds the geometry.
    pub fn invalidate(&self) {
        self.cache.clear();
    }
}

/// How one series is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// A line with the area under it tinted: the series the chart is about.
    Area,
    Solid,
    /// A secondary reading on another unit, such as a temperature over usage.
    Dashed,
}

/// One series of a chart, oldest reading first.
#[derive(Debug, Clone, Copy)]
pub struct Line<'a> {
    pub values: &'a [f32],
    /// The value at the bottom edge; by default the smaller of 0 and the
    /// lowest reading.
    pub min: Option<f32>,
    /// The value at the top edge; by default the highest reading.
    pub max: Option<f32>,
    pub color: Color,
    pub style: Style,
}

impl<'a> Line<'a> {
    /// A percentage, on a fixed 0 to 100 scale.
    pub fn percent(values: &'a [f32], color: Color, style: Style) -> Self {
        Self {
            values,
            min: Some(0.0),
            max: Some(100.0),
            color,
            style,
        }
    }
}

/// A moment on a history chart: a dotted rule where something happened (a
/// job started or ended), with a word or two at its top.
#[derive(Debug, Clone, PartialEq)]
pub struct Mark {
    /// Where on the chart, in slots from the oldest: a mark moves left with
    /// the lines, a slot per reading, and the chart's cache is only redrawn
    /// when one does.
    pub slot: usize,
    pub color: Color,
    pub label: String,
}

impl Mark {
    /// The slot `at_ms` falls in on a chart whose newest slot is `now_ms`, or
    /// `None` outside the [`LEN`] slots it spans.
    pub fn slot(now_ms: i64, at_ms: i64) -> Option<usize> {
        let period = PERIOD.as_millis() as i64;
        let age = (now_ms - at_ms + period / 2).div_euclid(period);
        (0..LEN as i64)
            .contains(&age)
            .then(|| LEN - 1 - age as usize)
    }
}

/// A trend in the height of a line of text: `values` as a filled line
/// `height` logical pixels tall, on an output at `scale` physical pixels per
/// logical one.
pub fn sparkline(values: &[f32], color: Color, height: f32, scale: f32) -> Sparkline<'_> {
    Sparkline {
        line: Line {
            values,
            min: None,
            max: None,
            color,
            style: Style::Area,
        },
        width: Length::Fill,
        height,
        scale: match scale.is_finite() && scale > 0.0 {
            true => scale,
            false => 1.0,
        },
        slots: 0,
        plot: None,
    }
}

/// A cell's sparkline: as tall as the digits beside it and twice as wide.
/// Shared, so an extension's cell trend looks like the CPU's.
pub fn cell_sparkline_size(font_size: f32) -> (f32, f32) {
    let height = (font_size * 0.9).round();
    (2.0 * height, height)
}

pub struct Sparkline<'a> {
    line: Line<'a>,
    width: Length,
    height: f32,
    scale: f32,
    slots: usize,
    plot: Option<&'a Plot>,
}

impl<'a> Sparkline<'a> {
    /// The value at the bottom edge, instead of the smaller of 0 and the
    /// lowest value.
    pub fn min(mut self, min: Option<f32>) -> Self {
        self.line.min = min;
        self
    }

    /// The value at the top edge, instead of the highest value.
    pub fn max(mut self, max: Option<f32>) -> Self {
        self.line.max = max;
        self
    }

    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    /// Lay the values out over `slots` places, the newest at the right edge,
    /// so a history that has only just started grows in from the right
    /// instead of stretching across the strip.
    pub fn slots(mut self, slots: usize) -> Self {
        self.slots = slots;
        self
    }

    /// Draw through `plot`'s cache, so frames between readings reuse the
    /// geometry and damage nothing. Without one the line is rebuilt, and
    /// repainted, on every frame.
    pub fn cache(mut self, plot: &'a Plot) -> Self {
        self.plot = Some(plot);
        self
    }
}

impl<'a> From<Sparkline<'a>> for Element<'a, Message> {
    fn from(sparkline: Sparkline<'a>) -> Self {
        canvas::Canvas::new(Graph {
            plot: sparkline.plot,
            lines: [sparkline.line],
            slots: sparkline.slots,
            grid: None,
            marks: Vec::new(),
            // At least one device pixel, so the line never fades out.
            stroke: CELL_STROKE.max(1.0 / sparkline.scale),
            fill: CELL_FILL_ALPHA,
        })
        .width(sparkline.width)
        .height(Length::Fixed(sparkline.height))
        .into()
    }
}

/// A popup's history chart: every line over the same `slots`, the newest at
/// the right edge, on a grid at nought, half and full scale, with `marks`
/// ruled across it.
pub fn chart<'a, const N: usize>(
    plot: &'a Plot,
    lines: [Line<'a>; N],
    slots: usize,
    grid: Color,
    height: f32,
    marks: Vec<Mark>,
) -> Element<'a, Message> {
    canvas::Canvas::new(Graph {
        plot: Some(plot),
        lines,
        slots,
        grid: Some(grid),
        marks,
        stroke: CHART_STROKE,
        fill: CHART_FILL_ALPHA,
    })
    .width(Length::Fill)
    .height(Length::Fixed(height))
    .into()
}

/// A level in a cell, beside its number: memory in use, VRAM in use. As wide
/// as a short word and as thick as a stroke of the digits, so it reads as part
/// of the reading rather than as a progress bar.
pub fn cell_meter<'a>(
    fraction: f32,
    color: Color,
    palette: &crate::theme::Palette,
    font_size: f32,
) -> Element<'a, Message> {
    let width = (font_size * 1.4).round();
    let height = (font_size * 0.3).round().max(3.0);
    popup::meter(fraction, color, palette, height)
        .apply(widget::container)
        .width(Length::Fixed(width))
        .into()
}

/// Height of a popup's history chart.
pub const CHART_HEIGHT: f32 = 72.0;

/// A popup block with the last three minutes of each series charted, `marks`
/// ruled across it, and a legend under the chart that names each line in its
/// own colour.
pub fn history<'a, const N: usize>(
    plot: &'a Plot,
    series: [(Line<'a>, &'a str); N],
    marks: Vec<Mark>,
    ctx: &Ctx,
) -> Element<'a, Message> {
    let legend = series.iter().fold(
        widget::Row::new().spacing(popup::ROW_GAP),
        |row, (line, label)| {
            let label = match line.style {
                Style::Dashed => format!("- - {label}"),
                Style::Area | Style::Solid => format!("— {label}"),
            };
            row.push(popup::detail(label, ctx).class(cosmic::theme::Text::Color(line.color)))
        },
    );
    popup::column()
        .push(chart(
            plot,
            series.map(|(line, _)| line),
            LEN,
            ctx.palette.hairline(),
            CHART_HEIGHT,
            marks,
        ))
        .push(popup::split(
            legend,
            [popup::detail("last 3 min", ctx)
                .class(cosmic::theme::Text::Color(ctx.palette.faint()))
                .into()],
        ))
        .into()
}

struct Graph<'a, const N: usize> {
    plot: Option<&'a Plot>,
    lines: [Line<'a>; N],
    slots: usize,
    grid: Option<Color>,
    marks: Vec<Mark>,
    stroke: f32,
    fill: f32,
}

impl<const N: usize> Graph<'_, N> {
    /// A fingerprint of every colour drawn, to notice a palette change, and
    /// of the marks, which move a slot at a time.
    fn colors(&self) -> u64 {
        let colors = self
            .lines
            .iter()
            .map(|line| line.color)
            .chain(self.grid)
            .chain(self.marks.iter().map(|mark| mark.color));
        let hash = colors.fold(0xcbf2_9ce4_8422_2325, |hash, color| {
            [color.r, color.g, color.b, color.a]
                .into_iter()
                .fold(hash, |hash, channel| {
                    (hash ^ u64::from(channel.to_bits())).wrapping_mul(0x100_0000_01b3)
                })
        });
        self.marks.iter().fold(hash, |hash, mark| {
            let hash = (hash ^ mark.slot as u64).wrapping_mul(0x100_0000_01b3);
            mark.label.bytes().fold(hash, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
            })
        })
    }

    /// Each mark's rule, under the lines, and its label at the top, on the
    /// side of the rule with room for it.
    fn draw_marks(&self, frame: &mut Frame<Renderer>, width: f32, height: f32) {
        let slots = self.slots.max(2);
        let rules: Vec<f32> = self
            .marks
            .iter()
            .map(|mark| {
                (mark.slot.min(slots - 1) as f32 * width / (slots - 1) as f32).round() + 0.5
            })
            .collect();
        let labels: Vec<(f32, f32)> = self
            .marks
            .iter()
            .zip(&rules)
            .map(|(mark, &x)| label_span(x, &mark.label, width))
            .collect();
        let rows = label_rows(&labels);
        for ((mark, &x), row) in self.marks.iter().zip(&rules).zip(rows) {
            let mut stroke = Stroke::default()
                .with_color(Color {
                    a: 0.8,
                    ..mark.color
                })
                .with_width(1.0);
            stroke.line_dash = LineDash {
                segments: &MARK_DASH,
                offset: 0,
            };
            frame.stroke(
                &Path::line(Point::new(x, 0.0), Point::new(x, height)),
                stroke,
            );
            let Some(row) = row else {
                continue;
            };
            let right = x > width / 2.0;
            frame.fill_text(canvas::Text {
                content: mark.label.clone(),
                position: Point::new(
                    match right {
                        true => x - MARK_LABEL_GAP,
                        false => x + MARK_LABEL_GAP,
                    },
                    1.0 + row as f32 * (MARK_LABEL_SIZE + 2.0),
                ),
                color: mark.color,
                size: MARK_LABEL_SIZE.into(),
                // The bar's family at regular weight: a mark's label is small print.
                font: cosmic::iced::Font {
                    weight: cosmic::iced::font::Weight::Normal,
                    ..crate::theme::bar_font()
                },
                align_x: match right {
                    true => cosmic::iced::advanced::text::Alignment::Right,
                    false => cosmic::iced::advanced::text::Alignment::Left,
                },
                ..canvas::Text::default()
            });
        }
    }

    fn draw_into(&self, frame: &mut Frame<Renderer>) {
        let (width, height) = (frame.width(), frame.height());
        if let Some(grid) = self.grid {
            for (fraction, dashed) in [(0.0, false), (0.5, true), (1.0, true)] {
                // Half a pixel in from the edge, so the outer lines are not
                // half clipped.
                let y = 0.5 + (height - 1.0) * (1.0 - fraction);
                let path = Path::line(Point::new(0.0, y), Point::new(width, y));
                let mut stroke = Stroke::default().with_color(grid).with_width(1.0);
                if dashed {
                    stroke.line_dash = LineDash {
                        segments: &GRID_DASH,
                        offset: 0,
                    };
                }
                frame.stroke(&path, stroke);
            }
        }
        self.draw_marks(frame, width, height);
        for line in &self.lines {
            self.draw_line(frame, line, width, height);
        }
    }

    fn draw_line(&self, frame: &mut Frame<Renderer>, line: &Line<'_>, width: f32, height: f32) {
        if line.values.is_empty() {
            return;
        }
        let stroke_width = match line.style {
            Style::Dashed => DASHED_STROKE,
            Style::Area | Style::Solid => self.stroke,
        };
        let points = Points::new(line, self.slots, width, height, stroke_width);
        // A reading alone between two gaps has no line to draw, and a path of
        // one point is not a path to the rasteriser.
        let runs = || points.runs().filter(|run| run.clone().nth(1).is_some());
        if runs().next().is_none() {
            return;
        }
        if line.style == Style::Area {
            let area = Path::new(|path| {
                for run in runs() {
                    let (Some(first), Some(last)) = (run.clone().next(), run.clone().last()) else {
                        continue;
                    };
                    path.move_to(Point::new(first.x, height));
                    for point in run {
                        path.line_to(point);
                    }
                    path.line_to(Point::new(last.x, height));
                    path.close();
                }
            });
            frame.fill(
                &area,
                Color {
                    a: self.fill,
                    ..line.color
                },
            );
        }
        let path = Path::new(|path| {
            for run in runs() {
                for (index, point) in run.enumerate() {
                    match index {
                        0 => path.move_to(point),
                        _ => path.line_to(point),
                    }
                }
            }
        });
        let mut stroke = Stroke::default()
            .with_color(line.color)
            .with_width(stroke_width)
            .with_line_join(canvas::LineJoin::Round);
        if line.style == Style::Dashed {
            stroke.line_dash = LineDash {
                segments: &DASH,
                offset: 0,
            };
        }
        frame.stroke(&path, stroke);
    }
}

/// Where a series' readings fall in a plot `width` by `height`.
struct Points<'a> {
    values: &'a [f32],
    /// The values at the bottom and top edges.
    low: f32,
    high: f32,
    /// Slots before the first reading, when the history is shorter than the
    /// plot is wide.
    offset: usize,
    step: f32,
    top: f32,
    span: f32,
}

impl<'a> Points<'a> {
    fn new(line: &Line<'a>, slots: usize, width: f32, height: f32, stroke: f32) -> Self {
        let values = line.values;
        let slots = slots.max(values.len());
        let (low, high) = bounds(values, line.min, line.max);
        Self {
            values,
            low,
            high,
            offset: slots - values.len(),
            step: match slots {
                0 | 1 => 0.0,
                slots => width / (slots - 1) as f32,
            },
            // Half a stroke in from the top and bottom, so a reading at either
            // end of the scale is drawn whole.
            top: stroke / 2.0,
            span: (height - stroke).max(0.0),
        }
    }

    fn point(&self, index: usize, value: f32) -> Point {
        let x = (self.offset + index) as f32 * self.step;
        let level = ((value - self.low) / (self.high - self.low)).clamp(0.0, 1.0);
        Point::new(x, self.top + self.span * (1.0 - level))
    }

    /// Unbroken runs of readings: a slot with no reading ends a run, so a gap
    /// stays a gap instead of being bridged by a straight line. Walks the
    /// readings in place; nothing is collected.
    fn runs(&self) -> impl Iterator<Item = impl Iterator<Item = Point> + Clone + '_> + '_ {
        let mut index = 0;
        std::iter::from_fn(move || {
            let values = self.values.iter().copied();
            let start = index + values.clone().skip(index).position(|v| !v.is_nan())?;
            let count = values
                .clone()
                .skip(start)
                .take_while(|v| !v.is_nan())
                .count();
            index = start + count;
            Some(
                values
                    .enumerate()
                    .skip(start)
                    .take(count)
                    .map(move |(index, value)| self.point(index, value)),
            )
        })
    }
}

/// The values at the bottom and top edges, as the extension sparkline has
/// them: the floor defaults to zero, so a load of 40-45% does not fill the
/// strip as if it swung from empty to full, and a flat run gets a span of one
/// so it draws as a level line rather than a division by zero. Gaps are
/// skipped.
fn bounds(values: &[f32], min: Option<f32>, max: Option<f32>) -> (f32, f32) {
    let readings = || values.iter().copied().filter(|value| !value.is_nan());
    let low = min.unwrap_or_else(|| readings().fold(0.0, f32::min));
    let high = max.unwrap_or_else(|| readings().fold(low, f32::max));
    match high > low {
        true => (low, high),
        false => (low, low + 1.0),
    }
}

impl<const N: usize> canvas::Program<Message, Theme, Renderer> for Graph<'_, N> {
    type State = ();

    fn draw(
        &self,
        _state: &(),
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry<Renderer>> {
        let Some(plot) = self.plot else {
            let mut frame = Frame::new(renderer, bounds.size());
            self.draw_into(&mut frame);
            return vec![frame.into_geometry()];
        };
        let colors = self.colors();
        if plot.colors.replace(colors) != colors {
            plot.invalidate();
        }
        vec![
            plot.cache
                .draw(renderer, bounds.size(), |frame| self.draw_into(frame)),
        ]
    }
}

/// Where a mark's label lies across a chart `width` wide, as `draw_marks`
/// places it: after its rule on the left half, before it on the right.
fn label_span(x: f32, label: &str, width: f32) -> (f32, f32) {
    let length = label.chars().count() as f32 * MARK_LABEL_SIZE * MARK_CHAR_WIDTH;
    match x > width / 2.0 {
        true => (x - MARK_LABEL_GAP - length, x),
        false => (x, x + MARK_LABEL_GAP + length),
    }
}

/// The row each label goes in, the first where it overlaps none already
/// placed, or `None` past [`MARK_ROWS`]: the rule is drawn, the label is not.
fn label_rows(spans: &[(f32, f32)]) -> Vec<Option<usize>> {
    let mut rows: [Vec<(f32, f32)>; MARK_ROWS] = Default::default();
    spans
        .iter()
        .map(|&(start, end)| {
            let row = rows.iter().position(|row| {
                row.iter()
                    .all(|&(other_start, other_end)| end <= other_start || other_end <= start)
            })?;
            rows[row].push((start, end));
            Some(row)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_labels_that_would_overlap_stack_and_the_overflow_is_dropped() {
        let spans = [
            (10.0, 60.0),
            (30.0, 80.0),
            (70.0, 90.0),
            (0.0, 100.0),
            (0.0, 100.0),
        ];
        assert_eq!(
            label_rows(&spans),
            [Some(0), Some(1), Some(0), Some(2), None]
        );
        // Either side of the middle, a label reads away from the edge.
        assert_eq!(label_span(10.0, "ab", 100.0), (10.0, 10.0 + 3.0 + 12.0));
        assert_eq!(label_span(90.0, "ab", 100.0), (90.0 - 3.0 - 12.0, 90.0));
    }

    fn line(values: &[f32]) -> Line<'_> {
        Line::percent(values, Color::WHITE, Style::Solid)
    }

    fn runs(points: &Points<'_>) -> Vec<Vec<(f32, f32)>> {
        points
            .runs()
            .map(|run| run.map(|point| (point.x, point.y)).collect())
            .collect()
    }

    #[test]
    fn readings_are_placed_newest_at_the_right_edge() {
        let values = [0.0, 50.0, 100.0];
        // Three readings in a five-slot plot start two slots in.
        let points = Points::new(&line(&values), 5, 40.0, 12.0, 2.0);
        assert_eq!(
            runs(&points),
            [vec![(20.0, 11.0), (30.0, 6.0), (40.0, 1.0)]]
        );
    }

    #[test]
    fn a_gap_splits_the_line_and_out_of_range_values_clamp() {
        let values = [f32::NAN, 10.0, 150.0, f32::NAN, f32::NAN, -5.0, f32::NAN];
        let points = Points::new(&line(&values), 7, 60.0, 10.0, 0.0);
        let runs = runs(&points);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0], [(10.0, 9.0), (20.0, 0.0)]);
        assert_eq!(runs[1], [(50.0, 10.0)]);
    }

    #[test]
    fn nothing_to_draw_is_no_run() {
        let points = Points::new(&line(&[]), 60, 24.0, 12.0, 1.3);
        assert_eq!(points.runs().count(), 0);
        let blank = [f32::NAN; 3];
        let points = Points::new(&line(&blank), 60, 24.0, 12.0, 1.3);
        assert_eq!(points.runs().count(), 0);
    }

    #[test]
    fn unpinned_bounds_float_from_zero_to_the_highest_reading() {
        assert_eq!(bounds(&[40.0, 45.0], None, None), (0.0, 45.0));
        assert_eq!(bounds(&[-3.0, 5.0], None, None), (-3.0, 5.0));
        assert_eq!(bounds(&[0.0, 0.0], None, None), (0.0, 1.0));
        assert_eq!(bounds(&[f32::NAN, 7.0], None, None), (0.0, 7.0));
        assert_eq!(bounds(&[200.0], Some(0.0), Some(100.0)), (0.0, 100.0));
    }

    #[test]
    fn a_mark_falls_in_the_slot_of_its_reading_and_leaves_with_the_history() {
        let period = PERIOD.as_millis() as i64;
        let now = 1_000_000;
        assert_eq!(Mark::slot(now, now), Some(LEN - 1));
        // Rounded to the nearest slot.
        assert_eq!(Mark::slot(now, now - period + period / 4), Some(LEN - 2));
        assert_eq!(Mark::slot(now, now - (LEN as i64 - 1) * period), Some(0));
        assert_eq!(Mark::slot(now, now - LEN as i64 * period), None);
        // Clocks disagree by a little; the future is off the chart.
        assert_eq!(Mark::slot(now, now + period), None);
    }

    #[test]
    fn a_single_slot_plot_does_not_divide_by_zero() {
        let points = Points::new(&line(&[40.0]), 1, 24.0, 12.0, 0.0);
        let runs = runs(&points);
        assert_eq!(runs.len(), 1);
        assert!(runs[0][0].0.is_finite());
    }
}
