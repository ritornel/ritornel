//! Interactive GPUI [`River`] element for History ("History tab and Lean back"
//! in docs/internals/desktop.md).
//!
//! Renders the all-music listening stream aligned to the page margins in shades
//! of the app's accent (oldest darkest). Clicking a year with plays opens that
//! year in place with its twelve months widened and other years dimmed.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ContentMask, Corners, CursorStyle, DispatchPhase,
    Element, ElementId, FontWeight, GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId,
    IntoElement, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, Path,
    Pixels, Point, Rgba, Style, Styled, Window, div, fill, point, px, relative, size,
};

use super::HistoryWhen;
use super::flow::{
    CalendarStream, Month, Poured, RiverPalette, SHORT_MONTHS, Seam, Shape, Spread, lerp, mix_rgba,
    ramp, short_count,
};
use crate::library_header::DISPLAY_FONT;
use crate::theme;
use crate::tracked::tracked;
use crate::words::{plural, thousands};

/// Plot height of the river stream.
pub(crate) const RIVER_HEIGHT: f32 = 132.;
/// Axis room below the stream (year/month label + play count).
pub(crate) const AXIS_HEIGHT: f32 = 42.;
/// Gap between bands so neighbouring layers separate cleanly.
const GAP: f32 = 0.65;

const LABEL_SIZE: f32 = 12.5;
const LABEL_LINE: f32 = 16.;
const COUNT_SIZE: f32 = 11.;
const COUNT_LINE: f32 = 14.;

/// What the pointer is currently over on the river or its axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RiverHover {
    pub year_idx: usize,
    /// Calendar month `0..12` when hovering inside the opened year.
    pub month: Option<usize>,
}

type OnPick = Rc<dyn Fn(&HistoryWhen, &mut Window, &mut App)>;
type OnHover = Rc<dyn Fn(&Option<RiverHover>, &mut Window, &mut App)>;

/// Shared per-page cache of poured river geometry and built paths so hover and
/// scroll frames reuse geometry without recomputing band curves or outlines.
pub(crate) type RiverCache = Rc<RefCell<Option<CachedRiver>>>;

pub(crate) fn river_cache() -> RiverCache {
    Rc::new(RefCell::new(None))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GeometryKey {
    width: u32,
    column: u32,
    open: u32,
    selected_year: Option<i32>,
}

#[derive(Clone)]
struct AxisSpec {
    x: f32,
    y: f32,
    text: String,
    size: f32,
    line: f32,
    weight: FontWeight,
    tracking: f32,
    opacity: f32,
    tone: AxisTone,
    hover_target: Option<RiverHover>,
}

#[derive(Clone, Copy)]
enum AxisTone {
    Ink,
    Dim,
    Faint,
}

pub(crate) struct CachedRiver {
    key: GeometryKey,
    stream: Arc<CalendarStream>,
    palette: RiverPalette,
    poured_local: Poured,
    spread: Spread,
    frost_colors: Rc<Vec<Rgba>>,
    axis: Vec<AxisSpec>,
    painted_origin: (u32, u32),
    painted: Painted,
    poured_at: Rc<Poured>,
    #[cfg(test)]
    pours: usize,
}

impl CachedRiver {
    fn matches(
        &self,
        stream: &Arc<CalendarStream>,
        palette: &RiverPalette,
        key: GeometryKey,
    ) -> bool {
        self.key == key && Arc::ptr_eq(&self.stream, stream) && self.palette == *palette
    }
}

/// Builds a [`River`] element for `calendar` with `palette`.
pub(crate) fn river(
    id: impl Into<ElementId>,
    calendar: Arc<CalendarStream>,
    palette: RiverPalette,
) -> River {
    River {
        id: id.into(),
        calendar,
        palette,
        column: 0.,
        open: 0.,
        selected_year: None,
        hover: None,
        on_pick: None,
        on_hover: None,
        bounds_out: None,
        cache: None,
    }
}

pub(crate) struct River {
    id: ElementId,
    calendar: Arc<CalendarStream>,
    palette: RiverPalette,
    column: f32,
    open: f32,
    selected_year: Option<i32>,
    hover: Option<RiverHover>,
    on_pick: Option<OnPick>,
    on_hover: Option<OnHover>,
    bounds_out: Option<Rc<Cell<Bounds<Pixels>>>>,
    cache: Option<RiverCache>,
}

impl std::fmt::Debug for River {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("River")
            .field("column", &self.column)
            .field("open", &self.open)
            .field("selected_year", &self.selected_year)
            .finish_non_exhaustive()
    }
}

