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
use ritornel_contract::{DominantColor, HistoryScope, HistorySpan, HistorySubject, SpanSeries};

use crate::theme;

/// Short month names for axes and date spans.
pub(crate) const SHORT_MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Full weekday names (Sunday = 0) for day labels and tooltips.
pub(crate) const FULL_WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// Full month names for captions and the Months list.
const FULL_MONTHS: [&str; 12] = [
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

/// Valid calendar month (`1..=12`), preventing out-of-range indexing by construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Month(u8);

impl Month {
    /// Constructs a month from a 1-based number (`1..=12`).
    pub(crate) fn new(month: u32) -> Option<Self> {
        (1..=12).contains(&month).then_some(Self(month as u8))
    }

    /// Constructs a month from a 0-based index (`0..12`).
    pub(crate) fn from_index(index: usize) -> Option<Self> {
        (index < 12).then_some(Self(index as u8 + 1))
    }

    /// All twelve calendar months in order (January through December).
    pub(crate) fn all() -> [Self; 12] {
        std::array::from_fn(|i| Self(i as u8 + 1))
    }

    /// One-based month number (`1..=12`).
    pub(crate) fn number(self) -> u32 {
        u32::from(self.0)
    }

    /// Zero-based month index (`0..12`).
    pub(crate) fn index(self) -> usize {
        usize::from(self.0 - 1)
    }

    pub(crate) fn full_name(self) -> &'static str {
        FULL_MONTHS.get(self.index()).copied().unwrap_or_default()
    }

    pub(crate) fn short_name(self) -> &'static str {
        SHORT_MONTHS.get(self.index()).copied().unwrap_or_default()
    }

    /// Number of calendar days in `(year, self)`.
    pub(crate) fn days_in(self, year: i32) -> usize {
        match self.0 {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
            2 => 28,
            _ => 30,
        }
    }
}

/// Valid Gregorian calendar date `(year, Month, day)` where `1 <= day <= month.days_in(year)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct CalendarDate {
    pub year: i32,
    pub month: Month,
    day: u8,
}

impl CalendarDate {
    /// Constructs a valid calendar date, returning `None` if `day` is out of
    /// range for `(year, month)`.
    pub(crate) fn new(year: i32, month: Month, day: u32) -> Option<Self> {
        let max = month.days_in(year) as u32;
        (1..=max).contains(&day).then_some(Self {
            year,
            month,
            day: day as u8,
        })
    }

    /// Parses strict `YYYY-MM-DD`, rejecting invalid calendar dates (such as
    /// Feb 29 in non-leap years).
    pub(crate) fn parse_ymd(text: &str) -> Option<Self> {
        let mut parts = text.split('-');
        let year = parts.next()?.parse::<i32>().ok()?;
        let month = Month::new(parts.next()?.parse::<u32>().ok()?)?;
        let day = parts.next()?.parse::<u32>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Self::new(year, month, day)
    }

    /// One-based day of month (`1..=31`).
    pub(crate) fn day(self) -> u32 {
        u32::from(self.day)
    }

    /// Formats as `YYYY-MM-DD`.
    pub(crate) fn format_ymd(self) -> String {
        format!(
            "{:04}-{:02}-{:02}",
            self.year,
            self.month.number(),
            self.day
        )
    }

    /// Weekday index (`0 = Sunday .. 6 = Saturday`).
    pub(crate) fn weekday(self) -> usize {
        weekday_of(self.year, self.month, self.day())
    }

    pub(crate) fn weekday_name(self) -> &'static str {
        FULL_WEEKDAYS
            .get(self.weekday())
            .copied()
            .unwrap_or_default()
    }

    /// Chip leaf label: `"Thursday 7"`.
    pub(crate) fn chip_label(self) -> String {
        format!("{} {}", self.weekday_name(), self.day)
    }

    /// Day heading in the feed: `"Thursday, November 7, 2013"`.
    pub(crate) fn long_label(self) -> String {
        format!(
            "{}, {} {}, {}",
            self.weekday_name(),
            self.month.full_name(),
            self.day,
            self.year
        )
    }

    /// Short month+day prefix for overnight session headers and `New` lens notes: `"Nov 7"`.
    pub(crate) fn short_month_day(self) -> String {
        format!("{} {}", self.month.short_name(), self.day)
    }

    /// Short month+year label for `Gone quiet` lens notes: `"Mar 2019"`.
    pub(crate) fn short_month_year(self) -> String {
        format!("{} {}", self.month.short_name(), self.year)
    }

    /// Days since 1970-01-01 (Howard Hinnant's civil-to-days algorithm).
    pub(crate) fn days_since_epoch(self) -> i64 {
        let y = i64::from(self.year) - i64::from(self.month.number() <= 2);
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let m = i64::from(self.month.number());
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// Signed calendar days from `earlier` to `later`.
    pub(crate) fn days_between(earlier: Self, later: Self) -> i64 {
        later.days_since_epoch() - earlier.days_since_epoch()
    }

    /// Short weekday+date label for Latest plays session headers: `"Thu, Nov 7, 2013"`.
    pub(crate) fn short_day_date(self) -> String {
        let wd = self.weekday_name();
        let short_wd = wd.get(..3).unwrap_or(wd);
        format!(
            "{short_wd}, {} {}, {}",
            self.month.short_name(),
            self.day,
            self.year
        )
    }

    /// Approximate UTC noon instant for `self`, used only to pick the nearer
    /// server cursor (`older` vs. `newer`) when jumping to the nearest matching session.
    pub(crate) fn noon_utc_ms(self) -> Option<i64> {
        let d = jiff::civil::date(
            i16::try_from(self.year).ok()?,
            self.month.number() as i8,
            self.day as i8,
        );
        jiff::tz::Offset::UTC
            .to_timestamp(d.at(12, 0, 0, 0))
            .ok()
            .map(jiff::Timestamp::as_millisecond)
    }
}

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

/// Maximum named album layers shown on an artist's river before grouping the rest.
pub(crate) const MAX_SUBJECT_SERIES: usize = 5;

/// Gamma-encoded Rec.601 luma weights used to enforce background and adjacent-band contrast.
fn luma(color: Rgba) -> f32 {
    0.299 * color.r + 0.587 * color.g + 0.114 * color.b
}

/// Circular distance in degrees (`0..=180`) between two hues.
fn hue_distance(a: f32, b: f32) -> f32 {
    let diff = (a - b).rem_euclid(360.);
    diff.min(360. - diff)
}

fn clamp_subject_color(
    hue: f32,
    sat: f32,
    achromatic: bool,
    light: f32,
    bg: Rgba,
    dark: bool,
) -> (f32, f32, f32, Rgba) {
    let h = hue.rem_euclid(360.);
    let s = if achromatic {
        0.
    } else {
        sat.clamp(0.26, 0.58)
    };
    let (lo, hi) = if dark { (0.38, 0.68) } else { (0.34, 0.62) };
    let mut l = light.clamp(lo, hi);
    let bg_luma = luma(bg);
    let make = |lv: f32| {
        let [r, g, b] = theme::hsl(h, s, lv);
        Rgba { r, g, b, a: 1. }
    };
    let mut color = make(l);
    if (luma(color) - bg_luma).abs() < 0.18 {
        for _ in 0..6 {
            l = if dark {
                (l + 0.05).min(0.76)
            } else {
                (l - 0.05).max(0.26)
            };
            color = make(l);
            if (luma(color) - bg_luma).abs() >= 0.18 {
                break;
            }
        }
    }
    (h, s, l, color)
}

fn separate_neighbor(
    hue: f32,
    achromatic: bool,
    light: f32,
    prev: Option<(f32, f32, f32)>,
    dark: bool,
) -> (f32, f32) {
    let Some((ph, _, pl)) = prev else {
        return (hue, light);
    };
    if hue_distance(hue, ph) >= 22. || (light - pl).abs() >= 0.13 {
        return (hue, light);
    }
    let (lo, hi) = if dark { (0.38, 0.68) } else { (0.34, 0.62) };
    let up = (pl + 0.15).min(hi);
    let down = (pl - 0.15).max(lo);
    let next_l = if (up - pl).abs() >= (pl - down).abs() {
        up
    } else {
        down
    };
    let next_h = if !achromatic && (next_l - pl).abs() < 0.11 {
        (hue + 26.).rem_euclid(360.)
    } else {
        hue
    };
    (next_h, next_l)
}

