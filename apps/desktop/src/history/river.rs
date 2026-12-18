//! Interactive GPUI [`River`] element for History ("History tab and Lean back"
//! in docs/internals/desktop.md).
//!
//! Renders the lifetime stream as one continuous picture that folds to a strip
//! on scroll, lights a year under the pointer, and opens a chosen year to its
//! twelve months with cohort labels inside the bands and monthly counts below.

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ContentMask, CursorStyle, DispatchPhase, Element,
    ElementId, FontWeight, GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId,
    InteractiveElement, IntoElement, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    ParentElement, Path, Pixels, Point, Rgba, Role as A11yRole, StatefulInteractiveElement, Style,
    Styled, Window, div, fill, linear_color_stop, linear_gradient, point, prelude::FluentBuilder,
    px, relative, rgba, size,
};

use super::flow::{
    CalendarStream, Poured, SHORT_MONTHS, Seam, Shape, Spread, Stage, Waters, lerp, mix_rgba, ramp,
};
use super::route::HistorySubjectRef;
use crate::theme;
use crate::tracked::{Tracked, tracked};
use crate::words::thousands;

/// Gap between bands at full height, and overlap when folded into a strip.
const GAP: f32 = 0.75;
const UNDER: f32 = 0.6;

/// Year label strip height beneath the river.
pub(crate) const AXIS: f32 = 32.;
/// Month label strip height when a year is open and unfolded (name + count).
pub(crate) const MONTHS_OPEN: f32 = 38.;
/// Month label strip height when a year is open and folded into a strip (name only).
pub(crate) const MONTHS_STRIP: f32 = 22.;
/// Vertical gap from the river or months strip to the year labels.
const DROP: f32 = 6.;
/// Month column width range over which month names fade in.
const MONTH_NAMED: (f32, f32) = (26., 36.);
/// Month column width range over which monthly play counts fade in.
const MONTH_COUNTED: (f32, f32) = (34., 46.);

const YEAR_SIZE: f32 = 14.;
const YEAR_LINE: f32 = 20.;
const SMALL_SIZE: f32 = 12.5;
const SMALL_LINE: f32 = 16.;
const COUNT_SIZE: f32 = 11.5;
const COUNT_LINE: f32 = 15.;

/// Room reserved below the river body for years and (when open) months.
pub(crate) fn axis_height(open: f32, closed: f32) -> f32 {
    let months_h = lerp(MONTHS_OPEN, MONTHS_STRIP, closed.clamp(0., 1.));
    AXIS + months_h * Stage::at(open).part(0., 0.6).eased().value()
}

/// What the pointer is currently over on the river or its axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RiverHover {
    pub year_idx: usize,
    /// Calendar month `0..12` when hovering inside an opened year.
    pub month: Option<usize>,
}

/// What the user clicked on the river or its axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RiverPick {
    pub year_idx: usize,
    /// Calendar month `0..12` when clicking inside an opened year.
    pub month: Option<usize>,
}

type OnPick = Rc<dyn Fn(&RiverPick, &mut Window, &mut App)>;
type OnHover = Rc<dyn Fn(&Option<RiverHover>, &mut Window, &mut App)>;
type OnArtist = Rc<dyn Fn(&super::route::HistorySubjectRef, &mut Window, &mut App)>;

/// Builds a [`River`] element for `calendar` with `waters` palette.
pub(crate) fn river(
    id: impl Into<ElementId>,
    calendar: Arc<CalendarStream>,
    waters: Waters,
) -> River {
    River {
        id: id.into(),
        calendar,
        waters,
        height: 204.,
        closed: 0.,
        column: 0.,
        lit: 0.,
        open: 0.,
        selected_year: None,
        hovered_year: None,
        hovered_month: None,
        on_pick: None,
        on_hover: None,
        on_artist: None,
        origin_out: None,
    }
}