impl River {
    pub(crate) fn open(mut self, column: f32, open: f32, selected_year: Option<i32>) -> Self {
        let max_col = self.calendar.flow.columns().saturating_sub(1) as f32;
        self.column = column.clamp(0., max_col);
        self.open = open.clamp(0., 1.);
        self.selected_year = selected_year;
        self
    }

    pub(crate) fn hover(mut self, hover: Option<RiverHover>) -> Self {
        self.hover = hover;
        self
    }

    pub(crate) fn on_pick(
        mut self,
        f: impl Fn(&HistoryWhen, &mut Window, &mut App) + 'static,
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

    pub(crate) fn report_bounds(mut self, out: Rc<Cell<Bounds<Pixels>>>) -> Self {
        self.bounds_out = Some(out);
        self
    }

    pub(crate) fn cache(mut self, cache: RiverCache) -> Self {
        self.cache = Some(cache);
        self
    }

    fn geometry_key(&self, width: f32) -> GeometryKey {
        GeometryKey {
            width: width.to_bits(),
            column: self.column.to_bits(),
            open: self.open.to_bits(),
            selected_year: self.selected_year,
        }
    }

    fn pickable_when(
        calendar: &CalendarStream,
        selected: Option<i32>,
        open: f32,
        spread: &Spread,
        x: f32,
    ) -> Option<HistoryWhen> {
        let col = spread.column_at(x);
        let year = calendar.year_at(col)?;
        if selected == Some(year) && open > 0.5 {
            let month = spread.step_in_column(col, x)?;
            return (calendar.month_plays(year, month) > 0)
                .then(|| Month::from_index(month).map(|m| HistoryWhen::Month(year, m)))
                .flatten();
        }
        (calendar.year_plays(year) > 0 && selected != Some(year)).then_some(HistoryWhen::Year(year))
    }

    fn room() -> f32 {
        RIVER_HEIGHT + AXIS_HEIGHT
    }

    fn shape(&self, width: f32) -> Shape {
        Shape {
            width,
            height: RIVER_HEIGHT,
            column: self.column,
            open: self.open,
        }
    }

    fn band_color(&self, band: usize, dim_amount: f32) -> Rgba {
        let base = self
            .palette
            .bands
            .get(band)
            .copied()
            .unwrap_or(self.palette.ground);
        let visibility = lerp(1., self.palette.dim, dim_amount);
        mix_rgba(self.palette.ground, base, visibility)
    }

    fn paths(&self, poured: &Poured) -> (Painted, Vec<Rgba>) {
        let seam = Seam { gap: GAP };
        let count = self.calendar.flow.bands();
        let steps = poured.xs.len();
        let bed_alpha = lerp(1., self.palette.dim, self.open);
        let bed = poured.whole(0.6).map(|path| {
            let c = Rgba {
                a: self.palette.seam_bed.a * bed_alpha,
                ..self.palette.seam_bed
            };
            (path, c)
        });
        let mut frost_colors = Vec::with_capacity(count);
        let bands: Vec<_> = (0..count)
            .filter_map(|at| {
                let band_idx = count.saturating_sub(1 + at);
                let color = self.band_color(band_idx, self.open);
                frost_colors.push(color);
                Some((poured.outline(at, 0..steps, seam)?, color))
            })
            .collect();
        let column = if self.open > 0.01 {
            let from = (self.column * self.calendar.flow.per() as f32) as usize;
            let near = from.saturating_sub(2)..(from + self.calendar.flow.per() + 3).min(steps);
            let open_bed = poured.whole(0.6).map(|path| (path, self.palette.seam_bed));
            let open_bands = (0..count).filter_map(|at| {
                let band_idx = count.saturating_sub(1 + at);
                let color = self.band_color(band_idx, 0.);
                Some((poured.outline(at, near.clone(), seam)?, color))
            });
            open_bed.into_iter().chain(open_bands).collect()
        } else {
            Vec::new()
        };
        let painted = Painted {
            bands: bed.into_iter().chain(bands).collect(),
            column,
        };
        (painted, frost_colors)
    }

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

    fn measure_axis(&self, spread: &Spread, window: &Window) -> Vec<AxisSpec> {
        let cols = self.calendar.flow.columns();
        if cols == 0 {
            return Vec::new();
        }
        let ink = theme::ink();
        let focused = self.focused_open_year();
        let per = self.calendar.flow.per();
        let mut out = Vec::new();
        let centered = |mid: f32,
                        y: f32,
                        text: String,
                        count: bool,
                        tracking: f32,
                        opacity: f32,
                        tone: AxisTone,
                        hover_target: Option<RiverHover>| {
            let (size, line) = if count {
                (COUNT_SIZE, COUNT_LINE)
            } else {
                (LABEL_SIZE, LABEL_LINE)
            };
            let w =
                tracked(text.as_str(), size, line, FontWeight::NORMAL, ink, tracking).width(window);
            AxisSpec {
                x: mid - w / 2.,
                y,
                text,
                size,
                line,
                weight: FontWeight::NORMAL,
                tracking,
                opacity,
                tone,
                hover_target,
            }
        };

        for at in 0..cols {
            let (from, to) = spread.column(at as f32);
            let cw = to - from;
            let Some(year) = self.calendar.year_at(at) else {
                continue;
            };

            if let Some((open_idx, strength)) = focused
                && open_idx == at
            {
                out.push(AxisSpec {
                    x: from + 10.,
                    y: 5.,
                    text: year.to_string(),
                    size: LABEL_SIZE,
                    line: LABEL_LINE,
                    weight: FontWeight::SEMIBOLD,
                    tracking: -0.01,
                    opacity: strength,
                    tone: AxisTone::Ink,
                    hover_target: None,
                });
                for (m, &short_name) in SHORT_MONTHS.iter().take(per).enumerate() {
                    let step = (at * per + m) as f32;
                    let mid = (spread.x(step) + spread.x(step + 1.)) / 2.;
                    let text = if cw >= 300. {
                        short_name
                    } else {
                        short_name.get(..1).unwrap_or(short_name)
                    };
                    let plays = self.calendar.month_plays(year, m);
                    let tone = if plays > 0 {
                        AxisTone::Dim
                    } else {
                        AxisTone::Faint
                    };
                    out.push(centered(
                        mid,
                        RIVER_HEIGHT + 5.,
                        text.to_owned(),
                        false,
                        0.,
                        strength,
                        tone,
                        (plays > 0).then_some(RiverHover {
                            year_idx: at,
                            month: Some(m),
                        }),
                    ));
                    if plays > 0 && cw >= 390. {
                        out.push(centered(
                            mid,
                            RIVER_HEIGHT + 21.,
                            thousands(plays),
                            true,
                            0.,
                            strength,
                            AxisTone::Faint,
                            None,
                        ));
                    }
                }
                continue;
            }

            if cw < 16. && at % 2 == 1 {
                continue;
            }
            let plays = self.calendar.year_plays(year);
            let mid = (from + to) / 2.;
            let text = if cw >= 38. {
                year.to_string()
            } else {
                format!("{:02}", year.rem_euclid(100))
            };
            let tone = if plays > 0 {
                AxisTone::Dim
            } else {
                AxisTone::Faint
            };
            out.push(centered(
                mid,
                RIVER_HEIGHT + 5.,
                text,
                false,
                -0.01,
                1.,
                tone,
                (plays > 0).then_some(RiverHover {
                    year_idx: at,
                    month: None,
                }),
            ));
            if plays > 0 && cw >= 30. {
                let count = if cw >= 48. {
                    thousands(plays)
                } else {
                    short_count(plays)
                };
                out.push(centered(
                    mid,
                    RIVER_HEIGHT + 21.,
                    count,
                    true,
                    0.,
                    1.,
                    AxisTone::Faint,
                    None,
                ));
            }
        }
        out
    }

    fn place_axis(&self, specs: &[AxisSpec]) -> Vec<Placed> {
        let (ink, dim, faint) = (theme::ink(), theme::dim(), theme::faint());
        let hover = self.hover_clickable().then_some(self.hover).flatten();
        specs
            .iter()
            .map(|spec| {
                let hovered = spec.hover_target.is_some() && spec.hover_target == hover;
                let weight = if hovered {
                    FontWeight::MEDIUM
                } else {
                    spec.weight
                };
                let color = if hovered {
                    ink
                } else {
                    match spec.tone {
                        AxisTone::Ink => ink,
                        AxisTone::Dim => dim,
                        AxisTone::Faint => faint,
                    }
                };
                let label = tracked(
                    spec.text.clone(),
                    spec.size,
                    spec.line,
                    weight,
                    color,
                    spec.tracking,
                );
                let mut el = div().font_family(DISPLAY_FONT).child(label);
                if spec.opacity < 0.999 {
                    el = el.opacity(spec.opacity);
                }
                Placed::new(spec.x, spec.y, el)
            })
            .collect()
    }

    fn hover_readout(&self, spread: &Spread, width: f32) -> Option<Placed> {
        let hover = self.hover?;
        let year = self.calendar.year_at(hover.year_idx)?;
        let (title, plays, mid_x) = if let Some(month) = hover.month {
            let step = (hover.year_idx * self.calendar.flow.per() + month) as f32;
            let (a, b) = (spread.x(step), spread.x(step + 1.));
            let name = SHORT_MONTHS.get(month).copied().unwrap_or_default();
            (
                format!("{name} {year}"),
                self.calendar.month_plays(year, month),
                (a + b) / 2.,
            )
        } else {
            let (a, b) = spread.column(hover.year_idx as f32);
            (
                year.to_string(),
                self.calendar.year_plays(year),
                (a + b) / 2.,
            )
        };
        let detail = if plays > 0 {
            plural(plays, "play")
        } else {
            "No plays".to_owned()
        };
        let pill = div()
            .px(px(9.))
            .py(px(3.))
            .rounded(px(6.))
            .bg(theme::raised())
            .border_1()
            .border_color(theme::line())
            .flex()
            .items_center()
            .gap(px(6.))
            .text_size(px(12.))
            .line_height(px(16.))
            .font_features(crate::bar::tabular())
            .whitespace_nowrap()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::ink())
                    .child(title),
            )
            .child(div().text_color(theme::faint()).child("·"))
            .child(div().text_color(theme::dim()).child(detail));
        let est_w = 152.;
        let mut x = (mid_x - est_w / 2.).clamp(4., (width - est_w - 4.).max(4.));
        if self.open > 0.5 && hover.month.is_some() {
            let (open_a, _) = spread.column(self.column);
            if x < open_a + 56. {
                x = (open_a + 56.).min((width - est_w - 4.).max(4.));
            }
        }
        Some(Placed::new(x, 4., pill))
    }

    fn hover_clickable(&self) -> bool {
        if self.on_pick.is_none() {
            return false;
        }
        let Some(hover) = self.hover else {
            return false;
        };
        let Some(year) = self.calendar.year_at(hover.year_idx) else {
            return false;
        };
        if let Some(month) = hover.month {
            self.selected_year == Some(year)
                && self.open > 0.5
                && self.calendar.month_plays(year, month) > 0
        } else {
            self.calendar.year_plays(year) > 0 && self.selected_year != Some(year)
        }
    }
}

