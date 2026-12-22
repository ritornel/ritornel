//! Stacked listening river geometry, spring motion, accent colour ramp, and
//! calendar-aligned stream and span helpers ("History tab and Lean back" in
//! docs/internals/desktop.md).
//!
//! Smoothing and stacking run once in [`Flow::new`]. Each frame computes a
//! weighted blend of the lifetime silhouette and month-level detail in
//! [`Flow::pour`], emitting quadratic B-spline edges directly for GPUI.

use std::f32::consts::TAU;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use gpui::{Hsla, Path, PathBuilder, Pixels, Point, Rgba, SpringConfig, SpringState, point, px};
use ritornel_contract::{HistoryScope, HistorySpan};

use crate::theme;

/// Short month names for axes and date spans.
pub(crate) const SHORT_MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Full month names for captions and the Months list.
pub(crate) const FULL_MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// How much of the plot height the stream fills at its tallest point.
const FILL: f32 = 0.92;
/// Share of horizontal width taken by the opened year when there are multiple years.
const SHARE: f32 = 0.44;
/// Steps beside the open column over which horizontal spreading tapers out.
const SHOULDER: f32 = 1.;
/// Steps at each side of the open column blending lifetime smoothing into monthly detail.
const BLEND: f32 = 2.;
/// Months over which a newly-born discovery layer rises from zero.
const BIRTH: f32 = 5.;
/// Settling tolerance for spring motion.
const SETTLED: f32 = 0.000_25;

/// Linear interpolation between `from` and `to`.
pub(crate) fn lerp(from: f32, to: f32, t: f32) -> f32 {
    from + (to - from) * t
}

/// Progress of `value` from `from` to `to`, clamped to `0..=1`. `to` may be smaller.
pub(crate) fn ramp(value: f32, from: f32, to: f32) -> f32 {
    if from == to {
        return if value < from { 0. } else { 1. };
    }
    ((value - from) / (to - from)).clamp(0., 1.)
}

/// Premultiplied-alpha colour blend so a colour fading in from transparent keeps its hue.
pub(crate) fn mix_rgba(from: Rgba, to: Rgba, t: f32) -> Rgba {
    let a = lerp(from.a, to.a, t);
    if a <= f32::EPSILON {
        return Rgba { a: 0., ..to };
    }
    let ch = |c0: f32, c1: f32| lerp(c0 * from.a, c1 * to.a, t) / a;
    Rgba {
        r: ch(from.r, to.r),
        g: ch(from.g, to.g),
        b: ch(from.b, to.b),
        a,
    }
}

/// A unitless progress value (`0..=1`) that can be sliced into sub-stages and eased.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Stage(f32);

impl Stage {
    pub(crate) fn at(t: f32) -> Self {
        Self(t)
    }

    pub(crate) fn eased(self) -> Self {
        let t = self.0.clamp(0., 1.);
        Self(t * t * (3. - 2. * t))
    }

    pub(crate) fn value(self) -> f32 {
        self.0
    }
}

/// Spring response (seconds) and damping ratio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Feel {
    pub response: f32,
    pub damping: f32,
}

impl Feel {
    /// Continuous year opening and gliding across the river.
    pub(crate) const SMOOTH: Self = Self {
        response: 0.34,
        damping: 1.,
    };

    fn config(self) -> SpringConfig {
        let rate = TAU / self.response;
        SpringConfig::new(rate * rate, 2. * self.damping * rate, 1.)
    }
}

/// One animated scalar driven by a critically damped spring, storing distance
/// to target so large targets settle cleanly without precision loss.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Spring {
    left: SpringState,
    target: f32,
    at: Option<Instant>,
}

impl Spring {
    pub(crate) fn settled(value: f32) -> Self {
        Self {
            left: SpringState::default(),
            target: value,
            at: None,
        }
    }

    pub(crate) fn value(&self) -> f32 {
        self.target + self.left.position
    }

    pub(crate) fn snap(&mut self, value: f32) {
        self.target = value;
        self.left = SpringState::default();
        self.at = None;
    }

    pub(crate) fn aim(&mut self, target: f32, still: bool, now: Instant) {
        if still {
            self.snap(target);
            return;
        }
        if (self.target - target).abs() > f32::EPSILON {
            self.left.position += self.target - target;
            self.target = target;
            self.at.get_or_insert(now);
        }
    }

    /// Advances the spring to `now`, returning `(current_value, still_moving)`.
    pub(crate) fn step_to(&mut self, feel: Feel, still: bool, now: Instant) -> (f32, bool) {
        if still {
            self.left = SpringState::default();
            self.at = None;
            return (self.target, false);
        }
        let dt = self
            .at
            .map_or(0., |prev| now.saturating_duration_since(prev).as_secs_f32())
            .min(0.05);
        self.at = Some(now);
        self.step_dt(feel, dt);
        let moving = !self.arrived();
        if !moving {
            self.at = None;
        }
        (self.value(), moving)
    }

    fn step_dt(&mut self, feel: Feel, dt: f32) {
        if self.arrived() {
            return;
        }
        let config = feel.config();
        self.left = config.step(self.left, 0., dt);
        if !self.left.position.is_finite() || config.is_settled(self.left, 0., SETTLED) {
            self.left = SpringState::default();
        }
    }

    pub(crate) fn arrived(&self) -> bool {
        self.left == SpringState::default()
    }
}

/// Shades of the app's accent for the all-music river (oldest darkest) and small charts.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RiverPalette {
    pub ground: Rgba,
    /// Band fills, oldest first (darkest to lightest).
    pub bands: Vec<Rgba>,
    /// Subtle bed colour revealed through inter-band seams.
    pub seam_bed: Rgba,
    /// Single-colour ink for small charts on time rows.
    pub chart: Rgba,
    /// Visibility factor for non-selected years when a year is open.
    pub dim: f32,
}

