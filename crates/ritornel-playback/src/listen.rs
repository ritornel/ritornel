//! The listen recorder: each listen, folded from what the output says it
//! did, with no I/O. A span that opens a listen opens it when its first
//! frame is heard, dated then; each span's end adds its frames and the
//! range of the track they covered; and the listen closes, dated when its
//! last frame was, unless a seek's span carries it on. Played time is
//! counted in frames handed to the output. See "Recording a listen" in
//! docs/internals/playback.md.

use std::collections::HashMap;

use ritornel_domain::history::EndReason;

use crate::Id;
use crate::renderer::{End, Event, Played, Progress};
use crate::store::{Ended, Heard, Saved, Started};

/// More ranges than this and neighbours are joined, and the record says it
/// is approximate, which keeps a listen inside one control message.
pub(crate) const MAX_RANGES: usize = 4096;

/// The ranges of a track that were heard, in milliseconds, merged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Ranges {
    ranges: Vec<(i64, i64)>,
    approximate: bool,
}

impl Ranges {
    /// Adds the range from `from` to `to`, merging it with any it touches.
    pub(crate) fn add(&mut self, from: i64, to: i64) {
        if to <= from {
            return;
        }
        let (mut from, mut to) = (from, to);
        self.ranges.retain(|&(start, end)| {
            let touches = start <= to && from <= end;
            if touches {
                from = from.min(start);
                to = to.max(end);
            }
            !touches
        });
        let at = self.ranges.partition_point(|&(start, _)| start < from);
        self.ranges.insert(at, (from, to));
        while self.ranges.len() > MAX_RANGES {
            self.join_closest();
        }
    }

    /// Joins the two neighbours with the smallest gap between them.
    fn join_closest(&mut self) {
        let closest = self
            .ranges
            .windows(2)
            .enumerate()
            .min_by_key(|(_, pair)| match pair {
                [(_, end), (start, _)] => start - end,
                _ => i64::MAX,
            })
            .map(|(at, _)| at);
        if let Some(at) = closest
            && let (Some(&(start, _)), Some(&(_, end))) =
                (self.ranges.get(at), self.ranges.get(at + 1))
        {
            self.ranges.splice(at..at + 2, [(start, end)]);
            self.approximate = true;
        }
    }

    /// The ranges with one more, not yet closed, from `from` to `to`.
    pub(crate) fn with(&self, from: i64, to: i64) -> Self {
        let mut all = self.clone();
        all.add(from, to);
        all
    }

    /// The ranges as the record carries them.
    pub(crate) fn pairs(&self) -> Vec<[i64; 2]> {
        self.ranges.iter().map(|&(from, to)| [from, to]).collect()
    }

    /// Whether neighbours were joined to keep the count down.
    pub(crate) fn approximate(&self) -> bool {
        self.approximate
    }

    /// The ranges as `heard_ranges_json` holds them: `[[from, to], ...]`.
    /// Whether they are approximate is a column of its own beside them.
    pub(crate) fn json(&self) -> String {
        serde_json::to_string(&self.pairs()).unwrap_or_else(|_| "[]".to_owned())
    }
}

/// What the player says of a span as it hands it down, before the output
/// can say anything of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Span {
    /// The listen it opens as its first frame is heard: all of it but when,
    /// decided with the span.
    pub(crate) listen: Started,
    /// The listen it carries on, where that is still open as the span
    /// begins: a seek's. Named while the span it replaces is not yet heard,
    /// it is that span's own listen, which stands for whichever listen that
    /// span turns out to open or carry on: see [`Recorder::listen_of`].
    pub(crate) continues: Option<Id>,
    /// Where in the track it starts.
    pub(crate) from_ms: i64,
    /// Why its listen ends if the span is replaced: noted by the command
    /// that replaces it.
    pub(crate) end: Option<EndReason>,
}

/// How far past its length a track plays before that is taken to be wrong, and
/// not the rounding of its last frames.
const OUTLASTS_MS: i64 = 500;

/// Where a track of `length` is after `played` from `from`. The library can have
/// an MP3 that does not say how long it is as shorter than it is.
pub(crate) fn place(from: i64, played: Played, length: i64) -> i64 {
    let at = from.saturating_add(played.to_ms());
    let rounded = from <= length && at <= length.saturating_add(OUTLASTS_MS);
    if rounded { at.min(length) } else { at }
}

/// A listen: open from its first frame heard until its track ends or the
/// player leaves it, and then closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listen {
    pub(crate) started: Started,
    /// Audio counted for closed spans at the current unit (frames or ms).
    counted: Played,
    /// Time its spans played at an earlier rate/unit before a reopen.
    before_ms: i64,
    /// The ranges closed so far.
    ranges: Ranges,
    /// Where the range being heard now began, and where it has reached.
    range_from: i64,
    position_ms: i64,
    max_position_ms: i64,
    seek_count: i64,
    pause_count: i64,
    /// The span playing it now.
    live: Option<u64>,
    /// Raw count already folded at a remote seek within the live span.
    folded_count: u64,
    pub(crate) ended: Option<Ended>,
}

