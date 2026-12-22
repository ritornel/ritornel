//! Page transitions ("Frame and navigation" in docs/internals/desktop.md):
//! one page leaves before the next arrives with a short hop; a cover that
//! was clicked travels to its place on the page it opens, in a fifth of a
//! second and without changing shape; between an artist and an album the
//! heading stays in place as the text changes; arriving at an artist,
//! the banner makes a small entrance of its own; back among the walls, the
//! artist you were with settles into place. With the system's Reduce motion
//! on, nothing moves: pages change.
//!
//! The page that arrives waits, unseen, until it is ready (what it shows
//! read, and its picture), for a quarter of a second at most; only then does
//! it arrive and a travelling cover land on it, aimed at where its target
//! will rest.

use std::time::{Duration, Instant};

use gpui::{Bounds, Pixels};

use crate::shell::bezier;
use crate::theme::motion;

/// The outgoing page has the first 70 ms to itself.
const LEAVE_MS: f32 = 70.;
pub(crate) const ARRIVE_MS: f32 = motion::SLOW_MS;
pub(crate) const FLY_MS: f32 = motion::MEDIUM_MS;
pub(crate) const BANNER_MS: f32 = motion::MEDIUM_MS;
pub(crate) const COLOUR_MS: f32 = 500.;
pub(crate) const PICTURE_MS: f32 = 900.;
pub(crate) const PICTURE_DELAY_MS: f32 = 60.;
pub(crate) const EBB_MS: f32 = 520.;
pub(crate) const TINT_MS: f32 = 900.;
/// A cover with nowhere to land fades where it stands.
pub(crate) const DROP_MS: f32 = motion::FAST_MS;
/// How long a page may take to be ready before it is shown as it is.
pub(crate) const READY_WITHIN: Duration = Duration::from_millis(250);
/// The hop a page arrives with.
pub(crate) const HOP: f32 = 8.;

#[cfg(test)]
thread_local! {
    static PINNED_NOW: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// The time a frame is drawn at.
pub(crate) fn now() -> Instant {
    #[cfg(test)]
    if let Some(at) = PINNED_NOW.with(std::cell::Cell::get) {
        return at;
    }
    Instant::now()
}

#[cfg(test)]
pub(crate) struct PinGuard {
    prev: Option<Instant>,
    _local: std::marker::PhantomData<*const ()>,
}

#[cfg(test)]
impl PinGuard {
    pub(crate) fn at(at: Instant) -> Self {
        let prev = PINNED_NOW.with(|pinned| pinned.replace(Some(at)));
        Self {
            prev,
            _local: std::marker::PhantomData,
        }
    }

    pub(crate) fn set(&self, at: Instant) {
        PINNED_NOW.with(|pinned| pinned.set(Some(at)));
    }
}

#[cfg(test)]
impl Drop for PinGuard {
    fn drop(&mut self) {
        PINNED_NOW.with(|pinned| pinned.set(self.prev));
    }
}

/// How far `ms` milliseconds into a motion of `duration`, from 0 to 1.
pub(crate) fn progress(ms: f32, duration: f32) -> f32 {
    (ms / duration).clamp(0., 1.)
}

/// Milliseconds since `at`.
pub(crate) fn since(at: Instant, now: Instant) -> f32 {
    now.saturating_duration_since(at).as_secs_f32() * 1000.
}

/// CSS's named curves.
pub(crate) fn ease_out(t: f32) -> f32 {
    bezier(0., 0., 0.58, 1., t)
}

pub(crate) fn ease_in(t: f32) -> f32 {
    bezier(0.42, 0., 1., 1., t)
}

/// CSS's `ease`.
pub(crate) fn ease(t: f32) -> f32 {
    bezier(0.25, 0.1, 0.25, 1., t)
}

/// Arrival and picture easing curve.
pub(crate) fn arrive_curve(t: f32) -> f32 {
    bezier(0.2, 0.7, 0.2, 1., t)
}

/// Cover flight easing curve.
pub(crate) fn fly_curve(t: f32) -> f32 {
    bezier(0.3, 0., 0.2, 1., t)
}

/// How a page with a banner shows itself while it moves: the parts the
/// stage moves apart. The page applies it as it draws.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Look {
    /// The banner's opacity: it fades in alone when it holds still.
    pub banner: f32,
    /// The body's opacity, and its hop down from where it rests.
    pub body: f32,
    pub hop: f32,
    /// The banner's picture: its opacity and its scale, for an artist's entrance.
    pub picture: f32,
    pub scale: f32,
}

