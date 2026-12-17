//! Small marks: a status's dot, ring or turning arc, alone or before its
//! words, and, wherever a song appears, its five stars and the three bars of
//! the song playing. Artwork has a ring outside its edge.

use std::time::{Duration, Instant};

use gpui::{
    Bounds, ContentMask, Context, Div, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, canvas, div, point,
    prelude::FluentBuilder, px, size,
};

use crate::InteractiveExt as _;
use crate::theme::{self, Status};

static REDUCE_MOTION: std::sync::OnceLock<fn() -> bool> = std::sync::OnceLock::new();

/// Install the host's live motion preference before drawing the first mark.
/// The first reader stays installed. Without a reader the working arc animates.
pub fn follow_motion(read: fn() -> bool) {
    let _ = REDUCE_MOTION.set(read);
}

/// Outline a portrait or cover without changing its layout. Attach it to
/// the artwork itself so the gap follows the picture as it moves.
pub fn artwork_ring(radius: f32, opacity: f32) -> Div {
    let width = 2.;
    let outset = 3. + width;
    div()
        .absolute()
        .top(px(-outset))
        .left(px(-outset))
        .right(px(-outset))
        .bottom(px(-outset))
        .rounded(px(radius + outset))
        .border(px(width))
        .border_color(gpui::Rgba {
            a: opacity,
            ..theme::focus_ring()
        })
}

/// A status's mark ("Status" in docs/internals/desktop.md). What is being
/// done is an open arc that turns, whether or not it is here; anything else
/// is a dot in its colour if it is here, or a ring if it is not, as a hub
/// that does not answer is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    pub status: Status,
    pub here: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Dot,
    Ring,
    Arc,
}

impl From<Status> for Mark {
    /// The mark of a thing that is here.
    fn from(status: Status) -> Self {
        Self::here(status)
    }
}

/// How long the working arc takes to turn once.
const TURN: Duration = Duration::from_millis(1000);

impl Mark {
    pub fn here(status: Status) -> Self {
        Self { status, here: true }
    }

    pub fn away(status: Status) -> Self {
        Self {
            status,
            here: false,
        }
    }

    fn shape(self) -> Shape {
        match (self.status, self.here) {
            (Status::Working, _) => Shape::Arc,
            (_, true) => Shape::Dot,
            (_, false) => Shape::Ring,
        }
    }

    /// The mark, `side` points square. The arc is turned by the renderer,
    /// so nothing is laid out again while it turns, and holds still where
    /// motion is reduced.
    pub fn draw(self, side: f32) -> gpui::AnyElement {
        self.draw_in(side, self.status.mark())
    }

    /// The same in `color`, on a ground its own would not show on.
    pub fn draw_in(self, side: f32, color: gpui::Rgba) -> gpui::AnyElement {
        let round = div().size(px(side)).flex_none().rounded_full();
        match self.shape() {
            Shape::Dot => round.bg(color).into_any_element(),
            Shape::Ring => round.border(px(1.5)).border_color(color).into_any_element(),
            Shape::Arc => gpui::svg()
                .path("icons/marks/working.svg")
                .size(px(side))
                .flex_none()
                .text_color(color)
                .when(!REDUCE_MOTION.get().is_some_and(|read| read()), |arc| {
                    arc.with_timed_transformation(
                        gpui::TimedTransformation::rotation(TURN, gpui::Transformation::default())
                            .with_max_fps(30.),
                    )
                })
                .into_any_element(),
        }
    }
}

/// How big a mark is before its words, in points.
pub const SAID: f32 = 8.;
/// The gap between them.
const SAID_GAP: f32 = 6.;

/// A status said on one line: its mark, then its words, cut short where they
/// do not fit. What waits on you or went wrong is said in its colour, and
/// anything else plainly, in the caller's.
pub fn said(mark: Mark, words: impl Into<SharedString>) -> Div {
    let colored = matches!(mark.status, Status::Need | Status::Fail);
    said_after(mark.draw(SAID), words).when(colored, |line| line.text_color(mark.status.text()))
}

/// The same on the ink, where the words keep the caller's colour.
pub fn said_on_ink(mark: Mark, words: impl Into<SharedString>) -> Div {
    said_after(mark.draw_in(SAID, mark.status.mark_on_ink()), words)
}