impl RiverPalette {
    /// Builds `count` band colours from `acc` (oldest darkest, newest lightest).
    pub(crate) fn from_accent(acc: Rgba, bg: Rgba, count: usize, dark: bool) -> Self {
        let hsla = Hsla::from(acc);
        let achromatic = hsla.s < 0.05;
        let hue = hsla.h * 360.;
        let band = |at: usize| {
            let along = if count <= 1 {
                0.65
            } else {
                at as f32 / (count - 1) as f32
            };
            let sat = if achromatic {
                0.
            } else if dark {
                lerp(0.30, 0.42, along)
            } else {
                lerp(0.34, 0.54, along)
            };
            let light = if dark {
                lerp(0.30, 0.76, along)
            } else {
                lerp(0.30, 0.72, along)
            };
            let [r, g, b] = theme::hsl(hue, sat, light);
            Rgba { r, g, b, a: 1. }
        };
        let chart = if dark { theme::mix(acc, bg, 0.08) } else { acc };
        let seam_bed = if dark {
            Rgba {
                r: 0.,
                g: 0.,
                b: 0.,
                a: 0.42,
            }
        } else {
            Rgba {
                r: 0.11,
                g: 0.13,
                b: 0.19,
                a: 0.24,
            }
        };
        Self {
            ground: bg,
            bands: (0..count).map(band).collect(),
            seam_bed,
            chart,
            dim: 0.44,
        }
    }
}

/// Stacked cumulative edge positions as shares of the box height (top edge first).
#[derive(Debug)]
struct Stack {
    edges: Vec<Vec<f32>>,
}

impl Stack {
    fn new(bands: &[Vec<f32>], tall: &[f32]) -> Self {
        let total: Vec<f32> = (0..tall.len()).map(|at| sum_at(bands, at)).collect();
        let mut edges = vec![vec![0.; tall.len()]];
        for band in bands.iter().rev() {
            let Some(above) = edges.last() else { break };
            let below = above
                .iter()
                .zip(band)
                .zip(total.iter().zip(tall))
                .map(|((above, value), (total, tall))| above + value / total.max(1e-6) * tall)
                .collect();
            edges.push(below);
        }
        Self { edges }
    }
}

fn sum_at(bands: &[Vec<f32>], at: usize) -> f32 {
    bands.iter().filter_map(|band| band.get(at)).sum()
}

/// Gaussian smoothing over `width` steps restricted to `at >= born`.
fn smooth(values: &[f32], born: usize, width: f32, taper: bool) -> Vec<f32> {
    let reach = (width * 2.5).ceil() as usize;
    (0..values.len())
        .map(|at| {
            if at < born {
                return 0.;
            }
            let near = at.saturating_sub(reach).max(born)..(at + reach + 1).min(values.len());
            let (sum, weight) = near.fold((0., 0.), |(sum, weight), other| {
                let far = (other as f32 - at as f32) / width;
                let w = (-far * far / 2.).exp();
                (
                    sum + values.get(other).copied().unwrap_or(0.) * w,
                    weight + w,
                )
            });
            if weight <= 0. {
                return 0.;
            }
            sum / weight * alive(at, born, taper)
        })
        .collect()
}

fn alive(at: usize, born: usize, taper: bool) -> f32 {
    if !taper || born == 0 {
        return 1.;
    }
    Stage::at(ramp(at as f32 + 1., born as f32, born as f32 + BIRTH))
        .eased()
        .value()
}

/// Precomputed multi-band listening stream ready to pour into any [`Shape`].
#[derive(Debug)]
pub(crate) struct Flow {
    per: usize,
    steps: usize,
    born: Vec<usize>,
    whole: Stack,
    close: Stack,
}

/// Layout and animation state of the stream for one frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Shape {
    pub width: f32,
    pub height: f32,
    pub column: f32,
    pub open: f32,
}

impl Flow {
    /// Builds a [`Flow`] from `bands` (oldest first), with `per` steps per column.
    pub(crate) fn new(bands: &[Vec<f32>], per: usize) -> Self {
        let per = per.max(1);
        let steps = bands.iter().map(Vec::len).max().unwrap_or(0);
        let born: Vec<usize> = bands
            .iter()
            .map(|band| band.iter().position(|value| *value > 0.).unwrap_or(steps))
            .collect();
        let all: Vec<f32> = (0..steps).map(|at| sum_at(bands, at)).collect();
        let first_active = all.iter().position(|v| *v > 0.).unwrap_or(0);
        let smoothed = |width: f32| -> (Vec<Vec<f32>>, Vec<f32>) {
            let smoothed_bands: Vec<Vec<f32>> = bands
                .iter()
                .zip(&born)
                .enumerate()
                .map(|(idx, (band, &b))| smooth(band, b, width, idx > 0))
                .collect();
            let tall: Vec<f32> = smooth(&all, first_active, width, false)
                .into_iter()
                .map(|v| v.max(0.).powf(0.62))
                .collect();
            (smoothed_bands, tall)
        };
        let (whole, whole_tall) = smoothed(1.35);
        let (close, close_tall) = smoothed(0.75);
        let most = whole_tall
            .iter()
            .chain(&close_tall)
            .copied()
            .fold(1e-6, f32::max);
        let scaled =
            |tall: Vec<f32>| -> Vec<f32> { tall.into_iter().map(|t| t / most * FILL).collect() };
        Self {
            per,
            steps,
            whole: Stack::new(&whole, &scaled(whole_tall)),
            close: Stack::new(&close, &scaled(close_tall)),
            born: born.into_iter().rev().collect(),
        }
    }

    pub(crate) fn bands(&self) -> usize {
        self.born.len()
    }

    pub(crate) fn columns(&self) -> usize {
        self.steps / self.per
    }

    pub(crate) fn per(&self) -> usize {
        self.per
    }

    pub(crate) fn spread(&self, shape: &Shape) -> Spread {
        Spread::new(self.steps, self.per, shape)
    }

    /// Evaluates every edge at every step for `shape`.
    pub(crate) fn pour(&self, shape: &Shape) -> Poured {
        let spread = self.spread(shape);
        let middles = || (0..self.steps).map(|at| at as f32 + 0.5);
        let close: Vec<f32> = middles()
            .map(|at| (spread.near(at) * shape.open).clamp(0., 1.))
            .collect();
        let (h, middle) = (shape.height, shape.height / 2.);
        let row = |stack: &Stack, at: usize| stack.edges.get(at).cloned().unwrap_or_default();
        let tall: Vec<f32> = row(&self.whole, self.bands())
            .iter()
            .zip(&row(&self.close, self.bands()))
            .zip(&close)
            .map(|((whole, near), t)| lerp(*whole, *near, *t) * h)
            .collect();
        let edges = self
            .whole
            .edges
            .iter()
            .zip(&self.close.edges)
            .map(|(whole, near)| {
                whole
                    .iter()
                    .zip(near)
                    .zip(close.iter().zip(&tall))
                    .map(|((w, n), (t, tall))| middle - tall / 2. + lerp(*w, *n, *t) * h)
                    .collect()
            })
            .collect();
        Poured {
            xs: middles().map(|at| spread.x(at)).collect(),
            edges,
            born: self.born.clone(),
            width: shape.width,
            origin: Point::default(),
        }
    }
}