impl Default for Look {
    fn default() -> Self {
        Self {
            banner: 1.,
            body: 1.,
            hop: 0.,
            picture: 1.,
            scale: 1.,
        }
    }
}

/// How the page that arrives comes in.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Arrival {
    pub started: Instant,
    /// When it was ready and began to arrive.
    pub ready: Option<Instant>,
    /// Keep the heading in place between an artist and an album.
    pub hold: bool,
    /// The banner makes an entrance of its own: an artist's page, arrived
    /// at from anywhere but held.
    pub entrance: bool,
    /// With Reduce motion, the page simply shows.
    pub still: bool,
}

impl Arrival {
    pub(crate) fn new(hold: bool, entrance: bool, still: bool) -> Self {
        Self {
            started: now(),
            ready: None,
            hold,
            entrance,
            still,
        }
    }

    /// Already settled in place, with no transition animation.
    pub(crate) fn settled() -> Self {
        let mut arrival = Self::new(false, false, true);
        arrival.ready = Some(arrival.started);
        arrival
    }

    /// Wait for both the page and the previous text to clear the way.
    fn begins(&self) -> Option<Instant> {
        let ready = self.ready?;
        Some(if self.still {
            ready
        } else {
            ready.max(self.started + Duration::from_millis(LEAVE_MS as u64))
        })
    }

    /// The light palette needs a dark ground between the two header pictures,
    /// even when the next page is still loading. The dark palette has its wash.
    pub(crate) fn holds_ground(&self, now: Instant, dark: bool) -> bool {
        self.hold
            && !dark
            && !self.still
            && self
                .begins()
                .is_none_or(|start| since(start, now) < BANNER_MS)
    }

    /// An interrupted arrival leaves from its current opacity.
    pub(crate) fn outgoing(&self, now: Instant, from: f32) -> Option<f32> {
        let ms = since(self.started, now);
        (!self.still && from > 0. && ms < LEAVE_MS).then(|| from * (1. - ease_in(ms / LEAVE_MS)))
    }

    /// The page as it shows now: the whole of it (its opacity and hop),
    /// and the look of its parts.
    pub(crate) fn at(&self, now: Instant) -> (f32, f32, Look) {
        let Some(start) = self.begins().filter(|start| now >= *start) else {
            return (0., 0., Look::default());
        };
        if self.still {
            return (1., 0., Look::default());
        }
        let ms = since(start, now);
        let hopped = arrive_curve(progress(ms, ARRIVE_MS));
        let mut look = Look::default();
        let whole = if self.hold {
            look.banner = ease_out(progress(ms, BANNER_MS));
            look.body = hopped;
            look.hop = HOP * (1. - hopped);
            (1., 0.)
        } else {
            (hopped, HOP * (1. - hopped))
        };
        if self.entrance {
            look.picture = ease_out(progress(ms, COLOUR_MS));
            let eased = arrive_curve(progress(ms - PICTURE_DELAY_MS, PICTURE_MS));
            look.scale = 1.05 - 0.05 * eased;
        }
        (whole.0, whole.1, look)
    }

    /// Whether it is still moving.
    pub(crate) fn moving(&self, now: Instant) -> bool {
        match self.begins() {
            None => true,
            Some(_) if self.still => false,
            Some(start) => {
                let ms = since(start, now);
                let longest = if self.entrance {
                    PICTURE_DELAY_MS + PICTURE_MS
                } else {
                    ARRIVE_MS
                };
                ms < longest
            }
        }
    }

    /// When nothing that carries a cover moves any more: the hop is done.
    pub(crate) fn settled_at(&self) -> Option<Instant> {
        Some(self.begins()? + Duration::from_millis(ARRIVE_MS as u64))
    }
}

/// Where a cover flies, worked out when the page is ready.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Phase {
    /// Waiting where it was clicked for the page to be ready.
    Waiting,
    /// Flying from `from` to `to`, since `start`.
    Flying { start: Instant, to: Bounds<Pixels> },
    /// Holding where it lands until the page has stopped moving.
    Holding { to: Bounds<Pixels> },
    /// Fading where it stands: there is nowhere to land.
    Dropping { start: Instant },
}