fn said_after(mark: gpui::AnyElement, words: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(SAID_GAP))
        .min_w_0()
        .child(mark)
        .child(div().min_w_0().truncate().child(words.into()))
}

/// Interaction emitted by [`stars`]: pointer clicks toggle a clicked star,
/// while keyboard/AccessKit slider adjustments resolve idempotently against
/// live rating state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StarAction {
    Click(u32),
    Adjust(crate::SliderChange),
}

/// Five stars: in the accent when set, and while the pointer is on them,
/// filled up to the one it is on. `hovered` is the star the pointer is on,
/// which the view holding them keeps since a star's colour depends on its
/// neighbour's hover. Pointer clicks emit [`StarAction::Click`]; keyboard and
/// AccessKit slider adjustments emit [`StarAction::Adjust`]. The pointer coming
/// onto a star and leaving it are told apart, since leaving one star for the
/// next may be heard after coming onto it.
#[allow(clippy::too_many_arguments)]
pub fn stars<V: 'static>(
    key: SharedString,
    shown: u32,
    hovered: Option<u32>,
    enabled: bool,
    size: f32,
    cx: &mut Context<V>,
    on_hover: impl Fn(&mut V, u32, bool, &mut Context<V>) + Clone + 'static,
    on_action: impl Fn(&mut V, StarAction, &mut Context<V>) + Clone + 'static,
) -> Stateful<Div> {
    let off = gpui::Rgba {
        a: 0.2,
        ..theme::ink()
    };
    let entity = cx.entity().downgrade();
    let adjust = on_action.clone();
    let mut row = div()
        .id(SharedString::from(format!("{key}-stars")))
        .rounded(px(4.))
        .flex()
        .flex_none()
        .items_center()
        .text_size(px(size))
        .line_height(px(size))
        .keyboard_slider(
            "Rating",
            crate::Slider {
                value: f64::from(shown),
                range: 0.0..=5.,
                step: 1.,
                big_step: 1.,
                enabled,
            },
            theme::focus_ring(),
            move |change, _, cx| {
                let _ = entity.update(cx, |view, cx| adjust(view, StarAction::Adjust(change), cx));
            },
        );
    for star in 1..=5u32 {
        let color = match hovered.filter(|_| enabled) {
            Some(at) if star <= at => theme::ink(),
            Some(_) => off,
            None if star <= shown => theme::acc(),
            None => off,
        };
        let mut cell = div()
            .id(SharedString::from(format!("{key}-star-{star}")))
            // The real stars have a point of letter-spacing after each:
            // GPUI's advance for the glyph is already that point wider.
            .text_color(color)
            .child("★");
        if enabled {
            let hover = on_hover.clone();
            let click = on_action.clone();
            cell = cell
                .cursor_pointer()
                .on_hover(cx.listener(move |view, over: &bool, _, cx| {
                    hover(view, star, *over, cx);
                    cx.notify();
                }))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(move |view, _, _, cx| {
                        // Not a double-click on the row it is in.
                        cx.stop_propagation();
                        click(view, StarAction::Click(star), cx);
                    }),
                );
        }
        row = row.child(cell);
    }
    row
}

/// Sampled just before GPUI constructs the application, as an approximation
/// of the private epoch it uses to advance timed sprite transformations.
#[derive(Debug)]
pub struct SceneClock(pub Instant);
impl gpui::Global for SceneClock {}

const EQ_PERIOD: Duration = Duration::from_millis(1800);
// The 16-unit artwork occupies a 13-point square in a row.
const EQ_SIDE: f32 = 13.;
const UNIT: f32 = EQ_SIDE / 16.;
// Each half of the Bézier wave runs for 100 SVG units. Two full cycles
// plus four units cover a moving bar at every starting phase.
const CYCLE_WIDTH: f32 = 200.;
const STRIP_WIDTH: f32 = 2. * CYCLE_WIDTH + 4.;
const WAVE: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="404" height="10">
    <path d="M0 6.5 c42 0 58 -6.5 100 -6.5 s58 6.5 100 6.5
              s58 -6.5 100 -6.5 s58 6.5 100 6.5 h4 V10 H0 Z"/>
</svg>"#;

/// Three staggered bars that follow playback and hold their height on pause.
#[derive(Debug)]
pub struct Equalizer {
    /// At rest, the held phase. In motion, the offset from GPUI's clock.
    phase: f32,
    moving: bool,
}