/// Horizontal mapping from step indices to points, smoothly expanding one column.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Spread {
    width: f32,
    steps: f32,
    per: f32,
    from: f32,
    extra: f32,
    total: f32,
}

impl Spread {
    fn new(steps: usize, per: usize, shape: &Shape) -> Self {
        let (steps_f, per_f) = (steps as f32, per.max(1) as f32);
        let mut spread = Self {
            width: shape.width.max(0.),
            steps: steps_f,
            per: per_f,
            from: (shape.column * per_f).clamp(0., (steps_f - per_f).max(0.)),
            extra: 0.,
            total: steps_f.max(1.),
        };
        if steps <= per {
            return spread;
        }
        let area = spread.before(steps_f);
        let base_share = per_f / steps_f.max(1.);
        let target_share = SHARE.max(base_share);
        let share = lerp(base_share, target_share, shape.open.clamp(0., 1.));
        let denom = per_f - share * area;
        if denom > 1e-4 {
            spread.extra = ((share * steps_f - per_f) / denom).max(0.);
        }
        spread.total = (steps_f + spread.extra * area).max(1.);
        spread
    }

    fn near(&self, at: f32) -> f32 {
        let (from, to) = (self.from, self.from + self.per);
        ramp(at, from - 0.5, from - 0.5 + BLEND).min(ramp(at, to + 0.5, to + 0.5 - BLEND))
    }

    fn before(&self, at: f32) -> f32 {
        let rise = |past: f32| {
            let on = past.clamp(0., SHOULDER);
            on * on / (2. * SHOULDER) + (past - SHOULDER).max(0.)
        };
        let upto = |at: f32| rise(at - self.from + SHOULDER) - rise(at - self.from - self.per);
        upto(at) - upto(0.)
    }

    pub(crate) fn x(&self, at: f32) -> f32 {
        (at + self.extra * self.before(at)) / self.total * self.width
    }

    pub(crate) fn column(&self, at: f32) -> (f32, f32) {
        (self.x(at * self.per), self.x((at + 1.) * self.per))
    }

    pub(crate) fn column_at(&self, x: f32) -> usize {
        let columns = (self.steps / self.per.max(1.)) as usize;
        if columns == 0 {
            return 0;
        }
        (1..columns)
            .take_while(|at| self.x(*at as f32 * self.per) <= x)
            .count()
    }

    pub(crate) fn step_in_column(&self, column: usize, x: f32) -> Option<usize> {
        let base = column as f32 * self.per;
        let (from, to) = (self.x(base), self.x(base + self.per));
        if x < from || x > to {
            return None;
        }
        let per = self.per as usize;
        let idx = (1..per)
            .take_while(|step| self.x(base + *step as f32) <= x)
            .count();
        Some(idx.min(per.saturating_sub(1)))
    }
}

/// Band seam parameters.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Seam {
    pub gap: f32,
}

/// Evaluated stream edges for one frame, ready to emit GPUI paths and frost samples.
#[derive(Clone, Debug)]
pub(crate) struct Poured {
    pub xs: Vec<f32>,
    pub edges: Vec<Vec<f32>>,
    born: Vec<usize>,
    width: f32,
    origin: Point<Pixels>,
}

impl Poured {
    pub(crate) fn at(mut self, origin: Point<Pixels>) -> Self {
        self.origin = origin;
        self
    }

    pub(crate) fn outline(&self, at: usize, steps: Range<usize>, seam: Seam) -> Option<Path> {
        let top = self.edges.get(at)?;
        let bottom = self.edges.get(at + 1)?;
        let born = self.born.get(at).copied()?;
        let steps = steps.start.max(born.saturating_sub(1))..steps.end.min(self.xs.len());
        let last = at + 2 == self.edges.len();
        let under = steps.clone().filter_map(|step| {
            let (from, to) = (*top.get(step)?, *bottom.get(step)?);
            if last {
                return Some(to);
            }
            let gap = (seam.gap * self.steep(bottom, step)).min((to - from) * 0.22);
            Some(to - gap)
        });
        let place = |step: usize, y: f32| -> Option<Point<Pixels>> {
            Some(self.origin + point(px(*self.xs.get(step)?), px(y)))
        };
        let above: Vec<Point<Pixels>> = steps
            .clone()
            .filter_map(|step| place(step, *top.get(step)?))
            .collect();
        let below: Vec<Point<Pixels>> = steps
            .clone()
            .zip(under)
            .filter_map(|(step, y)| place(step, y))
            .collect();
        build_outline(&above, &below, self.ends(&steps))
    }

    pub(crate) fn whole(&self, inset: f32) -> Option<Path> {
        let (top, bottom) = (self.edges.first()?, self.edges.last()?);
        let inset_at = |step: usize| {
            let room = bottom.get(step).zip(top.get(step)).map(|(b, t)| b - t);
            inset.min(room.unwrap_or_default() / 2.)
        };
        let place = |(step, (x, y)): (usize, (&f32, &f32)), by: f32| {
            self.origin + point(px(*x), px(y + by * inset_at(step)))
        };
        let above = self.xs.iter().zip(top).enumerate();
        let below = self.xs.iter().zip(bottom).enumerate();
        build_outline(
            &above.map(|at| place(at, 1.)).collect::<Vec<_>>(),
            &below.map(|at| place(at, -1.)).collect::<Vec<_>>(),
            self.ends(&(0..self.xs.len())),
        )
    }

    fn steep(&self, edge: &[f32], step: usize) -> f32 {
        let last = self.xs.len().saturating_sub(1);
        let (from, to) = (step.saturating_sub(1), (step + 1).min(last));
        let between = |row: &[f32]| Some(row.get(to)? - row.get(from)?);
        let slope = between(edge).zip(between(&self.xs));
        slope.map_or(1., |(down, across)| {
            (down / across.max(1e-3)).hypot(1.).min(3.)
        })
    }

