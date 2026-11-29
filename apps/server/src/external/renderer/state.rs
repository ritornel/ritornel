//! Fold one coherent device sample into engine events. Frames count from the start of a span.

use super::*;
use std::sync::atomic::Ordering;

pub(super) struct Track {
    // Its lease lives exactly as long as the current or next slot.
    pub(super) lease: Lease,
    pub(super) file: Arc<StreamFile>,
    pub(super) uri: String,
    pub(super) span: u64,
    pub(super) start: u64,
    pub(super) position: u64,
    pub(super) meta: TrackMeta,
    pub(super) began: bool,
}
impl Track {
    pub(super) fn end(&self, at: u64, end: End) -> Event {
        Event::Ended {
            span: self.span,
            frames: self.position.saturating_sub(self.start),
            at,
            end,
        }
    }
}

/// While a local change is in flight, the firmware can still report the old value.
#[derive(Default)]
pub(super) struct Setting<T> {
    value: Option<T>,
    expected: Option<T>,
}
impl<T: Copy + Eq> Setting<T> {
    pub(super) fn command(&mut self, value: T) {
        self.expected = Some(value);
        self.value = Some(value);
    }
    fn observe(&mut self, value: Option<T>) -> bool {
        let Some(value) = value else {
            return false;
        };
        if let Some(expected) = self.expected {
            if value == expected {
                self.expected = None;
            }
            return false;
        }
        self.value.replace(value) != Some(value)
    }
}