impl Equalizer {
    pub fn playback(played: Duration, since: Option<Instant>, cx: &gpui::App) -> Self {
        if cx.reduce_motion() {
            return Self {
                phase: 0.,
                moving: false,
            };
        }
        let start = since
            .zip(cx.try_global::<SceneClock>())
            .map_or(Duration::ZERO, |(start, clock)| {
                start.saturating_duration_since(clock.0)
            });
        let phase = (played.as_secs_f64() - start.as_secs_f64()) / EQ_PERIOD.as_secs_f64();
        Self {
            phase: phase.rem_euclid(1.) as f32,
            moving: since.is_some(),
        }
    }

    pub fn for_picker(opened: Option<Instant>, cx: &gpui::App) -> Self {
        Self::playback(Duration::ZERO, opened, cx)
    }

    pub fn draw(self, color: gpui::Rgba) -> Div {
        let cycle = px(CYCLE_WIDTH * UNIT);
        let pan = gpui::TimedTransformation::new(EQ_PERIOD)
            .to(gpui::Transformation::translate(point(-cycle, px(0.))))
            .with_max_fps(30.);
        let strip = size(px(STRIP_WIDTH * UNIT), px(10. * UNIT));
        let mut bars = div().relative().size(px(EQ_SIDE)).flex_none();
        // Each bar reveals a slice of the same ease-in-out curve,
        // 300 ms ahead of its neighbour.
        for (x, stagger) in [(3., 0.), (6.9, 1. / 6.), (10.8, 2. / 6.)] {
            let phase = (self.phase + stagger).fract();
            let wave = gpui::svg()
                .data(WAVE)
                .w(strip.width)
                .h(strip.height)
                .text_color(color)
                .when(self.moving, |wave| wave.with_timed_transformation(pan));
            let bar = canvas(
                move |bounds, window, cx| {
                    // Layout rounds the bar's width and position independently.
                    // A scroll offset can put it between pixels again. Round its
                    // absolute corners as a quad would before GPUI expands the clip.
                    let clip = ContentMask {
                        bounds: Bounds::from_corners(
                            window.pixel_snap_point(bounds.origin),
                            window.pixel_snap_point(bounds.bottom_right()),
                        ),
                    };
                    let origin = clip.bounds.origin - point(cycle * phase, px(0.));
                    let mut wave = wave.into_any_element();
                    window.with_content_mask(Some(clip), |window| {
                        wave.prepaint_as_root(origin, strip.into(), window, cx);
                    });
                    (clip, wave)
                },
                |_, (clip, mut wave), window, cx| {
                    window.with_content_mask(Some(clip), |window| wave.paint(window, cx));
                },
            );
            bars = bars.child(
                bar.absolute()
                    .left(px(x * UNIT))
                    .top(px(3. * UNIT))
                    .w(px(2.2 * UNIT))
                    .h(px(10. * UNIT)),
            );
        }
        bars
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_is_an_arc_and_anything_else_a_dot_here_or_a_ring_away() {
        assert_eq!(Mark::here(Status::Working).shape(), Shape::Arc);
        assert_eq!(Mark::away(Status::Working).shape(), Shape::Arc);
        for status in [Status::Quiet, Status::Ok, Status::Need, Status::Fail] {
            assert_eq!(Mark::here(status).shape(), Shape::Dot);
            assert_eq!(Mark::away(status).shape(), Shape::Ring);
        }
    }

    #[test]
    fn the_working_arc_s_picture_is_there() -> gpui::Result<()> {
        use gpui::AssetSource;
        assert!(
            crate::icons::Icons
                .load("icons/marks/working.svg")?
                .is_some()
        );
        Ok(())
    }

    #[gpui::test]
    fn bar_clips_keep_the_original_widths_and_gaps_at_both_scales(cx: &mut gpui::TestAppContext) {
        struct Marks;
        impl gpui::Render for Marks {
            fn render(&mut self, _: &mut gpui::Window, _: &mut Context<Self>) -> impl IntoElement {
                canvas(
                    |bounds, window, cx| {
                        let mut mark = Equalizer::for_picker(Some(Instant::now()), cx)
                            .draw(theme::ink())
                            .into_any_element();
                        // A subpixel scroll after layout: outward rounding would
                        // make each clip a device pixel wider.
                        let origin = bounds.origin + point(px(0.375), px(0.375));
                        mark.prepaint_as_root(
                            origin,
                            size(px(EQ_SIDE), px(EQ_SIDE)).into(),
                            window,
                            cx,
                        );
                        mark
                    },
                    |_, mut mark, window, cx| mark.paint(window, cx),
                )
                .size(px(EQ_SIDE))
            }
        }
        let (_, cx) = cx.add_window_view(|_, _| Marks);
        let mut edges = |scale| {
            cx.simulate_scale_factor_change(scale);
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                let mut edges: Vec<_> = window
                    .rendered_scene()
                    .monochrome_sprites
                    .iter()
                    .map(|sprite| {
                        assert_ne!(sprite.animation, gpui::SpriteAnimationId::NONE);
                        let b = sprite.content_mask.bounds;
                        (
                            b.left().0 as i32,
                            b.right().0 as i32,
                            b.top().0 as i32,
                            b.bottom().0 as i32,
                        )
                    })
                    .collect();
                edges.sort_unstable();
                edges
            })
        };
        // (left, right, top, bottom) in device pixels.
        assert_eq!(edges(1.), [(2, 4, 2, 10), (6, 8, 2, 10), (9, 11, 2, 10)]);
        assert_eq!(
            edges(2.),
            [(6, 10, 6, 22), (12, 16, 6, 22), (19, 23, 6, 22)]
        );
    }

    #[gpui::test]
    fn resuming_starts_at_the_held_phase_on_the_shared_clock(cx: &mut gpui::TestAppContext) {
        let origin = Instant::now();
        cx.update(|cx| {
            cx.set_global(SceneClock(origin));
            let played = Duration::from_millis(450);
            let held = Equalizer::playback(played, None, cx);
            assert!(!held.moving);
            assert_eq!(held.phase, 0.25);

            let paused_until = Duration::from_millis(3150);
            let resumed = Equalizer::playback(played, Some(origin + paused_until), cx);
            let scene_phase = (paused_until.as_secs_f64() / EQ_PERIOD.as_secs_f64()) as f32;
            assert!(resumed.moving);
            assert_eq!((scene_phase + resumed.phase).fract(), held.phase);
        });
    }

    #[gpui::test]
    fn a_status_is_said_on_one_line_cut_short_to_fit(cx: &mut gpui::TestAppContext) {
        struct Lines;
        impl gpui::Render for Lines {
            fn render(&mut self, _: &mut gpui::Window, _: &mut Context<Self>) -> impl IntoElement {
                let long = "Can’t reach the invented studio’s server ".repeat(10);
                let line = |name: &'static str, line: Div| line.debug_selector(move || name.into());
                div()
                    .w(px(200.))
                    .flex()
                    .flex_col()
                    .text_size(px(13.))
                    .line_height(px(18.))
                    .child(line(
                        "short",
                        said(Mark::away(Status::Need), "Offline").self_start(),
                    ))
                    .child(line("long", said(Status::Fail.into(), long.clone())))
                    .child(line("ink", said_on_ink(Status::Fail.into(), long)))
            }
        }
        let (_, cx) = cx.add_window_view(|_, _| Lines);
        assert!(cx.refresh().is_ok());
        let mut size = |name| cx.debug_bounds(name).map(|bounds| bounds.size);
        assert!(size("short").is_some_and(|size| {
            size.height == px(18.) && size.width > px(SAID + SAID_GAP) && size.width < px(200.)
        }));
        for long in ["long", "ink"] {
            assert_eq!(size(long), Some(gpui::size(px(200.), px(18.))), "{long}");
        }
    }

    #[test]
    fn only_what_waits_or_went_wrong_is_said_in_its_colour() {
        let color = |mark| gpui::Styled::style(&mut said(mark, "Said")).text.color;
        for status in [Status::Need, Status::Fail] {
            assert_eq!(color(Mark::here(status)), Some(status.text().into()));
        }
        for status in [Status::Quiet, Status::Ok, Status::Working] {
            assert_eq!(color(Mark::here(status)), None);
        }
        assert_eq!(Mark::from(Status::Fail), Mark::here(Status::Fail));
    }
}