#[derive(Clone)]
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
    words: Vec<Placed>,
    readout: Option<Placed>,
    hitbox: Hitbox,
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
            size: size(relative(1.).into(), px(Self::room()).into()),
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
        if let Some(out) = &self.bounds_out {
            out.set(bounds);
        }
        let width = f32::from(bounds.size.width);
        let origin_bits = (
            f32::from(bounds.origin.x).to_bits(),
            f32::from(bounds.origin.y).to_bits(),
        );
        let key = self.geometry_key(width);
        let (painted, spread, poured_at, frost_colors, mut words) = if let Some(cache) = &self.cache
        {
            let mut slot = cache.borrow_mut();
            let same_geom = slot
                .as_ref()
                .is_some_and(|c| c.matches(&self.calendar, &self.palette, key));
            if !same_geom {
                #[cfg(test)]
                let prev_pours = slot.as_ref().map_or(0, |c| c.pours);
                let shape = self.shape(width);
                let poured_local = self.calendar.flow.pour(&shape);
                let spread = self.calendar.flow.spread(&shape);
                let axis = self.measure_axis(&spread, window);
                let poured_at = Rc::new(poured_local.clone().at(bounds.origin));
                let (painted, frost_colors) = self.paths(&poured_at);
                let entry = slot.insert(CachedRiver {
                    key,
                    stream: Arc::clone(&self.calendar),
                    palette: self.palette.clone(),
                    poured_local,
                    spread,
                    frost_colors: Rc::new(frost_colors),
                    axis,
                    painted_origin: origin_bits,
                    painted,
                    poured_at,
                    #[cfg(test)]
                    pours: prev_pours + 1,
                });
                let words = self.place_axis(&entry.axis);
                (
                    entry.painted.clone(),
                    entry.spread,
                    Rc::clone(&entry.poured_at),
                    Rc::clone(&entry.frost_colors),
                    words,
                )
            } else if let Some(cached) = slot.as_mut() {
                if cached.painted_origin != origin_bits {
                    let poured_at = Rc::new(cached.poured_local.clone().at(bounds.origin));
                    let (painted, _) = self.paths(&poured_at);
                    cached.painted_origin = origin_bits;
                    cached.painted = painted;
                    cached.poured_at = poured_at;
                }
                let words = self.place_axis(&cached.axis);
                (
                    cached.painted.clone(),
                    cached.spread,
                    Rc::clone(&cached.poured_at),
                    Rc::clone(&cached.frost_colors),
                    words,
                )
            } else {
                unreachable!("same_geom is only true when slot is Some")
            }
        } else {
            let shape = self.shape(width);
            let poured = Rc::new(self.calendar.flow.pour(&shape).at(bounds.origin));
            let spread = self.calendar.flow.spread(&shape);
            let (painted, frost_colors) = self.paths(&poured);
            let axis = self.measure_axis(&spread, window);
            let words = self.place_axis(&axis);
            (painted, spread, poured, Rc::new(frost_colors), words)
        };
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        if crate::frost::wanted() {
            let stream_bounds =
                Bounds::new(bounds.origin, size(bounds.size.width, px(RIVER_HEIGHT)));
            let clip = window.content_mask().bounds.intersect(&stream_bounds);
            crate::frost::note(
                stream_bounds,
                clip,
                crate::frost::Fill::River(poured_at, frost_colors),
                1.,
            );
        }
        let mut readout = self.hover_readout(&spread, width);
        let any = size(AvailableSpace::MaxContent, AvailableSpace::MaxContent);
        for Placed { at, what } in words.iter_mut().chain(readout.iter_mut()) {
            what.prepaint_as_root(bounds.origin + *at, any, window, cx);
        }
        Laid {
            painted,
            spread,
            words,
            readout,
            hitbox,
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
        let open_column = Bounds::new(
            origin + point(px(from), px(0.)),
            size(px((to - from).max(1.)), px(RIVER_HEIGHT + 40.)),
        );

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            if self.hover_clickable()
                && let Some(hover) = self.hover
                && hover.month.is_none()
            {
                let (a, b) = laid.spread.column(hover.year_idx as f32);
                let rect = Bounds::new(
                    origin + point(px(a), px(0.)),
                    size(px((b - a).max(1.)), px(Self::room())),
                );
                window.paint_quad(fill(rect, theme::fill()).corner_radii(Corners::all(px(6.))));
            }

            for (path, color) in laid.painted.bands.drain(..) {
                window.paint_path(path, color);
            }

            if self.open > 0.01 {
                let base_fill = theme::fill();
                let base_border = theme::fill2();
                window.paint_quad(
                    fill(
                        open_column,
                        Rgba {
                            a: base_fill.a * self.open,
                            ..base_fill
                        },
                    )
                    .corner_radii(Corners::all(px(8.))),
                );
                window.with_content_mask(
                    Some(ContentMask {
                        bounds: open_column,
                    }),
                    |window| {
                        for (path, color) in laid.painted.column.drain(..) {
                            window.paint_path(path, color);
                        }
                        if self.hover_clickable()
                            && let Some(hover) = self.hover
                            && let Some(month) = hover.month
                        {
                            let step = (hover.year_idx * self.calendar.flow.per() + month) as f32;
                            let (a, b) = (laid.spread.x(step), laid.spread.x(step + 1.));
                            let rect = Bounds::new(
                                origin + point(px(a), px(0.)),
                                size(px((b - a).max(1.)), px(RIVER_HEIGHT + 40.)),
                            );
                            window.paint_quad(fill(rect, theme::fill()));
                        }
                    },
                );
                let frame = gpui::quad(
                    open_column,
                    Corners::all(px(8.)),
                    gpui::transparent_black(),
                    gpui::Edges::all(px(1.)),
                    Rgba {
                        a: base_border.a * self.open,
                        ..base_border
                    },
                    gpui::BorderStyle::Solid,
                );
                window.paint_quad(frame);
            }
        });

        for Placed { what, .. } in &mut laid.words {
            what.paint(window, cx);
        }
        if let Some(Placed { what, .. }) = &mut laid.readout {
            what.paint(window, cx);
        }

        if self.hover_clickable() {
            window.set_cursor_style(CursorStyle::PointingHand, &laid.hitbox);
        }

        if let Some(on_pick) = self.on_pick.clone() {
            let (hitbox, spread) = (laid.hitbox.clone(), laid.spread);
            let calendar = Arc::clone(&self.calendar);
            let selected = self.selected_year;
            let open = self.open;
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble
                    && event.button == MouseButton::Left
                    && hitbox.is_hovered(window)
                {
                    let x = f32::from(event.position.x - hitbox.bounds.left());
                    if let Some(when) = Self::pickable_when(&calendar, selected, open, &spread, x) {
                        on_pick(&when, window, cx);
                        cx.stop_propagation();
                    }
                }
            });
        }

        if let Some(on_hover) = self.on_hover.clone() {
            let hitbox = laid.hitbox.clone();
            let spread = laid.spread;
            let open_col = (self.open > 0.85).then_some(self.column.round() as usize);
            let prev = self.hover;
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let next = if hitbox.is_hovered(window) {
                    let x = f32::from(event.position.x - hitbox.bounds.left());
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

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use std::cell::Cell;

    use gpui::{Context, MouseButton, Render, TestAppContext, VisualContext as _};
    use ritornel_contract::{HistorySpan, SpanBucket, SpanLayerPlays, SpanSeries};

    use super::*;

    fn gap_calendar() -> Arc<CalendarStream> {
        // 2014 active, 2015 silent (0 plays), 2016 active.
        let mut buckets = Vec::new();
        for m in 1..=12_u32 {
            buckets.push(SpanBucket {
                period: format!("2014-{m:02}"),
                plays: 20,
                days: 1,
                first_played_at_ms: None,
                first_utc_offset_minutes: None,
                last_played_at_ms: None,
                last_utc_offset_minutes: None,
                layers: vec![SpanLayerPlays {
                    series: 0,
                    plays: 20,
                }],
                top: None,
            });
        }
        for m in 1..=12_u32 {
            // Leave May 2016 (m == 5) silent so we can verify 0-play months are unclickable.
            if m != 5 {
                buckets.push(SpanBucket {
                    period: format!("2016-{m:02}"),
                    plays: 30,
                    days: 1,
                    first_played_at_ms: None,
                    first_utc_offset_minutes: None,
                    last_played_at_ms: None,
                    last_utc_offset_minutes: None,
                    layers: vec![SpanLayerPlays {
                        series: 0,
                        plays: 30,
                    }],
                    top: None,
                });
            }
        }
        Arc::new(
            CalendarStream::from_all_music_span(&HistorySpan {
                about: None,
                today_date: "2016-12-31".to_owned(),
                plays: 600,
                days: 24,
                first_played_date: Some("2014-01-01".to_owned()),
                last_played_date: Some("2016-12-31".to_owned()),
                previous_date: None,
                next_date: None,
                undated: 0,
                buckets,
                series: vec![SpanSeries {
                    subject: None,
                    name: "2014".to_owned(),
                    cohort_year: Some(2014),
                    plays: 600,
                    image_id: None,
                    dominant_color: None,
                }],
                library_revision: 1,
            })
            .unwrap(),
        )
    }

    #[test]
    fn river_opens_active_years_and_months_and_blocks_zero_play_periods() {
        let cal = gap_calendar();
        let spread = cal.flow.spread(&Shape {
            width: 900.,
            height: RIVER_HEIGHT,
            column: 0.,
            open: 0.,
        });
        let (a14, b14) = spread.column(0.);
        let (a15, b15) = spread.column(1.);
        let (a16, b16) = spread.column(2.);
        assert_eq!(
            River::pickable_when(&cal, None, 0., &spread, (a14 + b14) / 2.),
            Some(HistoryWhen::Year(2014))
        );
        assert_eq!(
            River::pickable_when(&cal, None, 0., &spread, (a15 + b15) / 2.),
            None
        );
        assert_eq!(
            River::pickable_when(&cal, None, 0., &spread, (a16 + b16) / 2.),
            Some(HistoryWhen::Year(2016))
        );

        let open_spread = cal.flow.spread(&Shape {
            width: 900.,
            height: RIVER_HEIGHT,
            column: 2.,
            open: 1.,
        });
        // Active month (April 2016, index 3) inside open 2016 is pickable;
        // silent May (index 4) is not.
        let apr_mid = (open_spread.x(27.) + open_spread.x(28.)) / 2.;
        let may_mid = (open_spread.x(28.) + open_spread.x(29.)) / 2.;
        assert_eq!(
            River::pickable_when(&cal, Some(2016), 1., &open_spread, apr_mid),
            HistoryWhen::month(2016, 4)
        );
        assert_eq!(
            River::pickable_when(&cal, Some(2016), 1., &open_spread, may_mid),
            None
        );

        let palette = RiverPalette::from_accent(theme::acc(), theme::bg(), 1, true);
        let base = river("r", Arc::clone(&cal), palette.clone())
            .on_pick(|_, _, _| {})
            .open(2., 1., Some(2016));
        assert!(
            !base
                .hover(Some(RiverHover {
                    year_idx: 1,
                    month: None
                }))
                .hover_clickable()
        );
        let base2 = river("r2", Arc::clone(&cal), palette.clone())
            .on_pick(|_, _, _| {})
            .open(2., 1., Some(2016));
        assert!(
            !base2
                .hover(Some(RiverHover {
                    year_idx: 2,
                    month: Some(4)
                }))
                .hover_clickable(),
            "zero-play month in open year must not appear clickable"
        );
        let base3 = river("r3", Arc::clone(&cal), palette)
            .on_pick(|_, _, _| {})
            .open(2., 1., Some(2016));
        assert!(
            base3
                .hover(Some(RiverHover {
                    year_idx: 2,
                    month: Some(3)
                }))
                .hover_clickable(),
            "active month in open year must be clickable"
        );
    }

    #[gpui::test]
    fn river_cache_reuses_geometry_and_invalidates_on_stream_or_pose_change(
        cx: &mut TestAppContext,
    ) {
        struct Host {
            cal: Arc<CalendarStream>,
            palette: RiverPalette,
            cache: RiverCache,
            hover: Option<RiverHover>,
            top_pad: f32,
            column: f32,
            open: f32,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().w(px(900.)).pt(px(self.top_pad)).child(
                    river("test-river", Arc::clone(&self.cal), self.palette.clone())
                        .open(self.column, self.open, None)
                        .cache(Rc::clone(&self.cache))
                        .hover(self.hover),
                )
            }
        }

        let cache = river_cache();
        let palette = RiverPalette::from_accent(theme::acc(), theme::bg(), 1, true);
        let (view, cx) = cx.add_window_view(|_, _| Host {
            cal: gap_calendar(),
            palette,
            cache: Rc::clone(&cache),
            hover: None,
            top_pad: 0.,
            column: 0.,
            open: 0.,
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(900.), px(400.)));
        assert!(cx.refresh().is_ok());
        assert_eq!(cache.borrow().as_ref().map(|c| c.pours), Some(1));

        // Hover change and vertical scroll offset change must NOT re-pour geometry.
        view.update(cx, |host, cx| {
            host.hover = Some(RiverHover {
                year_idx: 0,
                month: None,
            });
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        view.update(cx, |host, cx| {
            host.top_pad = 40.;
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        assert_eq!(cache.borrow().as_ref().map(|c| c.pours), Some(1));

        // Replacing the stream Arc must invalidate the cache.
        view.update(cx, |host, cx| {
            host.cal = gap_calendar();
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        assert_eq!(cache.borrow().as_ref().map(|c| c.pours), Some(2));

        // Changing open or column must invalidate the cache.
        view.update(cx, |host, cx| {
            host.open = 0.5;
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        assert_eq!(cache.borrow().as_ref().map(|c| c.pours), Some(3));

        view.update(cx, |host, cx| {
            host.column = 1.0;
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        assert_eq!(cache.borrow().as_ref().map(|c| c.pours), Some(4));

        // Changing a palette field other than first_band/ground must invalidate the cache.
        view.update(cx, |host, cx| {
            host.palette.dim = 0.5;
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        assert_eq!(cache.borrow().as_ref().map(|c| c.pours), Some(5));
    }

    #[gpui::test]
    fn river_click_on_silent_year_does_not_open(cx: &mut TestAppContext) {
        struct Host {
            cal: Arc<CalendarStream>,
            picked: Rc<Cell<Option<HistoryWhen>>>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let palette = RiverPalette::from_accent(theme::acc(), theme::bg(), 1, true);
                let picked = Rc::clone(&self.picked);
                div().w(px(900.)).child(
                    river("test-river-click", Arc::clone(&self.cal), palette)
                        .on_pick(move |when, _, _| picked.set(Some(*when))),
                )
            }
        }

        let picked = Rc::new(Cell::new(None));
        let (_, cx) = cx.add_window_view(|_, _| Host {
            cal: gap_calendar(),
            picked: Rc::clone(&picked),
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(900.), px(400.)));
        assert!(cx.refresh().is_ok());

        // Clicking the middle column (silent 2015) must not pick; clicking 2016 must pick 2016.
        cx.simulate_mouse_down(
            point(px(450.), px(100.)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        assert_eq!(picked.get(), None);
        cx.simulate_mouse_down(
            point(px(750.), px(100.)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        assert_eq!(picked.get(), Some(HistoryWhen::Year(2016)));
    }

    #[gpui::test]
    fn river_click_inside_opened_year_opens_active_month_and_ignores_silent_month(
        cx: &mut TestAppContext,
    ) {
        struct Host {
            cal: Arc<CalendarStream>,
            picked: Rc<Cell<Option<HistoryWhen>>>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let palette = RiverPalette::from_accent(theme::acc(), theme::bg(), 1, true);
                let picked = Rc::clone(&self.picked);
                div().w(px(900.)).child(
                    river("test-river-month-click", Arc::clone(&self.cal), palette)
                        .open(2., 1., Some(2016))
                        .on_pick(move |when, _, _| picked.set(Some(*when))),
                )
            }
        }

        let cal = gap_calendar(); // 2016 has plays in Apr (idx 3) and Nov (idx 10), silent in Feb
        let spread = cal.flow.spread(&Shape {
            width: 900.,
            height: RIVER_HEIGHT,
            column: 2.,
            open: 1.,
        });
        let picked = Rc::new(Cell::new(None));
        let (_, cx) = cx.add_window_view(|_, _| Host {
            cal: Arc::clone(&cal),
            picked: Rc::clone(&picked),
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(900.), px(400.)));
        assert!(cx.refresh().is_ok());

        // Silent May (2016, step 28) must not trigger pick.
        let may_x = f32::midpoint(spread.x(28.), spread.x(29.));
        cx.simulate_mouse_down(
            point(px(may_x), px(100.)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        assert_eq!(picked.get(), None);

        // Active Apr (2016, step 27) must pick Month(2016, 4).
        let apr_x = f32::midpoint(spread.x(27.), spread.x(28.));
        cx.simulate_mouse_down(
            point(px(apr_x), px(100.)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        assert_eq!(picked.get(), HistoryWhen::month(2016, 4));
    }
}