impl Listen {
    /// A listen whose first frame has just been heard.
    pub(crate) fn new(started: Started) -> Self {
        let from = started.start_position_ms;
        Self {
            started,
            counted: Played::default(),
            before_ms: 0,
            ranges: Ranges::default(),
            range_from: from,
            position_ms: from,
            max_position_ms: from,
            seek_count: 0,
            pause_count: 0,
            live: None,
            folded_count: 0,
            ended: None,
        }
    }

    /// Where the track is after `played` more of the range being heard.
    fn reached(&self, played: Played) -> i64 {
        place(self.range_from, played, self.started.track_duration_ms)
    }

    /// The range being heard ends, `played` into it.
    pub(crate) fn heard(&mut self, played: Played) {
        let (folded_before, next) = self.counted.combine(played);
        self.before_ms = self.before_ms.saturating_add(folded_before);
        self.counted = next;
        self.position_ms = self.reached(played);
        self.max_position_ms = self.max_position_ms.max(self.position_ms);
        self.ranges.add(self.range_from, self.position_ms);
        self.range_from = self.position_ms;
    }

    /// The listener moved to `to_ms`.
    pub(crate) fn seek(&mut self, to_ms: i64) {
        (self.range_from, self.position_ms) = (to_ms, to_ms);
        self.seek_count += 1;
    }

    /// The played time, with `live` audio of the span playing it.
    pub(crate) fn played_ms(&self, live: Played) -> i64 {
        let (folded, combined) = self.counted.combine(live);
        self.before_ms
            .saturating_add(folded)
            .saturating_add(combined.to_ms())
    }

    /// Where the track is, with `live` audio of the span playing it.
    pub(crate) fn position_ms(&self, live: Played) -> i64 {
        if self.live.is_some() {
            self.reached(live)
        } else {
            self.position_ms
        }
    }

    /// What a save writes, with `live` audio of the span playing it.
    pub(crate) fn snapshot(&self, live: Played) -> Heard {
        let position = self.position_ms(live);
        let ranges = self.ranges.with(self.range_from, position);
        Heard {
            played_ms: self.played_ms(live),
            ranges_json: ranges.json(),
            ranges_approximate: ranges.approximate(),
            max_position_ms: self.max_position_ms.max(position),
            seek_count: self.seek_count,
            pause_count: self.pause_count,
        }
    }
}

/// Every listen, folded from what the output says it did, with no I/O:
/// the spans handed down that have not ended, the listen open, and those
/// closed and not yet saved.
#[derive(Debug, Default)]
pub(crate) struct Recorder {
    spans: HashMap<u64, Span>,
    open: Option<Listen>,
    closed: Vec<Listen>,
    /// Whether the open listen changed in a way its frames do not show
    /// since it was saved: it opened, or was sought or paused.
    changed: bool,
    /// What the open listen had played when it was last saved, and whether
    /// it has not been since it opened: its saves run every so often from
    /// its first frame.
    saved_ms: i64,
    fresh: bool,
    /// The listen closed last, and why.
    last: Option<(Id, EndReason)>,
    /// The open listen, paused, whose output was closed: the end of the span
    /// playing it leaves it open, for a span that carries it on once the
    /// output is opened again. Named as a span's continues is.
    held: Option<Id>,
    /// A delayed release closes the listen at the pause that handed it off.
    pub(super) handoff_end: Option<(Id, (i64, i64))>,
    /// A shutdown before release keeps the handoff pause monotonic instant alongside the close.
    pub(super) handoff_pause: Option<(Id, i64)>,
}

impl Recorder {
    /// Says what span `span` is, before any of it can be heard.
    pub(crate) fn register(&mut self, span: u64, spec: Span) {
        self.spans.insert(span, spec);
    }

    /// Notes why the listen of each span handed down ends, if the command
    /// about to replace them does.
    pub(crate) fn note(&mut self, reason: EndReason) {
        for spec in self.spans.values_mut() {
            spec.end = Some(reason);
        }
    }

    /// Notes why `span`'s listen ends if it is replaced, leaving any other
    /// span's noted reason untouched.
    pub(crate) fn note_span(&mut self, span: u64, reason: EndReason) {
        if let Some(spec) = self.spans.get_mut(&span) {
            spec.end = Some(reason);
        }
    }

    /// Notes why `span`'s listen ends if it is replaced and no reason has
    /// been noted for it yet.
    pub(crate) fn note_span_if_unnoted(&mut self, span: u64, reason: EndReason) {
        if let Some(spec) = self.spans.get_mut(&span) {
            spec.end.get_or_insert(reason);
        }
    }

