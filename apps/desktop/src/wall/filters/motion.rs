//! One measurement per frame for the header, content origin and keyboard inset.
use crate::moves::{arrive_curve, progress, since};
use std::time::Instant;

#[derive(Default)]
pub(super) struct Slide {
    pub value: f32,
    target: f32,
    start: Option<(Instant, f32)>,
}

impl Slide {
    pub(super) fn advance(&mut self, target: f32, now: Instant, reduced: bool) -> bool {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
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
}