/// Where a flying cover is and how it shows at `now`, from `from` to `to`:
/// its bounds, and its opacity.
pub(crate) fn flight_at(
    phase: Phase,
    from: Bounds<Pixels>,
    now: Instant,
) -> (Bounds<Pixels>, f32, bool) {
    match phase {
        Phase::Waiting => (from, 1., false),
        Phase::Flying { start, to } => {
            let t = progress(since(start, now), FLY_MS);
            let p = fly_curve(t);
            let lerp = |a: Pixels, b: Pixels| a + (b - a) * p;
            let bounds = Bounds::new(
                gpui::point(
                    lerp(from.origin.x, to.origin.x),
                    lerp(from.origin.y, to.origin.y),
                ),
                gpui::size(
                    lerp(from.size.width, to.size.width),
                    lerp(from.size.height, to.size.height),
                ),
            );
            (bounds, 1., t >= 1.)
        }
        Phase::Holding { to } => (to, 1., false),
        Phase::Dropping { start } => {
            let t = progress(since(start, now), DROP_MS);
            (from, 1. - ease_out(t), t >= 1.)
        }
    }
}

/// How much of each end's picture shows `along` a flight (0 to 1): the one
/// it flies to comes in over the first half, and the one it leaves goes
/// over the second, so the picture never thins (`Flight`).
pub(crate) fn crossed(along: f32) -> (f32, f32) {
    let along = along.clamp(0., 1.);
    let leaving = if along < 0.5 { 1. } else { 2. * (1. - along) };
    (leaving, (2. * along).min(1.))
}