pub(crate) struct River {
    id: ElementId,
    calendar: Arc<CalendarStream>,
    waters: Waters,
    height: f32,
    closed: f32,
    column: f32,
    lit: f32,
    open: f32,
    selected_year: Option<i32>,
    hovered_year: Option<usize>,
    hovered_month: Option<usize>,
    on_pick: Option<OnPick>,
    on_hover: Option<OnHover>,
    on_artist: Option<OnArtist>,
    origin_out: Option<Rc<Cell<Bounds<Pixels>>>>,
}

impl std::fmt::Debug for River {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("River")
            .field("height", &self.height)
            .field("closed", &self.closed)
            .field("column", &self.column)
            .field("lit", &self.lit)
            .field("open", &self.open)
            .finish_non_exhaustive()
    }
}

impl River {
    pub(crate) fn height(mut self, height: f32, closed: f32) -> Self {
        self.height = height;
        self.closed = closed.clamp(0., 1.);
        self
    }

    pub(crate) fn chosen(mut self, column: f32, lit: f32) -> Self {
        let max_col = self.calendar.flow.columns().saturating_sub(1) as f32;
        self.column = column.clamp(0., max_col);
        self.lit = lit.clamp(0., 1.);
        self
    }

    pub(crate) fn open(mut self, open: f32, selected_year: Option<i32>) -> Self {
        self.open = open.clamp(0., 1.);
        self.selected_year = selected_year;
        self
    }

    pub(crate) fn hover_state(mut self, year: Option<usize>, month: Option<usize>) -> Self {
        self.hovered_year = year;
        self.hovered_month = month;
        self
    }