    /// The player leaves the library `library`: every listen not saved yet,
    /// and any a span handed down may still open, is marked as that
    /// library's as it is saved.
    pub(crate) fn leaves(&mut self, library: Id) {
        let spans = self.spans.values_mut().map(|span| &mut span.listen);
        let listens = self.closed.iter_mut().chain(&mut self.open);
        for started in spans.chain(listens.map(|listen| &mut listen.started)) {
            started.library.get_or_insert(library);
        }
        // Saved again, if it is open, so that the mark is.
        self.changed |= self.open.is_some();
    }

    /// Clears `continues` on any queued, open, or unsaved listen naming
    /// `listen_id`.
    pub(crate) fn forget_continuation(&mut self, listen_id: Id) {
        let spans = self.spans.values_mut().map(|span| &mut span.listen);
        let listens = self.closed.iter_mut().chain(&mut self.open);
        for started in spans.chain(listens.map(|listen| &mut listen.started)) {
            if started.continues == Some(listen_id) {
                started.continues = None;
            }
        }
    }

    /// The listen open, if one is.
    pub(crate) fn open(&self) -> Option<&Listen> {
        self.open.as_ref()
    }

    /// Whether any closed listen or uncommitted state change waits to be saved.
    pub(crate) fn has_pending_save(&self) -> bool {
        !self.closed.is_empty() || self.changed
    }

    /// The listen closed last, and why.
    pub(crate) fn last_closed(&self) -> Option<(Id, EndReason)> {
        self.last
    }

    /// The audio of `progress` that the open listen has not been told of.
    pub(crate) fn live(&self, progress: Progress) -> Played {
        self.open
            .as_ref()
            .filter(|listen| listen.live == Some(progress.span))
            .map_or_else(Played::default, |listen| {
                progress.played.saturating_sub(listen.folded_count)
            })
    }

    /// The listen span `span` is heard in: the one open, while `span` plays
    /// it, or else, while the output has not yet been heard to begin `span`,
    /// `span`'s own, which stands for whichever listen `span` opens or
    /// carries on once it has. A seek's span is handed down while the output
    /// may already have begun the span it replaces, unheard by the recorder.
    pub(crate) fn listen_of(&self, span: u64) -> Option<Id> {
        match &self.open {
            Some(open) if open.live == Some(span) => Some(open.started.listen_id),
            _ => self.spans.get(&span).map(|spec| spec.listen.listen_id),
        }
    }

    /// The output is closed under the listen of span `span`, paused: it
    /// stays open as the span ends.
    pub(crate) fn hold(&mut self, span: u64) {
        self.held = self.listen_of(span);
    }

    /// Whether `span`'s listen is currently held across an output close.
    pub(crate) fn is_holding(&self, span: u64) -> bool {
        self.held.is_some() && self.listen_of(span) == self.held
    }

    /// A span whose own listen is `own` is heard in `listen`: what named
    /// `own`, standing for it, names `listen`.
    fn heard_in(&mut self, own: Id, listen: Id) {
        if own == listen {
            return;
        }
        for spec in self.spans.values_mut() {
            if spec.continues == Some(own) {
                spec.continues = Some(listen);
            }
        }
        if self.held == Some(own) {
            self.held = Some(listen);
        }
    }

    /// What the held listen records, while one is held.
    pub(crate) fn held(&self) -> Option<&Started> {
        let open = self.open.as_ref()?;
        (Some(open.started.listen_id) == self.held).then_some(&open.started)
    }

    /// The listener moved the held listen to `to_ms` while its output was
    /// closed.
    pub(crate) fn seek_held(&mut self, to_ms: i64) {
        if let Some(open) = self
            .open
            .as_mut()
            .filter(|open| Some(open.started.listen_id) == self.held)
        {
            open.seek(to_ms);
            self.changed = true;
        }
    }

    /// The player left the held listen, for `reason`, at `time`, as the
    /// wall and monotonic clocks read it.
    pub(crate) fn close_held(&mut self, reason: EndReason, time: (i64, i64)) {
        if let Some(held) = self.held.take()
            && self.open.as_ref().map(|open| open.started.listen_id) == Some(held)
        {
            self.close(reason, time);
        }
    }

    /// The listener paused.
    pub(crate) fn paused(&mut self) {
        if let Some(listen) = &mut self.open {
            listen.pause_count += 1;
            self.changed = true;
        }
    }