    fn ends(&self, steps: &Range<usize>) -> (Option<Pixels>, Option<Pixels>) {
        (
            (steps.start == 0).then_some(self.origin.x),
            (steps.end == self.xs.len()).then_some(self.origin.x + px(self.width)),
        )
    }

    /// Samples `(top, bottom)` edges of band `at` at `x` (stream points) for backdrop frost.
    pub(crate) fn sample_band_y(&self, at: usize, x: f32) -> Option<(f32, f32)> {
        if self.xs.is_empty() {
            return None;
        }
        let top = self.edges.get(at)?;
        let bottom = self.edges.get(at + 1)?;
        let right = self.xs.partition_point(|&sx| sx < x);
        let sample = |row: &[f32]| -> Option<f32> {
            if right == 0 {
                return row.first().copied();
            }
            if right >= self.xs.len() {
                return row.last().copied();
            }
            let left = right - 1;
            let (x0, x1) = (*self.xs.get(left)?, *self.xs.get(right)?);
            let t = ((x - x0) / (x1 - x0).max(1e-4)).clamp(0., 1.);
            Some(lerp(*row.get(left)?, *row.get(right)?, t))
        };
        Some((sample(top)?, sample(bottom)?))
    }
}

fn build_outline(
    above: &[Point<Pixels>],
    below: &[Point<Pixels>],
    (left, right): (Option<Pixels>, Option<Pixels>),
) -> Option<Path> {
    if above.len() < 2 || above.len() != below.len() {
        return None;
    }
    let out = |at: Option<&Point<Pixels>>, x: Option<Pixels>| -> Option<Point<Pixels>> {
        let at = at?;
        Some(point(x.unwrap_or(at.x), at.y))
    };
    let mut path = PathBuilder::fill();
    path.move_to(out(above.first(), left)?);
    append_edge(&mut path, above.iter().copied());
    path.line_to(out(above.last(), right)?);
    path.line_to(out(below.last(), right)?);
    append_edge(&mut path, below.iter().rev().copied());
    path.line_to(out(below.first(), left)?);
    path.close();
    path.build().ok()
}

fn append_edge(path: &mut PathBuilder, points: impl Iterator<Item = Point<Pixels>>) {
    let mut before: Option<Point<Pixels>> = None;
    let mut first = true;
    for at in points {
        if let Some(prev) = before {
            let between = point((prev.x + at.x) / 2., (prev.y + at.y) / 2.);
            if first {
                path.line_to(prev);
                path.line_to(between);
                first = false;
            } else {
                path.curve_to(between, prev);
            }
        }
        before = Some(at);
    }
    if let Some(last) = before {
        path.line_to(last);
    }
}

/// Calendar-aligned representation of an all-music monthly [`HistorySpan`] for
/// the river and time lists.
#[derive(Debug)]
pub(crate) struct CalendarStream {
    pub first_year: i32,
    pub last_year: i32,
    pub years: usize,
    pub span_label: String,
    /// Monthly play totals aligned to `first_year-01 ..= last_year-12`.
    pub month_totals: Vec<u64>,
    /// Yearly play totals aligned to `first_year ..= last_year`.
    pub year_totals: Vec<u64>,
    /// Sorted cohort years (`SpanSeries.cohort_year`) matching `flow` bands.
    #[cfg(test)]
    pub cohort_years: Vec<i32>,
    /// Precomputed river geometry.
    pub flow: Arc<Flow>,
}

impl CalendarStream {
    /// Aligns an all-music monthly [`HistorySpan`] (`by: "month"`,
    /// `layers: "artist_first_played_year"`) onto whole calendar years so each
    /// river column is one year (`Jan..Dec`). Builds the month axis from
    /// `buckets[0].period` through the later of `todayDate`'s month and the
    /// last non-empty bucket's month, filling missing months with zero.
    /// Returns `None` when the span has no plays or no cohort series.
    pub(crate) fn from_all_music_span(span: &HistorySpan) -> Option<Self> {
        let mut parsed: Vec<(i32, &ritornel_contract::SpanBucket)> = span
            .buckets
            .iter()
            .filter(|b| b.plays > 0)
            .filter_map(|b| Some((parse_month_opt(&b.period)?, b)))
            .collect();
        if parsed.is_empty() {
            return None;
        }
        parsed.sort_by_key(|(m, _)| *m);
        let start = parsed.first()?.0;
        let last_bucket = parsed.last()?.0;
        let today_month = parse_month_opt(&span.today_date);
        let end = today_month.map_or(last_bucket, |tm| last_bucket.max(tm));
        let first_year = start.div_euclid(12);
        let last_year = end.div_euclid(12);
        let years = (last_year - first_year + 1).max(1) as usize;
        let steps = years * 12;

        let mut month_totals = vec![0u64; steps];
        for &(m_idx, bucket) in &parsed {
            let slot = (m_idx - first_year * 12) as usize;
            if let Some(cell) = month_totals.get_mut(slot) {
                *cell += bucket.plays;
            }
        }
        if month_totals.iter().all(|&plays| plays == 0) {
            return None;
        }
        let year_totals: Vec<u64> = (0..years)
            .map(|y| {
                month_totals
                    .get(y * 12..(y + 1) * 12)
                    .map_or(0, |slice| slice.iter().sum())
            })
            .collect();

        let mut cohort_years: Vec<i32> = span.series.iter().filter_map(|s| s.cohort_year).collect();
        cohort_years.sort_unstable();
        cohort_years.dedup();
        if cohort_years.is_empty() {
            return None;
        }
        let series_to_band: Vec<Option<usize>> = span
            .series
            .iter()
            .map(|s| {
                s.cohort_year
                    .and_then(|y| cohort_years.iter().position(|&cy| cy == y))
            })
            .collect();
        let mut bands = vec![vec![0f32; steps]; cohort_years.len()];
        for &(m_idx, bucket) in &parsed {
            let slot = (m_idx - first_year * 12) as usize;
            for lp in &bucket.layers {
                if let Some(Some(band)) = series_to_band.get(lp.series as usize)
                    && let Some(cell) = bands.get_mut(*band).and_then(|row| row.get_mut(slot))
                {
                    *cell += lp.plays as f32;
                }
            }
        }
        let flow = Arc::new(Flow::new(&bands, 12));

        Some(Self {
            first_year,
            last_year,
            years,
            span_label: format_month_index_span(start, end),
            month_totals,
            year_totals,
            #[cfg(test)]
            cohort_years,
            flow,
        })
    }