    pub(crate) fn on_pick(
        mut self,
        f: impl Fn(&RiverPick, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_pick = Some(Rc::new(f));
        self
    }

    pub(crate) fn on_hover(
        mut self,
        f: impl Fn(&Option<RiverHover>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_hover = Some(Rc::new(f));
        self
    }

    pub(crate) fn on_artist(
        mut self,
        f: impl Fn(&super::route::HistorySubjectRef, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_artist = Some(Rc::new(f));
        self
    }

    pub(crate) fn report_bounds(mut self, out: Rc<Cell<Bounds<Pixels>>>) -> Self {
        self.origin_out = Some(out);
        self
    }

    pub(crate) fn room(&self) -> f32 {
        self.height + axis_height(self.open, self.closed)
    }

    fn shape(&self, width: f32) -> Shape {
        Shape {
            width,
            height: self.height,
            closed: self.closed,
            column: self.column,
            open: self.open,
        }
    }

    fn light(&self, year: usize) -> f32 {
        (1. - (self.column - year as f32).abs()).max(0.)
    }

    fn lit_years(&self) -> impl Iterator<Item = usize> + use<> {
        let at = self.column.floor() as usize;
        let last = self.column.ceil() as usize;
        at..=last
    }

    fn color(&self, band: usize, lit: f32) -> Rgba {
        let color = self
            .waters
            .bands
            .get(band)
            .copied()
            .unwrap_or(self.waters.ground);
        mix_rgba(self.waters.ground, color, lerp(self.waters.dim, 1., lit))
    }

    fn paths(&self, poured: &Poured) -> (Painted, Vec<Rgba>) {
        let seam = Seam {
            gap: GAP * (1. - self.closed),
            under: UNDER * ramp(self.closed, 0.3, 1.),
        };
        let count = self.calendar.flow.bands();
        let steps = poured.xs.len();
        let band = |at: usize, steps: Range<usize>, lit: f32| {
            let color = self.color(count.saturating_sub(1 + at), lit);
            Some((poured.outline(at, steps, seam)?, color))
        };
        let bed = (seam.gap > 0.)
            .then(|| poured.whole(0.6))
            .flatten()
            .map(|path| (path, mix_rgba(self.waters.ground, self.waters.lit, 0.16)));
        let unlit = 1. - self.lit;
        let mut frost_colors = Vec::with_capacity(count);
        let bands: Vec<_> = (0..count)
            .filter_map(|at| {
                let c = self.color(count.saturating_sub(1 + at), unlit);
                frost_colors.push(c);
                band(at, 0..steps, unlit)
            })
            .collect();
        let from = (self.column * self.calendar.flow.per() as f32) as usize;
        let near = from.saturating_sub(2)..(from + self.calendar.flow.per() + 3).min(steps);
        let column: Vec<_> = (0..count)
            .filter(|_| self.lit > 0.)
            .filter_map(|at| band(at, near.clone(), 1.))
            .collect();
        let painted = Painted {
            bands: bed.into_iter().chain(bands).collect(),
            column,
        };
        (painted, frost_colors)
    }

    fn years(&self, spread: &Spread, window: &Window) -> Vec<Placed> {
        let cols = self.calendar.flow.columns();
        if cols == 0 {
            return Vec::new();
        }
        let dim = theme::dim();
        let ink = theme::ink();
        let top = self.height + axis_height(self.open, self.closed) - AXIS + DROP;
        // Prevent adjacent compressed 2-digit labels from colliding on narrow viewports.
        let min_unlit_w = (0..cols)
            .filter(|&at| self.light(at) * self.lit < 0.5)
            .map(|at| {
                let (a, b) = spread.column(at as f32);
                b - a
            })
            .fold(f32::INFINITY, f32::min);
        let stride = if min_unlit_w.is_finite() && min_unlit_w < 21. {
            (22. / min_unlit_w.max(4.)).ceil() as usize
        } else {
            1
        };

        (0..cols)
            .filter_map(|at| {
                let (from, to) = spread.column(at as f32);
                let w = to - from;
                let light = self.light(at) * self.lit;
                let hovered = self.hovered_year == Some(at) && light < 0.5;
                let keep = light > 0.25
                    || hovered
                    || at == 0
                    || at + 1 == cols
                    || (stride <= 1 || at % stride == 0);
                if !keep {
                    return None;
                }
                let year = self.calendar.first_year + at as i32;
                let empty = self.calendar.year_plays(year) == 0;
                let base_color = if hovered {
                    ink
                } else if empty {
                    Rgba { a: 0.42, ..dim }
                } else {
                    dim
                };
                let color = mix_rgba(base_color, self.waters.lit, light);
                let weight = if light > 0.45 {
                    FontWeight::BOLD
                } else if hovered {
                    theme::text::WEIGHT_SEMIBOLD
                } else {
                    FontWeight::NORMAL
                };
                let make = |digits: i32| {
                    tracked(
                        format!("{digits:02}"),
                        YEAR_SIZE,
                        YEAR_LINE,
                        weight,
                        color,
                        -0.01,
                    )
                };
                let century = make(year.div_euclid(100));
                let short = make(year.rem_euclid(100));
                let whole = ramp(w, 46., 54.);
                let (before, short_w) = (century.width(window), short.width(window));
                let start = (w - before * whole - short_w) / 2. + before * (whole - 1.);
                let on_pick = self.on_pick.clone();
                let label = div()
                    .id(("river-year", at))
                    .relative()
                    .w(px(w.max(1.)))
                    .h(px(YEAR_LINE))
                    .role(A11yRole::RadioButton)
                    .aria_label(year.to_string())
                    .aria_selected(light > 0.5)
                    .when_some(on_pick, |el, on_pick| {
                        el.cursor_pointer().on_click(move |_, window, cx| {
                            on_pick(
                                &RiverPick {
                                    year_idx: at,
                                    month: None,
                                },
                                window,
                                cx,
                            );
                        })
                    })
                    .child(
                        div()
                            .absolute()
                            .left(px(start))
                            .opacity(whole)
                            .child(century),
                    )
                    .child(div().absolute().left(px(start + before)).child(short));
                Some(Placed::new(from, top, label))
            })
            .collect()
    }

    /// The single settled year eligible to display interior month/cohort labels,
    /// avoiding duplicate or cropped intermediate labels during year-to-year glides.
    fn focused_open_year(&self) -> Option<(usize, f32)> {
        if self.open <= 0.05 {
            return None;
        }
        let target = self.column.round() as usize;
        if let Some(sel) = self.selected_year
            && self.calendar.year_at(target) != Some(sel)
        {
            return None;
        }
        let rest = 1. - ramp((self.column - target as f32).abs(), 0.04, 0.22);
        let strength = rest * self.open;
        (strength > 0.01).then_some((target, strength))
    }

    fn months(&self, spread: &Spread, window: &Window) -> Vec<Placed> {
        let Some((year_idx, year_light)) = self.focused_open_year() else {
            return Vec::new();
        };
        let Some(year) = self.calendar.year_at(year_idx) else {
            return Vec::new();
        };
        let dim = theme::dim();
        let faint = theme::faint();
        let ink = theme::ink();
        let per = self.calendar.flow.per();
        let (clip_from, clip_to) = spread.column(self.column);
        let count_fade = 1. - ramp(self.closed, 0.1, 0.55);
        let mut out = Vec::new();
        for (m, &name_str) in SHORT_MONTHS.iter().take(per).enumerate() {
            let step = (year_idx * per + m) as f32;
            let (from, to) = (spread.x(step), spread.x(step + 1.));
            let col_w = to - from;
            let mid = (from + to) / 2.;
            let inside = ramp((mid - clip_from).min(clip_to - mid), 4., 12.);
            let shown = ramp(col_w, MONTH_NAMED.0, MONTH_NAMED.1) * year_light * inside;
            if shown <= 0.01 {
                continue;
            }
            let plays = self.calendar.month_plays(year, m);
            let is_hovered = self.hovered_month == Some(m) && self.open > 0.85;
            let name_color = if is_hovered {
                ink
            } else if plays == 0 {
                Rgba { a: 0.45, ..dim }
            } else {
                dim
            };
            let name_line = tracked(
                name_str,
                SMALL_SIZE,
                SMALL_LINE,
                if is_hovered {
                    theme::text::WEIGHT_SEMIBOLD
                } else {
                    FontWeight::NORMAL
                },
                name_color,
                0.,
            );
            let nx = (from + to - name_line.width(window)) / 2.;
            out.push(Placed::new(nx, self.height + 4., faded(name_line, shown)));

            let count_shown =
                ramp(col_w, MONTH_COUNTED.0, MONTH_COUNTED.1) * year_light * count_fade * inside;
            if count_shown > 0.01 {
                let text = if plays > 0 {
                    thousands(plays)
                } else {
                    "–".to_owned()
                };
                let count_color = if is_hovered {
                    self.waters.lit
                } else if plays == 0 {
                    Rgba { a: 0.45, ..faint }
                } else {
                    dim
                };
                let count_line = tracked(
                    text,
                    COUNT_SIZE,
                    COUNT_LINE,
                    FontWeight::NORMAL,
                    count_color,
                    0.,
                );
                let cx_pos = (from + to - count_line.width(window)) / 2.;
                out.push(Placed::new(
                    cx_pos,
                    self.height + 20.,
                    faded(count_line, count_shown),
                ));
            }
        }
        out
    }

    fn month_lines(&self, spread: &Spread, poured: &Poured) -> Vec<(Bounds<Pixels>, Rgba)> {
        let per = self.calendar.flow.per();
        let mut out = Vec::new();
        for year in self.lit_years() {
            let light = self.light(year) * self.open;
            if light <= 0.01 {
                continue;
            }
            for m in 1..per {
                let month = year * per + m;
                let x = spread.x(month as f32);
                let shown = ramp(spread.x(month as f32 + 1.) - x, 10., 30.) * light;
                if shown <= 0.01 {
                    continue;
                }
                let Some((top, bottom)) = poured.reach(month) else {
                    continue;
                };
                if bottom - top <= 1. {
                    continue;
                }
                let rect = Bounds::new(point(px(x), px(top)), size(px(1.), px(bottom - top)));
                let color = Rgba {
                    a: 0.32 * shown,
                    ..self.waters.ground
                };
                out.push((rect, color));
            }
        }
        out
    }

    fn names(
        &self,
        poured: &Poured,
        spread: &Spread,
        origin: Point<Pixels>,
        window: &Window,
    ) -> (Vec<Placed>, Vec<(Bounds<Pixels>, HistorySubjectRef)>) {
        if self.open <= 0.55 || self.closed >= 0.75 {
            return (Vec::new(), Vec::new());
        }
        let Some((year, focus)) = self.focused_open_year() else {
            return (Vec::new(), Vec::new());
        };
        let count = self.calendar.flow.bands();
        let (from, to) = spread.column(self.column);
        let unfold = 1. - ramp(self.closed, 0.35, 0.75);
        let mut out = Vec::new();
        let mut hits = Vec::new();
        for at in 0..count {
            let band = count.saturating_sub(1 + at);
            let Some(cohort_year) = self.calendar.layer_years.get(band).copied() else {
                continue;
            };
            let Some(step) = self.calendar.flow.roomiest(at, year) else {
                continue;
            };
            let Some((top, bottom)) = poured.band(at, step) else {
                continue;
            };
            let Some(&x) = poured.xs.get(step) else {
                continue;
            };
            let inside = ramp((x - from).min(to - x), 24., 40.);
            let room = ramp(bottom - top, 18., 23.);
            if room <= 0.05 {
                continue;
            }
            let shown = ramp(self.open, 0.60, 1.) * room.sqrt() * inside * unfold * focus;
            if shown <= 0.15 {
                continue;
            }
            let cal_year = self.calendar.year_at(year);
            let lead = cal_year
                .filter(|_| bottom - top >= 26. && (to - from) >= 180.)
                .and_then(|cy| self.calendar.cohort_lead_artist(cy, cohort_year));
            let text = match &lead {
                Some(subj) => format!("{cohort_year} · {}", subj.title()),
                None => cohort_year.to_string(),
            };
            let label = tracked(
                text,
                SMALL_SIZE,
                SMALL_LINE,
                theme::text::WEIGHT_SEMIBOLD,
                contrast_on(self.color(band, 1.)),
                -0.01,
            );
            let label_w = label.width(window);
            let lx = (x - label_w / 2.).clamp(from + 6., (to - label_w - 6.).max(from + 6.));
            let ly = (top + bottom - SMALL_LINE) / 2.;
            let node: AnyElement = if let Some(subj) = lead.filter(|_| self.on_artist.is_some()) {
                let hit = Bounds::new(
                    origin + point(px(lx - 4.), px(ly - 2.)),
                    size(px(label_w + 8.), px(SMALL_LINE + 4.)),
                );
                hits.push((hit, subj));
                div()
                    .id(("river-layer-artist", band))
                    .opacity(shown)
                    .px(px(4.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgba(0x0000_0028)))
                    .child(label)
                    .into_any_element()
            } else {
                faded(label, shown).into_any_element()
            };
            out.push(Placed::new(lx - 4., ly, node));
        }
        (out, hits)
    }
}

fn contrast_on(color: Rgba) -> Rgba {
    let light = 0.299 * color.r + 0.587 * color.g + 0.114 * color.b;
    if light > 0.62 {
        rgba(0x0000_00b8)
    } else {
        rgba(0xffff_ffd8)
    }
}

fn faded(line: Tracked, shown: f32) -> impl IntoElement {
    div().opacity(shown).child(line)
}

struct Painted {
    bands: Vec<(Path, Rgba)>,
    column: Vec<(Path, Rgba)>,
}

struct Placed {
    at: Point<Pixels>,
    what: AnyElement,
}

impl Placed {
    fn new(x: f32, y: f32, what: impl IntoElement) -> Self {
        Self {
            at: point(px(x), px(y)),
            what: what.into_any_element(),
        }
    }
}

pub(crate) struct Laid {
    painted: Painted,
    spread: Spread,
    lines: Vec<(Bounds<Pixels>, Rgba)>,
    column_words: Vec<Placed>,
    axis_words: Vec<Placed>,
    artist_hits: Vec<(Bounds<Pixels>, HistorySubjectRef)>,
    hitbox: Hitbox,
    axis_hitbox: Hitbox,
}

impl std::fmt::Debug for Laid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Laid").finish_non_exhaustive()
    }
}

impl Element for River {
    type RequestLayoutState = ();
    type PrepaintState = Laid;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let style = Style {
            size: size(relative(1.).into(), px(self.room()).into()),
            flex_shrink: 0.,
            ..Style::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Laid {
        if let Some(out) = &self.origin_out {
            out.set(bounds);
        }
        let shape = self.shape(f32::from(bounds.size.width));
        let poured = self.calendar.flow.pour(&shape).at(bounds.origin);
        let spread = self.calendar.flow.spread(&shape);
        let stream_bounds = Bounds::new(
            bounds.origin,
            size(bounds.size.width, px(self.room() - AXIS)),
        );
        let hitbox = window.insert_hitbox(stream_bounds, HitboxBehavior::Normal);
        let axis_hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let (painted, frost_colors) = self.paths(&poured);
        if crate::frost::wanted() {
            let clip = window.content_mask().bounds.intersect(&stream_bounds);
            crate::frost::note(
                stream_bounds,
                clip,
                crate::frost::Fill::River(Rc::new(poured.clone()), Rc::new(frost_colors)),
                1.,
            );
        }
        let (mut column_words, artist_hits) = self.names(&poured, &spread, bounds.origin, window);
        column_words.extend(self.months(&spread, window));
        let mut axis_words = self.years(&spread, window);
        let any = size(AvailableSpace::MaxContent, AvailableSpace::MaxContent);
        for Placed { at, what } in column_words.iter_mut().chain(axis_words.iter_mut()) {
            what.prepaint_as_root(bounds.origin + *at, any, window, cx);
        }
        Laid {
            painted,
            lines: self.month_lines(&spread, &poured),
            spread,
            column_words,
            axis_words,
            artist_hits,
            hitbox,
            axis_hitbox,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (): &mut (),
        laid: &mut Laid,
        window: &mut Window,
        cx: &mut App,
    ) {
        let origin = bounds.origin;
        let (from, to) = laid.spread.column(self.column);
        let floor = self.room() - AXIS + DROP + YEAR_LINE + 3.;
        let column = Bounds::new(
            origin + point(px(from), px(0.)),
            size(px(to - from), px(floor)),
        );
        let light = |a: f32| Rgba {
            a: a * self.lit,
            ..self.waters.lit
        };
        let rising = |a0: f32, a1: f32| {
            linear_gradient(
                180.,
                linear_color_stop(light(a0), 0.),
                linear_color_stop(light(a1), 1.),
            )
        };
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            if self.lit > 0. {
                window.paint_quad(fill(column, rising(0., 0.13)));
            }
            for (path, color) in laid.painted.bands.drain(..) {
                window.paint_path(path, color);
            }
            window.with_content_mask(Some(ContentMask { bounds: column }), |window| {
                for (path, color) in laid.painted.column.drain(..) {
                    window.paint_path(path, color);
                }
            });
            for (line, color) in laid.lines.drain(..) {
                window.paint_quad(fill(line + origin, color));
            }
            // Subtle month band highlight when hovering a month inside an open year.
            if self.open > 0.85
                && let Some(month) = self.hovered_month
            {
                let year_idx = self.column.round() as usize;
                let base = (year_idx * self.calendar.flow.per() + month) as f32;
                let (mx0, mx1) = (laid.spread.x(base), laid.spread.x(base + 1.));
                let m_bounds = Bounds::new(
                    origin + point(px(mx0), px(0.)),
                    size(px((mx1 - mx0).max(1.)), px(self.room() - AXIS)),
                );
                let tint = Rgba {
                    a: if theme::dark() { 0.12 } else { 0.10 },
                    ..self.waters.lit
                };
                window.paint_quad(fill(m_bounds, tint));
            }
            if self.lit > 0. {
                let rest = 1. - ramp((self.column - self.column.round()).abs(), 0., 0.2);
                let river_end = floor - DROP - YEAR_LINE;
                for x in [from, to - 1.] {
                    let side = |y0: f32, y1: f32| {
                        Bounds::new(origin + point(px(x), px(y0)), size(px(1.), px(y1 - y0)))
                    };
                    window.paint_quad(fill(side(0., river_end), rising(0., 0.42)));
                    window.paint_quad(fill(side(river_end, floor), rising(0.42, 0.42 * rest)));
                }
                let under = Bounds::new(
                    origin + point(px(from), px(floor)),
                    size(px(to - from), px(1.5)),
                );
                window.paint_quad(fill(under, light(1.)));
            }
            // Subtle hover underline on a compressed neighbour year when another year is open.
            if self.open > 0.5
                && let Some(hy) = self.hovered_year
                && self.light(hy) < 0.5
            {
                let (hf, ht) = laid.spread.column(hy as f32);
                let bar = Bounds::new(
                    origin + point(px(hf), px(floor)),
                    size(px((ht - hf).max(1.)), px(1.5)),
                );
                window.paint_quad(fill(
                    bar,
                    Rgba {
                        a: 0.45,
                        ..self.waters.lit
                    },
                ));
            }
            window.with_content_mask(Some(ContentMask { bounds: column }), |window| {
                for Placed { what, .. } in &mut laid.column_words {
                    what.paint(window, cx);
                }
            });
        });
        for Placed { what, .. } in &mut laid.axis_words {
            what.paint(window, cx);
        }

        let artist_hits = laid.artist_hits.clone();
        if self.on_pick.is_some() || self.on_artist.is_some() {
            window.set_cursor_style(CursorStyle::PointingHand, &laid.hitbox);
            let on_pick = self.on_pick.clone();
            let on_artist = self.on_artist.clone();
            let hits = artist_hits.clone();
            let (hitbox, axis_hitbox, spread) =
                (laid.hitbox.clone(), laid.axis_hitbox.clone(), laid.spread);
            let open_col = (self.open > 0.85).then_some(self.column.round() as usize);
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                    if let Some(on_artist) = &on_artist
                        && let Some((_, subj)) =
                            hits.iter().find(|(b, _)| b.contains(&event.position))
                    {
                        on_artist(subj, window, cx);
                        cx.stop_propagation();
                        return;
                    }
                    if let Some(on_pick) = &on_pick
                        && (hitbox.is_hovered(window)
                            || (open_col.is_some() && axis_hitbox.is_hovered(window)))
                    {
                        let x = f32::from(event.position.x - axis_hitbox.bounds.left());
                        let col = spread.column_at(x);
                        let month = open_col
                            .filter(|&open| open == col)
                            .and_then(|open| spread.step_in_column(open, x));
                        on_pick(
                            &RiverPick {
                                year_idx: col,
                                month,
                            },
                            window,
                            cx,
                        );
                        cx.stop_propagation();
                    }
                }
            });
        }

        if let Some(on_hover) = self.on_hover.clone() {
            let axis_hitbox = laid.axis_hitbox.clone();
            let spread = laid.spread;
            let open_col = (self.open > 0.85).then_some(self.column.round() as usize);
            let prev = self.hovered_year.map(|year_idx| RiverHover {
                year_idx,
                month: self.hovered_month,
            });
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let over_artist = artist_hits.iter().any(|(b, _)| b.contains(&event.position));
                let next = if !over_artist && axis_hitbox.is_hovered(window) {
                    let x = f32::from(event.position.x - axis_hitbox.bounds.left());
                    let year_idx = spread.column_at(x);
                    let month = open_col
                        .filter(|&col| col == year_idx)
                        .and_then(|col| spread.step_in_column(col, x));
                    Some(RiverHover { year_idx, month })
                } else {
                    None
                };
                if next != prev {
                    on_hover(&next, window, cx);
                }
            });
        }
    }
}
