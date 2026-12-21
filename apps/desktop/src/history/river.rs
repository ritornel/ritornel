//! Interactive GPUI [`River`] element for History ("History tab and Lean back"
//! in docs/internals/desktop.md).
//!
//! Renders the all-music listening stream aligned to the page margins in shades
//! of the app's accent (oldest darkest). Clicking a year with plays opens that
//! year in place with its twelve months widened and other years dimmed.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ContentMask, Corners, CursorStyle, DispatchPhase,
    Element, ElementId, FontWeight, GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId,
    IntoElement, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, Path,
    Pixels, Point, Rgba, Style, Styled, Window, div, fill, point, px, relative, size,
};

use super::flow::{
    CalendarStream, Poured, RiverPalette, SHORT_MONTHS, Seam, Shape, Spread, lerp, mix_rgba, ramp,
    short_count,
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

type OnPick = Rc<dyn Fn(&i32, &mut Window, &mut App)>;
type OnHover = Rc<dyn Fn(&Option<RiverHover>, &mut Window, &mut App)>;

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

    pub(crate) fn on_pick(mut self, f: impl Fn(&i32, &mut Window, &mut App) + 'static) -> Self {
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

    fn axis_labels(&self, spread: &Spread, window: &Window) -> Vec<Placed> {
        let cols = self.calendar.flow.columns();
        if cols == 0 {
            return Vec::new();
        }
        let dim = theme::dim();
        let faint = theme::faint();
        let ink = theme::ink();
        let focused = self.focused_open_year();
        let per = self.calendar.flow.per();
        let mut out = Vec::new();

        for at in 0..cols {
            let (from, to) = spread.column(at as f32);
            let cw = to - from;
            let Some(year) = self.calendar.year_at(at) else {
                continue;
            };

            if let Some((open_idx, strength)) = focused
                && open_idx == at
            {
                let yr_label = tracked(
                    year.to_string(),
                    LABEL_SIZE,
                    LABEL_LINE,
                    FontWeight::SEMIBOLD,
                    ink,
                    -0.01,
                );
                out.push(Placed::new(
                    from + 10.,
                    5.,
                    div()
                        .font_family(DISPLAY_FONT)
                        .opacity(strength)
                        .child(yr_label),
                ));
                for (m, &short_name) in SHORT_MONTHS.iter().take(per).enumerate() {
                    let step = (at * per + m) as f32;
                    let (mx0, mx1) = (spread.x(step), spread.x(step + 1.));
                    let text = if cw >= 300. {
                        short_name
                    } else {
                        short_name.get(..1).unwrap_or(short_name)
                    };
                    let plays = self.calendar.month_plays(year, m);
                    let m_label = tracked(
                        text,
                        LABEL_SIZE,
                        LABEL_LINE,
                        FontWeight::NORMAL,
                        if plays > 0 { dim } else { faint },
                        0.,
                    );
                    let nx = (mx0 + mx1 - m_label.width(window)) / 2.;
                    out.push(Placed::new(
                        nx,
                        RIVER_HEIGHT + 5.,
                        div()
                            .font_family(DISPLAY_FONT)
                            .opacity(strength)
                            .child(m_label),
                    ));
                    if plays > 0 && cw >= 390. {
                        let count = tracked(
                            thousands(plays),
                            COUNT_SIZE,
                            COUNT_LINE,
                            FontWeight::NORMAL,
                            faint,
                            0.,
                        );
                        let cx_pos = (mx0 + mx1 - count.width(window)) / 2.;
                        out.push(Placed::new(
                            cx_pos,
                            RIVER_HEIGHT + 21.,
                            div()
                                .font_family(DISPLAY_FONT)
                                .opacity(strength)
                                .child(count),
                        ));
                    }
                }
                continue;
            }

            if cw < 16. && at % 2 == 1 {
                continue;
            }
            let plays = self.calendar.year_plays(year);
            let hovered = self.hover.is_some_and(|h| h.year_idx == at) && plays > 0;
            let text = if cw >= 38. {
                year.to_string()
            } else {
                format!("{:02}", year.rem_euclid(100))
            };
            let label = tracked(
                text,
                LABEL_SIZE,
                LABEL_LINE,
                if hovered {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                },
                if hovered {
                    ink
                } else if plays > 0 {
                    dim
                } else {
                    faint
                },
                -0.01,
            );
            let lx = (from + to - label.width(window)) / 2.;
            out.push(Placed::new(
                lx,
                RIVER_HEIGHT + 5.,
                div().font_family(DISPLAY_FONT).child(label),
            ));
            if plays > 0 && cw >= 30. {
                let count_text = if cw >= 48. {
                    thousands(plays)
                } else {
                    short_count(plays)
                };
                let count = tracked(
                    count_text,
                    COUNT_SIZE,
                    COUNT_LINE,
                    FontWeight::NORMAL,
                    faint,
                    0.,
                );
                let cx_pos = (from + to - count.width(window)) / 2.;
                out.push(Placed::new(
                    cx_pos,
                    RIVER_HEIGHT + 21.,
                    div().font_family(DISPLAY_FONT).child(count),
                ));
            }
        }
        out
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
        let Some(hover) = self.hover else {
            return false;
        };
        let Some(year) = self.calendar.year_at(hover.year_idx) else {
            return false;
        };
        self.calendar.year_plays(year) > 0 && self.selected_year != Some(year)
    }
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
        let shape = self.shape(width);
        let poured = self.calendar.flow.pour(&shape).at(bounds.origin);
        let spread = self.calendar.flow.spread(&shape);
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let (painted, frost_colors) = self.paths(&poured);
        if crate::frost::wanted() {
            let stream_bounds =
                Bounds::new(bounds.origin, size(bounds.size.width, px(RIVER_HEIGHT)));
            let clip = window.content_mask().bounds.intersect(&stream_bounds);
            crate::frost::note(
                stream_bounds,
                clip,
                crate::frost::Fill::River(Rc::new(poured), Rc::new(frost_colors)),
                1.,
            );
        }
        let mut words = self.axis_labels(&spread, window);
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
            // Subtle hover highlight on clickable years or hovered months inside an open year.
            if let Some(hover) = self.hover {
                let highlight = if let Some(month) = hover.month {
                    let step = (hover.year_idx * self.calendar.flow.per() + month) as f32;
                    let (mx0, mx1) = (laid.spread.x(step), laid.spread.x(step + 1.));
                    Some((mx0, mx1 - mx0, RIVER_HEIGHT + 40.))
                } else if self
                    .calendar
                    .year_at(hover.year_idx)
                    .is_some_and(|y| self.calendar.year_plays(y) > 0)
                {
                    let (a, b) = laid.spread.column(hover.year_idx as f32);
                    Some((a, b - a, Self::room()))
                } else {
                    None
                };
                if let Some((hx, hw, hh)) = highlight {
                    let rect =
                        Bounds::new(origin + point(px(hx), px(0.)), size(px(hw.max(1.)), px(hh)));
                    window.paint_quad(fill(rect, theme::fill()).corner_radii(Corners::all(px(6.))));
                }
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
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble
                    && event.button == MouseButton::Left
                    && hitbox.is_hovered(window)
                {
                    let x = f32::from(event.position.x - hitbox.bounds.left());
                    let col = spread.column_at(x);
                    if let Some(year) = calendar.year_at(col)
                        && calendar.year_plays(year) > 0
                        && selected != Some(year)
                    {
                        on_pick(&year, window, cx);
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