fn seam_bed_for(dark: bool) -> Rgba {
    if dark {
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
    }
}

/// One legend/layer entry of a subject's river (top records for an artist, plus
/// an optional `"Everything else"` layer when `series` is `None`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SubjectLayer {
    pub series: Option<SpanSeries>,
}

/// Shades of the app's accent for the all-music river (oldest darkest) and small charts.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RiverPalette {
    pub ground: Rgba,
    /// Band fills, oldest first (darkest to lightest) or top-series first.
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
        Self {
            ground: bg,
            bands: (0..count).map(band).collect(),
            seam_bed: seam_bed_for(dark),
            chart,
            dim: 0.44,
        }
    }

    /// Builds a subject palette from stored dominant cover colours with fallbacks
    /// when a colour is missing, too close to the background, or too close to its
    /// adjacent layer.
    pub(crate) fn for_subject(
        base_color: Option<DominantColor>,
        layers: &[SubjectLayer],
        acc: Rgba,
        bg: Rgba,
        dark: bool,
    ) -> Self {
        let acc_hsla = Hsla::from(acc);
        let fallback_dc = base_color.or_else(|| {
            layers
                .iter()
                .find_map(|l| l.series.as_ref().and_then(|s| s.dominant_color))
        });
        let (base_h, base_s, base_achrom) = match fallback_dc {
            Some(dc) if dc.saturation >= 5 => (
                f32::from(dc.hue % 360),
                f32::from(dc.saturation) / 100.,
                false,
            ),
            _ => (acc_hsla.h * 360., acc_hsla.s, acc_hsla.s < 0.05),
        };

        if layers.is_empty() {
            let light = if dark { 0.545 } else { 0.47 };
            let (_, _, _, color) =
                clamp_subject_color(base_h, base_s, base_achrom, light, bg, dark);
            return Self {
                ground: bg,
                bands: vec![color],
                seam_bed: seam_bed_for(dark),
                chart: color,
                dim: 0.44,
            };
        }

        let named_count = layers.iter().filter(|l| l.series.is_some()).count();
        let mut bands = Vec::with_capacity(layers.len());
        let mut prev: Option<(f32, f32, f32)> = None;
        for (idx, layer) in layers.iter().enumerate() {
            match &layer.series {
                Some(series) => {
                    let (raw_h, raw_s, raw_achrom, raw_l) = match series.dominant_color {
                        Some(dc) if dc.saturation >= 5 => (
                            f32::from(dc.hue % 360),
                            f32::from(dc.saturation) / 100.,
                            false,
                            if dark { 0.54 } else { 0.47 },
                        ),
                        _ => {
                            let u = if named_count <= 1 {
                                0.55
                            } else {
                                1. - idx as f32 / (named_count - 1) as f32
                            };
                            let l = if dark {
                                lerp(0.38, 0.68, u)
                            } else {
                                lerp(0.34, 0.60, u)
                            };
                            (base_h, base_s, base_achrom, l)
                        }
                    };
                    let (h, l) = separate_neighbor(raw_h, raw_achrom, raw_l, prev, dark);
                    let (ch, cs, cl, color) =
                        clamp_subject_color(h, raw_s, raw_achrom, l, bg, dark);
                    bands.push(color);
                    prev = Some((ch, cs, cl));
                }
                None => {
                    let [r, g, b] = theme::hsl(220., 0.06, if dark { 0.46 } else { 0.56 });
                    bands.push(Rgba { r, g, b, a: 1. });
                    prev = None;
                }
            }
        }
        let (_, _, _, chart) = clamp_subject_color(
            base_h,
            base_s,
            base_achrom,
            if dark { 0.60 } else { 0.48 },
            bg,
            dark,
        );
        Self {
            ground: bg,
            bands,
            seam_bed: seam_bed_for(dark),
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
        Self::build(bands, per, true)
    }

    /// Builds a sharper [`Flow`] for a chosen artist, album, or song (square-root
    /// height scaling and no discovery birth taper so single-month bursts stay crisp).
    pub(crate) fn for_subject(bands: &[Vec<f32>], per: usize) -> Self {
        Self::build(bands, per, false)
    }

    fn build(bands: &[Vec<f32>], per: usize, smooth_all: bool) -> Self {
        let per = per.max(1);
        let steps = bands.iter().map(Vec::len).max().unwrap_or(0);
        let born: Vec<usize> = bands
            .iter()
            .map(|band| band.iter().position(|value| *value > 0.).unwrap_or(steps))
            .collect();
        let all: Vec<f32> = (0..steps).map(|at| sum_at(bands, at)).collect();
        let first_active = all.iter().position(|v| *v > 0.).unwrap_or(0);
        let (whole, whole_tall, close, close_tall) = if smooth_all {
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
            let (w, wt) = smoothed(1.35);
            let (c, ct) = smoothed(0.75);
            (w, wt, c, ct)
        } else {
            let raw_bands: Vec<Vec<f32>> = bands.to_vec();
            let raw_tall: Vec<f32> = all.iter().map(|v| v.max(0.).sqrt()).collect();
            (raw_bands.clone(), raw_tall.clone(), raw_bands, raw_tall)
        };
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

/// Calendar-aligned representation of an all-music or subject monthly
/// [`HistorySpan`] for the river and time lists.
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
    /// Legend metadata for multi-layer subject streams (empty for all music or single-layer).
    pub layers: Vec<SubjectLayer>,
    /// Exact monthly play counts per layer for multi-layer artist sparklines.
    pub layer_months: Vec<Vec<u64>>,
    /// Sorted cohort years (`SpanSeries.cohort_year`) matching `flow` bands on all-music streams.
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
            layers: Vec::new(),
            layer_months: Vec::new(),
            cohort_years,
            flow,
        })
    }

    /// Aligns a subject's unbounded monthly [`HistorySpan`] onto whole calendar years
    /// (extending to `all_bounds` when the all-music timeline is known so the x-axis
    /// stays anchored across subject changes).
    pub(crate) fn from_subject_span(
        span: &HistorySpan,
        all_bounds: Option<(i32, i32)>,
        split_series: bool,
    ) -> Option<Self> {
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
        let end = parsed.last()?.0;
        let sub_first = start.div_euclid(12);
        let sub_last = end.div_euclid(12);
        let (first_year, last_year) = match all_bounds {
            Some((a0, a1)) => (a0.min(sub_first), a1.max(sub_last)),
            None => (sub_first, sub_last),
        };
        let years = (last_year - first_year + 1).max(1) as usize;
        let steps = years * 12;

        let mut month_totals = vec![0u64; steps];
        for &(m_idx, bucket) in &parsed {
            let slot = (m_idx - first_year * 12) as usize;
            if let Some(cell) = month_totals.get_mut(slot) {
                *cell += bucket.plays;
            }
        }
        let year_totals: Vec<u64> = (0..years)
            .map(|y| {
                month_totals
                    .get(y * 12..(y + 1) * 12)
                    .map_or(0, |slice| slice.iter().sum())
            })
            .collect();

        let (layers, layer_months, bands) = if split_series && !span.series.is_empty() {
            let top_n = span.series.len().min(MAX_SUBJECT_SERIES);
            let has_other = span.series.len() > top_n
                || parsed.iter().any(|(_, b)| {
                    let top_sum: u64 = b
                        .layers
                        .iter()
                        .filter(|l| (l.series as usize) < top_n)
                        .map(|l| l.plays)
                        .sum();
                    b.plays > top_sum
                });
            let n_layers = top_n + usize::from(has_other);
            let mut l_months = vec![vec![0u64; steps]; n_layers];
            for &(m_idx, bucket) in &parsed {
                let slot = (m_idx - first_year * 12) as usize;
                if slot >= steps {
                    continue;
                }
                let mut top_sum = 0u64;
                for lp in &bucket.layers {
                    let idx = lp.series as usize;
                    if idx < top_n
                        && let Some(row) = l_months.get_mut(idx)
                        && let Some(cell) = row.get_mut(slot)
                    {
                        *cell += lp.plays;
                        top_sum += lp.plays;
                    }
                }
                if has_other
                    && let Some(row) = l_months.get_mut(top_n)
                    && let Some(cell) = row.get_mut(slot)
                {
                    *cell += bucket.plays.saturating_sub(top_sum);
                }
            }
            let mut meta: Vec<SubjectLayer> = span
                .series
                .iter()
                .take(top_n)
                .cloned()
                .map(|s| SubjectLayer { series: Some(s) })
                .collect();
            if has_other {
                meta.push(SubjectLayer { series: None });
            }
            let bands: Vec<Vec<f32>> = l_months
                .iter()
                .map(|row| row.iter().map(|&v| v as f32).collect())
                .collect();
            (meta, l_months, bands)
        } else {
            let single: Vec<f32> = month_totals.iter().map(|&v| v as f32).collect();
            (Vec::new(), Vec::new(), vec![single])
        };

        let flow = Arc::new(Flow::for_subject(&bands, 12));
        Some(Self {
            first_year,
            last_year,
            years,
            span_label: format_month_index_span(start, end),
            month_totals,
            year_totals,
            layers,
            layer_months,
            cohort_years: Vec::new(),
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

    /// Twelve per-layer monthly counts for `year` on multi-layer artist streams.
    pub(crate) fn year_month_split_bars(&self, year: i32) -> Option<Vec<Vec<u64>>> {
        if self.layer_months.len() <= 1 {
            return None;
        }
        let y_idx = self.year_index(year)?;
        let base = y_idx * 12;
        Some(
            (0..12)
                .map(|m| {
                    self.layer_months
                        .iter()
                        .map(|row| row.get(base + m).copied().unwrap_or(0))
                        .collect()
                })
                .collect(),
        )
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

/// One non-empty year in the Years list, aggregated from either `by: Year` or `by: Month`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct YearRow {
    pub year: i32,
    pub plays: u64,
    pub days: u64,
}

/// Aggregates year (`YYYY`) or month (`YYYY-MM`) buckets from `history.span` into
/// oldest-first non-empty [`YearRow`]s. Because calendar months are disjoint, summing
/// monthly `days` yields exact distinct listening days per year.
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
    pub month: Month,
    pub plays: u64,
    pub days: u64,
    /// Daily play counts for each day of this month (`28..=31` bins).
    pub daily: Vec<u64>,
    /// Optional per-layer daily counts aligned to the artist river's palette.
    pub daily_layers: Vec<Vec<u64>>,
}

/// One non-empty day in a month's Days list or waveform, parsed from
/// `history.span(..., by: DayHour)` or `history.span(..., by: Day)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DayRow {
    /// One-based day of month (`1..=31`).
    pub day: u32,
    pub plays: u64,
    pub first_played_at_ms: Option<i64>,
    pub first_utc_offset_minutes: Option<i32>,
    pub last_played_at_ms: Option<i64>,
    pub last_utc_offset_minutes: Option<i32>,
    /// True when hourly buckets (`YYYY-MM-DDTHH`) populated `hours`.
    pub has_hours: bool,
    /// Hourly play counts (`0..=23`) for `by: DayHour` spans.
    pub hours: [u64; 24],
    /// Per-hour per-layer counts aligned to the active river or cohort palette.
    pub hour_layers: Vec<Vec<u64>>,
    /// Optional per-layer daily totals aligned to the active river or cohort palette.
    pub layers: Vec<u64>,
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

/// Builds inclusive `YYYY-MM-01 ..= YYYY-MM-DD` scope for a calendar month.
pub(crate) fn month_scope(year: i32, month: Month) -> HistoryScope {
    let m = month.number();
    let last = month.days_in(year);
    HistoryScope {
        from_date: Some(format!("{year:04}-{m:02}-01")),
        to_date: Some(format!("{year:04}-{m:02}-{last:02}")),
        time_of_week: None,
        subject: None,
    }
}

/// Builds inclusive `YYYY-MM-DD ..= YYYY-MM-DD` scope for a single calendar day.
pub(crate) fn day_scope(date: CalendarDate, subject: Option<HistorySubject>) -> HistoryScope {
    let ymd = date.format_ymd();
    HistoryScope {
        from_date: Some(ymd.clone()),
        to_date: Some(ymd),
        time_of_week: None,
        subject,
    }
}

/// Sorted ascending calendar dates with at least one play inside `year` from a
/// daily `HistorySpan`.
pub(crate) fn year_active_dates(year: i32, span: &HistorySpan) -> Vec<CalendarDate> {
    let mut dates: Vec<CalendarDate> = span
        .buckets
        .iter()
        .filter(|b| b.plays > 0)
        .filter_map(|b| CalendarDate::parse_ymd(&b.period))
        .filter(|d| d.year == year)
        .collect();
    dates.sort();
    dates.dedup();
    dates
}

/// Computes the local [`CalendarDate`] for an instant using the server-recorded
/// historical `utc_offset_minutes` when present, falling back to the system
/// time zone.
pub(crate) fn local_date_from_ms(
    played_at_ms: i64,
    utc_offset_minutes: Option<i32>,
) -> Option<CalendarDate> {
    let ts = jiff::Timestamp::from_millisecond(played_at_ms).ok()?;
    let date = if let Some(offset_min) = utc_offset_minutes {
        let offset = jiff::tz::Offset::from_seconds(offset_min * 60).ok()?;
        offset.to_datetime(ts).date()
    } else {
        ts.to_zoned_datetime(jiff::tz::TimeZone::system()).date()
    };
    CalendarDate::new(
        i32::from(date.year()),
        Month::new(u32::from(date.month() as u8))?,
        u32::from(date.day() as u8),
    )
}

/// Computes local `(hour, minute)` for an instant using the server-recorded
/// historical `utc_offset_minutes` when present, falling back to the system
/// time zone.
pub(crate) fn local_hour_minute(
    played_at_ms: i64,
    utc_offset_minutes: Option<i32>,
) -> Option<(u32, u32)> {
    if let Some(offset_min) = utc_offset_minutes {
        let local_secs = played_at_ms.div_euclid(1000) + i64::from(offset_min) * 60;
        let day_mins = (local_secs.rem_euclid(86_400) / 60) as u32;
        return Some((day_mins / 60, day_mins % 60));
    }
    let ts = jiff::Timestamp::from_millisecond(played_at_ms).ok()?;
    let zoned = ts.to_zoned_datetime(jiff::tz::TimeZone::system());
    Some((
        u32::from(zoned.hour() as u8),
        u32::from(zoned.minute() as u8),
    ))
}

/// Formats a local wall-clock time as `"2:13 pm"` (12-hour) or `"14:13"` (24-hour).
pub(crate) fn format_local_time(
    played_at_ms: i64,
    utc_offset_minutes: Option<i32>,
    hour12: bool,
) -> Option<String> {
    let (h, m) = local_hour_minute(played_at_ms, utc_offset_minutes)?;
    if hour12 {
        let h12 = (h + 11) % 12 + 1;
        let suffix = if h < 12 { "am" } else { "pm" };
        Some(format!("{h12}:{m:02} {suffix}"))
    } else {
        Some(format!("{h}:{m:02}"))
    }
}

/// Formats a day's first–last play span (`"9:12 am – 11:04 pm"` or `"9:12 am"`),
/// using each play's recorded UTC offset when available.
pub(crate) fn format_day_time_range(
    first_ms: Option<i64>,
    first_utc_offset_minutes: Option<i32>,
    last_ms: Option<i64>,
    last_utc_offset_minutes: Option<i32>,
    hour12: bool,
) -> String {
    let time = |ms: Option<i64>, offset| Some((ms?, format_local_time(ms?, offset, hour12)?));
    match (
        time(first_ms, first_utc_offset_minutes),
        time(last_ms, last_utc_offset_minutes),
    ) {
        (Some(first), Some(last)) => join_times(first, last),
        (Some((_, first)), None) => first,
        (None, _) => String::new(),
    }
}

/// Joins two formatted instants as a range, or gives the first alone when both
/// fall in one minute and read alike. Neither is enough: plays hours apart in
/// two recorded zones can read alike, and one minute reads differently in each.
pub(crate) fn join_times(first: (i64, String), last: (i64, String)) -> String {
    if first.0.div_euclid(60_000) == last.0.div_euclid(60_000) && first.1 == last.1 {
        first.1
    } else {
        format!("{} – {}", first.1, last.1)
    }
}

/// Fraction of the local 24-hour day (`0.0..=1.0`) for placing the strip playhead.
pub(crate) fn local_minute_fraction(
    played_at_ms: i64,
    utc_offset_minutes: Option<i32>,
) -> Option<f32> {
    let (h, m) = local_hour_minute(played_at_ms, utc_offset_minutes)?;
    Some(((h * 60 + m) as f32 / 1440.).clamp(0., 1.))
}

/// Calendar day-of-week (`0 = Sunday .. 6 = Saturday`) for proleptic Gregorian
/// `(year, month, day)`.
pub(crate) fn weekday_of(year: i32, month: Month, day: u32) -> usize {
    let m = i64::from(month.number());
    let y = i64::from(year) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    (days + 4).rem_euclid(7) as usize
}

pub(crate) fn parse_ymd(period: &str) -> Option<(i32, Month, u32)> {
    let mut parts = period.split('-');
    let y = parts.next()?.parse::<i32>().ok()?;
    let m = Month::new(parts.next()?.parse::<u32>().ok()?)?;
    let d = parts.next()?.parse::<u32>().ok()?;
    (d >= 1).then_some((y, m, d))
}

fn parse_ymd_hour(period: &str) -> Option<(i32, Month, u32, Option<usize>)> {
    if let Some((date, hour)) = period.split_once('T') {
        let (y, m, d) = parse_ymd(date)?;
        let h = hour.parse::<usize>().ok()?;
        (h < 24).then_some((y, m, d, Some(h)))
    } else {
        let (y, m, d) = parse_ymd(period)?;
        Some((y, m, d, None))
    }
}

fn series_layer_map(
    span: &HistorySpan,
    river_layers: &[SubjectLayer],
) -> (Vec<Option<usize>>, Option<usize>) {
    if river_layers.len() <= 1 {
        return (Vec::new(), None);
    }
    let other_idx = river_layers.iter().position(|l| l.series.is_none());
    let map = span
        .series
        .iter()
        .map(|s| {
            s.subject
                .as_ref()
                .and_then(|sub| {
                    river_layers.iter().position(|rl| {
                        rl.series.as_ref().and_then(|rs| rs.subject.as_ref()) == Some(sub)
                    })
                })
                .or(other_idx)
        })
        .collect();
    (map, other_idx)
}

fn sorted_span_cohorts(span: &HistorySpan) -> Vec<i32> {
    let mut years: Vec<i32> = span.series.iter().filter_map(|s| s.cohort_year).collect();
    years.sort_unstable();
    years.dedup();
    years
}

/// Number of distinct artist-first-played cohort years present in `span.series`.
pub(crate) fn cohort_count(span: &HistorySpan) -> usize {
    sorted_span_cohorts(span).len()
}

fn cohort_layer_map(span: &HistorySpan, cohort_years: &[i32]) -> (Vec<Option<usize>>, usize) {
    if !span.series.iter().any(|s| s.cohort_year.is_some()) {
        return (Vec::new(), 0);
    }
    let fallback;
    let years: &[i32] = if cohort_years.is_empty() {
        fallback = sorted_span_cohorts(span);
        &fallback
    } else {
        cohort_years
    };
    let map = span
        .series
        .iter()
        .map(|s| {
            s.cohort_year
                .and_then(|y| years.iter().position(|&cy| cy == y))
        })
        .collect();
    (map, years.len())
}

fn accumulate_bucket_layers(
    bucket: &ritornel_contract::SpanBucket,
    series_to_layer: &[Option<usize>],
    other_idx: Option<usize>,
    bins: &mut [u64],
) {
    let mut accounted = 0u64;
    for lp in &bucket.layers {
        if let Some(Some(target)) = series_to_layer.get(lp.series as usize)
            && let Some(cell) = bins.get_mut(*target)
        {
            *cell += lp.plays;
            accounted += lp.plays;
        }
    }
    if let Some(oi) = other_idx
        && let Some(cell) = bins.get_mut(oi)
    {
        *cell += bucket.plays.saturating_sub(accounted);
    }
}

/// Groups daily buckets from `history.span(..., by: Day)` into oldest-first non-empty months,
/// optionally mapping each day's `layers` onto the artist river's `river_layers` indices for
/// split-coloured bars.
pub(crate) fn group_year_months_layered(
    year: i32,
    span: &HistorySpan,
    river_layers: &[SubjectLayer],
) -> Vec<MonthRow> {
    let split = river_layers.len() > 1;
    let (series_to_layer, other_idx) = series_layer_map(span, river_layers);
    let mut rows: Vec<MonthRow> = Month::all()
        .into_iter()
        .map(|month| {
            let days = month.days_in(year);
            MonthRow {
                month,
                plays: 0,
                days: 0,
                daily: vec![0; days],
                daily_layers: if split {
                    vec![vec![0; river_layers.len()]; days]
                } else {
                    Vec::new()
                },
            }
        })
        .collect();
    for bucket in &span.buckets {
        let Some((y, m, d)) = parse_ymd(&bucket.period) else {
            continue;
        };
        if y != year {
            continue;
        }
        if let Some(row) = rows.get_mut(m.index())
            && let Some(slot) = row.daily.get_mut(d as usize - 1)
        {
            *slot += bucket.plays;
            row.plays += bucket.plays;
            if bucket.plays > 0 {
                row.days += 1;
            }
            if split && let Some(day_bins) = row.daily_layers.get_mut(d as usize - 1) {
                accumulate_bucket_layers(bucket, &series_to_layer, other_idx, day_bins);
            }
        }
    }
    rows.into_iter().filter(|row| row.plays > 0).collect()
}

/// Extracts daily play counts for all 12 months of `year` from a year's `by: Day` span.
pub(crate) fn year_daily_counts(year: i32, span: &HistorySpan) -> [Vec<u64>; 12] {
    let mut out = Month::all().map(|m| vec![0u64; m.days_in(year)]);
    for bucket in &span.buckets {
        if let Some((y, m, d)) = parse_ymd(&bucket.period)
            && y == year
            && let Some(month_days) = out.get_mut(m.index())
            && let Some(slot) = month_days.get_mut(d as usize - 1)
        {
            *slot += bucket.plays;
        }
    }
    out
}

/// Groups daily or hourly (`YYYY-MM-DDTHH`) buckets for `(year, month)` into
/// oldest-first non-empty [`DayRow`]s, mapping artist series layers onto
/// `river_layers` or all-music cohort layers strictly by `SpanSeries.cohort_year`.
pub(crate) fn group_month_days_layered(
    year: i32,
    month: Month,
    span: &HistorySpan,
    river_layers: &[SubjectLayer],
    cohort_years: &[i32],
) -> Vec<DayRow> {
    let dim = month.days_in(year);
    let (series_to_layer, other_idx, layer_count) = if river_layers.len() > 1 {
        let (map, other) = series_layer_map(span, river_layers);
        (map, other, river_layers.len())
    } else {
        let (map, count) = cohort_layer_map(span, cohort_years);
        (map, None, count)
    };
    let split = layer_count > 1;
    let mut rows: Vec<DayRow> = (1..=dim)
        .map(|d| DayRow {
            day: d as u32,
            plays: 0,
            first_played_at_ms: None,
            first_utc_offset_minutes: None,
            last_played_at_ms: None,
            last_utc_offset_minutes: None,
            has_hours: false,
            hours: [0; 24],
            hour_layers: if split {
                vec![vec![0; layer_count]; 24]
            } else {
                Vec::new()
            },
            layers: if split {
                vec![0; layer_count]
            } else {
                Vec::new()
            },
        })
        .collect();
    for bucket in &span.buckets {
        let Some((y, m, d, hour)) = parse_ymd_hour(&bucket.period) else {
            continue;
        };
        if y != year || m != month {
            continue;
        }
        if let Some(row) = rows.get_mut(d as usize - 1) {
            row.plays += bucket.plays;
            // Of two ends at one instant, the one that knows its zone is kept.
            let first = (bucket.first_played_at_ms, bucket.first_utc_offset_minutes);
            let earlier = |ms: i64| {
                row.first_played_at_ms.is_none_or(|cur| {
                    (ms, first.1.is_none()) < (cur, row.first_utc_offset_minutes.is_none())
                })
            };
            if first.0.is_some_and(earlier) {
                (row.first_played_at_ms, row.first_utc_offset_minutes) = first;
            }
            let last = (bucket.last_played_at_ms, bucket.last_utc_offset_minutes);
            let later = |ms: i64| {
                row.last_played_at_ms.is_none_or(|cur| {
                    (ms, last.1.is_some()) > (cur, row.last_utc_offset_minutes.is_some())
                })
            };
            if last.0.is_some_and(later) {
                (row.last_played_at_ms, row.last_utc_offset_minutes) = last;
            }
            if split {
                accumulate_bucket_layers(bucket, &series_to_layer, other_idx, &mut row.layers);
            }
            if let Some(h) = hour {
                row.has_hours = true;
                if let Some(slot) = row.hours.get_mut(h) {
                    *slot += bucket.plays;
                }
                if split && let Some(bins) = row.hour_layers.get_mut(h) {
                    accumulate_bucket_layers(bucket, &series_to_layer, other_idx, bins);
                }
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
    use ritornel_contract::{HistorySubject, SpanBucket, SpanLayerPlays, SpanSeries};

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

    #[test]
    fn all_music_span_shaping_handles_empty_gaps_trailing_today_east_of_utc_and_one_month() {
        let make_span = |today: &str, buckets: Vec<SpanBucket>, cohorts: &[i32]| HistorySpan {
            about: None,
            today_date: today.to_owned(),
            plays: buckets.iter().map(|b| b.plays).sum(),
            days: buckets.len() as u64,
            first_played_date: None,
            last_played_date: None,
            previous_date: None,
            next_date: None,
            undated: 0,
            buckets,
            series: cohort_series(cohorts),
            library_revision: 1,
        };

        // 1. Empty history -> None.
        let empty = make_span("2026-12-22", Vec::new(), &[]);
        assert!(CalendarStream::from_all_music_span(&empty).is_none());

        // 2. One month in todayDate's month.
        let one = make_span(
            "2026-07-15",
            vec![month_bucket("2026-07", 14, 3, vec![(0, 14)])],
            &[2026],
        );
        let one_cal = CalendarStream::from_all_music_span(&one).unwrap();
        assert_eq!(one_cal.first_year, 2026);
        assert_eq!(one_cal.last_year, 2026);
        assert_eq!(one_cal.years, 1);
        assert_eq!(one_cal.span_label, "Jul 2026");
        assert_eq!(one_cal.cohort_years, vec![2026]);
        assert_eq!(one_cal.year_totals, vec![14]);
        let mut expected_one = vec![0u64; 12];
        expected_one[6] = 14;
        assert_eq!(one_cal.month_totals, expected_one);

        // 3. Multi-year gaps + last play well before todayDate's month (2019-05 .. 2026-12).
        let gapped = make_span(
            "2026-12-22",
            vec![
                month_bucket("2019-05", 40, 4, vec![(0, 40)]),
                month_bucket("2019-06", 25, 3, vec![(0, 25)]),
                month_bucket("2020-02", 42, 5, vec![(0, 12), (1, 30)]),
                month_bucket("2022-09", 63, 6, vec![(0, 8), (2, 55)]),
                month_bucket("2024-03", 33, 4, vec![(1, 14), (3, 19)]),
            ],
            &[2019, 2020, 2022, 2024],
        );
        let cal = CalendarStream::from_all_music_span(&gapped).unwrap();
        assert_eq!(cal.first_year, 2019);
        assert_eq!(cal.last_year, 2026);
        assert_eq!(cal.years, 8);
        assert_eq!(cal.span_label, "May 2019 – Dec 2026");
        assert_eq!(cal.cohort_years, vec![2019, 2020, 2022, 2024]);
        assert_eq!(cal.year_totals, vec![65, 42, 0, 63, 0, 33, 0, 0]);
        assert_eq!(cal.month_totals.len(), 96);
        assert_eq!(cal.month_totals[4], 40);
        assert_eq!(cal.month_totals[5], 25);
        assert_eq!(cal.month_totals[6..13], [0; 7]);
        assert_eq!(cal.month_totals[13], 42);
        assert_eq!(cal.month_totals[44], 63);
        assert_eq!(cal.month_totals[62], 33);
        assert_eq!(cal.month_totals[63..96], [0; 33]);
        // The month each cohort's band begins, newest cohort first.
        assert_eq!(cal.flow.born, [62, 44, 13, 4]);

        // 4. East-of-UTC play in a month after todayDate's month extends axis to 2027-01.
        let east = make_span(
            "2026-12-31",
            vec![
                month_bucket("2026-11", 10, 2, vec![(0, 10)]),
                month_bucket("2027-01", 5, 1, vec![(0, 5)]),
            ],
            &[2026],
        );
        let east_cal = CalendarStream::from_all_music_span(&east).unwrap();
        assert_eq!(east_cal.first_year, 2026);
        assert_eq!(east_cal.last_year, 2027);
        assert_eq!(east_cal.years, 2);
        assert_eq!(east_cal.span_label, "Nov 2026 – Jan 2027");
        assert_eq!(east_cal.year_totals, vec![10, 5]);
        assert_eq!(east_cal.month_totals[10], 10);
        assert_eq!(east_cal.month_totals[11], 0);
        assert_eq!(east_cal.month_totals[12], 5);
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
            (true, gpui::rgba(0x9daafdff), gpui::rgba(0x191c22ff)),
            (false, gpui::rgba(0x5a61d6ff), gpui::rgba(0xf7f8faff)),
            (true, gpui::rgba(0x9a9a9aff), gpui::rgba(0x191c22ff)),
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
        let months = group_year_months_layered(2024, &span, &[]);
        assert_eq!(months.len(), 2);
        assert_eq!(months[0].month, Month::new(2).unwrap());
        assert_eq!(months[0].plays, 13);
        assert_eq!(months[0].days, 2);
        assert_eq!(months[0].daily.len(), 29);
        assert_eq!(months[0].daily[0], 5);
        assert_eq!(months[0].daily[28], 8);
        assert_eq!(months[1].month, Month::new(11).unwrap());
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

    #[test]
    fn subject_span_builds_multi_album_layers_with_everything_else_and_all_bounds() {
        use ritornel_contract::{SpanLayerPlays, SpanSeries};
        let series: Vec<SpanSeries> = (0..6)
            .map(|i| SpanSeries {
                subject: Some(HistorySubject::Album {
                    album: None,
                    artist_key: Some("a".into()),
                    key: Some(format!("al-{i}")),
                }),
                name: format!("Album {i}"),
                cohort_year: None,
                plays: (20 - i) as u64,
                image_id: None,
                dominant_color: Some(DominantColor {
                    hue: (i as u16) * 55,
                    saturation: 65,
                }),
            })
            .collect();
        let span = HistorySpan {
            about: None,
            today_date: "2026-12-20".into(),
            plays: 30,
            days: 6,
            first_played_date: Some("2020-03-01".into()),
            last_played_date: Some("2021-05-10".into()),
            previous_date: None,
            next_date: None,
            undated: 0,
            buckets: vec![
                SpanBucket {
                    period: "2020-03".into(),
                    plays: 14,
                    days: 3,
                    first_played_at_ms: None,
                    first_utc_offset_minutes: None,
                    last_played_at_ms: None,
                    last_utc_offset_minutes: None,
                    layers: vec![
                        SpanLayerPlays {
                            series: 0,
                            plays: 8,
                        },
                        SpanLayerPlays {
                            series: 1,
                            plays: 4,
                        },
                        SpanLayerPlays {
                            series: 5,
                            plays: 2,
                        },
                    ],
                    top: None,
                },
                SpanBucket {
                    period: "2021-05".into(),
                    plays: 16,
                    days: 3,
                    first_played_at_ms: None,
                    first_utc_offset_minutes: None,
                    last_played_at_ms: None,
                    last_utc_offset_minutes: None,
                    layers: vec![SpanLayerPlays {
                        series: 0,
                        plays: 10,
                    }],
                    top: None,
                },
            ],
            series,
            library_revision: 1,
        };
        let cal = CalendarStream::from_subject_span(&span, Some((2018, 2022)), true).unwrap();
        assert_eq!((cal.first_year, cal.last_year, cal.years), (2018, 2022, 5));
        assert_eq!(cal.layers.len(), MAX_SUBJECT_SERIES + 1);
        assert!(cal.layers[MAX_SUBJECT_SERIES].series.is_none());
        assert_eq!(cal.active_years(), vec![2020, 2021]);
        let split = cal.year_month_split_bars(2020).unwrap();
        assert_eq!(split[2][0], 8);
        assert_eq!(split[2][1], 4);
        assert_eq!(split[2][MAX_SUBJECT_SERIES], 2);
        let split_21 = cal.year_month_split_bars(2021).unwrap();
        assert_eq!(split_21[4][0], 10);
        assert_eq!(split_21[4][MAX_SUBJECT_SERIES], 6);

        let single = CalendarStream::from_subject_span(&span, None, false).unwrap();
        assert_eq!((single.first_year, single.last_year), (2020, 2021));
        assert!(single.layers.is_empty());
        assert!(single.year_month_split_bars(2020).is_none());
    }

    #[test]
    fn subject_palette_respects_dominant_colors_contrast_and_neighbor_separation() {
        use ritornel_contract::SpanSeries;
        let same_red = DominantColor {
            hue: 12,
            saturation: 72,
        };
        let layers = vec![
            SubjectLayer {
                series: Some(SpanSeries {
                    subject: Some(HistorySubject::Album {
                        album: None,
                        artist_key: Some("a".into()),
                        key: Some("1".into()),
                    }),
                    name: "One".into(),
                    cohort_year: None,
                    plays: 10,
                    image_id: None,
                    dominant_color: Some(same_red),
                }),
            },
            SubjectLayer {
                series: Some(SpanSeries {
                    subject: Some(HistorySubject::Album {
                        album: None,
                        artist_key: Some("a".into()),
                        key: Some("2".into()),
                    }),
                    name: "Two".into(),
                    cohort_year: None,
                    plays: 8,
                    image_id: None,
                    dominant_color: Some(same_red),
                }),
            },
            SubjectLayer { series: None },
        ];
        for (dark, acc, bg) in [
            (true, gpui::rgba(0x9daafdff), gpui::rgba(0x191c22ff)),
            (false, gpui::rgba(0x5a61d6ff), gpui::rgba(0xf7f8faff)),
        ] {
            let p = RiverPalette::for_subject(None, &layers, acc, bg, dark);
            assert_eq!(p.bands.len(), 3);
            let dist = (p.bands[0].r - p.bands[1].r).abs()
                + (p.bands[0].g - p.bands[1].g).abs()
                + (p.bands[0].b - p.bands[1].b).abs();
            assert!(
                dist > 0.08,
                "adjacent same-colour bands must separate: {dist}"
            );
            let muted_cover = DominantColor {
                hue: 220,
                saturation: 5,
            };
            let single = RiverPalette::for_subject(Some(muted_cover), &[], acc, bg, dark);
            assert_eq!(single.bands.len(), 1);
            let c = single.bands[0];
            let luma = 0.299 * c.r + 0.587 * c.g + 0.114 * c.b;
            let bg_luma = 0.299 * bg.r + 0.587 * bg.g + 0.114 * bg.b;
            assert!(
                (luma - bg_luma).abs() >= 0.16,
                "single band must lift off bg: luma={luma} bg={bg_luma}"
            );
        }
    }

    #[test]
    fn group_span_years_and_layered_months_map_series_cleanly() {
        use ritornel_contract::{SpanLayerPlays, SpanSeries};
        let al1 = HistorySubject::Album {
            album: None,
            artist_key: Some("a".into()),
            key: Some("al-1".into()),
        };
        let al2 = HistorySubject::Album {
            album: None,
            artist_key: Some("a".into()),
            key: Some("al-2".into()),
        };
        let monthly = HistorySpan {
            about: None,
            today_date: "2026-12-20".into(),
            plays: 15,
            days: 5,
            first_played_date: None,
            last_played_date: None,
            previous_date: None,
            next_date: None,
            undated: 0,
            buckets: vec![
                SpanBucket {
                    period: "2022-01".into(),
                    plays: 4,
                    days: 2,
                    first_played_at_ms: None,
                    first_utc_offset_minutes: None,
                    last_played_at_ms: None,
                    last_utc_offset_minutes: None,
                    layers: Vec::new(),
                    top: None,
                },
                SpanBucket {
                    period: "2022-06".into(),
                    plays: 6,
                    days: 2,
                    first_played_at_ms: None,
                    first_utc_offset_minutes: None,
                    last_played_at_ms: None,
                    last_utc_offset_minutes: None,
                    layers: Vec::new(),
                    top: None,
                },
                SpanBucket {
                    period: "2024-02".into(),
                    plays: 5,
                    days: 1,
                    first_played_at_ms: None,
                    first_utc_offset_minutes: None,
                    last_played_at_ms: None,
                    last_utc_offset_minutes: None,
                    layers: Vec::new(),
                    top: None,
                },
            ],
            series: Vec::new(),
            library_revision: 1,
        };
        let years = group_span_years(&monthly);
        assert_eq!(
            years,
            vec![
                YearRow {
                    year: 2022,
                    plays: 10,
                    days: 4,
                },
                YearRow {
                    year: 2024,
                    plays: 5,
                    days: 1,
                },
            ]
        );

        let river_layers = vec![
            SubjectLayer {
                series: Some(SpanSeries {
                    subject: Some(al1.clone()),
                    name: "Al 1".into(),
                    cohort_year: None,
                    plays: 5,
                    image_id: None,
                    dominant_color: None,
                }),
            },
            SubjectLayer { series: None },
        ];
        let daily = HistorySpan {
            about: None,
            today_date: "2026-12-20".into(),
            plays: 9,
            days: 1,
            first_played_date: None,
            last_played_date: None,
            previous_date: None,
            next_date: None,
            undated: 0,
            buckets: vec![SpanBucket {
                period: "2024-04-03".into(),
                plays: 9,
                days: 1,
                first_played_at_ms: None,
                first_utc_offset_minutes: None,
                last_played_at_ms: None,
                last_utc_offset_minutes: None,
                layers: vec![
                    SpanLayerPlays {
                        series: 0,
                        plays: 5,
                    },
                    SpanLayerPlays {
                        series: 1,
                        plays: 3,
                    },
                ],
                top: None,
            }],
            series: vec![
                SpanSeries {
                    subject: Some(al1),
                    name: "Al 1".into(),
                    cohort_year: None,
                    plays: 5,
                    image_id: None,
                    dominant_color: None,
                },
                SpanSeries {
                    subject: Some(al2),
                    name: "Al 2".into(),
                    cohort_year: None,
                    plays: 3,
                    image_id: None,
                    dominant_color: None,
                },
            ],
            library_revision: 1,
        };
        let months = group_year_months_layered(2024, &daily, &river_layers);
        assert_eq!(months.len(), 1);
        assert_eq!(months[0].month, Month::new(4).unwrap());
        assert_eq!(months[0].daily[2], 9);
        // al1 -> layer 0 (5); al2 (unlisted in river) + remaining 1 -> other layer 1 (4)
        assert_eq!(months[0].daily_layers[2], vec![5, 4]);
    }

    #[test]
    fn month_scope_weekday_active_months_and_layered_days_cover_leap_and_gaps() {
        use ritornel_contract::{HistorySubject, SpanLayerPlays};

        use crate::history::HistoryWhen;

        let m = |n: u32| Month::new(n).unwrap();
        assert!(Month::new(0).is_none());
        assert!(Month::new(13).is_none());
        assert!(Month::from_index(12).is_none());
        assert!(HistoryWhen::month(2024, 0).is_none());
        assert!(HistoryWhen::month(2024, 13).is_none());
        assert!(HistoryWhen::parse_scripted("2024-00").is_none());
        assert!(HistoryWhen::parse_scripted("2024-13").is_none());
        assert_eq!(
            HistoryWhen::parse_scripted("2024-02"),
            Some(HistoryWhen::Month(2024, m(2)))
        );

        // Known dates: 1970-01-01 Thu(4), 2000-02-29 Tue(2), 2023-02-28 Tue(2),
        // 2024-02-29 Thu(4), 2026-12-21 Mon(1).
        assert_eq!(weekday_of(1970, m(1), 1), 4);
        assert_eq!(weekday_of(2000, m(2), 29), 2);
        assert_eq!(weekday_of(2023, m(2), 28), 2);
        assert_eq!(weekday_of(2024, m(2), 29), 4);
        assert_eq!(weekday_of(2026, m(12), 21), 1);

        let leap_feb = HistoryWhen::Month(2024, m(2)).scope(None).unwrap();
        assert_eq!(leap_feb.from_date.as_deref(), Some("2024-02-01"));
        assert_eq!(leap_feb.to_date.as_deref(), Some("2024-02-29"));
        let plain_feb = HistoryWhen::Month(2023, m(2)).scope(None).unwrap();
        assert_eq!(plain_feb.from_date.as_deref(), Some("2023-02-01"));
        assert_eq!(plain_feb.to_date.as_deref(), Some("2023-02-28"));
        let nov = HistoryWhen::Month(2024, m(11)).scope(None).unwrap();
        assert_eq!(nov.from_date.as_deref(), Some("2024-11-01"));
        assert_eq!(nov.to_date.as_deref(), Some("2024-11-30"));

        // Layered day grouping on leap Feb 2024 + year_daily_counts sizing.
        let al1 = HistorySubject::Album {
            album: None,
            artist_key: Some("a".into()),
            key: Some("al-1".into()),
        };
        let river_layers = vec![
            SubjectLayer {
                series: Some(SpanSeries {
                    subject: Some(al1.clone()),
                    name: "Al 1".into(),
                    cohort_year: None,
                    plays: 6,
                    image_id: None,
                    dominant_color: None,
                }),
            },
            SubjectLayer { series: None },
        ];
        let span = HistorySpan {
            about: None,
            today_date: "2026-12-20".into(),
            plays: 11,
            days: 2,
            first_played_date: None,
            last_played_date: None,
            previous_date: None,
            next_date: None,
            undated: 0,
            buckets: vec![
                SpanBucket {
                    period: "2024-02-29".into(),
                    plays: 7,
                    days: 1,
                    first_played_at_ms: None,
                    first_utc_offset_minutes: None,
                    last_played_at_ms: None,
                    last_utc_offset_minutes: None,
                    layers: vec![SpanLayerPlays {
                        series: 0,
                        plays: 5,
                    }],
                    top: None,
                },
                SpanBucket {
                    period: "2024-02-04".into(),
                    plays: 4,
                    days: 1,
                    first_played_at_ms: None,
                    first_utc_offset_minutes: None,
                    last_played_at_ms: None,
                    last_utc_offset_minutes: None,
                    layers: Vec::new(),
                    top: None,
                },
                SpanBucket {
                    period: "2024-03-01".into(),
                    plays: 9,
                    days: 1,
                    first_played_at_ms: None,
                    first_utc_offset_minutes: None,
                    last_played_at_ms: None,
                    last_utc_offset_minutes: None,
                    layers: Vec::new(),
                    top: None,
                },
            ],
            series: vec![SpanSeries {
                subject: Some(al1),
                name: "Al 1".into(),
                cohort_year: None,
                plays: 5,
                image_id: None,
                dominant_color: None,
            }],
            library_revision: 1,
        };
        let days = group_month_days_layered(2024, m(2), &span, &river_layers, &[]);
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].day, 4);
        assert_eq!(days[0].plays, 4);
        assert_eq!(days[1].day, 29);
        assert_eq!(days[1].plays, 7);
        assert_eq!(days[1].layers, vec![5, 2]);

        let yd = year_daily_counts(2024, &span);
        assert_eq!(yd.len(), 12);
        assert_eq!(yd[1].len(), 29);
        assert_eq!(yd[1][28], 7);
        assert_eq!(yd[2][0], 9);

        let active = year_active_dates(2024, &span);
        assert_eq!(
            active,
            vec![
                CalendarDate::parse_ymd("2024-02-04").unwrap(),
                CalendarDate::parse_ymd("2024-02-29").unwrap(),
                CalendarDate::parse_ymd("2024-03-01").unwrap(),
            ]
        );
    }

    #[test]
    fn calendar_date_validates_bounds_and_formats_local_clock_times() {
        assert!(CalendarDate::parse_ymd("2024-02-29").is_some());
        assert!(CalendarDate::parse_ymd("2023-02-29").is_none());
        assert!(CalendarDate::parse_ymd("2024-04-31").is_none());
        assert!(CalendarDate::parse_ymd("2024-00-10").is_none());
        assert!(CalendarDate::parse_ymd("2024-13-01").is_none());
        assert!(CalendarDate::parse_ymd("2024-01-00").is_none());
        assert!(CalendarDate::parse_ymd("2024-01-01-01").is_none());

        let d = CalendarDate::parse_ymd("2013-11-07").unwrap();
        assert_eq!(d.format_ymd(), "2013-11-07");
        assert_eq!(d.chip_label(), "Thursday 7");
        assert_eq!(d.long_label(), "Thursday, November 7, 2013");
        assert_eq!(d.short_month_day(), "Nov 7");
        assert_eq!(d.short_month_year(), "Nov 2013");
        let leap_before = CalendarDate::parse_ymd("2024-02-28").unwrap();
        let leap_after = CalendarDate::parse_ymd("2024-03-01").unwrap();
        assert_eq!(CalendarDate::days_between(leap_before, leap_after), 2);
        let non_leap_before = CalendarDate::parse_ymd("2023-02-28").unwrap();
        let non_leap_after = CalendarDate::parse_ymd("2023-03-01").unwrap();
        assert_eq!(
            CalendarDate::days_between(non_leap_before, non_leap_after),
            1
        );
        assert_eq!(CalendarDate::days_between(leap_after, leap_before), -2);

        // 2013-11-07 19:13 UTC with -300 min (EST) = 14:13 local = 2:13 pm.
        let ms = jiff::tz::Offset::UTC
            .to_timestamp(jiff::civil::date(2013, 11, 7).at(19, 13, 0, 0))
            .unwrap()
            .as_millisecond();
        assert_eq!(
            format_local_time(ms, Some(-300), true).as_deref(),
            Some("2:13 pm")
        );
        assert_eq!(
            format_local_time(ms, Some(-300), false).as_deref(),
            Some("14:13")
        );
        let frac = local_minute_fraction(ms, Some(-300)).unwrap();
        assert!((frac - (14. * 60. + 13.) / 1440.).abs() < 1e-4);
    }

    #[test]
    fn day_hour_grouping_uses_cohort_year_and_aggregates_time_range() {
        use ritornel_contract::SpanLayerPlays;

        let span = HistorySpan {
            about: None,
            today_date: "2026-12-20".into(),
            plays: 9,
            days: 1,
            first_played_date: Some("2024-03-04".into()),
            last_played_date: Some("2024-03-04".into()),
            previous_date: None,
            next_date: None,
            undated: 0,
            buckets: vec![
                SpanBucket {
                    period: "2024-03-04T09".into(),
                    plays: 4,
                    days: 1,
                    first_played_at_ms: Some(1_709_543_520_000),
                    first_utc_offset_minutes: Some(0),
                    last_played_at_ms: Some(1_709_544_420_000),
                    last_utc_offset_minutes: Some(0),
                    layers: vec![
                        SpanLayerPlays {
                            series: 0,
                            plays: 3,
                        },
                        SpanLayerPlays {
                            series: 1,
                            plays: 1,
                        },
                    ],
                    top: None,
                },
                SpanBucket {
                    period: "2024-03-04T21".into(),
                    plays: 5,
                    days: 1,
                    first_played_at_ms: Some(1_709_586_720_000),
                    first_utc_offset_minutes: Some(0),
                    last_played_at_ms: Some(1_709_589_000_000),
                    last_utc_offset_minutes: Some(0),
                    layers: vec![SpanLayerPlays {
                        series: 1,
                        plays: 5,
                    }],
                    top: None,
                },
            ],
            // Deliberately misleading `name` proves cohort_year (never name) aligns bands.
            series: vec![
                SpanSeries {
                    subject: None,
                    name: "2024".into(),
                    cohort_year: Some(2016),
                    plays: 3,
                    image_id: None,
                    dominant_color: None,
                },
                SpanSeries {
                    subject: None,
                    name: "2016".into(),
                    cohort_year: Some(2024),
                    plays: 6,
                    image_id: None,
                    dominant_color: None,
                },
            ],
            library_revision: 1,
        };
        let days =
            group_month_days_layered(2024, Month::new(3).unwrap(), &span, &[], &[2016, 2024]);
        assert_eq!(days.len(), 1);
        let d = &days[0];
        assert_eq!(d.day, 4);
        assert_eq!(d.plays, 9);
        assert!(d.has_hours);
        assert_eq!(d.first_played_at_ms, Some(1_709_543_520_000));
        assert_eq!(d.last_played_at_ms, Some(1_709_589_000_000));
        assert_eq!(d.hours[9], 4);
        assert_eq!(d.hours[21], 5);
        assert_eq!(d.layers, vec![3, 6]);
        assert_eq!(d.hour_layers[9], vec![3, 1]);
        assert_eq!(d.hour_layers[21], vec![0, 5]);
    }

    #[test]
    fn time_range_is_one_time_only_within_a_minute_that_reads_alike() {
        let midnight = 1_710_028_800_000_i64;
        let hour = 3_600_000;
        let range = |first, first_offset, last, last_offset| {
            let (first_offset, last_offset) = (Some(first_offset), Some(last_offset));
            format_day_time_range(Some(first), first_offset, Some(last), last_offset, true)
        };
        assert_eq!(range(midnight - 1, 0, midnight, 0), "11:59 pm – 12:00 am");
        // Nine in the morning in UTC+5, then in UTC-5.
        let nine_east = midnight + 4 * hour;
        let nine_west = nine_east + 10 * hour;
        assert_eq!(range(nine_east, 300, nine_west, -300), "9:00 am – 9:00 am");
        assert_eq!(range(nine_east, 300, nine_east + 40_000, 300), "9:00 am");
        // One minute, an hour apart by the clock.
        let ten = midnight + 10 * hour;
        assert_eq!(range(ten, 0, ten + 30_000, 60), "10:00 am – 11:00 am");
    }

    #[test]
    fn day_ends_that_tie_keep_the_zone_one_of_them_knows() {
        let at = 1_710_028_800_000_i64;
        let bucket = |hour: u32, offset| SpanBucket {
            period: format!("2024-03-10T{hour:02}"),
            plays: 1,
            days: 1,
            first_played_at_ms: Some(at),
            first_utc_offset_minutes: offset,
            last_played_at_ms: Some(at),
            last_utc_offset_minutes: offset,
            layers: Vec::new(),
            top: None,
        };
        for buckets in [
            vec![bucket(9, None), bucket(14, Some(300))],
            vec![bucket(9, Some(300)), bucket(14, None)],
        ] {
            let span = HistorySpan {
                about: None,
                today_date: "2026-12-20".into(),
                plays: 2,
                days: 1,
                first_played_date: Some("2024-03-10".into()),
                last_played_date: Some("2024-03-10".into()),
                previous_date: None,
                next_date: None,
                undated: 0,
                buckets,
                series: Vec::new(),
                library_revision: 1,
            };
            let rows = group_month_days_layered(2024, Month::new(3).unwrap(), &span, &[], &[]);
            assert_eq!(rows[0].first_utc_offset_minutes, Some(300));
            assert_eq!(rows[0].last_utc_offset_minutes, Some(300));
        }
    }

    #[test]
    fn bucket_utc_offsets_format_first_and_last_times_in_each_plays_recorded_zone() {
        // 2024-03-10T14:15:00Z = 09:15 in UTC-5 (-300);
        // 2024-03-10T21:40:00Z = 22:40 in UTC+1 (+60).
        let first_utc = 1_710_080_100_000_i64;
        let last_utc = 1_710_106_800_000_i64;

        // Direct formatting uses each play's recorded zone regardless of host timezone.
        assert_eq!(
            format_day_time_range(Some(first_utc), Some(-300), Some(last_utc), Some(60), true),
            "9:15 am – 10:40 pm"
        );
        assert_eq!(
            format_day_time_range(Some(first_utc), Some(-300), Some(last_utc), Some(60), false),
            "9:15 – 22:40"
        );

        // Single daily bucket with mixed first/last offsets preserves both offsets.
        let daily_span = HistorySpan {
            about: None,
            today_date: "2026-12-20".into(),
            plays: 2,
            days: 1,
            first_played_date: Some("2024-03-10".into()),
            last_played_date: Some("2024-03-10".into()),
            previous_date: None,
            next_date: None,
            undated: 0,
            buckets: vec![SpanBucket {
                period: "2024-03-10".into(),
                plays: 2,
                days: 1,
                first_played_at_ms: Some(first_utc),
                first_utc_offset_minutes: Some(-300),
                last_played_at_ms: Some(last_utc),
                last_utc_offset_minutes: Some(60),
                layers: Vec::new(),
                top: None,
            }],
            series: Vec::new(),
            library_revision: 1,
        };
        let daily_rows =
            group_month_days_layered(2024, Month::new(3).unwrap(), &daily_span, &[], &[]);
        assert_eq!(daily_rows.len(), 1);
        assert_eq!(daily_rows[0].first_utc_offset_minutes, Some(-300));
        assert_eq!(daily_rows[0].last_utc_offset_minutes, Some(60));
        assert_eq!(
            format_day_time_range(
                daily_rows[0].first_played_at_ms,
                daily_rows[0].first_utc_offset_minutes,
                daily_rows[0].last_played_at_ms,
                daily_rows[0].last_utc_offset_minutes,
                true,
            ),
            "9:15 am – 10:40 pm"
        );

        // Hourly buckets across the same day pair the earliest play's offset (-300)
        // and the latest play's offset (+60), even when arriving out of order.
        let hourly_span = HistorySpan {
            buckets: vec![
                SpanBucket {
                    period: "2024-03-10T22".into(),
                    plays: 1,
                    days: 1,
                    first_played_at_ms: Some(last_utc),
                    first_utc_offset_minutes: Some(60),
                    last_played_at_ms: Some(last_utc),
                    last_utc_offset_minutes: Some(60),
                    layers: Vec::new(),
                    top: None,
                },
                SpanBucket {
                    period: "2024-03-10T09".into(),
                    plays: 1,
                    days: 1,
                    first_played_at_ms: Some(first_utc),
                    first_utc_offset_minutes: Some(-300),
                    last_played_at_ms: Some(first_utc),
                    last_utc_offset_minutes: Some(-300),
                    layers: Vec::new(),
                    top: None,
                },
            ],
            ..daily_span
        };
        let hourly_rows =
            group_month_days_layered(2024, Month::new(3).unwrap(), &hourly_span, &[], &[]);
        assert_eq!(hourly_rows.len(), 1);
        assert_eq!(hourly_rows[0].first_utc_offset_minutes, Some(-300));
        assert_eq!(hourly_rows[0].last_utc_offset_minutes, Some(60));
        assert_eq!(
            format_day_time_range(
                hourly_rows[0].first_played_at_ms,
                hourly_rows[0].first_utc_offset_minutes,
                hourly_rows[0].last_played_at_ms,
                hourly_rows[0].last_utc_offset_minutes,
                true,
            ),
            "9:15 am – 10:40 pm"
        );
    }
}