    /// Takes in one thing the output did. `time` gives an output time as
    /// the wall and monotonic clocks read it.
    pub(crate) fn fold(&mut self, event: &Event, time: &dyn Fn(u64) -> (i64, i64)) {
        match *event {
            Event::Began { span, at } => self.began(span, time(at)),
            Event::Ended {
                span,
                played,
                at,
                ref end,
            } => self.ended(span, played, end, time(at)),
            Event::RemoteSeek {
                span,
                played,
                position_ms,
            } => {
                if let Some(open) = self.open.as_mut().filter(|l| l.live == Some(span)) {
                    open.heard(played.saturating_sub(open.folded_count));
                    open.folded_count = played.count();
                    open.seek(i64::try_from(position_ms).unwrap_or(i64::MAX));
                    self.changed = true;
                }
            }
            // Not of a span. The player says when it paused.
            Event::RemotePaused | Event::RemoteResumed | Event::RemoteVolume { .. } => {}
        }
    }

    fn began(&mut self, span: u64, (wall, mono): (i64, i64)) {
        let Some(spec) = self.spans.get(&span).cloned() else {
            return;
        };
        if let Some(open) = &mut self.open {
            let id = open.started.listen_id;
            if open.live.is_none() && spec.continues == Some(id) {
                open.live = Some(span);
                open.folded_count = 0;
                self.held = self.held.filter(|held| *held != id);
                self.heard_in(spec.listen.listen_id, id);
                return;
            }
            // A span begins only once the one before has ended; were one
            // still open, it ends here.
            self.close(EndReason::Stopped, (wall, mono));
        }
        let started = Started {
            started_at_ms: wall,
            started_mono_ms: mono,
            start_position_ms: spec.from_ms,
            ..spec.listen.clone()
        };
        let mut listen = Listen::new(started);
        listen.live = Some(span);
        self.open = Some(listen);
        (self.changed, self.fresh, self.saved_ms) = (true, true, 0);
    }

    fn ended(&mut self, span: u64, played: Played, end: &End, at: (i64, i64)) {
        let Some(spec) = self.spans.remove(&span) else {
            return;
        };
        // A span never heard leaves nothing held that it stood for.
        let own = spec.listen.listen_id;
        let Some(open) = &mut self.open else {
            self.held = self.held.filter(|held| *held != own);
            return;
        };
        let id = open.started.listen_id;
        if open.live == Some(span) {
            open.heard(played.saturating_sub(open.folded_count));
            open.folded_count = 0;
            open.live = None;
        } else if open.live.is_some() || spec.continues != Some(id) {
            // Not its listen's: a span that was never heard.
            self.held = self.held.filter(|held| *held != own);
            return;
        }
        self.heard_in(own, id);
        // Replaced by a seek, it carries on in the span that continues it.
        let carried = matches!(end, End::Replaced)
            .then(|| {
                self.spans
                    .iter()
                    .filter(|(_, spec)| spec.continues == Some(id))
                    .max_by_key(|(span, _)| **span)
                    .map(|(_, spec)| spec.from_ms)
            })
            .flatten();
        if let (Some(to), Some(open)) = (carried, &mut self.open) {
            open.seek(to);
            self.changed = true;
            return;
        }
        // Its output was closed while it was paused: it carries on once
        // the output is opened again.
        if matches!(end, End::Replaced) && self.held == Some(id) {
            return;
        }
        let reason = match end {
            End::Joined { .. } | End::Drained => EndReason::Finished,
            End::Skipped { .. } => EndReason::Next,
            End::Failed(_) => EndReason::Error,
            End::Replaced => spec.end.unwrap_or(EndReason::Stopped),
        };
        self.close(reason, at);
    }

    fn close(&mut self, reason: EndReason, (wall, mono): (i64, i64)) {
        if let Some(mut listen) = self.open.take() {
            // A hold of a span not yet heard stands for a listen still to come.
            self.held = self.held.filter(|held| *held != listen.started.listen_id);
            let (wall, mono) = self
                .handoff_end
                .take()
                .filter(|(id, _)| *id == listen.started.listen_id)
                .map_or((wall, mono), |(_, time)| time);
            let handoff_mono_ms = self
                .handoff_pause
                .take()
                .filter(|(id, _)| *id == listen.started.listen_id)
                .map(|(_, mono)| mono);
            listen.ended = Some(Ended {
                end_position_ms: listen.position_ms,
                end_reason: reason,
                ended_at_ms: wall,
                ended_mono_ms: Some(mono),
                handoff_mono_ms,
            });
            self.last = Some((listen.started.listen_id, reason));
            self.closed.push(listen);
        }
    }

    /// Whether a save is due: a listen opened or closed, the open one was
    /// sought or paused, or it has played `every_ms` since it was saved.
    pub(crate) fn due(&self, live: Played, every_ms: i64) -> bool {
        !self.closed.is_empty()
            || self.changed
            || self
                .open
                .as_ref()
                .is_some_and(|listen| listen.played_ms(live) - self.saved_ms >= every_ms)
    }