    pub(crate) fn year_index(&self, year: i32) -> Option<usize> {
        if year < self.first_year || year > self.last_year {
            return None;
        }
        Some((year - self.first_year) as usize)
    }

    pub(crate) fn year_at(&self, index: usize) -> Option<i32> {
        (index < self.years).then_some(self.first_year + index as i32)
    }

    pub(crate) fn year_plays(&self, year: i32) -> u64 {
        self.year_index(year)
            .and_then(|idx| self.year_totals.get(idx).copied())
            .unwrap_or(0)
    }

    pub(crate) fn month_plays(&self, year: i32, month: usize) -> u64 {
        self.year_index(year)
            .and_then(|idx| self.month_totals.get(idx * 12 + month).copied())
            .unwrap_or(0)
    }

    /// Twelve monthly play counts (`Jan..Dec`) for `year`.
    pub(crate) fn year_month_bars(&self, year: i32) -> [u64; 12] {
        let mut bars = [0u64; 12];
        for (m, slot) in bars.iter_mut().enumerate() {
            *slot = self.month_plays(year, m);
        }
        bars
    }

    /// Sorted ascending list of calendar years with at least one play.
    pub(crate) fn active_years(&self) -> Vec<i32> {
        self.year_totals
            .iter()
            .enumerate()
            .filter_map(|(idx, &plays)| (plays > 0).then_some(self.first_year + idx as i32))
            .collect()
    }
}

/// One non-empty calendar year in the Years list, aggregated from either yearly
/// (`YYYY`) or monthly (`YYYY-MM`) buckets of `history.span`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct YearRow {
    pub year: i32,
    pub plays: u64,
    pub days: u64,
}

/// Groups yearly or monthly buckets from `history.span` into oldest-first non-empty years.
pub(crate) fn group_span_years(span: &HistorySpan) -> Vec<YearRow> {
    let mut rows: Vec<YearRow> = Vec::new();
    for bucket in &span.buckets {
        if bucket.plays == 0 {
            continue;
        }
        let Some(year) = bucket
            .period
            .split('-')
            .next()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        if let Some(last) = rows.last_mut().filter(|r| r.year == year) {
            last.plays += bucket.plays;
            last.days += bucket.days;
        } else if let Some(existing) = rows.iter_mut().find(|r| r.year == year) {
            existing.plays += bucket.plays;
            existing.days += bucket.days;
        } else {
            rows.push(YearRow {
                year,
                plays: bucket.plays,
                days: bucket.days,
            });
        }
    }
    rows.sort_by_key(|r| r.year);
    rows
}

/// One non-empty month in a year's Months list, aggregated from `history.span(..., by: Day)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MonthRow {
    /// Zero-based month index (`0..12`).
    pub month: usize,
    pub plays: u64,
    pub days: u64,
    /// Daily play counts for each day of this month (`28..=31` bins).
    pub daily: Vec<u64>,
}

/// Builds inclusive `YYYY-01-01 ..= YYYY-12-31` scope for a calendar year.
pub(crate) fn year_scope(year: i32) -> HistoryScope {
    HistoryScope {
        from_date: Some(format!("{year:04}-01-01")),
        to_date: Some(format!("{year:04}-12-31")),
        time_of_week: None,
        subject: None,
    }
}

