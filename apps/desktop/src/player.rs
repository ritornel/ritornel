//! The server's player as the window shows it: what is playing and where,
//! what is up next, the calls that change them, and optimistic star ratings.
//! What fails is said in the window's notices (`notices.rs`).
//!
//! The player followed is this server's own, or another place chosen in the
//! bar's picker (`places.rs`): then every call names it as `player`, its
//! events are followed on their own subscription, and the server's own are
//! let pass.
//!
//! The state comes whole on the `playback` topic and the position on
//! `progress`, carried on between ticks. Every command carries a key of its
//! own, so sending it again is safe ("Commands, playback, and jobs" in
//! docs/internals/contract.md). A rating set here shows at once wherever
//! the song is; if the server refuses it, it goes back.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui::{Context, Entity, Subscription, Task};
use ritornel_client::{Error, idempotency_key};
use ritornel_contract::methods::{
    AlbumsGet, LibrarySetRating, Method, PlaybackGet, PlaybackJump, PlaybackPause, PlaybackPlay,
    PlaybackResume, PlaybackSeek, PlaybackSet, PlaybackSetMediaTarget, PlaybackSkip, QueueEdit,
    QueueWindow,
};
use ritornel_contract::{
    AlbumGetParams, AlbumRef, ContextKind, ErrorCode, ErrorReason, FILTER_VERSION, Filter, Id,
    PlayContext, PlaySource, PlaybackCommandParams, PlaybackGetParams, PlaybackJumpParams,
    PlaybackPlayParams, PlaybackSeekParams, PlaybackSetParams, PlaybackSkipParams, PlaybackState,
    PlaybackStatus, Predicate, ProgressEvent, QueryCollection, QueueAddParams, QueueEditParams,
    QueueEntry, QueueMoveParams, QueueOrder, QueuePlace, QueueRemoveParams, QueueWindowParams,
    RatingSetParams, Repeat, SetMediaTargetParams, SkipDirection, SortKey, Topic, TrackSummary,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::link::{Link, LinkEvent};
use crate::marks::Mark;
use crate::net::Net;
use crate::notices::Notices;
use crate::theme::Status;

/// How many entries of Up next the card shows.
pub(crate) const UP_NEXT: u32 = 150;

/// What plays after the current entry, as the card last read it.
#[derive(Debug, Clone)]
pub(crate) struct UpNext {
    pub revision: u64,
    pub ratings_revision: u64,
    /// How many there are in all.
    pub total: u64,
    pub entries: Vec<QueueEntry>,
}

/// Emitted when only playback progress or the quiet buffering threshold
/// changes, so views that display the clock or seek bar refresh without
/// waking `Shell` or `PlayerBar`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlayerProgress;

impl gpui::EventEmitter<PlayerProgress> for Player {}

/// Where the playing entry was at a tick, and when.
#[derive(Debug, Clone, Copy)]
struct Tick {
    position_ms: u64,
    at: Instant,
    playing: bool,
}

/// Where a track is `elapsed` after a tick put it at `position_ms`, not past its end.
/// A length of 0 is not known.
pub(crate) fn carried(position_ms: u64, elapsed: Duration, duration_ms: Option<u64>) -> u64 {
    let at = position_ms.saturating_add(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
    duration_ms
        .filter(|&end| end > 0)
        .map_or(at, |end| at.min(end))
}

/// How long a player may wait for its audio before the bar shows it: a song
/// the place already has never flickers.
pub(crate) const BUFFER_QUIET: Duration = Duration::from_millis(500);
/// How long it waits before the bar says where the audio is coming from.
pub(crate) const BUFFER_SAY: Duration = Duration::from_secs(5);
/// One slow breath of the seek bar's empty part while it waits, in seconds.
const BREATH: f32 = 1.6;

/// How far into a breath the seek bar's empty part is, 0 to 1, after the
/// player has waited `waited` for its audio: nothing at first, then up and
/// down from nothing, so it starts without a jump.
pub(crate) fn breath(waited: Duration) -> f32 {
    let Some(breathing) = waited.checked_sub(BUFFER_QUIET) else {
        return 0.;
    };
    let turn = breathing.as_secs_f32() / BREATH * std::f32::consts::TAU;
    0.5 - 0.5 * turn.cos()
}

/// What the line under the title says once the wait has gone on: where the
/// audio is coming from.
pub(crate) fn getting_from(hub: Option<&str>) -> String {
    match hub.map(str::trim).filter(|hub| !hub.is_empty()) {
        Some(hub) => format!("Getting it from {hub}…"),
        None => "Getting it from the hub…".to_owned(),
    }
}

/// Since when the player has waited for its audio, given whether it was
/// waiting and is waiting now: a wait that goes on keeps its start, even
/// across songs, so the bar does not start over.
fn waiting_since(was: bool, is: bool, since: Option<Instant>, now: Instant) -> Option<Instant> {
    match (was, is) {
        (_, false) => None,
        (true, true) => since.or(Some(now)),
        (false, true) => Some(now),
    }
}

/// What the repeat button turns repeat to: off, all, one, and off again.
pub(crate) fn next_repeat(repeat: Repeat) -> Repeat {
    match repeat {
        Repeat::Off => Repeat::All,
        Repeat::All => Repeat::One,
        Repeat::One => Repeat::Off,
    }
}

/// Whole stars from a rating of 0 to 100. A love with no stars shows five.
pub(crate) fn stars_of(rating: Option<u32>, loved: bool) -> u32 {
    match rating {
        Some(rating) => (rating + 10) / 20,
        None if loved => 5,
        None => 0,
    }
}

/// What a click on star `star` sets: that many stars, or none when it is the
/// last star lit by the song's own (`stars_of`).
pub(crate) fn clicked(star: u32, own: Option<u32>) -> Option<u32> {
    (own.map(|own| stars_of(Some(own), false)) != Some(star)).then_some(star * 20)
}

/// What the card shows once `moving` has gone to `place`: at the top,
/// straight after another, or at the end, which is past what the card holds
/// when it has not read the whole of Up next (`complete`).
pub(crate) fn moved(
    entries: &[QueueEntry],
    moving: &[Id],
    place: QueuePlace,
    complete: bool,
) -> Vec<QueueEntry> {
    let (taken, kept): (Vec<QueueEntry>, Vec<QueueEntry>) = entries
        .iter()
        .cloned()
        .partition(|entry| moving.contains(&Id::from(entry.entry_id)));
    let at = match place {
        QueuePlace::End => {
            return if complete {
                kept.into_iter().chain(taken).collect()
            } else {
                kept
            };
        }
        QueuePlace::Next => 0,
        QueuePlace::After { entry_id } => kept
            .iter()
            .position(|entry| entry.entry_id == entry_id)
            .map_or(0, |at| at + 1),
    };
    let (before, after) = kept.split_at(at);
    before.iter().chain(&taken).chain(after).cloned().collect()
}

/// Where entries of Up next dropped at `place` go: at the top, straight
/// after another, or to the end of all of Up next, however much of it the
/// card has read. `None` for entries dropped on themselves.
pub(crate) fn move_to(place: QueuePlace, moving: &[Id]) -> Option<QueuePlace> {
    match place {
        QueuePlace::After { entry_id } if moving.contains(&Id::from(entry_id)) => None,
        _ => Some(place),
    }
}

/// What a call that failed says, in the window's words. `None` for a
/// conflict, which says nothing: Up next is read again instead.
fn said(error: &Error) -> Option<(Mark, &'static str)> {
    let failed = |words| (Mark::here(Status::Fail), words);
    Some(match error {
        // Another place's trouble is said briefly: the bar names the place.
        Error::Call(rpc) if rpc.reason() == Some(ErrorReason::PlayerUnreachable) => {
            (Mark::away(Status::Need), "Out of reach right now")
        }
        Error::Call(rpc) if rpc.reason() == Some(ErrorReason::PlayerBusy) => {
            (Mark::here(Status::Need), "Busy. Try again in a moment")
        }
        Error::Call(rpc) => failed(match rpc.known_kind() {
            ErrorCode::Unsupported => "There’s no player there",
            ErrorCode::Unavailable => "The server cannot play that now",
            ErrorCode::NotFound => "That is no longer in the library",
            ErrorCode::Conflict => return None,
            _ => "That did not work",
        }),
        Error::Transport(_) => failed("Not connected to the server"),
        _ => failed("That did not work"),
    })
}

/// How long a volume set here is shown over the place's own reports of
/// it, until one says the same: those sent before it arrive late.
const VOLUME_SETTLES: Duration = Duration::from_millis(1500);

/// The sound set here last, and when: a volume, or none for muting alone.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SoundSet {
    /// Counts the sets, so that one is told from a later one alike.
    id: u64,
    volume: Option<f64>,
    muted: bool,
    /// When it was answered, or sent while it is not yet.
    at: Instant,
}

/// What the player's state says of its sound, given what was set here
/// last and how many sets are still unanswered: while any is, and for a
/// while after the last is answered, a report of another sound is one sent
/// before it, and what was set stands. Whether the set is still waited for.
fn settled(
    state: &mut PlaybackState,
    set: Option<SoundSet>,
    unanswered: usize,
    now: Instant,
) -> bool {
    let Some(set) = set else {
        return false;
    };
    let same = set
        .volume
        .is_none_or(|volume| (state.volume - volume).abs() < 1e-6)
        && state.muted == set.muted;
    if unanswered == 0 && (same || now.duration_since(set.at) >= VOLUME_SETTLES) {
        return false;
    }
    if let Some(volume) = set.volume {
        state.volume = volume;
    }
    state.muted = set.muted;
    true
}

/// The topics followed for another place.
const PLACE_TOPICS: [Topic; 3] = [Topic::Playback, Topic::Progress, Topic::Queue];

/// How long to wait before asking again to follow a place's events.
const FOLLOW_AGAIN: Duration = Duration::from_secs(2);

/// Pending clicks take precedence over a receipt, then the stars in the row.
#[derive(Default)]
struct Ratings {
    pending: HashMap<Id, (Id, Option<u32>)>,
    in_flight: HashSet<Id>,
    confirmed: HashMap<Id, (u64, Option<u32>)>,
    revision: u64,
    version: u64,
}

impl Ratings {
    /// Records an optimistic edit. Returns `true` when no request is in flight
    /// for `recording` and the caller should send now; `false` coalesces until
    /// the active request finishes so rapid steps never race out of order.
    fn start(&mut self, recording: Id, key: Id, rating: Option<u32>) -> bool {
        self.pending.insert(recording, (key, rating));
        self.version += 1;
        self.in_flight.insert(recording)
    }

    fn own(&self, recording: Id, saved: Option<u32>, row_revision: Option<u64>) -> Option<u32> {
        if let Some((_, rating)) = self.pending.get(&recording) {
            return *rating;
        }
        if let Some(&(written, rating)) = self.confirmed.get(&recording) {
            // Playback events have their own clock. List rows carry a library revision.
            if row_revision.map_or(written >= self.revision, |read| written > read) {
                return rating;
            }
        }
        saved
    }

    /// Completes an in-flight edit, returning `(was_current, queued_next)`.
    fn finish(&mut self, recording: Id, key: Id) -> (bool, Option<(Id, Option<u32>)>) {
        match self.pending.get(&recording).copied() {
            Some((pending, _)) if pending == key => {
                self.pending.remove(&recording);
                self.in_flight.remove(&recording);
                self.version += 1;
                (true, None)
            }
            Some(next) => (false, Some(next)),
            None => {
                self.in_flight.remove(&recording);
                (false, None)
            }
        }
    }

    /// The receipt can arrive on either side of its own library event.
    fn confirm(&mut self, recording: Id, rating: Option<u32>, revision: u64) {
        self.revision = self.revision.max(revision);
        if self
            .confirmed
            .get(&recording)
            .is_none_or(|(kept, _)| revision > *kept)
        {
            self.confirmed.insert(recording, (revision, rating));
            self.version += 1;
        }
    }
}

/// Takes a state unless it is no newer than the one held.
fn keep_state(
    kept: &mut Option<PlaybackState>,
    state: PlaybackState,
) -> Option<&mut PlaybackState> {
    if kept
        .as_ref()
        .is_some_and(|previous| state.revision <= previous.revision)
    {
        return None;
    }
    Some(kept.insert(state))
}

/// Keeps a session following the events of the place `wanted` names, and
/// of no other, telling `followed` each place once it is followed. It ends,
/// letting the last place go, when `wanted`'s sender is dropped.
///
/// This machine's media keys go with the place (`playback.setMediaTarget`).
/// They are left as they are for this computer to begin with, as a command
/// may have pointed them elsewhere, and at the end, so that a place playing
/// keeps them once the window has closed.
async fn follow_places(
    client: Arc<ritornel_client::Client>,
    mut wanted: watch::Receiver<Option<Id>>,
    followed: mpsc::UnboundedSender<Id>,
) {
    let mut held: Option<Id> = None;
    let mut keys: Option<Id> = None;
    loop {
        let want = *wanted.borrow_and_update();
        if want != keys {
            // A server that cannot leaves the keys where they were, which
            // the place played on does not depend on.
            let target = SetMediaTargetParams {
                player_id: want.map(Into::into),
            };
            let _ = client.call::<PlaybackSetMediaTarget>(&target).await;
            keys = want;
        }
        if want != held {
            if let Some(old) = held.take() {
                let _ = client.unsubscribe_player(old, &PLACE_TOPICS).await;
            }
            if let Some(new) = want {
                if client.subscribe_player(new, &PLACE_TOPICS).await.is_ok() {
                    held = Some(new);
                    let _ = followed.send(new);
                } else {
                    tokio::select! {
                        () = tokio::time::sleep(FOLLOW_AGAIN) => {}
                        changed = wanted.changed() => if changed.is_err() { return },
                    }
                }
            }
            continue;
        }
        if wanted.changed().await.is_err() {
            if let Some(old) = held {
                let _ = client.unsubscribe_player(old, &PLACE_TOPICS).await;
            }
            return;
        }
    }
}

pub(crate) struct Player {
    net: Option<Arc<Net>>,
    /// The place played on, from `players.list`, or `None` for this
    /// server's own player.
    target: Option<Id>,
    /// Counts changes of place and session: an answer for an earlier one
    /// is dropped.
    generation: u64,
    /// The place whose events this session follows (`follow`), and what
    /// reads its state once it is followed.
    following: Option<(watch::Sender<Option<Id>>, Task<()>)>,
    /// The sound last set here, until the place says the same.
    volume_set: Option<SoundSet>,
    /// Whether the state shown is the place left's, kept through a move
    /// until the new place's first report replaces it.
    stale: bool,
    /// The song shown through a move, by its entry: the new place's first
    /// reports of that entry may not name it yet.
    kept_track: Option<(Id, TrackSummary, Option<u64>)>,
    /// Whether a move is under way: the place it leaves may say it is
    /// empty before the move is answered, and that is held back here, to
    /// be shown only if the move fails.
    moving: bool,
    held_back: Option<PlaybackState>,
    /// Sound sets not yet answered.
    sounds_unanswered: usize,
    /// Counts the sound sets (`SoundSet::id`).
    sound_sets: u64,
    /// Reads the state again after a read failed while the song kept
    /// through a move waits on it.
    read_again_later: Option<Task<()>>,
    /// Ends when the last sound set has been answered: the next waits for
    /// it, so the place hears them in order. With it, the newest level set
    /// since the sound was last muted or unmuted.
    volume_sent: Option<(oneshot::Receiver<()>, Arc<AtomicU64>)>,
    /// Reads the state again if the volume set is never confirmed.
    volume_check: Option<Task<()>>,
    /// Whether the place is out of reach: the clock holds.
    pub out_of_reach: bool,
    /// The player's state, whole, or `None` before it is read or on a server with none.
    pub state: Option<PlaybackState>,
    tick: Tick,
    /// How long the bars of the song playing have moved, and since when
    /// they have been moving: they hold while it is paused.
    eq_base: Duration,
    eq_since: Option<Instant>,
    rated: Ratings,
    notices: Entity<Notices>,
    /// The time the hub went, if a notice has said it is away and not yet
    /// that it is back. Kept across reconnecting to this app's own server,
    /// so one absence is said once and its end is not missed.
    hub_away_said: Option<i64>,
    /// What plays next, while the card is open.
    pub up_next: Option<UpNext>,
    /// Monotonic counter bumped whenever `up_next` changes (server read or
    /// optimistic reorder/removal) so observers see queue edits immediately.
    up_next_version: u64,
    /// Whether Up next's card is open.
    pub open: bool,
    /// The last read of Up next asked for: an older one that answers late is dropped.
    reading: u64,
    /// Since when the player has waited for its audio (`Buffering`), and
    /// what wakes the bar when the wait is long enough to show and to say.
    buffering_since: Option<Instant>,
    buffering_wakes: Option<Task<()>>,
    _link: Subscription,
}

impl Player {
    pub(crate) fn new(
        link: &Entity<Link>,
        notices: Entity<Notices>,
        cx: &mut Context<Self>,
    ) -> Self {
        let followed = cx.subscribe(link, |player, _, event: &LinkEvent, cx| match event {
            LinkEvent::Connected(net) => {
                player.state = None;
                // A move the last session left unanswered is sent again
                // by `Places`, which begins it again; nothing it held back
                // stands in this one.
                player.moving = false;
                player.held_back = None;
                player.end_wait();
                player.stale = false;
                player.sounds_unanswered = 0;
                player.rated = Ratings::default();
                player.generation += 1;
                player.volume_set = None;
                player.volume_sent = None;
                player.net = Some(Arc::clone(net));
                player.say_of_hub(net, cx);
                // What was next in another session is not shown again: a
                // closed card reads it afresh as it opens, and an open one
                // keeps it until the read below replaces it.
                if !player.open && player.up_next.take().is_some() {
                    player.up_next_version = player.up_next_version.wrapping_add(1);
                }
                // A new session follows nothing of another place's yet.
                player.follow(cx);
                player.read(cx);
                cx.notify();
            }
            // The same session, saying something new of itself, such as a
            // library made since: what plays next is read again, or, with
            // the card closed, read afresh as it opens.
            LinkEvent::Restated(net) => {
                let prev_rate = player.can_rate();
                player.net = Some(Arc::clone(net));
                player.say_of_hub(net, cx);
                if player.open {
                    player.read_up_next(cx);
                } else if player.up_next.take().is_some() {
                    player.up_next_version = player.up_next_version.wrapping_add(1);
                }
                if player.can_rate() != prev_rate {
                    cx.notify();
                }
            }
            LinkEvent::Away => {
                player.net = None;
                player.generation += 1;
                player.moving = false;
                player.held_back = None;
                player.following = None;
                player.volume_sent = None;
                player.rated = Ratings::default();
                player.state = None;
                player.end_wait();
                player.stale = false;
                player.sounds_unanswered = 0;
                player.tick.playing = false;
                player.carry();
                cx.notify();
            }
            // Only the place followed: the others' events pass.
            LinkEvent::Server(event)
                if event.topic().is_per_player() && event.player() != player.target => {}
            LinkEvent::Server(ritornel_contract::Event::Playback(event)) => {
                player.took(event.state.clone(), cx);
            }
            LinkEvent::Server(ritornel_contract::Event::Progress(event)) => {
                player.ticked(event, cx);
            }
            // Up next shows titles, covers and stars, and no plays.
            LinkEvent::Server(ritornel_contract::Event::Library(event))
                if event.changed.is_empty()
                    || event
                        .changed
                        .iter()
                        .any(|change| *change != ritornel_contract::LibraryChange::Stats) =>
            {
                if event.changed.is_empty()
                    || event
                        .changed
                        .contains(&ritornel_contract::LibraryChange::Ratings)
                {
                    player.rated.revision = player.rated.revision.max(event.library_revision);
                }
                if player.open {
                    player.read_up_next(cx);
                }
                cx.notify();
            }
            LinkEvent::Server(ritornel_contract::Event::Queue(_)) => {
                if player.open {
                    player.read_up_next(cx);
                }
            }
            LinkEvent::Server(_) => {}
        });
        let mut player = Self {
            net: None,
            target: None,
            generation: 0,
            following: None,
            volume_set: None,
            stale: false,
            kept_track: None,
            moving: false,
            held_back: None,
            sounds_unanswered: 0,
            sound_sets: 0,
            read_again_later: None,
            volume_sent: None,
            volume_check: None,
            out_of_reach: false,
            state: None,
            tick: Tick {
                position_ms: 0,
                at: Instant::now(),
                playing: false,
            },
            eq_base: Duration::ZERO,
            eq_since: None,
            rated: Ratings::default(),
            notices,
            hub_away_said: None,
            up_next: None,
            up_next_version: 0,
            open: false,
            reading: 0,
            buffering_since: None,
            buffering_wakes: None,
            _link: followed,
        };
        if let Some(net) = link.read(cx).net() {
            player.say_of_hub(&net, cx);
            player.net = Some(net);
            player.read(cx);
        }
        player
    }

    /// A player whose notices no window shows, for tests.
    #[cfg(test)]
    pub(crate) fn unheard(link: &Entity<Link>, cx: &mut Context<Self>) -> Self {
        let notices = gpui::AppContext::new(cx, |_| Notices::default());
        Self::new(link, notices, cx)
    }

    /// Whether something is playing now, or about to once its master is
    /// here: the toggle pauses it either way.
    pub(crate) fn playing(&self) -> bool {
        self.state.as_ref().is_some_and(|state| {
            matches!(
                state.status,
                PlaybackStatus::Playing | PlaybackStatus::Buffering
            )
        })
    }

    /// How long the player has waited for its audio, while it waits.
    pub(crate) fn buffering(&self) -> Option<Duration> {
        let waiting = self
            .state
            .as_ref()
            .is_some_and(|state| state.status == PlaybackStatus::Buffering);
        waiting
            .then_some(self.buffering_since)
            .flatten()
            .map(|since| since.elapsed())
    }

    /// The hub's name, on a satellite.
    pub(crate) fn hub_name(&self) -> Option<&str> {
        Some(self.net.as_ref()?.hub.as_ref()?.name.as_str())
    }

    /// Whether the player is on an entry: the transport works.
    pub(crate) fn on(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.entry_id.is_some())
    }

    /// The appearance playing, to mark its row wherever it is listed.
    pub(crate) fn appearance(&self) -> Option<Id> {
        (self
            .state
            .as_ref()?
            .track
            .as_ref()
            .map(|track| track.track_id))
        .map(Into::into)
    }

    /// Where the playing entry is now, carried on between ticks, and held
    /// while the place is out of reach.
    pub(crate) fn position(&self) -> u64 {
        let duration = self.state.as_ref().and_then(|state| state.duration_ms);
        if self.advancing() && !self.out_of_reach {
            carried(self.tick.position_ms, self.tick.at.elapsed(), duration)
        } else {
            self.tick.position_ms
        }
    }

    /// Reads the place's state again.
    pub(crate) fn read(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone() else { return };
        let client = Arc::clone(&net.client);
        let target = self.target;
        let generation = self.generation;
        let read = net.rt().spawn(async move {
            client
                .call::<PlaybackGet>(&PlaybackGetParams {
                    player_id: target.map(Into::into),
                })
                .await
        });
        cx.spawn(async move |this, cx| {
            let answer = read.await;
            this.update(cx, |player, cx| {
                // A place left meanwhile, or a session ended, says nothing.
                if player.generation != generation {
                    return;
                }
                match answer {
                    Ok(Ok(state)) => player.took(state, cx),
                    // The song kept through a move waits on this read, and a
                    // place that is paused says nothing more by itself: ask again.
                    _ if player.stale => {
                        player.read_again_later = Some(cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(FOLLOW_AGAIN).await;
                            this.update(cx, |player, cx| {
                                if player.generation == generation && player.stale {
                                    player.read(cx);
                                }
                            })
                            .ok();
                        }));
                    }
                    _ => {}
                }
                if player.open {
                    player.read_up_next(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Takes a state, unless it is older than the one held.
    fn took(&mut self, state: PlaybackState, cx: &mut Context<Self>) {
        crate::debug(format_args!(
            "playback: revision {}, {:?}, entry {:?} at {} ms, queue {}",
            state.revision, state.status, state.entry_id, state.position_ms, state.queue_length
        ));
        // The place a move leaves may say it is empty before the move is
        // answered: that waits, to be shown if the move fails.
        if self.moving && state.entry_id.is_none() {
            self.held_back = Some(state);
            return;
        }
        let before = self.state.as_ref().and_then(|kept| kept.entry_id);
        let was_buffering = self
            .state
            .as_ref()
            .is_some_and(|kept| kept.status == PlaybackStatus::Buffering);
        // The place left's state gives way to the new place's first, whatever its revision.
        if std::mem::take(&mut self.stale) {
            self.state = None;
        }
        let Some(state) = keep_state(&mut self.state, state) else {
            return;
        };
        // The song moved keeps its name and cover until the place names it.
        match &self.kept_track {
            Some((entry, track, duration))
                if state.entry_id == Some((*entry).into()) && state.track.is_none() =>
            {
                state.track = Some(track.clone());
                state.duration_ms = state.duration_ms.or(*duration);
            }
            Some(_) => self.kept_track = None,
            None => {}
        }
        if !settled(
            state,
            self.volume_set,
            self.sounds_unanswered,
            Instant::now(),
        ) {
            self.volume_set = None;
        }
        let entry = state.entry_id;
        let buffering = state.status == PlaybackStatus::Buffering;
        self.tick = Tick {
            position_ms: state.position_ms,
            at: Instant::now(),
            playing: state.status == PlaybackStatus::Playing,
        };
        self.wait_for_audio(was_buffering, buffering, cx);
        self.carry();
        // What is next moves on with the entry.
        if self.open && before != entry {
            self.read_up_next(cx);
        }
        cx.notify();
    }

    fn ticked(&mut self, event: &ProgressEvent, cx: &mut Context<Self>) {
        crate::debug(format_args!(
            "progress: {} at {} ms, playing {}",
            event.entry_id, event.position_ms, event.playing
        ));
        // The song kept through a move holds still until the place reports it whole.
        if self.stale
            || Some(event.entry_id) != self.state.as_ref().and_then(|state| state.entry_id)
        {
            return;
        }
        let was_playing = self.tick.playing;
        let was_buffering = self.buffering_since.is_some();
        self.tick = Tick {
            position_ms: event.position_ms,
            at: Instant::now(),
            playing: event.playing,
        };
        // Sound has come, though the state that says so may not have yet:
        // the two topics are sent apart.
        if event.playing {
            self.end_wait();
        }
        self.carry();
        if event.playing != was_playing || (event.playing && was_buffering) {
            cx.notify();
        } else {
            cx.emit(PlayerProgress);
        }
    }

    /// Follows a wait for audio: `ScrubBar` wakes when it has gone on long
    /// enough to breathe, the bar wakes when it is long enough to say, and
    /// neither runs once it ends.
    fn wait_for_audio(&mut self, was: bool, is: bool, cx: &mut Context<Self>) {
        let since = waiting_since(was, is, self.buffering_since, Instant::now());
        if since.is_some() && self.buffering_since.is_none() {
            self.buffering_wakes = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(BUFFER_QUIET).await;
                if this.update(cx, |_, cx| cx.emit(PlayerProgress)).is_err() {
                    return;
                }
                cx.background_executor()
                    .timer(BUFFER_SAY.saturating_sub(BUFFER_QUIET))
                    .await;
                let _ = this.update(cx, |_, cx| cx.notify());
            }));
        }
        if since.is_none() {
            self.buffering_wakes = None;
        }
        self.buffering_since = since;
    }

    /// Ends a wait for audio and what would wake the bar for it.
    fn end_wait(&mut self) {
        self.buffering_since = None;
        self.buffering_wakes = None;
    }

    /// Whether the playback clock is advancing between progress reports.
    pub(crate) fn advancing(&self) -> bool {
        self.tick.playing
    }

    pub(crate) fn equalizer(&self, cx: &gpui::App) -> crate::marks::Equalizer {
        crate::marks::Equalizer::playback(self.eq_base, self.eq_since, cx)
    }

    /// Tracks equalizer animation time as playback starts and pauses.
    fn carry(&mut self) {
        match (self.tick.playing, self.eq_since) {
            (true, None) => self.eq_since = Some(Instant::now()),
            (false, Some(since)) => {
                self.eq_base += since.elapsed();
                self.eq_since = None;
            }
            _ => {}
        }
    }

    /// Says once that the hub has gone, when it has been away long enough
    /// to say so (`crate::away`), and once that it is back. The shell hides a
    /// `hub_away` notice at presentation time whenever the Library body itself
    /// is showing the unreachable-hub screen.
    fn say_of_hub(&mut self, net: &Net, cx: &mut Context<Self>) {
        let (word, said) =
            crate::away::notice(self.hub_away_said, net.hub.as_ref(), crate::away::now_ms());
        self.hub_away_said = said;
        if let Some(word) = word {
            self.notices.update(cx, |notices, cx| match said {
                Some(_) => notices.say_hub_away(Mark::away(Status::Need), word, cx),
                None => notices.say(word, cx),
            });
        }
    }

    /// Says that something failed.
    fn say_failed(&self, words: &'static str, cx: &mut Context<Self>) {
        self.notices.update(cx, |notices, cx| {
            notices.say_status(Status::Fail, words, cx);
        });
    }

    /// Sends a call, and says so if it fails. `None` when it did not work.
    fn send<M>(&mut self, params: M::Params, cx: &mut Context<Self>) -> Task<Option<M::Result>>
    where
        M: Method + 'static,
        M::Params: Send + Sync + 'static,
        M::Result: Send + 'static,
    {
        let Some(net) = self.net.clone() else {
            self.say_failed("Not connected to the server", cx);
            return Task::ready(None);
        };
        let client = Arc::clone(&net.client);
        let generation = self.generation;
        let call = net
            .rt()
            .spawn(async move { client.call::<M>(&params).await });
        cx.spawn(async move |this, cx| match call.await {
            Ok(Ok(result)) => Some(result),
            Ok(Err(error)) => {
                this.update(cx, |player, cx| {
                    // The place it was sent to has been left: nothing is said over another.
                    if player.generation != generation {
                        return;
                    }
                    match said(&error) {
                        Some((mark, words)) => player.notices.update(cx, |notices, cx| {
                            notices.say_status(mark, words, cx);
                        }),
                        // Up next changed under the edit: what it is now is read again.
                        None => player.read_up_next(cx),
                    }
                })
                .ok();
                None
            }
            Err(_) => None,
        })
    }

    /// A new command's key, or a word that there is none.
    fn key(&mut self, cx: &mut Context<Self>) -> Option<Id> {
        let key = idempotency_key().ok();
        if key.is_none() {
            self.say_failed("That did not work", cx);
        }
        key
    }

    /// Plays `source` in place of the queue. Whether the server took it.
    pub(crate) fn play(
        &mut self,
        source: PlaySource,
        start: Option<u32>,
        context: Option<PlayContext>,
        shuffle: bool,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        let Some(key) = self.key(cx) else {
            return Task::ready(false);
        };
        let sent = self.send::<PlaybackPlay>(
            PlaybackPlayParams {
                player_id: self.target.map(Into::into),
                command_id: key.into(),
                source,
                start,
                context,
                shuffle: shuffle.then_some(true),
            },
            cx,
        );
        cx.spawn(async move |_, _| sent.await.is_some())
    }

    /// Plays, or pauses.
    pub(crate) fn toggle(&mut self, cx: &mut Context<Self>) {
        if !self.on() {
            return;
        }
        let Some(key) = self.key(cx) else { return };
        let params = PlaybackCommandParams {
            player_id: self.target.map(Into::into),
            command_id: key.into(),
        };
        if !self.playing() {
            self.send::<PlaybackResume>(params, cx).detach();
            return;
        }
        // Shown once it is answered, unless a newer state has come. Its event may be
        // seconds late, or missed, while the place is not followed yet, and until
        // then the next press would pause again. What it is by now is read as well:
        // somebody may have played since, and that event be missed too.
        let revision = |player: &Self| player.state.as_ref().map(|state| state.revision);
        let sent = (self.generation, revision(self));
        let paused = self.send::<PlaybackPause>(params, cx);
        cx.spawn(async move |this, cx| {
            if paused.await.is_none() {
                return;
            }
            this.update(cx, |player, cx| {
                // A place left meanwhile, or a session ended, says nothing.
                if player.generation != sent.0 {
                    return;
                }
                let position_ms = player.position();
                let is_shown = revision(player) == sent.1;
                if let Some(state) = player.state.as_mut().filter(|_| is_shown) {
                    state.status = PlaybackStatus::Paused;
                    player.tick.position_ms = position_ms;
                    player.tick.playing = false;
                    player.end_wait();
                    player.carry();
                    cx.notify();
                }
                player.read(cx);
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn skip(&mut self, direction: SkipDirection, cx: &mut Context<Self>) {
        let Some(from) = self.state.as_ref().and_then(|state| state.entry_id) else {
            return;
        };
        let Some(key) = self.key(cx) else { return };
        self.send::<PlaybackSkip>(
            PlaybackSkipParams {
                player_id: self.target.map(Into::into),
                command_id: key.into(),
                from_entry_id: from,
                direction,
            },
            cx,
        )
        .detach();
    }

    /// Moves the playing entry to `position_ms`, and shows it there at once.
    pub(crate) fn seek(&mut self, entry: Id, position_ms: u64, cx: &mut Context<Self>) {
        if self.state.as_ref().and_then(|state| state.entry_id) != Some(entry.into()) {
            return;
        }
        let Some(key) = self.key(cx) else { return };
        self.tick.position_ms = position_ms;
        self.tick.at = Instant::now();
        cx.emit(PlayerProgress);
        self.send::<PlaybackSeek>(
            PlaybackSeekParams {
                player_id: self.target.map(Into::into),
                command_id: key.into(),
                entry_id: entry.into(),
                position_ms,
            },
            cx,
        )
        .detach();
    }

    fn set(&mut self, shuffle: Option<bool>, repeat: Option<Repeat>, cx: &mut Context<Self>) {
        let Some(key) = self.key(cx) else { return };
        self.send::<PlaybackSet>(
            PlaybackSetParams {
                player_id: self.target.map(Into::into),
                command_id: key.into(),
                volume: None,
                muted: None,
                shuffle,
                repeat,
            },
            cx,
        )
        .detach();
    }

    /// Sets the place's volume, from 0 to 1, and unmutes it.
    pub(crate) fn set_volume(&mut self, volume: f64, cx: &mut Context<Self>) {
        self.set_sound(Some(volume.clamp(0., 1.)), false, cx);
    }

    /// Mutes the place, or unmutes it, leaving its volume as it is.
    pub(crate) fn set_muted(&mut self, muted: bool, cx: &mut Context<Self>) {
        self.set_sound(None, muted, cx);
    }

    /// Sets the place's sound and shows it at once. Each set waits for the
    /// one before, so the place hears them in order, and a level that a newer
    /// one has overtaken by then is not sent: a place slow to answer does not
    /// trail behind the hand. Muting is always sent. Reports of another
    /// sound that follow soon after were sent before it, and pass
    /// (`settled`); if none confirms it, or it fails, the state is read
    /// again.
    fn set_sound(&mut self, volume: Option<f64>, muted: bool, cx: &mut Context<Self>) {
        if self.stale {
            return;
        }
        let (Some(state), Some(net)) = (self.state.as_mut(), self.net.clone()) else {
            return;
        };
        let Ok(key) = idempotency_key() else {
            return;
        };
        if let Some(volume) = volume {
            state.volume = volume;
        }
        state.muted = muted;
        self.sound_sets += 1;
        let set = SoundSet {
            id: self.sound_sets,
            volume,
            muted,
            at: Instant::now(),
        };
        self.volume_set = Some(set);
        cx.notify();
        let params = PlaybackSetParams {
            player_id: self.target.map(Into::into),
            command_id: key.into(),
            volume,
            muted: Some(muted),
            shuffle: None,
            repeat: None,
        };
        let must_send = volume.is_none() || self.sounds_unanswered == 0;
        self.sounds_unanswered += 1;
        let client = Arc::clone(&net.client);
        let (before, newest) = self.volume_sent.take().unzip();
        let newest = newest.filter(|_| volume.is_some()).unwrap_or_default();
        newest.store(set.id, Ordering::Release);
        let (sent, answered) = oneshot::channel();
        self.volume_sent = Some((answered, Arc::clone(&newest)));
        let call = net.rt().spawn(async move {
            if let Some(before) = before {
                let _ = before.await;
            }
            let answer = if must_send || newest.load(Ordering::Acquire) == set.id {
                client.call::<PlaybackSet>(&params).await.map(drop)
            } else {
                Ok(())
            };
            let _ = sent.send(());
            answer
        });
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let failed = !matches!(call.await, Ok(Ok(_)));
            this.update(cx, |player, cx| {
                if player.generation != generation {
                    return;
                }
                player.sounds_unanswered = player.sounds_unanswered.saturating_sub(1);
                if failed {
                    player.say_failed("The volume could not be set", cx);
                    player.check_sound(set.id, cx);
                } else if let Some(latest) = player
                    .volume_set
                    .as_mut()
                    .filter(|latest| latest.id == set.id)
                {
                    // The last set is answered: its while begins now, and if
                    // no report confirms it by then, the state is read again.
                    latest.at = Instant::now();
                    player.volume_check = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(VOLUME_SETTLES).await;
                        this.update(cx, |player, cx| {
                            if player.generation == generation {
                                player.check_sound(set.id, cx);
                            }
                        })
                        .ok();
                    }));
                }
            })
            .ok();
        })
        .detach();
    }

    /// Reads the state again in place of the sound `set` showed, unless a
    /// later set or a report has taken its place.
    fn check_sound(&mut self, set: u64, cx: &mut Context<Self>) {
        if self.volume_set.is_none_or(|latest| latest.id != set) {
            return;
        }
        self.volume_set = None;
        self.read_sound(cx);
    }

    /// Reads the place's sound again, to put right what was shown ahead of
    /// it: a state of the revision shown gives its volume and muting alone,
    /// so the read cannot move the clock or the wait back; a newer one is
    /// taken whole.
    fn read_sound(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone() else { return };
        let client = Arc::clone(&net.client);
        let target = self.target;
        let generation = self.generation;
        let read = net.rt().spawn(async move {
            client
                .call::<PlaybackGet>(&PlaybackGetParams {
                    player_id: target.map(Into::into),
                })
                .await
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(read)) = read.await else { return };
            this.update(cx, |player, cx| {
                if player.generation != generation || player.volume_set.is_some() {
                    return;
                }
                match &mut player.state {
                    Some(shown) if shown.revision == read.revision => {
                        shown.volume = read.volume;
                        shown.muted = read.muted;
                        cx.notify();
                    }
                    _ => player.took(read, cx),
                }
            })
            .ok();
        })
        .detach();
    }

    /// A move begins: what the place it leaves says while it is empty is
    /// held back until the move is answered.
    pub(crate) fn move_began(&mut self) {
        self.moving = true;
    }

    /// No move is under way any more: what was held back through it is shown.
    pub(crate) fn move_ended(&mut self, cx: &mut Context<Self>) {
        self.moving = false;
        if let Some(state) = self.held_back.take() {
            self.took(state, cx);
        }
    }

    /// Whether the state shown is the place left's, until the new place reports.
    pub(crate) fn stale(&self) -> bool {
        self.stale
    }

    /// The place played on: `None` for this server's own player.
    pub(crate) fn target(&self) -> Option<Id> {
        self.target
    }

    /// The count of changes of place and session, for what must not
    /// outlive one.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Plays on another place from here on, or on this server's own player
    /// with `None`: its events are followed in place of the last one's,
    /// and its state, read again, replaces what was shown.
    pub(crate) fn retarget(&mut self, target: Option<Id>, cx: &mut Context<Self>) {
        self.switch(target, false, cx);
    }

    /// Plays on the place the music has just moved to: what was shown
    /// stays, the clock held, until the place's first report replaces it,
    /// so the song does not blink out and back between two places.
    pub(crate) fn moved_to(&mut self, target: Option<Id>, cx: &mut Context<Self>) {
        self.switch(target, true, cx);
    }

    fn switch(&mut self, target: Option<Id>, moved: bool, cx: &mut Context<Self>) {
        if target == self.target {
            // A move answered for the place already played on changes no
            // place, but it is over all the same. Taking over the place
            // played on again leaves a move to another under way.
            if moved {
                self.move_ended(cx);
            }
            return;
        }
        crate::debug(format_args!("player: from {:?} to {target:?}", self.target));
        self.target = target;
        self.generation += 1;
        self.volume_set = None;
        self.volume_sent = None;
        self.volume_check = None;
        self.out_of_reach = false;
        let kept = moved && self.state.is_some();
        self.stale = kept;
        // A wait for the place left's audio is not the new place's.
        self.end_wait();
        self.moving = false;
        self.held_back = None;
        self.sounds_unanswered = 0;
        self.kept_track = self.state.as_ref().filter(|_| kept).and_then(|state| {
            Some((
                state.entry_id?.into(),
                state.track.clone()?,
                state.duration_ms,
            ))
        });
        self.tick = Tick {
            position_ms: if kept { self.position() } else { 0 },
            at: Instant::now(),
            playing: false,
        };
        self.carry();
        if !kept {
            self.state = None;
            self.up_next = None;
            self.up_next_version = self.up_next_version.wrapping_add(1);
        }
        // A read of the place left that answers late is dropped.
        self.reading += 1;
        match &self.following {
            Some((wanted, _)) => {
                wanted.send_replace(target);
            }
            None => self.follow(cx),
        }
        self.read(cx);
        if self.open {
            self.read_up_next(cx);
        }
        cx.notify();
    }

    /// Follows the target's events on this session: one task changes what
    /// the session follows, a change at a time and in order, asking again
    /// every `FOLLOW_AGAIN` until it works, and lets the last place go when
    /// the player or the session does. Once a place is followed, its state
    /// is read again, since it may have changed before.
    fn follow(&mut self, cx: &mut Context<Self>) {
        self.following = None;
        let Some(net) = self.net.clone() else { return };
        let (wanted, asked) = watch::channel(self.target);
        let (followed, mut heard) = mpsc::unbounded_channel();
        net.rt()
            .spawn(follow_places(Arc::clone(&net.client), asked, followed));
        let reads = cx.spawn(async move |this, cx| {
            while let Some(place) = heard.recv().await {
                let done = this.update(cx, |player, cx| {
                    if player.target == Some(place) {
                        player.read(cx);
                    }
                });
                if done.is_err() {
                    return;
                }
            }
        });
        self.following = Some((wanted, reads));
    }

    pub(crate) fn set_shuffle(&mut self, shuffle: bool, cx: &mut Context<Self>) {
        self.set(Some(shuffle), None, cx);
    }

    pub(crate) fn cycle_repeat(&mut self, cx: &mut Context<Self>) {
        let repeat = next_repeat(
            self.state
                .as_ref()
                .map_or(Repeat::Off, |state| state.repeat),
        );
        self.set(None, Some(repeat), cx);
    }

    /// Plays an entry of Up next now.
    pub(crate) fn jump(&mut self, entry: Id, cx: &mut Context<Self>) {
        let Some(key) = self.key(cx) else { return };
        self.send::<PlaybackJump>(
            PlaybackJumpParams {
                player_id: self.target.map(Into::into),
                command_id: key.into(),
                entry_id: entry.into(),
            },
            cx,
        )
        .detach();
    }

    /// Adds `source` to the queue at `place`. With nothing in the queue it
    /// plays it: the server decides that, as it adds, for this window may
    /// not have heard of the queue yet. With the card closed, the window
    /// says where it went, unless it seemed to start playing.
    pub(crate) fn add(
        &mut self,
        source: PlaySource,
        place: QueuePlace,
        name: String,
        context: Option<PlayContext>,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        let Some(key) = self.key(cx) else {
            return Task::ready(false);
        };
        let seemed_empty = self
            .state
            .as_ref()
            .is_none_or(|state| state.queue_length == 0);
        let sent = self.send::<QueueEdit>(
            QueueEditParams::Add(QueueAddParams {
                player_id: self.target.map(Into::into),
                command_id: key.into(),
                source,
                place,
                context,
                expected_revision: None,
                play_if_empty: Some(true),
            }),
            cx,
        );
        cx.spawn(async move |this, cx| {
            let done = sent.await.is_some();
            if done && !seemed_empty {
                let words = if matches!(place, QueuePlace::Next) {
                    format!("{name} plays next")
                } else {
                    format!("{name} is in Up next")
                };
                this.update(cx, |player, cx| {
                    if !player.open {
                        player
                            .notices
                            .update(cx, |notices, cx| notices.say(words, cx));
                    }
                })
                .ok();
            }
            done
        })
    }

    /// Monotonic version of `up_next` (server updates and optimistic edits).
    pub(crate) fn up_next_version(&self) -> u64 {
        self.up_next_version
    }

    /// Takes an entry out of Up next, and out of the card at once.
    pub(crate) fn remove(&mut self, entry: Id, cx: &mut Context<Self>) {
        let Some(key) = self.key(cx) else { return };
        let revision = self.up_next.as_ref().map(|up_next| up_next.revision);
        if let Some(up_next) = &mut self.up_next {
            up_next.total = up_next.total.saturating_sub(1);
            up_next.entries.retain(|kept| kept.entry_id != entry.into());
            self.up_next_version = self.up_next_version.wrapping_add(1);
            cx.notify();
        }
        self.send::<QueueEdit>(
            QueueEditParams::Remove(QueueRemoveParams {
                player_id: self.target.map(Into::into),
                command_id: key.into(),
                entry_ids: vec![entry.into()],
                expected_revision: revision,
            }),
            cx,
        )
        .detach();
    }

    /// Puts entries of Up next at its top, straight after another, or at
    /// its end, and shows them there at once.
    pub(crate) fn move_entries(
        &mut self,
        entries: Vec<Id>,
        place: QueuePlace,
        cx: &mut Context<Self>,
    ) {
        let Some(revision) = self.up_next.as_ref().map(|up_next| up_next.revision) else {
            return;
        };
        let Some(key) = self.key(cx) else { return };
        if let Some(up_next) = &mut self.up_next {
            let complete = up_next.entries.len() as u64 >= up_next.total;
            up_next.entries = moved(&up_next.entries, &entries, place, complete);
            self.up_next_version = self.up_next_version.wrapping_add(1);
            cx.notify();
        }
        self.send::<QueueEdit>(
            QueueEditParams::Move(QueueMoveParams {
                player_id: self.target.map(Into::into),
                command_id: key.into(),
                entry_ids: entries.into_iter().map(Into::into).collect::<Vec<_>>(),
                place,
                expected_revision: Some(revision),
            }),
            cx,
        )
        .detach();
    }

    /// Reads what plays next. The card keeps what it showed until a read works.
    pub(crate) fn read_up_next(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone() else { return };
        self.reading += 1;
        let asked = self.reading;
        let ratings_revision = self.rated.revision;
        let client = Arc::clone(&net.client);
        let target = self.target;
        let read = net.rt().spawn(async move {
            client
                .call::<QueueWindow>(&QueueWindowParams {
                    player_id: target.map(Into::into),
                    offset: 0,
                    limit: Some(UP_NEXT),
                    order: Some(QueueOrder::UpNext),
                })
                .await
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(window)) = read.await else { return };
            this.update(cx, |player, cx| {
                if asked != player.reading
                    || player
                        .net
                        .as_ref()
                        .is_none_or(|current| !current.same_session(&net))
                {
                    return;
                }
                crate::debug(format_args!(
                    "up next: revision {}, {} of {}",
                    window.queue_revision,
                    window.entries.len(),
                    window.total
                ));
                player.up_next = Some(UpNext {
                    revision: window.queue_revision,
                    ratings_revision,
                    total: window.total,
                    entries: window.entries,
                });
                player.up_next_version = player.up_next_version.wrapping_add(1);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Opens or closes Up next's card.
    pub(crate) fn toggle_card(&mut self, open: Option<bool>, cx: &mut Context<Self>) {
        self.open = open.unwrap_or(!self.open);
        if self.open {
            self.read_up_next(cx);
        }
        cx.notify();
    }

    /// The listener's own rating of a recording: one set here, or what the server said.
    pub(crate) fn own(
        &self,
        recording: Id,
        said: Option<u32>,
        row_revision: Option<u64>,
    ) -> Option<u32> {
        self.rated.own(recording, said, row_revision)
    }

    /// Monotonic counter bumped on optimistic or confirmed rating changes.
    pub(crate) fn ratings_version(&self) -> u64 {
        self.rated.version
    }

    /// Whether the active session holds `library:write` and can rate recordings.
    pub(crate) fn can_rate(&self) -> bool {
        self.net.as_ref().is_some_and(|net| net.changes_library)
    }

    /// Handles a star interaction from [`crate::marks::stars`]. Pointer clicks
    /// toggle; keyboard/AccessKit slider changes resolve idempotently against
    /// the recording's live rating so repeated steps never toggle off.
    pub(crate) fn star(
        &mut self,
        recording: Id,
        said: Option<u32>,
        row_revision: Option<u64>,
        loved: bool,
        action: crate::marks::StarAction,
        cx: &mut Context<Self>,
    ) {
        if !self.can_rate() {
            return;
        }
        let own = self.own(recording, said, row_revision);
        match action {
            crate::marks::StarAction::Click(star) => {
                self.rate(recording, clicked(star, own), cx);
            }
            crate::marks::StarAction::Adjust(change) => {
                let shown = stars_of(own, loved);
                let (min, is_home) = match change {
                    ritornel_ui::SliderChange::Step(_) => {
                        (if loved && shown > 0 { 1. } else { 0. }, false)
                    }
                    ritornel_ui::SliderChange::Set(v) => (0., v <= 0.),
                };
                let next = change.apply(f64::from(shown), min..=5.).round() as u32;
                let target = (next > 0).then_some(next * 20);
                if (next != shown || is_home) && target != own {
                    self.rate(recording, target, cx);
                }
            }
        }
    }

    /// Sets a recording's stars, or takes them away with `None`.
    pub(crate) fn rate(&mut self, recording: Id, rating: Option<u32>, cx: &mut Context<Self>) {
        if !self.can_rate() {
            return;
        }
        let Some(key) = self.key(cx) else { return };
        let send_now = self.rated.start(recording, key, rating);
        cx.notify();
        if send_now {
            self.send_rating(recording, key, rating, cx);
        }
    }

    fn send_rating(&mut self, recording: Id, key: Id, rating: Option<u32>, cx: &mut Context<Self>) {
        let session = self.net.clone();
        let sent = self.send::<LibrarySetRating>(
            RatingSetParams {
                command_id: key.into(),
                recording_id: recording.into(),
                rating,
            },
            cx,
        );
        cx.spawn(async move |this, cx| {
            let answer = sent.await;
            this.update(cx, |player, cx| {
                let same_session = match (&session, &player.net) {
                    (Some(from), Some(current)) => from.same_session(current),
                    (None, None) => true,
                    _ => false,
                };
                if !same_session {
                    return;
                }
                let (current_edit, next) = player.rated.finish(recording, key);
                if let Some(set) = answer {
                    if let Some(revision) = set.receipt.library_revision {
                        player.rated.confirm(recording, set.rating, revision);
                        if set.recording_id != recording.into() {
                            player
                                .rated
                                .confirm(set.recording_id.into(), set.rating, revision);
                        }
                    }
                } else if current_edit {
                    player.say_failed("The stars could not be saved", cx);
                }
                if let Some((next_key, next_rating)) = next {
                    player.send_rating(recording, next_key, next_rating, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// A record's songs, read as it is played, so that a group gives the
    /// release its page shows.
    pub(crate) fn record_songs(
        &mut self,
        album: AlbumRef,
        cx: &mut Context<Self>,
    ) -> Task<Option<(PlaySource, PlayContext)>> {
        let read = self.send::<AlbumsGet>(AlbumGetParams { album }, cx);
        cx.spawn(async move |_, _| {
            let page = read.await?;
            Some((
                PlaySource::Tracks {
                    track_ids: page.tracks.iter().map(|track| track.track_id).collect(),
                },
                PlayContext::of(ContextKind::Album, Some(page.release_id.into())),
            ))
        })
    }

    /// An artist's songs, record by record, as a query their page's Play plays.
    fn artist_songs(artist: Id) -> (PlaySource, PlayContext) {
        (
            PlaySource::Query {
                collection: QueryCollection::Tracks,
                sort: Some(SortKey::Album),
                filter: Some(Filter {
                    version: FILTER_VERSION,
                    predicate: Predicate::ByArtist {
                        artist_id: artist.into(),
                    },
                }),
                text: None,
                start_track_id: None,
            },
            PlayContext::of(ContextKind::Artist, Some(artist)),
        )
    }

    /// Apply a page or menu action to the tracks resolved for it.
    pub(crate) fn play_or_queue(
        &mut self,
        source: PlaySource,
        context: Option<PlayContext>,
        name: &str,
        doing: Doing,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        match doing {
            Doing::Next => self.add(source, QueuePlace::Next, format!("“{name}”"), context, cx),
            Doing::Last => self.add(source, QueuePlace::End, format!("“{name}”"), context, cx),
            Doing::Play | Doing::Shuffle => {
                self.play(source, None, context, doing == Doing::Shuffle, cx)
            }
        }
    }

    /// What a record's or an artist's menu does: queue it, play it or shuffle it.
    pub(crate) fn many(&mut self, many: Many, doing: Doing, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let (source, context) = match &many {
                Many::Record { album, .. } => {
                    this.update(cx, |player, cx| player.record_songs(*album, cx))
                        .ok()?
                        .await?
                }
                Many::Artist { id, .. } => Self::artist_songs(*id),
            };
            let done = this
                .update(cx, |player, cx| {
                    player.play_or_queue(source, Some(context), many.name(), doing, cx)
                })
                .ok()?;
            done.await;
            Some(())
        })
        .detach();
    }
}

/// A thing of many songs, as its menu plays it.
#[derive(Debug, Clone)]
pub(crate) enum Many {
    Record { album: AlbumRef, name: String },
    Artist { id: Id, name: String },
}

impl Many {
    fn name(&self) -> &str {
        match self {
            Self::Record { name, .. } | Self::Artist { name, .. } => name,
        }
    }
}

/// What a menu's item asks of a thing of many songs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Doing {
    Next,
    Last,
    Play,
    Shuffle,
}

impl Doing {
    /// The item of the record's and the artist's menus, by its words.
    pub(crate) fn named(item: &str) -> Option<Self> {
        Some(match item {
            "Play Next" => Self::Next,
            "Play Last" => Self::Last,
            "Play" => Self::Play,
            "Shuffle" => Self::Shuffle,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use ritornel_contract::{QueueEntryId, RecordingId, TrackId};

    #[test]
    fn a_short_wait_for_audio_shows_nothing_then_breathes_from_nothing() {
        let ms = Duration::from_millis;
        assert_eq!(breath(ms(0)), 0.);
        assert_eq!(breath(ms(499)), 0.);
        assert!(breath(BUFFER_QUIET) < 1e-6);
        // A breath is 1.6 s: full at its middle, and back to nothing.
        assert!((breath(BUFFER_QUIET + ms(800)) - 1.).abs() < 1e-4);
        assert!(breath(BUFFER_QUIET + ms(1600)) < 1e-4);
        for at in (0..4000).step_by(37) {
            let b = breath(ms(at));
            assert!((0. ..=1.).contains(&b), "{at} ms: {b}");
        }
    }

    #[test]
    fn a_wait_keeps_its_start_until_it_ends() {
        let start = Instant::now();
        let later = start + Duration::from_secs(3);
        // Starting to wait starts the clock.
        assert_eq!(waiting_since(false, true, None, start), Some(start));
        // Still waiting, as on the next song, keeps it.
        assert_eq!(waiting_since(true, true, Some(start), later), Some(start));
        // Playing, paused or stopped, the wait is over at once.
        assert_eq!(waiting_since(true, false, Some(start), later), None);
        assert_eq!(waiting_since(false, false, None, later), None);
        // A wait that starts again starts over.
        assert_eq!(waiting_since(false, true, Some(start), later), Some(later));
    }

    /// A state of the player on `entry`, at `revision`, with `status`.
    fn state_of(revision: u64, status: &str, entry: Id) -> PlaybackState {
        serde_json::from_value(serde_json::json!({
            "revision": revision, "status": status, "positionMs": 0, "volume": 1.0,
            "muted": false, "shuffle": false, "repeat": "off", "queueRevision": 1,
            "queueLength": 2, "entryId": QueueEntryId::from(entry),
            "output": {"name": "null", "mode": "shared", "sampleRateHz": 44100, "channels": 2}
        }))
        .unwrap_or_else(|error| unreachable!("an invented state reads: {error}"))
    }

    #[gpui::test]
    fn only_visible_playing_rows_put_animation_in_the_scene(cx: &mut gpui::TestAppContext) {
        use crate::{tracks::Tracks, upnext::UpNextCard};
        use gpui::{AppContext, IntoElement, ParentElement, Render, Styled, Window, div, px};

        struct Page {
            tracks: Entity<Tracks>,
            card: Option<Entity<UpNextCard>>,
            scroll: f32,
        }

        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .flex()
                    .size_full()
                    .child(
                        div()
                            .relative()
                            .w(px(450.))
                            .h(px(100.))
                            .overflow_hidden()
                            .child(
                                div()
                                    .absolute()
                                    .top(px(-self.scroll))
                                    .child(self.tracks.clone()),
                            ),
                    )
                    .child(div().w(px(340.)).h_full().children(self.card.clone()))
            }
        }

        let song = Id::from_bytes([1; 16]);
        let link = cx.update(crate::link::unlinked);
        cx.update(|cx| cx.set_global(crate::marks::SceneClock(Instant::now())));
        let player = cx.new(|cx| Player::unheard(&link, cx));
        let tracks = cx.new(|cx| Tracks::new(player.clone(), cx));
        let row = serde_json::from_value(serde_json::json!({
            "trackId": TrackId::from(song), "recordingId": RecordingId::from(song), "playCount": 0,
            "copies": [], "loved": false
        }))
        .unwrap_or_else(|error| unreachable!("an invented row reads: {error}"));
        tracks.update(cx, |tracks, cx| {
            tracks.width = 450.;
            let album = PlayContext::of(ritornel_contract::ContextKind::Album, None);
            tracks.set(vec![row], 1, None, album, cx);
        });
        let card = cx.new(|cx| UpNextCard::new(link, player.clone(), cx));
        let (page, cx) = cx.add_window_view(|_, _| Page {
            tracks,
            card: Some(card),
            scroll: 0.,
        });
        let mut revision = 0;
        let mut playback = |status, cx: &mut gpui::VisualTestContext| {
            revision += 1;
            let mut state = state_of(revision, status, song);
            state.track = Some(
                serde_json::from_value(serde_json::json!({"trackId": TrackId::from(song)}))
                    .unwrap_or_else(|error| unreachable!("an invented track reads: {error}")),
            );
            player.update(cx, |player, cx| player.took(state, cx));
        };
        let check = |expected, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                let animated = window
                    .rendered_scene()
                    .monochrome_sprites
                    .iter()
                    .filter(|sprite| sprite.animation != gpui::SpriteAnimationId::NONE)
                    .count();
                assert_eq!(animated, expected, "retained equalizer sprites");
                assert_eq!(
                    window.simulate_next_frame(cx),
                    0,
                    "a view asked for a redraw"
                );
            });
        };

        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(cx.update(|window, _| window.is_window_active()));
        playback("playing", cx);
        check(6, cx);
        cx.deactivate_window();
        assert!(!cx.update(|window, _| window.is_window_active()));
        check(6, cx);
        playback("paused", cx);
        check(0, cx);
        playback("playing", cx);
        check(6, cx);
        playback("stopped", cx);
        check(0, cx);
        playback("playing", cx);
        page.update(cx, |page, cx| {
            page.card = None;
            cx.notify();
        });
        check(3, cx);
        page.update(cx, |page, cx| {
            page.scroll = 110.;
            cx.notify();
        });
        check(0, cx);
        page.update(cx, |page, cx| {
            page.scroll = 0.;
            cx.notify();
        });
        check(3, cx);
        cx.update(|_, cx| cx.set_reduce_motion(true));
        check(0, cx);
    }

    #[gpui::test]
    fn a_wait_ends_with_the_first_sound_or_a_new_session(cx: &mut gpui::TestAppContext) {
        let (first, second) = (Id::from_bytes([1; 16]), Id::from_bytes([2; 16]));
        let link = cx.update(crate::link::unlinked);
        let player = gpui::AppContext::new(cx, |cx| Player::unheard(&link, cx));
        let waiting = |cx: &mut gpui::TestAppContext| {
            player.read_with(cx, |player, _| player.buffering().is_some())
        };
        player.update(cx, |player, cx| {
            player.took(state_of(1, "buffering", first), cx)
        });
        assert!(waiting(cx), "a buffering state starts the wait");
        // The next song still waits: the wait goes on.
        player.update(cx, |player, cx| {
            player.took(state_of(2, "buffering", second), cx)
        });
        assert!(waiting(cx));
        // Progress on another entry says nothing of this one.
        player.update(cx, |player, cx| {
            player.ticked(
                &ProgressEvent {
                    player_id: None,
                    entry_id: first.into(),
                    position_ms: 0,
                    playing: true,
                },
                cx,
            );
        });
        assert!(waiting(cx));
        // Sound on this one ends it, before the state says so.
        player.update(cx, |player, cx| {
            player.ticked(
                &ProgressEvent {
                    player_id: None,
                    entry_id: second.into(),
                    position_ms: 10,
                    playing: true,
                },
                cx,
            );
        });
        assert!(!waiting(cx), "the first sound ends the wait");
        player.update(cx, |player, cx| {
            player.took(state_of(3, "playing", second), cx)
        });
        assert!(!waiting(cx));
        // A new wait, then the session goes: it ends with it, timer and all.
        player.update(cx, |player, cx| {
            player.took(state_of(4, "buffering", first), cx)
        });
        assert!(waiting(cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
        player.read_with(cx, |player, _| {
            assert!(player.buffering().is_none());
            assert!(player.buffering_since.is_none() && player.buffering_wakes.is_none());
        });
        // And a wait in the next session starts afresh, with its timer.
        player.update(cx, |player, cx| {
            player.took(state_of(1, "buffering", first), cx)
        });
        player.read_with(cx, |player, _| {
            assert!(player.buffering().is_some() && player.buffering_wakes.is_some());
        });
    }

    /// The same state, on no entry: what a place says once it is empty.
    fn empty_of(revision: u64) -> PlaybackState {
        let mut state = state_of(revision, "stopped", Id::from_bytes([0; 16]));
        state.entry_id = None;
        state
    }

    #[gpui::test]
    fn a_move_answered_for_the_place_already_played_on_ends_the_move(
        cx: &mut gpui::TestAppContext,
    ) {
        let entry = Id::from_bytes([1; 16]);
        let link = cx.update(crate::link::unlinked);
        let player = gpui::AppContext::new(cx, |cx| Player::unheard(&link, cx));
        player.update(cx, |player, cx| {
            player.took(state_of(1, "playing", entry), cx);
            player.move_began();
            // The place left says it is empty: held back through the move.
            player.took(empty_of(2), cx);
        });
        player.read_with(cx, |player, _| assert!(player.on()));
        // The move is answered for the place already played on.
        player.update(cx, |player, cx| player.moved_to(None, cx));
        player.read_with(cx, |player, _| {
            assert!(!player.moving, "the move is over");
            assert!(!player.on(), "what was held back is shown");
        });
        // What the place says from then on is shown, not held back.
        player.update(cx, |player, cx| {
            player.took(state_of(3, "playing", entry), cx);
            player.took(empty_of(4), cx);
        });
        player.read_with(cx, |player, _| assert!(!player.on()));
    }

    #[gpui::test]
    fn taking_over_the_place_played_on_again_leaves_a_move_under_way(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let entry = Id::from_bytes([1; 16]);
        let link = cx.update(crate::link::unlinked);
        let player = gpui::AppContext::new(cx, |cx| Player::unheard(&link, cx));
        player.update(cx, |player, cx| {
            player.took(state_of(1, "playing", entry), cx);
            player.move_began();
            // The place played on is taken over again, nothing moved.
            player.retarget(None, cx);
            player.took(empty_of(2), cx);
        });
        player.read_with(cx, |player, _| {
            assert!(
                player.moving,
                "the move to another place is still under way"
            );
            assert!(
                player.on(),
                "the place left's empty report is still held back"
            );
        });
        // The session ends: nothing held back through it stands in the next.
        link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
        player.read_with(cx, |player, _| {
            assert!(!player.moving && player.held_back.is_none());
        });
        player.update(cx, |player, cx| {
            player.move_began();
            player.took(empty_of(3), cx);
        });
        let (net, _) = crate::places::tests::hub(Vec::new(), Default::default());
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        player.read_with(cx, |player, _| {
            assert!(!player.moving && player.held_back.is_none());
        });
        // What the new session reads lands before the test ends.
        crate::places::tests::until(cx, "read the new session's player", |cx| {
            player.read_with(cx, |player, _| player.state.is_some())
        });
    }

    /// Every read of Up next on `answers` answers `id` alone, from now on.
    fn next_is(answers: &crate::places::tests::Answers, id: u128) {
        let window = ritornel_contract::QueueWindow {
            queue_revision: 1,
            total: 1,
            current_index: None,
            entries: vec![entry(id)],
        };
        let window = serde_json::to_value(window)
            .unwrap_or_else(|error| unreachable!("a window writes: {error}"));
        let mut answers = answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        answers.clear();
        answers.extend((0..8).map(|_| ("queue.window".to_owned(), Ok(window.clone()))));
    }

    /// What Up next shows, by entry.
    fn shown(rig: &crate::places::tests::Rig, cx: &mut gpui::TestAppContext) -> Option<Vec<u128>> {
        rig.player.read_with(cx, |player, _| {
            player.up_next.as_ref().map(|up_next| ids(&up_next.entries))
        })
    }

    #[gpui::test]
    fn up_next_is_read_again_when_what_it_shows_changes(cx: &mut gpui::TestAppContext) {
        use crate::places::tests::{Answers, hub, rig, until};

        let rig = rig(cx, None);
        let answers = Answers::default();
        next_is(&answers, 1);
        let (net, _) = hub(Vec::new(), answers.clone());
        rig.link
            .update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        until(cx, "read the player", |cx| {
            rig.player.read_with(cx, |player, _| player.state.is_some())
        });
        rig.player
            .update(cx, |player, cx| player.toggle_card(Some(true), cx));
        until(cx, "read what is next", |cx| {
            shown(&rig, cx) == Some(vec![1])
        });

        use ritornel_contract::LibraryChange::{Artwork, Metadata};
        for (next, change) in [(3, Metadata), (4, Artwork)] {
            next_is(&answers, next);
            let changed = ritornel_contract::LibraryEvent {
                library_revision: 5,
                catalog_revision: 5,
                changed: vec![change],
            };
            rig.link.update(cx, |_, cx| {
                cx.emit(LinkEvent::Server(ritornel_contract::Event::Library(
                    changed,
                )))
            });
            until(cx, "read what is next again", |cx| {
                shown(&rig, cx) == Some(vec![next])
            });
        }
    }

    #[gpui::test]
    fn up_next_is_read_again_in_a_new_session_and_when_its_server_restates(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::places::tests::{Answers, hub, rig, until};

        let rig = rig(cx, None);
        let first_answers = Answers::default();
        next_is(&first_answers, 1);
        let (first, _) = hub(Vec::new(), first_answers.clone());
        let first = Arc::new(first);
        rig.link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Connected(Arc::clone(&first)))
        });
        until(cx, "read the player", |cx| {
            rig.player.read_with(cx, |player, _| player.state.is_some())
        });
        rig.player
            .update(cx, |player, cx| player.toggle_card(Some(true), cx));
        until(cx, "read what is next", |cx| {
            shown(&rig, cx) == Some(vec![1])
        });

        // The server says something new of itself: what is next is read again.
        next_is(&first_answers, 3);
        rig.link
            .update(cx, |_, cx| cx.emit(LinkEvent::Restated(Arc::clone(&first))));
        until(cx, "read what is next again", |cx| {
            shown(&rig, cx) == Some(vec![3])
        });

        // Closed, the card keeps nothing of a session that has ended.
        rig.player
            .update(cx, |player, cx| player.toggle_card(Some(false), cx));
        let second_answers = Answers::default();
        next_is(&second_answers, 2);
        let (second, _) = hub(Vec::new(), second_answers);
        rig.link
            .update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(second))));
        assert_eq!(shown(&rig, cx), None);
        rig.player
            .update(cx, |player, cx| player.toggle_card(Some(true), cx));
        until(cx, "read the new session's", |cx| {
            shown(&rig, cx) == Some(vec![2])
        });
    }

    #[test]
    fn a_long_wait_says_where_the_audio_comes_from() {
        assert_eq!(getting_from(Some("Kestrel")), "Getting it from Kestrel…");
        assert_eq!(getting_from(Some("  ")), "Getting it from the hub…");
        assert_eq!(getting_from(None), "Getting it from the hub…");
    }

    use super::*;

    #[test]
    fn an_initial_read_cannot_rewind_a_newer_event() -> Result<(), serde_json::Error> {
        let event: PlaybackState = serde_json::from_value(serde_json::json!({
            "revision": 12, "status": "paused", "positionMs": 2000, "volume": 1.0,
            "muted": false, "shuffle": false, "repeat": "off", "queueRevision": 1,
            "queueLength": 1, "output": {"name": "null", "mode": "shared", "sampleRateHz": 44100, "channels": 2}
        }))?;
        let mut kept = None;
        assert!(keep_state(&mut kept, event.clone()).is_some());
        let mut reply = event.clone();
        reply.position_ms = 0;
        for revision in [11, 12] {
            reply.revision = revision;
            assert!(keep_state(&mut kept, reply.clone()).is_none());
        }
        assert_eq!(kept, Some(event));
        assert!(keep_state(&mut None, reply).is_some());
        Ok(())
    }

    #[test]
    fn rating_replies_only_retire_their_own_edit() {
        let [song, first, second] = [1, 2, 3].map(|n| Id::from_bytes([n; 16]));
        let mut ratings = Ratings::default();
        assert!(ratings.start(song, first, Some(80)));
        assert!(!ratings.start(song, second, None));
        assert_eq!(ratings.finish(song, first), (false, Some((second, None))));
        assert_eq!(ratings.own(song, Some(40), None), None);
        assert_eq!(ratings.finish(song, second), (true, None));
        assert_eq!(ratings.own(song, Some(40), None), Some(40));
    }

    #[test]
    fn a_receipt_bridges_the_row_refresh_until_a_newer_rating_change() {
        let [song, edit] = [1, 2].map(|n| Id::from_bytes([n; 16]));
        for event_first in [true, false] {
            let mut ratings = Ratings::default();
            assert!(ratings.start(song, edit, Some(80)));
            if event_first {
                ratings.revision = 5;
            }
            assert_eq!(ratings.finish(song, edit), (true, None));
            ratings.confirm(song, Some(80), 5);
            ratings.revision = 5;
            assert_eq!(ratings.own(song, Some(20), None), Some(80));
            assert_eq!(clicked(4, ratings.own(song, Some(20), None)), None);
            ratings.revision = 6;
            ratings.confirm(song, Some(80), 5);
            assert_eq!(ratings.own(song, Some(40), None), Some(40));
        }
    }

    #[test]
    fn two_song_ratings_stay_visible_until_their_rows_refresh() {
        let [first, second] = [1, 2].map(|n| Id::from_bytes([n; 16]));
        let mut ratings = Ratings::default();
        ratings.confirm(first, Some(80), 5);
        ratings.confirm(second, None, 6);
        assert_eq!(ratings.own(first, None, Some(4)), Some(80));
        assert_eq!(ratings.own(second, Some(40), Some(4)), None);
        assert_eq!(clicked(4, ratings.own(first, None, Some(4))), None);
        assert_eq!(ratings.own(first, Some(20), Some(7)), Some(20));
    }

    #[test]
    fn the_position_is_carried_on_and_stops_at_the_end() {
        let second = Duration::from_millis(1000);
        assert_eq!(carried(5_000, second, Some(200_000)), 6_000);
        assert_eq!(carried(199_500, second, Some(200_000)), 200_000);
        assert_eq!(carried(5_000, second, None), 6_000);
        assert_eq!(carried(5_000, second, Some(0)), 6_000);
    }

    #[test]
    fn a_set_sound_stands_while_any_set_is_unanswered_and_a_while_after() {
        let mut state = state_of(1, "paused", id_of(1));
        state.volume = 0.2;
        let t0 = Instant::now();
        let set = SoundSet {
            id: 2,
            volume: Some(0.6),
            muted: false,
            at: t0,
        };
        // A late report of an earlier set, long after, while this one is unanswered.
        let late = t0 + Duration::from_secs(5);
        assert!(settled(&mut state, Some(set), 1, late));
        assert!((state.volume - 0.6).abs() < 1e-9);
        // Answered: a report of another sound still passes for a while.
        state.volume = 0.2;
        assert!(settled(
            &mut state,
            Some(set),
            0,
            t0 + Duration::from_millis(500)
        ));
        // Then the place's word stands, and so does one that confirms it.
        state.volume = 0.2;
        assert!(!settled(&mut state, Some(set), 0, late));
        assert!((state.volume - 0.2).abs() < 1e-9);
        state.volume = 0.6;
        assert!(!settled(&mut state, Some(set), 0, t0));
    }

    #[test]
    fn repeat_goes_off_all_one_and_off_again() {
        assert_eq!(next_repeat(Repeat::Off), Repeat::All);
        assert_eq!(next_repeat(Repeat::All), Repeat::One);
        assert_eq!(next_repeat(Repeat::One), Repeat::Off);
    }

    #[test]
    fn stars_are_a_fifth_of_the_rating_and_a_love_with_none_is_five() {
        assert_eq!(stars_of(Some(80), false), 4);
        assert_eq!(stars_of(Some(100), true), 5);
        assert_eq!(stars_of(Some(0), true), 0);
        assert_eq!(stars_of(None, true), 5);
        assert_eq!(stars_of(None, false), 0);
    }

    fn id_of(id: u128) -> Id {
        Id::from_bytes(id.to_be_bytes())
    }

    fn entry(id: u128) -> QueueEntry {
        QueueEntry {
            entry_id: id_of(id).into(),
            track: ritornel_contract::TrackSummary {
                track_id: (Id::from_bytes((id + 100).to_be_bytes())).into(),
                recording_id: None,
                release_id: None,
                title: None,
                artist: None,
                album: None,
                disc_number: None,
                track_number: None,
                duration_ms: None,
                image_id: None,
                rating: None,
                loved: false,
            },
            failed_reason: None,
        }
    }

    fn ids(entries: &[QueueEntry]) -> Vec<u128> {
        entries
            .iter()
            .map(|entry| u128::from_be_bytes(*entry.entry_id.as_bytes()))
            .collect()
    }

    fn after(id: u128) -> QueuePlace {
        QueuePlace::After {
            entry_id: id_of(id).into(),
        }
    }

    #[test]
    fn what_is_moved_goes_straight_after_the_entry_it_is_dropped_under() {
        let entries: Vec<QueueEntry> = (1..=4).map(entry).collect();
        let one = |id: u128| [id_of(id)];
        assert_eq!(ids(&moved(&entries, &one(4), after(1), true)), [1, 4, 2, 3]);
        assert_eq!(ids(&moved(&entries, &one(1), after(3), true)), [2, 3, 1, 4]);
    }

    #[test]
    fn songs_dropped_below_the_list_go_to_the_end_past_what_the_card_has_not_read() {
        let entries: Vec<QueueEntry> = (1..=4).map(entry).collect();
        let one = |id: u128| [id_of(id)];
        assert_eq!(move_to(QueuePlace::End, &one(1)), Some(QueuePlace::End));
        assert_eq!(move_to(after(2), &one(1)), Some(after(2)));
        assert_eq!(move_to(QueuePlace::Next, &one(3)), Some(QueuePlace::Next));
        assert_eq!(move_to(after(1), &one(1)), None);
        // Shown at once: at the end of a card that holds all of Up next,
        // and gone from one that holds only its first entries.
        assert_eq!(
            ids(&moved(&entries, &one(2), QueuePlace::End, true)),
            [1, 3, 4, 2]
        );
        assert_eq!(
            ids(&moved(&entries, &one(2), QueuePlace::End, false)),
            [1, 3, 4]
        );
    }

    #[test]
    fn what_is_moved_goes_to_the_top_when_dropped_above_every_entry() {
        let entries: Vec<QueueEntry> = (1..=4).map(entry).collect();
        let one = [id_of(3)];
        assert_eq!(
            ids(&moved(&entries, &one, QueuePlace::Next, true)),
            [3, 1, 2, 4]
        );
    }

    #[test]
    fn a_click_on_the_stars_a_song_has_takes_them_away() {
        assert_eq!(clicked(3, None), Some(60));
        assert_eq!(clicked(3, Some(80)), Some(60));
        assert_eq!(clicked(3, Some(60)), None);
        // Three and a half stars show as four: the fourth is the lit one.
        assert_eq!(clicked(4, Some(70)), None);
        assert_eq!(clicked(3, Some(70)), Some(60));
    }

    #[gpui::test]
    fn what_fails_is_said_after_its_mark_and_the_hub_s_return_plainly(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let link = cx.update(crate::link::unlinked);
        let notices = gpui::AppContext::new(cx, |_| Notices::default());
        let player = gpui::AppContext::new(cx, |cx| Player::new(&link, notices.clone(), cx));
        let said = |cx: &mut gpui::TestAppContext| {
            notices.read_with(cx, |notices, _| {
                notices
                    .shown()
                    .map(|notice| (notice.text.to_string(), notice.mark))
            })
        };
        // Nothing is connected.
        player.update(cx, |player, cx| {
            player.set_shuffle(true, cx);
        });
        assert_eq!(
            said(cx),
            Some((
                "Not connected to the server".to_owned(),
                Some(Mark::here(Status::Fail))
            ))
        );

        let _runtime = crate::net::rt().enter();
        let restated = |answers, cx: &mut gpui::TestAppContext| {
            let (send, _calls) = mpsc::channel(1);
            let (_answers, receive) = mpsc::channel(1);
            let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
            let net = Arc::new(Net::satellite(client, answers));
            link.update(cx, |_, cx| cx.emit(LinkEvent::Restated(net)));
            said(cx)
        };
        assert_eq!(
            restated(false, cx),
            Some((
                "Can’t reach Studio Mac. Waiting for it to come back.".to_owned(),
                Some(Mark::away(Status::Need))
            ))
        );
        assert_eq!(
            restated(true, cx),
            Some(("Studio Mac is back.".to_owned(), None))
        );
    }

    #[test]
    fn a_place_out_of_reach_or_busy_waits_on_you_and_anything_else_failed() {
        let call = |code, why: Option<&str>| {
            let mut error = ritornel_contract::RpcError::new(code, "refused");
            if let Some(why) = why {
                error = error.with_detail("reason", why);
            }
            said(&Error::Call(Box::new(error))).map(|(mark, _)| mark)
        };
        assert_eq!(
            call(ErrorCode::Unavailable, Some("player_unreachable")),
            Some(Mark::away(Status::Need))
        );
        assert_eq!(
            call(ErrorCode::Unavailable, Some("player_busy")),
            Some(Mark::here(Status::Need))
        );
        for code in [
            ErrorCode::Unsupported,
            ErrorCode::Unavailable,
            ErrorCode::NotFound,
            ErrorCode::Internal,
        ] {
            assert_eq!(call(code, None), Some(Mark::here(Status::Fail)));
        }
        assert_eq!(call(ErrorCode::Conflict, None), None);
    }

    #[gpui::test]
    fn keyboard_rating_slider_clears_without_writing_loved_unrated_track(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{
            Context, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent, KeyUpEvent,
            Keystroke, ParentElement, PlatformInput, Render, Styled, VisualContext, Window, div,
            px, size,
        };

        cx.executor().allow_parking();
        let _runtime = crate::net::rt().enter();
        let (send, mut calls) = mpsc::channel::<String>(8);
        let (answers, receive) = mpsc::channel::<String>(8);
        let reply_on =
            |tx: &mpsc::Sender<String>, rpc: &str, rec_id: Id, rating: Option<u32>, rev: u64| {
                let v: serde_json::Value =
                    serde_json::from_str(rpc).unwrap_or_else(|e| unreachable!("rpc json: {e}"));
                let result = ritornel_contract::RatingSet {
                    receipt: ritornel_contract::Receipt::done(
                        Id::from_bytes([rev as u8; 16]).into(),
                        Some(rev),
                    ),
                    recording_id: rec_id.into(),
                    rating,
                };
                let msg = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": v.get("id"),
                    "result": result,
                })
                .to_string();
                let _ = tx.try_send(msg);
            };
        let reply = |rpc: &str, rec_id: Id, rating: Option<u32>, rev: u64| {
            reply_on(&answers, rpc, rec_id, rating, rev);
        };
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        let net = Arc::new(Net::satellite(client, true));
        let link = cx.update(crate::link::unlinked);
        let notices = gpui::AppContext::new(cx, |_| Notices::default());
        let player = gpui::AppContext::new(cx, |cx| Player::new(&link, notices, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Restated(net)));

        let rec = Id::from_bytes([42; 16]);
        struct Host {
            focus: FocusHandle,
            player: Entity<Player>,
            rec: Id,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let own = self.player.read(cx).own(self.rec, None, None);
                let shown = stars_of(own, true); // loved with no explicit rating => 5
                let rec = self.rec;
                div()
                    .id("rating-host")
                    .track_focus(&self.focus)
                    .size_full()
                    .on_key_down(|event: &KeyDownEvent, window, cx| {
                        if ritornel_ui::handle_tab_navigation(event, None, window, cx) {
                            cx.stop_propagation();
                        }
                    })
                    .child(crate::marks::stars(
                        "loved".into(),
                        shown,
                        None,
                        true,
                        14.,
                        cx,
                        |_, _, _, _| {},
                        move |host: &mut Self, action, cx| {
                            host.player
                                .update(cx, |p, cx| p.star(rec, None, None, true, action, cx));
                        },
                    ))
            }
        }

        let (_host, cx) = cx.add_window_view(|window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            Host {
                focus,
                player: player.clone(),
                rec,
            }
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(300.), px(100.)));
        assert!(cx.refresh().is_ok());

        let press = |cx: &mut gpui::VisualTestContext, spec: &'static str| {
            let keystroke =
                Keystroke::parse(spec).unwrap_or_else(|e| unreachable!("bad key {spec}: {e}"));
            cx.update(|window, cx| {
                let _ = window.dispatch_event(
                    PlatformInput::KeyDown(KeyDownEvent {
                        keystroke: keystroke.clone(),
                        is_held: false,
                        prefer_character_input: false,
                    }),
                    cx,
                );
                let _ = window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke }), cx);
            });
            assert!(cx.refresh().is_ok());
            cx.run_until_parked();
        };

        let recv_rpc = |cx: &mut gpui::VisualTestContext, calls: &mut mpsc::Receiver<String>| {
            let mut got = None;
            crate::places::tests::until(cx, "RPC received", |_| {
                got = calls.try_recv().ok();
                got.is_some()
            });
            got.unwrap_or_else(|| unreachable!("RPC received"))
        };

        // Focus the Rating slider on a loved, unrated track (shown == 5).
        press(cx, "tab");
        // Pressing Home (0) must NOT write a 100 rating; no RPC should be sent.
        press(cx, "home");
        assert_eq!(
            player.read_with(cx, |p, _| p.ratings_version()),
            0,
            "Home on loved unrated track must not write a rating"
        );
        assert!(calls.try_recv().is_err());

        // Pressing Left drops from 5 -> 4, writing rating = 80.
        press(cx, "left");
        assert_eq!(
            player.read_with(cx, |p, _| p.own(rec, None, None)),
            Some(80)
        );
        let set_rpc = recv_rpc(cx, &mut calls);
        assert!(set_rpc.contains("\"rating\":80"), "got {set_rpc}");
        reply(&set_rpc, rec, Some(80), 1);
        crate::places::tests::until(cx, "80 confirmed", |cx| {
            player.read_with(cx, |p, _| {
                p.rated.confirmed.get(&rec) == Some(&(1, Some(80)))
            })
        });

        // Now that an explicit rating exists (80), Home clears it explicitly (null).
        press(cx, "home");
        assert_eq!(player.read_with(cx, |p, _| p.own(rec, None, None)), None);
        let clear_rpc = recv_rpc(cx, &mut calls);
        assert!(clear_rpc.contains("\"rating\":null"), "got {clear_rpc}");
        reply(&clear_rpc, rec, None, 2);
        crate::places::tests::until(cx, "clear confirmed", |cx| {
            player.read_with(cx, |p, _| p.rated.confirmed.get(&rec) == Some(&(2, None)))
        });

        // Two rapid Increment steps on Some(70) (4 stars) before repaint must
        // set 100 ONCE and never toggle/erase back to null.
        let rec_b = Id::from_bytes([18; 16]);
        player.update(cx, |p, cx| {
            let inc = crate::marks::StarAction::Adjust(ritornel_ui::SliderChange::Step(1.));
            p.star(rec_b, Some(70), None, false, inc, cx);
            p.star(rec_b, Some(70), None, false, inc, cx);
        });
        assert_eq!(
            player.read_with(cx, |p, _| p.own(rec_b, Some(70), None)),
            Some(100)
        );
        let five_rpc = recv_rpc(cx, &mut calls);
        assert!(five_rpc.contains("\"rating\":100"), "got {five_rpc}");
        reply(&five_rpc, rec_b, Some(100), 3);
        crate::places::tests::until(cx, "five confirmed", |cx| {
            player.read_with(cx, |p, _| {
                p.rated.confirmed.get(&rec_b) == Some(&(3, Some(100)))
            })
        });
        assert!(
            calls.try_recv().is_err(),
            "second Increment at 5 stars must not erase rating"
        );

        // Three rapid Increment steps on Some(40) (2 stars) serialize and
        // coalesce per recording: first sends 60, holds 80/100 until 60 replies,
        // then sends the coalesced final 100 (strictly in order, never reversed).
        let rec_c = Id::from_bytes([19; 16]);
        player.update(cx, |p, cx| {
            let inc = crate::marks::StarAction::Adjust(ritornel_ui::SliderChange::Step(1.));
            p.star(rec_c, Some(40), None, false, inc, cx);
            p.star(rec_c, Some(40), None, false, inc, cx);
            p.star(rec_c, Some(40), None, false, inc, cx);
        });
        assert_eq!(
            player.read_with(cx, |p, _| p.own(rec_c, Some(40), None)),
            Some(100)
        );
        let first_c = recv_rpc(cx, &mut calls);
        assert!(first_c.contains("\"rating\":60"), "got {first_c}");
        assert!(
            calls.try_recv().is_err(),
            "follow-up writes must wait for in-flight RPC so they cannot race out of order"
        );
        reply(&first_c, rec_c, Some(60), 4);
        let second_c = recv_rpc(cx, &mut calls);
        assert!(second_c.contains("\"rating\":100"), "got {second_c}");
        reply(&second_c, rec_c, Some(100), 5);
        crate::places::tests::until(cx, "coalesced 100 confirmed", |cx| {
            player.read_with(cx, |p, _| {
                p.rated.confirmed.get(&rec_c) == Some(&(5, Some(100)))
            })
        });
        assert!(calls.try_recv().is_err(), "intermediate 80 was coalesced");

        // Loved track rated 5 (displays 0 stars): Decrement must NOT raise to 20.
        let rec_loved_low = Id::from_bytes([22; 16]);
        player.update(cx, |p, cx| {
            let dec = crate::marks::StarAction::Adjust(ritornel_ui::SliderChange::Step(-1.));
            p.star(rec_loved_low, Some(5), None, true, dec, cx);
        });
        assert_eq!(
            player.read_with(cx, |p, _| p.own(rec_loved_low, Some(5), None)),
            Some(5)
        );
        assert!(
            calls.try_recv().is_err(),
            "Left on loved track rated 5 must not raise to 20"
        );

        // Left/Decrement at 0 displayed stars on explicit rating 5 must NOT
        // clear; explicit Home (Set(0)) DOES clear it to null.
        let rec_d = Id::from_bytes([20; 16]);
        player.update(cx, |p, cx| {
            let dec = crate::marks::StarAction::Adjust(ritornel_ui::SliderChange::Step(-1.));
            p.star(rec_d, Some(5), None, false, dec, cx);
        });
        assert_eq!(
            player.read_with(cx, |p, _| p.own(rec_d, Some(5), None)),
            Some(5)
        );
        assert!(calls.try_recv().is_err(), "Left on rating 5 must not clear");
        player.update(cx, |p, cx| {
            let home = crate::marks::StarAction::Adjust(ritornel_ui::SliderChange::Set(0.));
            p.star(rec_d, Some(5), None, false, home, cx);
        });
        assert_eq!(
            player.read_with(cx, |p, _| p.own(rec_d, Some(5), None)),
            None
        );
        let cleared_low = recv_rpc(cx, &mut calls);
        assert!(
            cleared_low.contains("\"rating\":null"),
            "Home must clear explicit 0..=9 rating, got {cleared_low}"
        );

        // Loved track rated 20 (1 star): two Decrement steps clamp at 1 star
        // (never clearing to 5 and raising to 80); explicit Home clears to null.
        let rec_e = Id::from_bytes([21; 16]);
        player.update(cx, |p, cx| {
            let dec = crate::marks::StarAction::Adjust(ritornel_ui::SliderChange::Step(-1.));
            p.star(rec_e, Some(20), None, true, dec, cx);
            p.star(rec_e, Some(20), None, true, dec, cx);
        });
        assert_eq!(
            player.read_with(cx, |p, _| p.own(rec_e, Some(20), None)),
            Some(20)
        );
        assert!(
            calls.try_recv().is_err(),
            "Left on loved 1-star track must stay at 20, not clear/jump to 80"
        );
        player.update(cx, |p, cx| {
            let home = crate::marks::StarAction::Adjust(ritornel_ui::SliderChange::Set(0.));
            p.star(rec_e, Some(20), None, true, home, cx);
        });
        assert!(recv_rpc(cx, &mut calls).contains("\"rating\":null"));

        // Stale reply from an old connection after reconnect must NOT drop a
        // queued edit or in-flight state on the new connection.
        let rec_reconn = Id::from_bytes([23; 16]);
        player.update(cx, |p, cx| p.rate(rec_reconn, Some(40), cx));
        let old_rpc = recv_rpc(cx, &mut calls);
        let (send2, mut calls2) = mpsc::channel::<String>(8);
        let (answers2, receive2) = mpsc::channel::<String>(8);
        let net2 = Arc::new(Net::satellite(
            Arc::new(ritornel_client::Client::over_memory(send2, receive2)),
            true,
        ));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(net2)));
        // Drain the initial playback.get triggered by LinkEvent::Connected.
        let init_rpc = recv_rpc(cx, &mut calls2);
        assert!(init_rpc.contains("playback.get"), "got {init_rpc}");
        player.update(cx, |p, cx| {
            p.rate(rec_reconn, Some(60), cx);
            p.rate(rec_reconn, Some(80), cx);
        });
        let new_first = recv_rpc(cx, &mut calls2);
        assert!(new_first.contains("\"rating\":60"), "got {new_first}");
        // Deliver the stale reply from the old connection while new_first is in flight.
        reply(&old_rpc, rec_reconn, Some(40), 1);
        cx.run_until_parked();
        assert_eq!(
            player.read_with(cx, |p, _| p.own(rec_reconn, None, None)),
            Some(80),
            "stale old-session reply must not clear new session's queued edit"
        );
        assert!(
            calls2.try_recv().is_err(),
            "stale old-session reply must not release new session's in-flight lock"
        );
        reply_on(&answers2, &new_first, rec_reconn, Some(60), 1);
        let new_second = recv_rpc(cx, &mut calls2);
        assert!(new_second.contains("\"rating\":80"), "got {new_second}");
    }

    #[gpui::test]
    fn read_only_session_ignores_star_ratings(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let _runtime = crate::net::rt().enter();
        let (send, mut calls) = mpsc::channel::<String>(8);
        let (_answers, receive) = mpsc::channel::<String>(8);
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        let mut net = Net::satellite(Arc::clone(&client), true);
        net.changes_library = false;
        let link = cx.update(crate::link::unlinked);
        let player = gpui::AppContext::new(cx, |cx| Player::unheard(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Restated(Arc::new(net))));

        let rec = Id::from_bytes([77; 16]);
        assert!(!player.read_with(cx, |p, _| p.can_rate()));
        player.update(cx, |p, cx| {
            p.rate(rec, Some(80), cx);
            p.star(
                rec,
                None,
                None,
                false,
                crate::marks::StarAction::Click(4),
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(player.read_with(cx, |p, _| p.ratings_version()), 0);
        assert_eq!(player.read_with(cx, |p, _| p.own(rec, None, None)), None);
        assert!(calls.try_recv().is_err());

        // Restating with library:write re-enables rating.
        let writable = Arc::new(Net::satellite(client, true));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Restated(writable)));
        assert!(player.read_with(cx, |p, _| p.can_rate()));
    }

    use crate::places::tests::{Answers, Asked, Gate, LIVING_ROOM, Rig, place, until};
    use gpui::TestAppContext;
    use ritornel_contract::{Event, PlaybackEvent, PlayerId, RpcError, ServerRole};
    use serde_json::{Value, json};

    /// A player on a server that answers its first sound set only when let go.
    struct Slow {
        rig: Rig,
        asked: Asked,
        first: Gate,
    }

    impl Slow {
        /// `refused` of the sound sets, by their number, are refused.
        fn connect(refused: &[usize], cx: &mut TestAppContext) -> Self {
            let mut planned = vec![(
                "players.list".to_owned(),
                Ok(json!({ "players": [place(LIVING_ROOM, "Living Room", false, true)] })),
            )];
            for revision in 1..=4 {
                let mut state = crate::places::tests::state(0.9);
                state.revision = revision;
                planned.push(("playback.get".to_owned(), Ok(json!(state))));
            }
            for nth in 0..8 {
                let answer = if refused.contains(&nth) {
                    Err(RpcError::new(ErrorCode::Unavailable, "out of reach"))
                } else {
                    Ok(json!({
                        "commandId": ritornel_contract::CommandId::from(id_of(1)),
                        "status": "done",
                        "queueRevision": 1,
                    }))
                };
                planned.push(("playback.set".to_owned(), answer));
            }
            let first = Gate::on("playback.set", 0);
            let answers = Answers::new(std::sync::Mutex::new(planned.into()));
            let (client, asked) = crate::places::tests::scripted(answers, [&first]);
            let rig = crate::places::tests::rig(cx, None);
            let net = Net::test_session(client, ServerRole::Hub).with_players();
            crate::places::tests::connect(&rig, net, cx);
            until(cx, "read the player", |cx| {
                crate::places::tests::listed(&rig, cx)
            });
            Self { rig, asked, first }
        }

        fn set(&self, levels: &[f64], cx: &mut TestAppContext) {
            self.rig.player.update(cx, |player, cx| {
                for level in levels {
                    player.set_volume(*level, cx);
                }
            });
        }

        fn mute(&self, muted: bool, cx: &mut TestAppContext) {
            let player = &self.rig.player;
            player.update(cx, |player, cx| player.set_muted(muted, cx));
        }

        /// The sets heard for `place`, once there are `count` of them: a level, or none for muting.
        fn heard(
            &self,
            place: Option<Id>,
            count: usize,
            cx: &mut TestAppContext,
        ) -> Vec<Option<f64>> {
            let of = |sets: Vec<Value>| -> Vec<_> {
                let place = place.map_or(Value::Null, |id| json!(PlayerId::from(id)));
                sets.iter()
                    .filter(|set| set["playerId"] == place)
                    .map(|set| set["volume"].as_f64())
                    .collect()
            };
            until(cx, "heard the sets", |_| {
                of(self.asked.of("playback.set")).len() >= count
            });
            of(self.asked.of("playback.set"))
        }

        /// The level that stands once every set to the place played on is answered: none if
        /// the last was refused.
        fn answered(&self, cx: &mut TestAppContext) -> Option<f64> {
            let player = &self.rig.player;
            until(cx, "heard back from the place", |cx| {
                player.read_with(cx, |player, _| player.sounds_unanswered == 0)
            });
            player.read_with(cx, |player, _| player.volume_set?.volume)
        }

        /// What is shown once the place reports `volume`.
        fn shown_after(&self, volume: f64, revision: u64, cx: &mut TestAppContext) -> Option<f64> {
            let mut state = crate::places::tests::state(volume);
            state.revision = revision;
            let player_id = None;
            let report = Event::Playback(Box::new(PlaybackEvent { player_id, state }));
            let link = &self.rig.link;
            link.update(cx, |_, cx| cx.emit(LinkEvent::Server(report)));
            self.shown(cx)
        }

        fn shown(&self, cx: &mut TestAppContext) -> Option<f64> {
            let player = &self.rig.player;
            player.read_with(cx, |player, _| {
                player.state.as_ref().map(|state| state.volume)
            })
        }
    }

    #[gpui::test]
    fn levels_waiting_for_a_slow_answer_give_way_to_the_newest(cx: &mut TestAppContext) {
        let slow = Slow::connect(&[], cx);
        slow.set(&[0.1, 0.2, 0.3, 0.4], cx);
        assert_eq!(slow.heard(None, 1, cx), [Some(0.1)]);
        // Late word of the first leaves the slider alone, and a pause waits for no level.
        assert_eq!(slow.shown_after(0.1, 10, cx), Some(0.4));
        slow.rig.player.update(cx, |player, cx| player.toggle(cx));
        until(cx, "paused", |_| {
            !slow.asked.of("playback.pause").is_empty()
        });
        assert_eq!(slow.heard(None, 1, cx), [Some(0.1)]);

        slow.first.release();
        assert_eq!(slow.heard(None, 2, cx), [Some(0.1), Some(0.4)]);
        assert_eq!(slow.answered(cx), Some(0.4));
        slow.set(&[0.5], cx);
        assert_eq!(slow.heard(None, 3, cx), [Some(0.1), Some(0.4), Some(0.5)]);
    }

    #[gpui::test]
    fn muting_keeps_its_place_among_levels(cx: &mut TestAppContext) {
        let slow = Slow::connect(&[], cx);
        slow.set(&[0.1, 0.2, 0.3], cx);
        slow.mute(true, cx);
        slow.set(&[0.4, 0.5], cx);
        slow.mute(true, cx);
        slow.mute(false, cx);
        slow.first.release();
        assert_eq!(
            slow.heard(None, 6, cx),
            [Some(0.1), Some(0.3), None, Some(0.5), None, None]
        );
        let sets = slow.asked.of("playback.set");
        let muted: Vec<_> = sets.iter().map(|set| set["muted"].as_bool()).collect();
        let expected = [false, false, true, false, true, false];
        assert_eq!(muted, expected.map(Some));
    }

    #[gpui::test]
    fn last_level_is_sent_after_an_earlier_one_fails(cx: &mut TestAppContext) {
        let slow = Slow::connect(&[0], cx);
        slow.set(&[0.1, 0.2, 0.3], cx);
        slow.first.release();
        assert_eq!(slow.heard(None, 2, cx), [Some(0.1), Some(0.3)]);
        assert_eq!(slow.answered(cx), Some(0.3));
    }

    #[gpui::test]
    fn last_level_refused_shows_the_places_own(cx: &mut TestAppContext) {
        let slow = Slow::connect(&[1], cx);
        slow.set(&[0.1, 0.2, 0.3], cx);
        slow.first.release();
        assert_eq!(slow.heard(None, 2, cx), [Some(0.1), Some(0.3)]);
        until(cx, "showed the place's level again", |cx| {
            slow.shown(cx) == Some(0.9)
        });
    }

    #[gpui::test]
    fn levels_of_two_places_do_not_displace_each_other(cx: &mut TestAppContext) {
        let slow = Slow::connect(&[], cx);
        slow.set(&[0.1, 0.2, 0.3], cx);
        let player = slow.rig.player.clone();
        player.update(cx, |player, cx| player.retarget(Some(LIVING_ROOM), cx));
        until(cx, "read the living room", |cx| slow.shown(cx).is_some());
        slow.set(&[0.7], cx);
        assert_eq!(slow.heard(Some(LIVING_ROOM), 1, cx), [Some(0.7)]);
        // The place left still gets the last level set there.
        slow.first.release();
        assert_eq!(slow.heard(None, 2, cx), [Some(0.1), Some(0.3)]);
        assert_eq!(slow.heard(Some(LIVING_ROOM), 1, cx), [Some(0.7)]);
        assert_eq!(slow.answered(cx), Some(0.7));
    }
}