    /// What a save writes: each listen closed since the last, oldest first,
    /// then the open one, with `live` audio of the span playing it.
    pub(crate) fn unsaved(&self, live: Played) -> Vec<Saved> {
        let closed = self.closed.iter().map(|listen| Saved {
            started: listen.started.clone(),
            heard: listen.snapshot(Played::default()),
            position_ms: listen.position_ms,
            ended: listen.ended.clone(),
        });
        let open = self.open.iter().map(|listen| Saved {
            started: listen.started.clone(),
            heard: listen.snapshot(live),
            position_ms: listen.position_ms(live),
            ended: None,
        });
        closed.chain(open).collect()
    }

    /// The save of [`unsaved`](Self::unsaved) committed. Whether it closed
    /// any listen.
    pub(crate) fn saved(&mut self, live: Played) -> bool {
        if let Some(open) = self.open.as_ref().filter(|_| !self.fresh) {
            self.saved_ms = open.played_ms(live);
        }
        (self.changed, self.fresh) = (false, false);
        !std::mem::take(&mut self.closed).is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Draws;

    #[test]
    fn ranges_merge_where_they_touch_and_keep_their_order() {
        let mut ranges = Ranges::default();
        ranges.add(30_000, 60_000);
        ranges.add(0, 10_000);
        ranges.add(180_000, 192_000);
        ranges.add(10_000, 20_000);
        ranges.add(50_000, 70_000);
        ranges.add(5, 5);
        assert_eq!(
            ranges.pairs(),
            [[0, 20_000], [30_000, 70_000], [180_000, 192_000]]
        );
        assert!(!ranges.approximate());
        assert_eq!(
            serde_json::from_str::<Vec<[i64; 2]>>(&ranges.json()).unwrap(),
            ranges.pairs()
        );
    }

    #[test]
    fn past_the_limit_the_closest_neighbours_are_joined_and_it_says_so() {
        let mut ranges = Ranges::default();
        for at in 0..=i64::try_from(MAX_RANGES).unwrap() {
            // A gap of 10 between each, but 1 between the first two.
            let from = if at == 1 { 11 } else { at * 20 };
            ranges.add(from, from + 10);
        }
        assert_eq!(ranges.pairs().len(), MAX_RANGES);
        assert!(ranges.approximate());
        assert_eq!(ranges.pairs()[0], [0, 21]);
    }

    fn started(listen: u8) -> Started {
        let id = Id::from_bytes([listen; 16]);
        Started {
            listen_id: id,
            entry: None,
            listener: id,
            actor_session: None,
            played_on_server: id,
            player: id,
            copy_kind: ritornel_domain::history::CopyKind::Master,
            hardware_kind: None,
            via: None,
            output_name: None,
            platform: None,
            appearance: id,
            asset: id,
            source_item: id,
            source_revision: 1,
            started_at_ms: 0,
            zone_name: None,
            started_mono_ms: 0,
            boot: id,
            start_reason: ritornel_domain::history::StartReason::UserPick,
            continues: None,
            start_position_ms: 0,
            track_duration_ms: 1_000_000,
            context_kind: ritornel_domain::history::ContextKind::Manual,
            context_uuid: None,
            shuffle: false,
            library: None,
        }
    }

    #[test]
    fn a_track_outlasts_its_length_by_more_than_rounding() {
        let at = |from, ms| place(from, Played::Millis(ms), 240_000);
        assert_eq!(at(239_000, 1_500), 240_000);
        assert_eq!(at(239_000, 1_501), 240_501);
        // From just past the end, where it came back, it goes on.
        assert_eq!(at(240_300, 100), 240_400);
    }

    #[test]
    fn advancing_into_a_prepared_span_records_the_reason_and_frames_heard() {
        for (end, frames, reason) in [
            (End::Skipped { next: 2 }, 5000, EndReason::Next),
            (End::Joined { next: 2 }, 60000, EndReason::Finished),
        ] {
            let mut recorder = Recorder::default();
            let mut listen = started(1);
            listen.track_duration_ms = 60000;
            recorder.register(
                1,
                Span {
                    listen,
                    continues: None,
                    from_ms: 0,
                    end: None,
                },
            );
            recorder.fold(&Event::Began { span: 1, at: 0 }, &|_| (0, 0));
            recorder.fold(
                &Event::Ended {
                    span: 1,
                    played: Played::Millis(frames),
                    at: frames,
                    end,
                },
                &|at| (at as i64, at as i64),
            );
            let [closed] = recorder.closed.as_slice() else {
                panic!("expected a completed listen")
            };
            assert_eq!(closed.ended.as_ref().unwrap().end_reason, reason);
            assert_eq!(closed.played_ms(Played::default()), frames as i64);
        }
    }

    #[test]
    fn whatever_the_output_says_every_listen_closes_once_and_its_time_is_its_frames() {
        let mut sought = 0;
        for seed in 1..=500 {
            let mut draws = Draws::seeded(seed);
            let mut recorder = Recorder::default();
            let time = |at: u64| (i64::try_from(at).unwrap(), i64::try_from(at).unwrap());
            let say = |recorder: &mut Recorder, event: Event| recorder.fold(&event, &time);
            let (mut next, mut clock, mut heard) = (1_u64, 0_u64, 0_u64);
            // The span in hand: its number, frames, and whether it began.
            let mut in_hand: Option<(u64, u64, bool)> = None;
            let mut listens = 0_u8;
            let mut closed = Vec::new();
            // A seek in place of span `of` carries on its listen, whether or
            // not the output has yet been heard to begin it, and anything
            // else may name the open one: either may instead open its own.
            let register = |recorder: &mut Recorder,
                            span: u64,
                            of: Option<u64>,
                            listens: &mut u8,
                            draws: &mut Draws| {
                let continues = of
                    .map_or_else(
                        || recorder.open().map(|open| open.started.listen_id),
                        |of| recorder.listen_of(of),
                    )
                    .filter(|_| draws.below(3) == 0);
                *listens += 1;
                recorder.register(
                    span,
                    Span {
                        listen: started(*listens),
                        continues,
                        from_ms: i64::try_from(draws.below(100_000)).unwrap(),
                        end: None,
                    },
                );
            };
            for _ in 0..60 {
                clock += draws.below(5_000);
                match draws.below(6) {
                    0 => {
                        // Something is put in place of the span in hand,
                        // registered before the output says so, as a seek's
                        // span is: one that carries the listen on keeps it.
                        recorder.note(EndReason::Next);
                        let of = in_hand.map(|(span, ..)| span);
                        register(&mut recorder, next, of, &mut listens, &mut draws);
                        if let Some((span, frames, _)) = in_hand.take() {
                            say(
                                &mut recorder,
                                Event::Ended {
                                    span,
                                    played: Played::frames(frames, 1000),
                                    at: clock,
                                    end: End::Replaced,
                                },
                            );
                        }
                        in_hand = Some((next, 0, false));
                        next += 1;
                    }
                    1 | 2 => {
                        // Some of it is heard.
                        if let Some((span, frames, began)) = &mut in_hand {
                            let more = draws.below(3_000);
                            if more > 0 && !*began {
                                *began = true;
                                say(
                                    &mut recorder,
                                    Event::Began {
                                        span: *span,
                                        at: clock,
                                    },
                                );
                            }
                            *frames += more;
                            heard += more;
                        }
                    }
                    3 => {
                        // It ends into one queued after it.
                        if let Some((span, frames, _)) = in_hand.take() {
                            register(&mut recorder, next, None, &mut listens, &mut draws);
                            let end = End::Joined { next };
                            say(
                                &mut recorder,
                                Event::Ended {
                                    span,
                                    played: Played::frames(frames, 1000),
                                    at: clock,
                                    end,
                                },
                            );
                            in_hand = Some((next, 0, false));
                            next += 1;
                        }
                    }
                    4 => {
                        // Its audio runs out, or fails.
                        if let Some((span, frames, _)) = in_hand.take() {
                            let end = if draws.below(2) == 0 {
                                End::Drained
                            } else {
                                End::Failed("x".into())
                            };
                            say(
                                &mut recorder,
                                Event::Ended {
                                    span,
                                    played: Played::frames(frames, 1000),
                                    at: clock,
                                    end,
                                },
                            );
                        }
                    }
                    _ => {
                        // One queued and let go before it was reached.
                        register(&mut recorder, next, None, &mut listens, &mut draws);
                        say(
                            &mut recorder,
                            Event::Ended {
                                span: next,
                                played: Played::frames(0, 1000),
                                at: clock,
                                end: End::Replaced,
                            },
                        );
                        next += 1;
                    }
                }
                // A save now and then: what it writes closed is gone after.
                if draws.below(4) == 0 {
                    closed.extend(
                        recorder
                            .unsaved(Played::default())
                            .into_iter()
                            .filter(|saved| saved.ended.is_some()),
                    );
                    recorder.saved(Played::default());
                }
            }
            if let Some((span, frames, _)) = in_hand.take() {
                recorder.note(EndReason::Stopped);
                say(
                    &mut recorder,
                    Event::Ended {
                        span,
                        played: Played::frames(frames, 1000),
                        at: clock + 1,
                        end: End::Replaced,
                    },
                );
            }
            closed.extend(recorder.unsaved(Played::default()));
            assert!(
                recorder.open().is_none(),
                "seed {seed}: a listen was left open"
            );
            assert!(recorder.spans.is_empty(), "seed {seed}: a span never ended");
            let mut ids: Vec<Id> = closed.iter().map(|saved| saved.started.listen_id).collect();
            ids.sort();
            ids.dedup();
            assert_eq!(
                ids.len(),
                closed.len(),
                "seed {seed}: a listen closed twice"
            );
            // At a rate of 1000 a frame is a millisecond.
            let kept: i64 = closed.iter().map(|saved| saved.heard.played_ms).sum();
            assert_eq!(
                kept,
                i64::try_from(heard).unwrap(),
                "seed {seed}: frames heard and kept differ"
            );
            for saved in &closed {
                let ended = saved.ended.as_ref().unwrap();
                assert!(
                    saved.started.started_at_ms <= ended.ended_at_ms,
                    "seed {seed}"
                );
                assert!(
                    saved.heard.played_ms > 0,
                    "seed {seed}: a listen of nothing"
                );
                sought += usize::from(saved.heard.seek_count > 0);
            }
        }
        // Listens were carried on across seeks, not only opened and closed.
        assert!(sought > 100, "{sought} listens carried across a seek");
    }

    /// Spans 1 to `spans`, each after the first a seek handed down before
    /// the output was heard to say anything, as each is named then.
    fn sought_unheard(spans: u64) -> Recorder {
        let mut recorder = Recorder::default();
        for span in 1..=spans {
            let continues = recorder.listen_of(span - 1);
            let listen = started(u8::try_from(span).unwrap());
            let from_ms = i64::try_from(span).unwrap() * 10_000;
            let end = None;
            let spec = Span {
                listen,
                continues,
                from_ms,
                end,
            };
            recorder.register(span, spec);
        }
        recorder
    }

    fn time(at: u64) -> (i64, i64) {
        (i64::try_from(at).unwrap(), i64::try_from(at).unwrap())
    }

    /// Span `span` ends, a second in if it was heard, for `end`.
    fn heard(recorder: &mut Recorder, span: u64, began: bool, end: End) {
        let at = span * 10_000;
        if began {
            recorder.fold(&Event::Began { span, at }, &time);
        }
        let played = Played::Millis(if began { 1_000 } else { 0 });
        let at = at + 1_000;
        recorder.fold(
            &Event::Ended {
                span,
                played,
                at,
                end,
            },
            &time,
        );
    }

    #[test]
    fn seeks_handed_down_before_any_span_is_heard_carry_one_listen_on() {
        for heard_mask in 0_u8..8 {
            let mut recorder = sought_unheard(3);
            let began = |span: u64| heard_mask & (1 << (span - 1)) != 0;
            for span in 1..=3 {
                let end = if span == 3 {
                    End::Drained
                } else {
                    End::Replaced
                };
                heard(&mut recorder, span, began(span), end);
            }
            let saved = recorder.unsaved(Played::default());
            let Some(first) = (1..=3).find(|&span| began(span)) else {
                assert!(saved.is_empty(), "nothing heard, nothing kept");
                continue;
            };
            let [saved] = saved.try_into().unwrap();
            let first_id = started(u8::try_from(first).unwrap()).listen_id;
            let ended = saved.ended.unwrap();
            assert_eq!(
                (
                    saved.started.listen_id,
                    saved.heard.played_ms,
                    saved.heard.seek_count,
                    ended.end_reason,
                ),
                (
                    first_id,
                    1_000 * i64::from(heard_mask.count_ones()),
                    3 - i64::try_from(first).unwrap(),
                    EndReason::Finished,
                ),
                "spans heard: {heard_mask:03b}"
            );
        }
    }

    #[test]
    fn seek_handed_down_as_its_track_ran_out_opens_a_listen_of_its_own() {
        let mut recorder = sought_unheard(3);
        // Span 1 ran out before the seek took; span 3 then sought within 2.
        heard(&mut recorder, 1, true, End::Drained);
        heard(&mut recorder, 2, true, End::Replaced);
        heard(&mut recorder, 3, true, End::Drained);
        let [first, second] = recorder.unsaved(Played::default()).try_into().unwrap();
        let ids = (first.started.listen_id, second.started.listen_id);
        assert_eq!(ids, (started(1).listen_id, started(2).listen_id));
        let heard = |saved: &Saved| (saved.heard.played_ms, saved.heard.seek_count);
        assert_eq!((heard(&first), heard(&second)), ((1_000, 0), (2_000, 1)));
    }

    #[test]
    fn listen_held_before_its_span_is_heard_stays_open_as_the_span_ends() {
        let mut recorder = sought_unheard(1);
        recorder.hold(1);
        heard(&mut recorder, 1, true, End::Replaced);
        let held = recorder.held().map(|held| held.listen_id);
        assert_eq!(held, Some(started(1).listen_id));
    }

    #[test]
    fn hold_of_a_seek_outlasts_the_track_it_replaced_running_out() {
        let mut recorder = sought_unheard(2);
        recorder.hold(2);
        // Span 1 ran out before the seek took: span 2 opens its own listen.
        heard(&mut recorder, 1, true, End::Drained);
        heard(&mut recorder, 2, true, End::Replaced);
        let held = recorder.held().map(|held| held.listen_id);
        assert_eq!(held, Some(started(2).listen_id));
        assert_eq!(recorder.unsaved(Played::default()).len(), 2);
    }

    #[test]
    fn hold_of_a_span_never_heard_is_let_go_as_it_ends() {
        // Nothing open, then a listen open that the span is not part of.
        for opened in [false, true] {
            let mut recorder = sought_unheard(1);
            if opened {
                recorder.fold(&Event::Began { span: 1, at: 0 }, &time);
            }
            let spec = Span {
                listen: started(2),
                continues: None,
                from_ms: 0,
                end: None,
            };
            recorder.register(2, spec);
            recorder.hold(2);
            heard(&mut recorder, 2, false, End::Replaced);
            assert_eq!(recorder.held, None, "a listen open: {opened}");
        }
    }

    #[test]
    fn hold_carries_over_a_seek_handed_down_before_it() {
        let mut recorder = sought_unheard(2);
        recorder.fold(&Event::Began { span: 1, at: 0 }, &time);
        recorder.paused();
        recorder.hold(1);
        // Span 1 is carried on into span 2, which the closed output never
        // begins: the listen stays held for the output opened again.
        heard(&mut recorder, 1, false, End::Replaced);
        heard(&mut recorder, 2, false, End::Replaced);
        let held = recorder.held().map(|held| held.listen_id);
        assert_eq!(held, Some(started(1).listen_id));
    }

    #[test]
    fn a_listen_held_across_a_closed_output_carries_on_at_the_rate_it_is_opened_again_at() {
        let mut recorder = Recorder::default();
        let time = |at: u64| (i64::try_from(at).unwrap(), i64::try_from(at).unwrap());
        let span = |from_ms, continues| Span {
            listen: started(1),
            continues,
            from_ms,
            end: None,
        };
        // A second heard at 48 kHz, then paused, and the output closed.
        recorder.register(1, span(0, None));
        recorder.fold(&Event::Began { span: 1, at: 0 }, &time);
        recorder.paused();
        recorder.hold(1);
        let replaced = |span, frames, rate, at| Event::Ended {
            span,
            played: Played::frames(frames, rate),
            at,
            end: End::Replaced,
        };
        recorder.fold(&replaced(1, 48_000, 48_000, 1_000), &time);
        let id = recorder.open().unwrap().started.listen_id;
        // Opened again at 44.1 kHz from where it was: half a second more.
        recorder.register(2, span(1_000, Some(id)));
        recorder.fold(
            &Event::Began {
                span: 2,
                at: 60_000,
            },
            &time,
        );
        assert_eq!(
            recorder
                .open()
                .unwrap()
                .position_ms(Played::frames(22_050, 44_100)),
            1_500
        );
        recorder.note(EndReason::Stopped);
        recorder.fold(&replaced(2, 22_050, 44_100, 60_500), &time);
        let [saved] = recorder.unsaved(Played::default()).try_into().unwrap();
        assert_eq!(saved.started.listen_id, id);
        assert_eq!(
            (
                saved.heard.played_ms,
                saved.heard.ranges_json.as_str(),
                saved.heard.seek_count,
                saved.ended.unwrap().end_reason
            ),
            (1_500, "[[0,1500]]", 0, EndReason::Stopped)
        );
    }

    #[test]
    fn a_held_listen_the_player_leaves_closes_then_for_its_reason() {
        let mut recorder = Recorder::default();
        let time = |at: u64| (i64::try_from(at).unwrap(), i64::try_from(at).unwrap());
        recorder.register(
            1,
            Span {
                listen: started(1),
                continues: None,
                from_ms: 0,
                end: None,
            },
        );
        recorder.fold(&Event::Began { span: 1, at: 0 }, &time);
        recorder.hold(1);
        recorder.note(EndReason::Next);
        let ended = Event::Ended {
            span: 1,
            played: Played::Millis(2_000),
            at: 2_000,
            end: End::Replaced,
        };
        recorder.fold(&ended, &time);
        recorder.seek_held(5_000);
        assert!(recorder.open().is_some());
        recorder.close_held(EndReason::Next, (9_000, 9_000));
        let [saved] = recorder.unsaved(Played::default()).try_into().unwrap();
        let ended = saved.ended.unwrap();
        assert_eq!(
            (ended.end_reason, ended.end_position_ms, ended.ended_at_ms),
            (EndReason::Next, 5_000, 9_000)
        );
        assert_eq!((saved.heard.played_ms, saved.heard.seek_count), (2_000, 1));
    }
}
