//! Stacked listening river geometry, spring motion, Oklab colour ramp, and
//! calendar-aligned stream data ("History tab and Lean back" in
//! docs/internals/desktop.md).
//!
//! Smoothing and stacking run once in [`Flow::new`]. Each frame computes a
//! weighted blend of the lifetime silhouette and month-level detail in
//! [`Flow::pour`], emitting quadratic B-spline edges directly for GPUI.

use std::collections::HashSet;
use std::f32::consts::TAU;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use gpui::{Path, PathBuilder, Pixels, Point, Rgba, SpringConfig, SpringState, point, px};
use ritornel_contract::HistoryStream;

/// Short month names for axes and spans.
pub(crate) const SHORT_MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Full month names for captions and month-by-month rows.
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

/// Warm terracotta/amber Oklab base hue (degrees) for the listening river.
pub(crate) const RIVER_HUE: f32 = 32.;

/// How much of the box the stream fills at its tallest point.
const FILL: f32 = 0.96;
/// Share of horizontal width taken by the opened year when there are multiple years.
const SHARE: f32 = 0.54;
/// Steps beside the open column over which horizontal spreading tapers out.
const SHOULDER: f32 = 1.;
/// Steps at each side of the open column blending lifetime smoothing into monthly detail.
const BLEND: f32 = 2.;
/// Minimum band thickness in points when folded to a strip (one Retina pixel).
const FLOOR: f32 = 0.5;
/// Months over which a newly-born discovery layer rises from zero.
const BIRTH: f32 = 5.;
/// Bleed past the left and right edges so vertical path ends stay outside the clip.
const BLEED: f32 = 2.;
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

    pub(crate) fn part(self, from: f32, to: f32) -> Self {
        Self(ramp(self.0, from, to))
    }

    pub(crate) fn eased(self) -> Self {
        let t = self.0.clamp(0., 1.);
        Self(t * t * (3. - 2. * t))
    }

    pub(crate) fn of(self, from: f32, to: f32) -> f32 {
        lerp(from, to, self.0)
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
    /// Crisp pointer hover fade response.
    pub(crate) const QUICK: Self = Self {
        response: 0.20,
        damping: 1.,
    };
    /// Continuous year opening and gliding across the river.
    pub(crate) const SMOOTH: Self = Self {
        response: 0.36,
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

/// Converts Oklch (`lightness`, `chroma`, `hue` in degrees) into sRGB `Rgba`.
pub(crate) fn oklch(lightness: f32, chroma: f32, hue: f32) -> Rgba {
    let (sin, cos) = hue.to_radians().sin_cos();
    let (a, b) = (chroma * cos, chroma * sin);
    let l = (lightness + 0.396_337_78 * a + 0.215_803_76 * b).powi(3);
    let m = (lightness - 0.105_561_346 * a - 0.063_854_17 * b).powi(3);
    let s = (lightness - 0.089_484_18 * a - 1.291_485_5 * b).powi(3);
    let channel = |linear: f32| {
        let linear = linear.clamp(0., 1.);
        if linear <= 0.003_130_8 {
            linear * 12.92
        } else {
            1.055 * linear.powf(1. / 2.4) - 0.055
        }
    };
    Rgba {
        r: channel(4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s),
        g: channel(-1.268_438 * l + 2.609_757_4 * m - 0.341_319_4 * s),
        b: channel(-0.004_196_086 * l - 0.703_418_6 * m + 1.707_614_7 * s),
        a: 1.,
    }
}

/// Cohesive river palette derived from one Oklab hue for dark and light modes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Waters {
    pub ground: Rgba,
    pub wash_top: Rgba,
    pub bands: Vec<Rgba>,
    pub lit: Rgba,
    pub dim: f32,
}

impl Waters {
    /// Builds `count` band colours (oldest first) with alternating lightness
    /// offsets so neighbouring bands stay distinct even when very thin.
    pub(crate) fn new(hue: f32, count: usize, dark: bool) -> Self {
        let last = count.saturating_sub(1).max(1) as f32;
        let band = |at: usize| {
            let along = at as f32 / last;
            let back = (at % 2) as f32;
            let (lightness, chroma) = if dark {
                (
                    lerp(0.36, 0.87, along) - back * 0.048,
                    lerp(0.088, 0.132, along) + back * 0.008,
                )
            } else {
                (
                    lerp(0.80, 0.48, along) + back * 0.048,
                    lerp(0.088, 0.156, along) - back * 0.006,
                )
            };
            oklch(lightness, chroma, hue + lerp(-26., 18., along))
        };
        Self {
            ground: if dark {
                oklch(0.20, 0.028, hue - 18.)
            } else {
                oklch(0.968, 0.012, hue)
            },
            wash_top: if dark {
                oklch(0.31, 0.072, 16.)
            } else {
                oklch(0.935, 0.028, hue + 6.)
            },
            bands: (0..count).map(band).collect(),
            lit: if dark {
                oklch(0.87, 0.115, hue + 12.)
            } else {
                oklch(0.47, 0.158, hue + 8.)
            },
            dim: if dark { 0.38 } else { 0.56 },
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
    count: Stack,
}

/// Layout and animation state of the stream for one frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Shape {
    pub width: f32,
    pub height: f32,
    pub closed: f32,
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
                .map(|v| v.max(0.).sqrt())
                .collect();
            (smoothed_bands, tall)
        };
        let (whole, whole_tall) = smoothed(3.2);
        let (close, close_tall) = smoothed(0.7);
        let most = whole_tall
            .iter()
            .chain(&close_tall)
            .copied()
            .fold(1e-6, f32::max);
        let scaled =
            |tall: Vec<f32>| -> Vec<f32> { tall.into_iter().map(|t| t / most * FILL).collect() };
        let lives: Vec<Vec<f32>> = born
            .iter()
            .enumerate()
            .map(|(idx, &b)| {
                (0..steps)
                    .map(|at| if at < b { 0. } else { alive(at, b, idx > 0) })
                    .collect()
            })
            .collect();
        let living: Vec<f32> = (0..steps).map(|at| sum_at(&lives, at)).collect();
        Self {
            per,
            steps,
            whole: Stack::new(&whole, &scaled(whole_tall)),
            close: Stack::new(&close, &scaled(close_tall)),
            count: Stack::new(&lives, &living),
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

    /// Step within `column` where stacked band `at` (newest = 0) has the most vertical room.
    pub(crate) fn roomiest(&self, at: usize, column: usize) -> Option<usize> {
        let (top, bottom) = (self.close.edges.get(at)?, self.close.edges.get(at + 1)?);
        let thick = |step: &usize| {
            bottom
                .get(*step)
                .zip(top.get(*step))
                .map_or(0., |(b, t)| b - t)
        };
        let start = column * self.per + 1;
        let end = ((column + 1) * self.per).saturating_sub(1);
        (start..end).max_by(|a, b| thick(a).total_cmp(&thick(b)))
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
        let lift: Vec<(f32, f32)> = tall
            .iter()
            .zip(&row(&self.count, self.bands()))
            .map(|(tall, count)| {
                let floor = (FLOOR * shape.closed.clamp(0., 1.)).min(tall / 2. / count.max(1.));
                (floor, 1. - floor * count / tall.max(1e-6))
            })
            .collect();
        let edges = self
            .whole
            .edges
            .iter()
            .zip(&self.close.edges)
            .zip(&self.count.edges)
            .map(|((whole, near), count)| {
                let values = whole.iter().zip(near).zip(count);
                let here = close.iter().zip(tall.iter().zip(&lift));
                values
                    .zip(here)
                    .map(|(((w, n), c), (t, (tall, (floor, rest))))| {
                        middle - tall / 2. + lerp(*w, *n, *t) * h * rest + c * floor
                    })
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

/// Band seam parameters: visible gap when tall, overlap when folded to a strip.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Seam {
    pub gap: f32,
    pub under: f32,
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

    pub(crate) fn band(&self, at: usize, step: usize) -> Option<(f32, f32)> {
        let edge = |idx: usize| self.edges.get(idx)?.get(step).copied();
        Some((edge(at)?, edge(at + 1)?))
    }

    pub(crate) fn reach(&self, step: usize) -> Option<(f32, f32)> {
        let begins = |edge: &Vec<f32>| {
            let before = edge.get(step.checked_sub(1)?)?;
            Some((before + edge.get(step)?) / 2.)
        };
        Some((begins(self.edges.first()?)?, begins(self.edges.last()?)?))
    }

    pub(crate) fn outline(&self, at: usize, steps: Range<usize>, seam: Seam) -> Option<Path> {
        let top = self.edges.get(at)?;
        let bottom = self.edges.get(at + 1)?;
        let floor = self.edges.last()?;
        let born = self.born.get(at).copied()?;
        let steps = steps.start.max(born.saturating_sub(1))..steps.end.min(self.xs.len());
        let last = at + 2 == self.edges.len();
        let under = steps.clone().filter_map(|step| {
            let (from, to) = (*top.get(step)?, *bottom.get(step)?);
            if last {
                return Some(to);
            }
            let gap = (seam.gap * self.steep(bottom, step)).min((to - from) * 0.22);
            Some((to - gap + seam.under).min(floor.get(step)?.max(to)))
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
            (steps.start == 0).then_some(self.origin.x - px(BLEED)),
            (steps.end == self.xs.len()).then_some(self.origin.x + px(self.width + BLEED)),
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

/// Summary of one calendar year derived from `history.stream`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct YearSummary {
    pub year: i32,
    pub plays: u64,
    pub months: [u64; 12],
    pub new_artist_plays: u64,
    pub artists: Vec<String>,
}

/// Summary of one calendar month within a year.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MonthSummary {
    pub month: usize,
    pub plays: u64,
    pub artists: Vec<String>,
}

/// Share of one first-heard year cohort within a selected calendar year.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CohortShare {
    pub band: usize,
    pub year: i32,
    pub plays: u64,
    pub share: f32,
    pub artists: Vec<String>,
}

/// Calendar-aligned representation of [`HistoryStream`] for the river and year views.
#[derive(Debug)]
pub(crate) struct CalendarStream {
    pub first_year: i32,
    pub last_year: i32,
    pub years: usize,
    pub total_plays: u64,
    pub span_label: String,
    /// Cohort year for each band in `flow` (oldest first).
    pub layer_years: Vec<i32>,
    /// Monthly play totals aligned to `first_year-01 ..= last_year-12`.
    pub month_totals: Vec<u64>,
    /// Yearly play totals aligned to `first_year ..= last_year`.
    pub year_totals: Vec<u64>,
    /// Precomputed river geometry.
    pub flow: Arc<Flow>,
    offset: usize,
    stream: HistoryStream,
}

impl CalendarStream {
    /// Aligns `stream` onto whole calendar years so each river column is one year
    /// (`Jan..Dec`). Returns `None` when `stream` has no months, no plays, or no layers.
    pub(crate) fn from_stream(stream: HistoryStream) -> Option<Self> {
        let months = stream.months as usize;
        if months == 0 || stream.layers.is_empty() {
            return None;
        }
        let start = parse_month(stream.from_month.as_deref().unwrap_or("1970-01"));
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
        let total_plays: u64 = month_totals.iter().sum();
        if total_plays == 0 {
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
        let layer_years: Vec<i32> = layers.iter().map(|layer| layer.year).collect();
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

        Some(Self {
            first_year,
            last_year,
            years,
            total_plays,
            span_label: format_span(start, end),
            layer_years,
            month_totals,
            year_totals,
            flow,
            offset,
            stream,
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

    /// Plays in `year` from artists first heard in `year`.
    pub(crate) fn new_discovery_plays(&self, year: i32) -> u64 {
        let Some(col) = self.year_index(year) else {
            return 0;
        };
        let Some(layer) = self.stream.layers.iter().find(|l| l.year == year) else {
            return 0;
        };
        (0..12)
            .filter_map(|m| (col * 12 + m).checked_sub(self.offset))
            .filter_map(|raw| layer.plays.get(raw).copied())
            .sum()
    }

    /// Notable artists heard in `year`, weighted by cohort month plays.
    pub(crate) fn year_artists(&self, year: i32, limit: usize) -> Vec<String> {
        let Some(col) = self.year_index(year) else {
            return Vec::new();
        };
        let mut hits: Vec<(u32, u64)> = Vec::new();
        for layer in &self.stream.layers {
            self.collect_layer_year(layer, col, &mut hits);
        }
        self.top_weighted_artists(hits, limit)
    }

    /// Number of calendar years in this history with at least one recorded play.
    pub(crate) fn active_years(&self) -> usize {
        self.year_totals.iter().filter(|&&plays| plays > 0).count()
    }

    /// Active years, newest first, for the lifetime Year-by-year table.
    pub(crate) fn year_summaries(&self) -> Vec<YearSummary> {
        (0..self.years)
            .rev()
            .filter_map(|col| {
                let plays = self.year_totals.get(col).copied().unwrap_or(0);
                if plays == 0 {
                    return None;
                }
                let year = self.first_year + col as i32;
                let mut months = [0u64; 12];
                for (m, slot) in months.iter_mut().enumerate() {
                    *slot = self.month_totals.get(col * 12 + m).copied().unwrap_or(0);
                }
                Some(YearSummary {
                    year,
                    plays,
                    months,
                    new_artist_plays: self.new_discovery_plays(year),
                    artists: self.year_artists(year, 3),
                })
            })
            .collect()
    }

    /// Month-by-month summaries (`Jan..Dec`) for `year`.
    pub(crate) fn year_months(&self, year: i32) -> Vec<MonthSummary> {
        if self.year_index(year).is_none() {
            return Vec::new();
        }
        (0..12)
            .map(|month| MonthSummary {
                month,
                plays: self.month_plays(year, month),
                artists: self.month_artists(year, month, 3),
            })
            .collect()
    }

    /// Cohorts contributing to `year`, ordered by plays descending.
    pub(crate) fn year_cohorts(&self, year: i32) -> Vec<CohortShare> {
        let Some(col) = self.year_index(year) else {
            return Vec::new();
        };
        let total = self.year_totals.get(col).copied().unwrap_or(0);
        if total == 0 {
            return Vec::new();
        }
        let mut cohorts: Vec<CohortShare> = self
            .layer_years
            .iter()
            .enumerate()
            .filter_map(|(band, &cohort_year)| {
                let layer = self
                    .stream
                    .layers
                    .iter()
                    .find(|layer| layer.year == cohort_year)?;
                let mut hits: Vec<(u32, u64)> = Vec::new();
                let plays = self.collect_layer_year(layer, col, &mut hits);
                if plays == 0 {
                    return None;
                }
                Some(CohortShare {
                    band,
                    year: cohort_year,
                    plays,
                    share: plays as f32 / total as f32,
                    artists: self.top_weighted_artists(hits, 3),
                })
            })
            .collect();
        cohorts.sort_by_key(|c| std::cmp::Reverse(c.plays));
        cohorts
    }

    fn collect_layer_year(
        &self,
        layer: &ritornel_contract::StreamLayer,
        col: usize,
        hits: &mut Vec<(u32, u64)>,
    ) -> u64 {
        let mut plays = 0u64;
        for m in 0..12 {
            let Some(raw) = (col * 12 + m).checked_sub(self.offset) else {
                continue;
            };
            let month_plays = layer.plays.get(raw).copied().unwrap_or(0);
            if month_plays == 0 {
                continue;
            }
            plays += month_plays;
            if let Some(most) = layer.most.get(raw) {
                for (rank, &id) in most.iter().enumerate() {
                    let weight = month_plays * (3u64.saturating_sub(rank as u64)).max(1);
                    match hits.iter_mut().find(|(seen, _)| *seen == id) {
                        Some((_, score)) => *score += weight,
                        None => hits.push((id, weight)),
                    }
                }
            }
        }
        plays
    }

    fn top_weighted_artists(&self, mut hits: Vec<(u32, u64)>, limit: usize) -> Vec<String> {
        hits.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
        let mut seen = HashSet::new();
        hits.into_iter()
            .filter_map(|(id, _)| self.stream.artists.get(id as usize).cloned())
            .filter(|name| seen.insert(name.clone()))
            .take(limit)
            .collect()
    }

    /// Looks up the Contract 20 addressable artist reference for a river artist name, if present.
    pub(crate) fn artist_ref_by_name(&self, name: &str) -> Option<super::route::HistorySubjectRef> {
        let idx = self.stream.artists.iter().position(|n| n == name)?;
        let artist_ref = self.stream.artist_refs.as_ref()?.get(idx)?;
        if artist_ref.artist_id.is_none() && artist_ref.key.is_none() {
            return None;
        }
        Some(super::route::HistorySubjectRef::Artist {
            name: name.to_owned(),
            artist_id: artist_ref.artist_id,
            key: artist_ref.key.clone(),
        })
    }

    /// Lead artist for `cohort_year`'s layer inside calendar `year`, when addressable.
    pub(crate) fn cohort_lead_artist(
        &self,
        year: i32,
        cohort_year: i32,
    ) -> Option<super::route::HistorySubjectRef> {
        let col = self.year_index(year)?;
        let layer = self.stream.layers.iter().find(|l| l.year == cohort_year)?;
        let mut hits: Vec<(u32, u64)> = Vec::new();
        self.collect_layer_year(layer, col, &mut hits);
        let name = self.top_weighted_artists(hits, 1).into_iter().next()?;
        self.artist_ref_by_name(&name)
    }

    /// Notable artists heard in calendar month `(year, month)` across its leading cohorts.
    pub(crate) fn month_artists(&self, year: i32, month: usize, limit: usize) -> Vec<String> {
        let Some(col) = self.year_index(year) else {
            return Vec::new();
        };
        let Some(raw) = (col * 12 + month).checked_sub(self.offset) else {
            return Vec::new();
        };
        let mut by_layer: Vec<(u64, &[u32])> = self
            .stream
            .layers
            .iter()
            .filter_map(|layer| {
                let plays = layer.plays.get(raw).copied().unwrap_or(0);
                let most = layer.most.get(raw)?;
                (plays > 0 && !most.is_empty()).then_some((plays, most.as_slice()))
            })
            .collect();
        by_layer.sort_by_key(|(plays, _)| std::cmp::Reverse(*plays));
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (_, most) in by_layer {
            for &id in most {
                if let Some(name) = self.stream.artists.get(id as usize)
                    && seen.insert(name.clone())
                {
                    out.push(name.clone());
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
        out
    }
}

fn parse_month(from: &str) -> i32 {
    let mut parts = from.split('-').map(|part| part.parse::<i32>().ok());
    let year = parts.next().flatten().unwrap_or(1970);
    let month = parts.next().flatten().unwrap_or(1).clamp(1, 12);
    year * 12 + month - 1
}

fn format_span(start: i32, end: i32) -> String {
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
    use ritornel_contract::StreamLayer;

    use super::*;

    fn multi_year_stream() -> HistoryStream {
        let months = 32;
        let mut l2007 = vec![0u64; months];
        let mut l2009 = vec![0u64; months];
        for (i, slot) in l2007.iter_mut().enumerate() {
            *slot = if i < 8 {
                40
            } else if i < 20 {
                15
            } else {
                25
            };
        }
        for (i, slot) in l2009.iter_mut().enumerate() {
            *slot = if i >= 20 { 50 } else { 0 };
        }
        let total: Vec<u64> = l2007.iter().zip(&l2009).map(|(a, b)| a + b).collect();
        HistoryStream {
            from_month: Some("2007-05".to_owned()),
            months: months as u32,
            total,
            layers: vec![
                StreamLayer {
                    year: 2007,
                    most: vec![vec![0]; months],
                    plays: l2007,
                },
                StreamLayer {
                    year: 2009,
                    most: (0..months)
                        .map(|i| if i >= 20 { vec![1, 2] } else { vec![] })
                        .collect(),
                    plays: l2009,
                },
            ],
            artists: ["Alder", "Briony", "Corin"].map(str::to_owned).to_vec(),
            artist_refs: None,
            days_left_out: 0,
            library_revision: 7,
        }
    }

    #[test]
    fn calendar_stream_aligns_partial_first_year_and_tracks_gap_cohorts() {
        let cal = CalendarStream::from_stream(multi_year_stream()).unwrap();
        assert_eq!((cal.first_year, cal.last_year, cal.years), (2007, 2009, 3));
        assert_eq!(cal.span_label, "May 2007 – Dec 2009");
        assert_eq!(cal.layer_years, [2007, 2009]);
        assert_eq!(cal.month_plays(2007, 0), 0);
        assert_eq!(cal.month_plays(2007, 4), 40);
        assert_eq!(cal.year_plays(2007), 8 * 40);
        assert_eq!(cal.year_plays(2008), 12 * 15);
        assert_eq!(cal.year_plays(2009), 12 * 75);
        assert_eq!(cal.new_discovery_plays(2009), 12 * 50);
        assert_eq!(cal.year_artists(2009, 3), ["Briony", "Corin", "Alder"]);
    }

    #[test]
    fn single_play_and_single_year_pour_without_nan() {
        let one = HistoryStream {
            from_month: Some("2026-06".to_owned()),
            months: 1,
            total: vec![1],
            layers: vec![StreamLayer {
                year: 2026,
                plays: vec![1],
                most: vec![vec![0]],
            }],
            artists: vec!["Solo".to_owned()],
            artist_refs: None,
            days_left_out: 0,
            library_revision: 1,
        };
        let cal = CalendarStream::from_stream(one).unwrap();
        assert_eq!(cal.span_label, "Jun 2026");
        assert_eq!(cal.years, 1);
        for open in [0., 0.5, 1.] {
            for closed in [0., 1.] {
                let shape = Shape {
                    width: 900.,
                    height: lerp(200., 44., closed),
                    closed,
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
    }

    #[test]
    fn history_with_silent_gap_years_pours_cleanly() {
        let months = 72;
        let mut l2010 = vec![0u64; months];
        let mut l2015 = vec![0u64; months];
        l2010[3] = 20;
        l2015[65] = 30;
        let total: Vec<u64> = l2010.iter().zip(&l2015).map(|(a, b)| a + b).collect();
        let cal = CalendarStream::from_stream(HistoryStream {
            from_month: Some("2010-01".to_owned()),
            months: months as u32,
            total,
            layers: vec![
                StreamLayer {
                    year: 2010,
                    plays: l2010,
                    most: vec![vec![]; months],
                },
                StreamLayer {
                    year: 2015,
                    plays: l2015,
                    most: vec![vec![]; months],
                },
            ],
            artists: Vec::new(),
            artist_refs: None,
            days_left_out: 0,
            library_revision: 1,
        })
        .unwrap();
        assert_eq!(cal.years, 6);
        assert_eq!(cal.year_plays(2012), 0);
        for col in [0., 2., 5.] {
            let poured = cal.flow.pour(&Shape {
                width: 1000.,
                height: 180.,
                closed: 0.5,
                column: col,
                open: 1.,
            });
            for step in 0..months {
                let edges: Vec<f32> = poured.edges.iter().map(|row| row[step]).collect();
                assert!(edges.iter().all(|y| y.is_finite()));
                assert!(edges.windows(2).all(|w| w[1] - w[0] > -1e-3));
            }
        }
    }

    #[test]
    fn waters_bands_stay_distinct_in_dark_and_light() {
        let apart = |a: Rgba, b: Rgba| {
            let (r, g, c) = (a.r - b.r, a.g - b.g, a.b - b.b);
            (0.299 * r * r + 0.587 * g * g + 0.114 * c * c).sqrt()
        };
        for dark in [true, false] {
            let w = Waters::new(RIVER_HUE, 20, dark);
            for (i, pair) in w.bands.windows(2).enumerate() {
                assert!(apart(pair[0], pair[1]) > 0.018, "dark={dark} at {i}");
            }
            for band in &w.bands {
                assert!(apart(*band, w.ground) > 0.09, "dark={dark}");
            }
        }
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
    fn empty_or_zero_play_stream_returns_none() {
        let empty = HistoryStream {
            from_month: Some("2026-01".to_owned()),
            months: 3,
            total: vec![0, 0, 0],
            layers: vec![],
            artists: vec![],
            artist_refs: None,
            days_left_out: 0,
            library_revision: 1,
        };
        assert!(CalendarStream::from_stream(empty).is_none());
    }
    #[test]
    fn year_summaries_months_and_cohorts_reflect_stream_layers() {
        let months = 36;
        let mut l2015 = vec![0u64; months];
        let mut l2017 = vec![0u64; months];
        let mut m2015 = vec![Vec::new(); months];
        let mut m2017 = vec![Vec::new(); months];
        l2015[0] = 40;
        m2015[0] = vec![0];
        l2015[24] = 30;
        m2015[24] = vec![0];
        l2017[24] = 70;
        m2017[24] = vec![1];
        let total: Vec<u64> = l2015.iter().zip(&l2017).map(|(a, b)| a + b).collect();
        let cal = CalendarStream::from_stream(HistoryStream {
            from_month: Some("2015-01".to_owned()),
            months: months as u32,
            total,
            layers: vec![
                StreamLayer {
                    year: 2015,
                    plays: l2015,
                    most: m2015,
                },
                StreamLayer {
                    year: 2017,
                    plays: l2017,
                    most: m2017,
                },
            ],
            artists: vec!["Roots".to_owned(), "Fresh".to_owned()],
            artist_refs: None,
            days_left_out: 0,
            library_revision: 1,
        })
        .unwrap();

        let summaries = cal.year_summaries();
        assert_eq!(summaries.len(), 2, "silent 2016 is skipped");
        assert_eq!(summaries[0].year, 2017);
        assert_eq!(summaries[0].plays, 100);
        assert_eq!(summaries[0].new_artist_plays, 70);
        assert_eq!(summaries[1].year, 2015);

        let y2017_months = cal.year_months(2017);
        assert_eq!(y2017_months.len(), 12);
        assert_eq!(y2017_months[0].plays, 100);
        assert_eq!(y2017_months[1].plays, 0);

        assert_eq!(cal.active_years(), 2);
        let cohorts = cal.year_cohorts(2017);
        assert_eq!(cohorts.len(), 2);
        assert_eq!(cohorts[0].year, 2017);
        assert!((cohorts[0].share - 0.7).abs() < 1e-4);
        assert_eq!(cohorts[1].year, 2015);
        assert!((cohorts[1].share - 0.3).abs() < 1e-4);
    }
}