pub(super) struct State {
    pub(super) timing: Timing,
    endpoint: SocketAddr,
    origin: Instant,
    pub(super) current: Option<Track>,
    pub(super) next: Option<Track>,
    pub(super) previous: Option<(u64, Arc<StreamFile>, TrackMeta)>,
    pub(super) lost: Option<RenderError>,
    pub(super) events: Vec<Event>,
    pub(super) epoch: u64,
    pub(super) serial: u64,
    pub(super) loading: Option<Instant>,
    pub(super) expect_playing: Option<bool>,
    pub(super) playing: bool,
    pub(super) seek_sent: bool,
    pub(super) settling: Option<Instant>,
    pub(super) carry: Option<u64>,
    pub(super) volume: Setting<u8>,
    pub(super) muted: Setting<bool>,
}
impl State {
    pub(super) fn new(endpoint: SocketAddr, timing: Timing) -> Self {
        Self {
            endpoint,
            timing,
            origin: Instant::now(),
            current: None,
            next: None,
            previous: None,
            lost: None,
            events: Vec::new(),
            epoch: 0,
            serial: 0,
            loading: None,
            expect_playing: None,
            playing: false,
            seek_sent: false,
            settling: None,
            carry: None,
            volume: Setting::default(),
            muted: Setting::default(),
        }
    }
    pub(super) fn now(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
    pub(super) fn progress(&self) -> Progress {
        let mut p = Progress::default();
        if let Some(t) = &self.current {
            p.span = t.span;
            p.frames = t.position.saturating_sub(t.start);
        }
        if self.lost.is_some() {
            p.lost = Some("external renderer unavailable");
        }
        p
    }
    pub(super) fn reset(&mut self) {
        if let Some(t) = self.current.take() {
            self.events.push(t.end(self.now(), End::Replaced));
        }
        self.next = None;
        self.previous = None;
        self.lost = None;
        self.loading = None;
        self.playing = false;
        self.expect_playing = None;
        self.seek_sent = false;
        self.settling = None;
        self.carry = None;
        self.epoch = self.epoch.wrapping_add(1);
    }
    pub(super) fn fail(&mut self, error: RenderError) {
        self.reset();
        self.lost = Some(error);
    }
    pub(super) fn startup_failed(&mut self, now: Instant) -> bool {
        if !self
            .loading
            .is_some_and(|at| now.saturating_duration_since(at) >= self.timing.startup)
        {
            return false;
        }
        let no_pulls = self
            .current
            .as_ref()
            .is_some_and(|t| t.file.audio_hits.load(Ordering::Relaxed) == 0);
        let error = if no_pulls {
            unreachable(format!(
                "the renderer did not fetch audio from http://{}; check the hub listener, firewall and LAN route",
                self.endpoint
            ))
        } else {
            RenderError::output(
                OutputProblemReason::Lost,
                None,
                "the renderer fetched audio but did not start playback",
            )
        };
        self.fail(error);
        true
    }

    /// Returns a deferred initial seek once Play has taken effect.
    pub(super) fn observe(&mut self, info: &upnp::Info, now: Instant) -> Option<u64> {
        let at = self.now();
        let current = self.current.as_ref()?;
        let playing = info.state == "PLAYING";
        let paused = info.state == "PAUSED_PLAYBACK";
        // SetURI loads paused. Some devices report the previous medium and its EOF
        // while connecting. No terminal or remote event belongs to the new track yet.
        if !current.began
            && !self.seek_sent
            && !(playing && info.uri == current.uri && self.loading.is_some())
        {
            self.startup_failed(now);
            return None;
        }
        let source = info.external_source();
        let joining = self.next.as_ref().is_some_and(|t| t.uri == info.uri);
        if source.is_some() || (!joining && current.uri != info.uri) {
            self.taken_over(
                source.or_else(|| upnp::source_label(&info.track_source).map(str::to_owned)),
            );
            return None;
        }
        if joining {
            let next = self.next.take()?;
            let mut old = self.current.replace(next)?;
            let prior = old.position;
            old.position = old.meta.duration_ms.unwrap_or(old.position);
            let new = self.current.as_mut()?;
            self.events
                .push(old.end(at, End::Joined { next: new.span }));
            self.previous = Some((old.span, old.file, old.meta));
            new.began = true;
            self.events.push(Event::Began { span: new.span, at });
            self.carry = Some(prior);
            self.settling = None;
            self.seek_sent = false;
        }

        let current = self.current.as_mut()?;
        let starting = !current.began;
        if starting && playing {
            current.began = true;
            self.events.push(Event::Began {
                span: current.span,
                at,
            });
            self.loading = None;
            if current.start > 0 && !self.seek_sent {
                self.seek_sent = true;
                self.settling = Some(now + self.timing.seek_settle);
                self.expect_playing = None;
                self.playing = true;
                return Some(current.start);
            }
        }
        if playing || paused {
            if let Some(wanted) = self.expect_playing {
                if wanted == playing {
                    self.expect_playing = None;
                    self.playing = playing;
                }
            } else if self.playing != playing {
                self.playing = playing;
                if !starting {
                    self.events.push(if playing {
                        Event::RemoteResumed
                    } else {
                        Event::RemotePaused
                    });
                }
            }
        }
        let volume = self.volume.observe(info.volume);
        let mute = self.muted.observe(info.muted);
        if (volume || mute)
            && let (Some(v), Some(muted)) = (self.volume.value, self.muted.value)
        {
            self.events.push(Event::RemoteVolume {
                volume: f32::from(v) / 100.,
                muted,
            });
        }

        if self.settling.is_some_and(|until| now < until) {
            return None;
        }
        self.settling = None;
        let duration = info
            .duration_ms
            .filter(|d| *d > 0)
            .or(current.meta.duration_ms);
        if matches!(info.state.as_str(), "STOPPED" | "NO_MEDIA_PRESENT") {
            let at_end = duration.is_some_and(|d| {
                [info.position_ms, Some(current.position)]
                    .into_iter()
                    .flatten()
                    .any(|p| d.abs_diff(p) <= 2000)
            });
            if info.state == "STOPPED" && self.playing && self.next.is_none() && at_end {
                current.position = duration.unwrap_or(current.position);
                self.events.push(current.end(at, End::Drained));
                self.current = None;
            } else {
                self.taken_over(None);
            }
            return None;
        }
        if let Some(p) = info.position_ms
            && current.began
        {
            if self.carry.is_some_and(|last| p >= last && p > 2000) {
                self.carry = Some(p);
                return None;
            }
            self.carry = None;
            current.position = current.position.max(p);
        }
        None
    }
    fn taken_over(&mut self, source: Option<String>) {
        self.fail(RenderError::output(
            OutputProblemReason::TakenOver,
            source,
            "playback changed at the renderer",
        ));
    }
}