/// Whether a target can be seen in the page's area: a cover lands only
/// where it can be seen.
pub(crate) fn seen(target: Bounds<Pixels>, top: f32, bottom: f32) -> bool {
    let y = f32::from(target.origin.y);
    let height = f32::from(target.size.height);
    y + height > top && y < bottom && height > 0.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_crossing_never_thins() {
        assert_eq!(crossed(0.), (1., 0.));
        assert_eq!(crossed(0.5), (1., 1.));
        assert_eq!(crossed(1.), (0., 1.));
        for step in 0..=20 {
            let (leaving, coming) = crossed(step as f32 / 20.);
            assert!(leaving.max(coming) >= 1. - 1e-6, "{step}");
        }
    }

    #[test]
    fn a_page_waits_unseen_then_hops_into_place() {
        let mut arrival = Arrival::new(false, false, false);
        let start = arrival.started;
        assert_eq!(arrival.at(start).0, 0.);
        arrival.ready = Some(start);
        assert_eq!(arrival.at(start + Duration::from_millis(60)).0, 0.);
        let (opacity, hop, _) = arrival.at(start + Duration::from_millis(70));
        assert!(
            opacity.abs() < 1e-3 && (hop - HOP).abs() < 1e-3,
            "{opacity} {hop}"
        );
        let (opacity, hop, _) = arrival.at(start + Duration::from_millis(400));
        assert!(
            (opacity - 1.).abs() < 1e-3 && hop.abs() < 1e-2,
            "{opacity} {hop}"
        );
    }

    #[test]
    fn held_the_banner_fades_in_alone_and_the_body_hops() {
        let mut arrival = Arrival::new(true, false, false);
        let start = arrival.started;
        arrival.ready = Some(start);
        let (opacity, hop, look) = arrival.at(start + Duration::from_millis(100));
        assert_eq!((opacity, hop), (1., 0.));
        assert!(look.banner > 0. && look.banner < 1.);
        assert!(look.hop > 0.);
    }

    #[test]
    fn an_artists_picture_comes_up_and_eases_into_place() {
        let mut arrival = Arrival::new(false, true, false);
        let start = arrival.started;
        arrival.ready = Some(start);
        let (_, _, look) = arrival.at(start + Duration::from_millis(120));
        assert!(look.picture < 0.5 && (look.scale - 1.05).abs() < 1e-3);
        let (_, _, look) = arrival.at(start + Duration::from_millis(1100));
        assert!((look.picture - 1.).abs() < 1e-3 && (look.scale - 1.).abs() < 1e-3);
    }

    #[test]
    fn with_reduce_motion_a_page_simply_shows() {
        let mut arrival = Arrival::new(true, true, true);
        arrival.ready = Some(arrival.started);
        assert_eq!(arrival.at(arrival.started).0, 1.);
        assert!(!arrival.moving(arrival.started));
        assert!(arrival.outgoing(arrival.started, 1.).is_none());
    }

    #[test]
    fn the_light_header_keeps_its_ground_until_the_new_picture_is_opaque() {
        for delay in [0, 35, 150, 250] {
            let mut arrival = Arrival::new(true, false, false);
            let start = arrival.started;
            let at = |ms| start + Duration::from_millis(ms);
            for ms in 0..=500 {
                if ms == delay {
                    arrival.ready = Some(at(ms));
                }
                let (whole, _, look) = arrival.at(at(ms));
                assert!(arrival.holds_ground(at(ms), false) || whole * look.banner >= 0.999);
                assert!(!arrival.holds_ground(at(ms), true));
            }
            assert!(!arrival.holds_ground(at(500), false));
            assert_eq!(arrival.settled_at(), Some(at(delay.max(70) + 300)));
        }
    }

    #[test]
    fn going_back_does_not_flash_an_unseen_or_partly_visible_page() {
        let mut page = Arrival::new(false, false, false);
        let mut back = Arrival::new(false, false, false);
        back.started = page.started + Duration::from_millis(120);
        let leaving = |page: &Arrival| back.outgoing(back.started, page.at(back.started).0);
        assert_eq!(leaving(&page), None);
        page.ready = Some(page.started);
        let partial = page.at(back.started).0;
        assert!(partial > 0. && partial < 1.);
        assert_eq!(leaving(&page), Some(partial));
    }

    #[test]
    fn the_old_title_is_gone_before_the_new_one_appears() {
        for hold in [false, true] {
            for delay in [0, 25, 70, 250] {
                let mut arrival = Arrival::new(hold, false, false);
                let start = arrival.started;
                let at = |ms| start + Duration::from_millis(ms);
                assert_eq!(arrival.at(start).0, 0.);
                assert_eq!(arrival.outgoing(start, 1.), Some(1.));
                arrival.ready = Some(at(delay));
                for ms in delay..=650 {
                    let (whole, _, look) = arrival.at(at(ms));
                    if arrival.outgoing(at(ms), 1.).is_some() {
                        assert_eq!(whole * look.banner, 0., "hold {hold} at {ms} ms");
                    }
                }
                let (whole, _, look) = arrival.at(at(650));
                assert!((whole * look.banner - 1.).abs() < 1e-6);
                assert!(arrival.outgoing(at(650), 1.).is_none());
            }
        }
    }

    #[test]
    fn pin_guard_overrides_frame_clock_and_restores_on_drop_and_unwind() {
        let pinned = || PINNED_NOW.with(std::cell::Cell::get);
        let base = Instant::now();
        let later = base + Duration::from_millis(120);
        let inner_at = later + Duration::from_millis(40);
        {
            let outer = PinGuard::at(base);
            assert_eq!(now(), base);
            let arrival = Arrival::new(false, false, false);
            assert_eq!(arrival.started, base);

            outer.set(later);
            assert_eq!(now(), later);

            {
                let _inner = PinGuard::at(inner_at);
                assert_eq!(now(), inner_at);
            }
            assert_eq!(now(), later, "inner drop must restore outer pin");

            let unwound = std::panic::catch_unwind(|| {
                let _inner = PinGuard::at(inner_at);
                assert_eq!(now(), inner_at);
                std::panic::resume_unwind(Box::new("simulated panic under guard"));
            });
            assert!(unwound.is_err());
            assert_eq!(
                now(),
                later,
                "panic inside inner guard must restore outer pin"
            );
        }
        assert_eq!(pinned(), None, "outer drop must restore live clock");

        let unwound = std::panic::catch_unwind(|| {
            let _guard = PinGuard::at(base);
            assert_eq!(now(), base);
            std::panic::resume_unwind(Box::new("simulated panic under top-level guard"));
        });
        assert!(unwound.is_err());
        assert_eq!(
            pinned(),
            None,
            "panic inside top-level guard must restore live clock"
        );
    }
}
