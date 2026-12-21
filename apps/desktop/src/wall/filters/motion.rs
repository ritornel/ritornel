//! One measurement per frame for the header, content origin and keyboard inset.
use crate::moves::{arrive_curve, progress, since};
use std::time::Instant;

#[derive(Default)]
pub(super) struct Slide {
    pub value: f32,
    target: f32,
    start: Option<(Instant, f32)>,
    #[cfg(test)]
    clock: Option<Instant>,
}

impl Slide {
    /// Keep intercepting input, but let local reads finish without flashing a veil.
    pub(super) fn dim(&mut self, pending: Option<Instant>, now: Instant, reduced: bool) -> bool {
        #[cfg(test)]
        let now = self.clock.unwrap_or(now);
        let waiting = pending.is_some_and(|start| since(start, now) >= 80.);
        let target = if waiting { 0.38 } else { 0. };
        self.advance(target, now, reduced) || (pending.is_some() && !waiting)
    }

    pub(super) fn advance(&mut self, target: f32, now: Instant, reduced: bool) -> bool {
        #[cfg(test)]
        let now = self.clock.unwrap_or(now);
        if self.target != target {
            self.start = Some((now, self.value));
            self.target = target;
        }
        if let Some((at, from)) = self.start
            && !reduced
        {
            let ms = if target > from { 230. } else { 175. };
            let t = progress(since(at, now), ms);
            if t == 0. {
                return true;
            }
            if t < 1. {
                self.value = from + (target - from) * arrive_curve(t);
                return true;
            }
        }
        self.start = None;
        self.value = target;
        false
    }

    #[cfg(test)]
    pub(super) fn pin_clock(&mut self, at: Instant) {
        self.clock = Some(at);
    }

    #[cfg(test)]
    pub(super) fn advance_clock(&mut self, by: std::time::Duration) {
        let Some(at) = &mut self.clock else {
            unreachable!("Slide::advance_clock requires pin_clock first");
        };
        *at += by;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn only_slow_replies_dim_the_old_results() {
        let mut veil = Slide::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert!(veil.dim(Some(start), at(30), false));
        assert!(!veil.dim(None, at(60), false));
        assert_eq!(veil.value, 0.);
        veil.dim(Some(start), at(80), false);
        veil.dim(Some(start), at(120), false);
        let dimmed = veil.value;
        assert!(dimmed > 0. && dimmed < 0.38);
        veil.dim(None, at(120), false);
        assert_eq!(veil.value, dimmed);
        veil.dim(None, at(320), false);
        assert_eq!(veil.value, 0.);
    }

    #[test]
    fn reduced_motion_still_waits_before_dimming() {
        let mut veil = Slide::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert!(veil.dim(Some(start), at(79), true));
        assert_eq!(veil.value, 0.);
        assert!(!veil.dim(Some(start), at(80), true));
        assert_eq!(veil.value, 0.38);
        assert!(!veil.dim(None, at(81), true));
        assert_eq!(veil.value, 0.);
    }

    #[test]
    fn reversing_uses_the_current_position() {
        let t = Instant::now();
        let mut s = Slide::default();
        assert!(s.advance(208., t, false));
        let mid = t + Duration::from_millis(64);
        assert!(s.advance(208., mid, false));
        let y = s.value;
        assert!(y > 0. && y < 208.);
        assert!(s.advance(0., mid, false));
        assert_eq!(s.value, y);
        assert!(!s.advance(0., mid + Duration::from_millis(180), false));
        assert_eq!(s.value, 0.);
        assert!(!s.advance(208., t, true));
        assert_eq!(s.value, 208.);
    }

    #[test]
    fn pinned_clock_ignores_wall_clock_advances() {
        let t = Instant::now();
        let later = t + Duration::from_secs(60);
        let mut s = Slide::default();
        s.pin_clock(t);
        assert!(s.advance(204., later, false));
        assert_eq!(s.value, 0.);
        s.advance_clock(Duration::from_millis(40));
        assert!(s.advance(204., later, false));
        let mid = s.value;
        assert!(mid > 0. && mid < 204., "{mid}");
        assert!(s.advance(204., later + Duration::from_secs(60), false));
        assert_eq!(s.value, mid);
        s.advance_clock(Duration::from_millis(240));
        assert!(!s.advance(204., later, false));
        assert_eq!(s.value, 204.);
    }
}