/// Number of calendar days in `(year, month)` where `month` is `1..=12`.
pub(crate) fn days_in_month(year: i32, month: u32) -> usize {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Groups daily buckets from `history.span(..., by: Day)` into oldest-first non-empty months.
pub(crate) fn group_year_months(year: i32, span: &HistorySpan) -> Vec<MonthRow> {
    let mut rows: Vec<MonthRow> = (0..12)
        .map(|m| MonthRow {
            month: m,
            plays: 0,
            days: 0,
            daily: vec![0; days_in_month(year, (m + 1) as u32)],
        })
        .collect();
    for bucket in &span.buckets {
        let mut parts = bucket.period.split('-');
        let Some(y) = parts.next().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let Some(m) = parts.next().and_then(|s| s.parse::<usize>().ok()) else {
            continue;
        };
        let Some(d) = parts.next().and_then(|s| s.parse::<usize>().ok()) else {
            continue;
        };
        if y != year || !(1..=12).contains(&m) || d == 0 {
            continue;
        }
        if let Some(row) = rows.get_mut(m - 1)
            && let Some(slot) = row.daily.get_mut(d - 1)
        {
            *slot += bucket.plays;
            row.plays += bucket.plays;
            if bucket.plays > 0 {
                row.days += 1;
            }
        }
    }
    rows.into_iter().filter(|row| row.plays > 0).collect()
}

/// Compact play count formatting for narrow river year labels (`15k`, `9.5k`, `420`).
pub(crate) fn short_count(n: u64) -> String {
    if n >= 10_000 {
        format!("{}k", (n + 500) / 1000)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

/// Formats an ISO `YYYY-MM-DD` (or `YYYY-MM`) date range as `May 2007 – Dec 2026`.
pub(crate) fn format_date_span(first: Option<&str>, last: Option<&str>) -> Option<String> {
    let start = parse_month_opt(first?)?;
    let end = parse_month_opt(last?)?;
    Some(format_month_index_span(start, end))
}

fn parse_month_opt(from: &str) -> Option<i32> {
    let mut parts = from.split('-');
    let year = parts.next()?.parse::<i32>().ok()?;
    let month = parts.next()?.parse::<i32>().ok()?;
    if !(1..=12).contains(&month) {
        return None;
    }
    Some(year * 12 + month - 1)
}

fn format_month_index_span(start: i32, end: i32) -> String {
    let fmt = |m: i32| {
        let name = SHORT_MONTHS.get(m.rem_euclid(12) as usize).unwrap_or(&"");
        format!("{name} {}", m.div_euclid(12))
    };
    if start == end {
        fmt(start)
    } else {
        format!("{} – {}", fmt(start), fmt(end))
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use ritornel_contract::{HistoryStream, SpanBucket, SpanLayerPlays, SpanSeries, StreamLayer};

    use super::*;

    fn cohort_series(years: &[i32]) -> Vec<SpanSeries> {
        years
            .iter()
            .map(|&y| SpanSeries {
                subject: None,
                name: y.to_string(),
                cohort_year: Some(y),
                plays: 0,
                image_id: None,
                dominant_color: None,
            })
            .collect()
    }

    fn month_bucket(period: &str, plays: u64, days: u64, layers: Vec<(u32, u64)>) -> SpanBucket {
        SpanBucket {
            period: period.to_owned(),
            plays,
            days,
            first_played_at_ms: None,
            first_utc_offset_minutes: None,
            last_played_at_ms: None,
            last_utc_offset_minutes: None,
            layers: layers
                .into_iter()
                .map(|(series, plays)| SpanLayerPlays { series, plays })
                .collect(),
            top: None,
        }
    }

    /// Legacy `history.stream` shaping kept in tests only to prove the new
    /// `history.span` river path produces identical calendar layout and curves.
    fn from_legacy_stream(stream: &HistoryStream) -> Option<CalendarStream> {
        let months = stream.months as usize;
        if months == 0 || stream.layers.is_empty() {
            return None;
        }
        let start =
            parse_month_opt(stream.from_month.as_deref().unwrap_or("1970-01")).unwrap_or(1970 * 12);
        let end = start + months as i32 - 1;
        let first_year = start.div_euclid(12);
        let last_year = end.div_euclid(12);
        let years = (last_year - first_year + 1).max(1) as usize;
        let steps = years * 12;
        let offset = start.rem_euclid(12) as usize;

        let mut month_totals = vec![0u64; steps];
        for (i, &plays) in stream.total.iter().take(months).enumerate() {
            if let Some(slot) = month_totals.get_mut(offset + i) {
                *slot = plays;
            }
        }
        if month_totals.iter().all(|&plays| plays == 0) {
            return None;
        }
        let year_totals: Vec<u64> = (0..years)
            .map(|y| {
                month_totals
                    .get(y * 12..(y + 1) * 12)
                    .map_or(0, |slice| slice.iter().sum())
            })
            .collect();
        let mut layers: Vec<_> = stream.layers.iter().collect();
        layers.sort_by_key(|layer| layer.year);
        let cohort_years: Vec<i32> = layers.iter().map(|layer| layer.year).collect();
        let bands: Vec<Vec<f32>> = layers
            .iter()
            .map(|layer| {
                let mut row = vec![0f32; steps];
                for (i, &plays) in layer.plays.iter().take(months).enumerate() {
                    if let Some(slot) = row.get_mut(offset + i) {
                        *slot = plays as f32;
                    }
                }
                row
            })
            .collect();
        let flow = Arc::new(Flow::new(&bands, 12));
        Some(CalendarStream {
            first_year,
            last_year,
            years,
            span_label: format_month_index_span(start, end),
            month_totals,
            year_totals,
            #[cfg(test)]
            cohort_years,
            flow,
        })
    }

    /// Feeds one invented history `(year, month, cohort_year, plays)` through
    /// both legacy `HistoryStream` shaping and new `HistorySpan` shaping.
    fn shape_both(
        entries: &[(i32, u32, i32, u64)],
        today_date: &str,
    ) -> (Option<CalendarStream>, Option<CalendarStream>) {
        let mut cohorts: Vec<i32> = entries.iter().filter(|e| e.3 > 0).map(|e| e.2).collect();
        cohorts.sort_unstable();
        cohorts.dedup();
        let today_idx = parse_month_opt(today_date).unwrap();

        let (stream, span) = if cohorts.is_empty() {
            (
                HistoryStream {
                    from_month: None,
                    months: 0,
                    total: Vec::new(),
                    layers: Vec::new(),
                    artists: Vec::new(),
                    days_left_out: 0,
                    library_revision: 1,
                },
                HistorySpan {
                    about: None,
                    today_date: today_date.to_owned(),
                    plays: 0,
                    days: 0,
                    first_played_date: None,
                    last_played_date: None,
                    previous_date: None,
                    next_date: None,
                    undated: 0,
                    buckets: Vec::new(),
                    series: Vec::new(),
                    library_revision: 1,
                },
            )
        } else {
            let start = entries
                .iter()
                .filter(|e| e.3 > 0)
                .map(|e| e.0 * 12 + e.1 as i32 - 1)
                .min()
                .unwrap();
            let last_play = entries
                .iter()
                .filter(|e| e.3 > 0)
                .map(|e| e.0 * 12 + e.1 as i32 - 1)
                .max()
                .unwrap();
            let end = last_play.max(today_idx);
            let months = (end - start + 1) as usize;
            let mut total = vec![0u64; months];
            let mut layer_plays = vec![vec![0u64; months]; cohorts.len()];
            for &(y, m, cohort, plays) in entries {
                if plays == 0 {
                    continue;
                }
                let idx = (y * 12 + m as i32 - 1 - start) as usize;
                let c_idx = cohorts.iter().position(|&c| c == cohort).unwrap();
                total[idx] += plays;
                layer_plays[c_idx][idx] += plays;
            }
            let from_month = format!(
                "{:04}-{:02}",
                start.div_euclid(12),
                start.rem_euclid(12) + 1
            );
            let stream = HistoryStream {
                from_month: Some(from_month),
                months: months as u32,
                total: total.clone(),
                layers: cohorts
                    .iter()
                    .enumerate()
                    .map(|(i, &year)| StreamLayer {
                        year,
                        plays: layer_plays[i].clone(),
                        most: vec![vec![]; months],
                    })
                    .collect(),
                artists: Vec::new(),
                days_left_out: 0,
                library_revision: 1,
            };
            let mut buckets = Vec::new();
            for offset in 0..months {
                if total[offset] == 0 {
                    continue;
                }
                let m_idx = start + offset as i32;
                let period = format!(
                    "{:04}-{:02}",
                    m_idx.div_euclid(12),
                    m_idx.rem_euclid(12) + 1
                );
                let layers: Vec<(u32, u64)> = cohorts
                    .iter()
                    .enumerate()
                    .filter_map(|(i, _)| {
                        let p = layer_plays[i][offset];
                        (p > 0).then_some((i as u32, p))
                    })
                    .collect();
                buckets.push(month_bucket(&period, total[offset], 1, layers));
            }
            let span = HistorySpan {
                about: None,
                today_date: today_date.to_owned(),
                plays: total.iter().sum(),
                days: buckets.len() as u64,
                first_played_date: None,
                last_played_date: None,
                previous_date: None,
                next_date: None,
                undated: 0,
                buckets,
                series: cohort_series(&cohorts),
                library_revision: 1,
            };
            (stream, span)
        };
        (
            from_legacy_stream(&stream),
            CalendarStream::from_all_music_span(&span),
        )
    }

    #[test]
    fn all_music_span_river_matches_legacy_stream_shaping_across_gaps_empty_and_trailing_today() {
        // 1. Empty history -> both None.
        let (old_empty, new_empty) = shape_both(&[], "2026-12-22");
        assert!(old_empty.is_none());
        assert!(new_empty.is_none());

        // 2. Multi-year history with multi-month silent gaps AND last play well before todayDate:
        //    axis must run from first listening month (2019-05) through todayDate's month
        //    (2026-12).
        let history = [
            (2019, 5, 2019, 40),
            (2019, 6, 2019, 25),
            // 7-month silent gap (2019-07 .. 2020-01)
            (2020, 2, 2019, 12),
            (2020, 2, 2020, 30),
            // Entire silent year 2021 + half of 2022
            (2022, 9, 2019, 8),
            (2022, 9, 2022, 55),
            // Last play in 2024-03, well before todayDate 2026-12-22
            (2024, 3, 2020, 14),
            (2024, 3, 2024, 19),
        ];
        let (old_cal, new_cal) = shape_both(&history, "2026-12-22");
        let (old_cal, new_cal) = (old_cal.unwrap(), new_cal.unwrap());
        assert_eq!(new_cal.first_year, old_cal.first_year);
        assert_eq!(new_cal.last_year, old_cal.last_year);
        assert_eq!(new_cal.last_year, 2026);
        assert_eq!(new_cal.years, old_cal.years);
        assert_eq!(new_cal.span_label, old_cal.span_label);
        assert_eq!(new_cal.span_label, "May 2019 – Dec 2026");
        assert_eq!(new_cal.month_totals, old_cal.month_totals);
        assert_eq!(new_cal.year_totals, old_cal.year_totals);
        assert_eq!(new_cal.cohort_years, old_cal.cohort_years);
        assert_eq!(new_cal.flow.bands(), old_cal.flow.bands());
        for open in [0., 0.5, 1.] {
            let shape = Shape {
                width: 1100.,
                height: 132.,
                column: 3.,
                open,
            };
            let old_poured = old_cal.flow.pour(&shape);
            let new_poured = new_cal.flow.pour(&shape);
            assert_eq!(new_poured.xs, old_poured.xs);
            assert_eq!(new_poured.edges, old_poured.edges);
        }

        // 3. East-of-UTC listener whose latest play is in the month after todayDate's month:
        //    axis must extend to the later of todayDate's month and the last bucket's month.
        let east_history = [(2026, 11, 2026, 10), (2027, 1, 2026, 5)];
        let (old_east, new_east) = shape_both(&east_history, "2026-12-31");
        let (old_east, new_east) = (old_east.unwrap(), new_east.unwrap());
        assert_eq!(new_east.first_year, 2026);
        assert_eq!(new_east.last_year, 2027);
        assert_eq!(new_east.span_label, "Nov 2026 – Jan 2027");
        assert_eq!(new_east.month_totals, old_east.month_totals);
        assert_eq!(new_east.year_totals, old_east.year_totals);
    }

    fn multi_year_span() -> HistorySpan {
        let mut buckets = Vec::new();
        for i in 0..32_i32 {
            let m_idx = 2007 * 12 + 4 + i;
            let period = format!(
                "{:04}-{:02}",
                m_idx.div_euclid(12),
                m_idx.rem_euclid(12) + 1
            );
            let p2007 = if i < 8 {
                40
            } else if i < 20 {
                15
            } else {
                25
            };
            let p2009 = if i >= 20 { 50 } else { 0 };
            let mut layers = vec![(0, p2007)];
            if p2009 > 0 {
                layers.push((1, p2009));
            }
            buckets.push(month_bucket(&period, p2007 + p2009, 1, layers));
        }
        HistorySpan {
            about: None,
            today_date: "2009-12-31".into(),
            plays: buckets.iter().map(|b| b.plays).sum(),
            days: 32,
            first_played_date: Some("2007-05-01".into()),
            last_played_date: Some("2009-12-31".into()),
            previous_date: None,
            next_date: None,
            undated: 0,
            buckets,
            series: cohort_series(&[2007, 2009]),
            library_revision: 7,
        }
    }

    #[test]
    fn calendar_stream_aligns_partial_first_year_and_tracks_active_years() {
        let cal = CalendarStream::from_all_music_span(&multi_year_span()).unwrap();
        assert_eq!((cal.first_year, cal.last_year, cal.years), (2007, 2009, 3));
        assert_eq!(cal.span_label, "May 2007 – Dec 2009");
        assert_eq!(cal.month_plays(2007, 0), 0);
        assert_eq!(cal.month_plays(2007, 4), 40);
        assert_eq!(cal.year_plays(2007), 8 * 40);
        assert_eq!(cal.year_plays(2008), 12 * 15);
        assert_eq!(cal.year_plays(2009), 12 * 75);
        assert_eq!(cal.active_years(), vec![2007, 2008, 2009]);
    }

    #[test]
    fn single_play_and_single_year_pour_without_nan() {
        let one = HistorySpan {
            about: None,
            today_date: "2026-06-15".into(),
            plays: 1,
            days: 1,
            first_played_date: Some("2026-06-15".into()),
            last_played_date: Some("2026-06-15".into()),
            previous_date: None,
            next_date: None,
            undated: 0,
            buckets: vec![month_bucket("2026-06", 1, 1, vec![(0, 1)])],
            series: cohort_series(&[2026]),
            library_revision: 1,
        };
        let cal = CalendarStream::from_all_music_span(&one).unwrap();
        assert_eq!(cal.span_label, "Jun 2026");
        assert_eq!(cal.years, 1);
        for open in [0., 0.5, 1.] {
            let shape = Shape {
                width: 900.,
                height: 132.,
                column: 0.,
                open,
            };
            let spread = cal.flow.spread(&shape);
            assert_eq!(spread.column(0.), (0., 900.));
            let poured = cal.flow.pour(&shape);
            assert!(poured.xs.iter().all(|x| x.is_finite()));
            assert!(
                poured
                    .edges
                    .iter()
                    .flatten()
                    .all(|y| y.is_finite() && *y >= -0.01 && *y <= shape.height + 0.01)
            );
        }
    }

    #[test]
    fn long_history_and_silent_gap_years_pour_cleanly() {
        let years = 20usize;
        let months = years * 12;
        let active_cohorts: Vec<i32> = (0..years)
            .filter(|&y| y != 4 && y != 11)
            .map(|y| 2007 + y as i32)
            .collect();
        let mut buckets = Vec::new();
        for m in 0..months {
            if m / 12 == 4 || m / 12 == 11 {
                continue;
            }
            let mut layers = Vec::new();
            let mut total = 0u64;
            for (s_idx, &cy) in active_cohorts.iter().enumerate() {
                let y = (cy - 2007) as usize;
                if m < y * 12 {
                    continue;
                }
                let count = 10 + ((m + y * 3) % 25) as u64;
                total += count;
                layers.push((s_idx as u32, count));
            }
            let period = format!("{:04}-{:02}", 2007 + m / 12, m % 12 + 1);
            buckets.push(month_bucket(&period, total, 1, layers));
        }
        let cal = CalendarStream::from_all_music_span(&HistorySpan {
            about: None,
            today_date: "2026-12-31".into(),
            plays: buckets.iter().map(|b| b.plays).sum(),
            days: buckets.len() as u64,
            first_played_date: Some("2007-01-01".into()),
            last_played_date: Some("2026-12-31".into()),
            previous_date: None,
            next_date: None,
            undated: 0,
            buckets,
            series: cohort_series(&active_cohorts),
            library_revision: 1,
        })
        .unwrap();
        assert_eq!(cal.years, 20);
        assert_eq!(cal.year_plays(2011), 0);
        assert_eq!(cal.year_plays(2018), 0);
        let active = cal.active_years();
        assert_eq!(active.len(), 18);
        for col in [0., 6., 19.] {
            let shape = Shape {
                width: 1400.,
                height: 132.,
                column: col,
                open: 1.,
            };
            let spread = cal.flow.spread(&shape);
            let (a, b) = spread.column(col);
            let share = (b - a) / shape.width;
            assert!((share - SHARE).abs() < 0.04, "col={col} share={share}");
            let poured = cal.flow.pour(&shape);
            for step in 0..months {
                let edges: Vec<f32> = poured.edges.iter().map(|row| row[step]).collect();
                assert!(edges.iter().all(|y| y.is_finite()));
                assert!(edges.windows(2).all(|w| w[1] - w[0] > -1e-3));
            }
        }
    }

    #[test]
    fn river_palette_oldest_is_darkest_and_handles_single_and_grey_accents() {
        let luma = |c: Rgba| 0.299 * c.r + 0.587 * c.g + 0.114 * c.b;
        for (dark, acc, bg) in [
            (true, gpui::rgba(0x8fb4d9ff), gpui::rgba(0x1b1c1fff)),
            (false, gpui::rgba(0x5a61d6ff), gpui::rgba(0xf7f8faff)),
            (true, gpui::rgba(0x9a9a9aff), gpui::rgba(0x1b1c1fff)),
        ] {
            let p = RiverPalette::from_accent(acc, bg, 16, dark);
            assert_eq!(p.bands.len(), 16);
            assert!(
                luma(p.bands[0]) < luma(p.bands[15]),
                "oldest must be darker than newest"
            );
            let single = RiverPalette::from_accent(acc, bg, 1, dark);
            assert_eq!(single.bands.len(), 1);
            assert!(single.bands[0].r.is_finite());
        }
    }

    #[test]
    fn group_year_months_aggregates_days_and_leap_february() {
        let span = HistorySpan {
            about: None,
            today_date: "2024-12-31".into(),
            plays: 25,
            days: 3,
            first_played_date: Some("2024-02-01".into()),
            last_played_date: Some("2024-11-15".into()),
            previous_date: None,
            next_date: None,
            undated: 0,
            buckets: vec![
                month_bucket("2024-02-01", 5, 1, Vec::new()),
                month_bucket("2024-02-29", 8, 1, Vec::new()),
                month_bucket("2024-11-15", 12, 1, Vec::new()),
            ],
            series: Vec::new(),
            library_revision: 1,
        };
        let months = group_year_months(2024, &span);
        assert_eq!(months.len(), 2);
        assert_eq!(months[0].month, 1);
        assert_eq!(months[0].plays, 13);
        assert_eq!(months[0].days, 2);
        assert_eq!(months[0].daily.len(), 29);
        assert_eq!(months[0].daily[0], 5);
        assert_eq!(months[0].daily[28], 8);
        assert_eq!(months[1].month, 10);
        assert_eq!(months[1].plays, 12);
        assert_eq!(months[1].days, 1);
        assert_eq!(months[1].daily.len(), 30);
    }

    #[test]
    fn spring_settles_and_snaps_under_reduce_motion() {
        let now = Instant::now();
        let mut s = Spring::settled(0.);
        s.aim(1., false, now);
        for _ in 0..300 {
            s.step_dt(Feel::SMOOTH, 1. / 120.);
        }
        assert!(s.arrived());
        assert_eq!(s.value(), 1.);

        let mut still = Spring::settled(0.);
        still.aim(5., true, now);
        assert!(still.arrived());
        assert_eq!(still.value(), 5.);
    }

    #[test]
    fn short_count_and_date_span_format_cleanly() {
        assert_eq!(short_count(420), "420");
        assert_eq!(short_count(9_503), "9.5k");
        assert_eq!(short_count(15_313), "15k");
        assert_eq!(
            format_date_span(Some("2007-05-03"), Some("2026-12-02")),
            Some("May 2007 – Dec 2026".into())
        );
        assert_eq!(
            format_date_span(Some("2026-06-01"), Some("2026-06-20")),
            Some("Jun 2026".into())
        );
        let s2016 = year_scope(2016);
        assert_eq!(s2016.from_date.as_deref(), Some("2016-01-01"));
        assert_eq!(s2016.to_date.as_deref(), Some("2016-12-31"));
        let s2024 = year_scope(2024);
        assert_eq!(s2024.from_date.as_deref(), Some("2024-01-01"));
        assert_eq!(s2024.to_date.as_deref(), Some("2024-12-31"));
    }
}
