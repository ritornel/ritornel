//! The player with a fake renderer, both stores in memory and clocks the
//! test moves: the queue, the session, what every listen records, the
//! crash, and delivery to history. The catalog is a few invented tracks
//! written straight into the library. See docs/internals/playback.md and
//! docs/internals/history.md.

use ritornel_store::{InvalidationSet, WriteScope};
mod catalog_reads;
mod external;

use std::sync::Arc;

use ritornel_domain::history::{ContextKind, EndReason};
use ritornel_history::{History, PlayRow};
use ritornel_store::{Command, Fingerprint, Id, LibraryStore, ServerIdentity, WriteRequest};
use rusqlite::OptionalExtension;

use super::Catalog;
use super::player::{Direction, PlayTracks, Player, PlayerSetup, Request, Status};
use super::renderer::fake::Fake;
use super::store::{
    Staged, close_crashed_listens, due_deliveries, outbox_listens, playback_session, queue,
    staged_listen, undelivered_listens,
};
use super::{
    CapturePlayedVia, Clock, DeliveryOutcome, Destination, ServerStore, deliver_listens_to,
    forget_superseded_resumes,
};
pub(crate) use crate::test_helpers::{ALBUM, Track};

pub(crate) fn catalog(library: &LibraryStore, server: Id, tracks: &[Track]) -> (Vec<Id>, Vec<i64>) {
    crate::test_helpers::try_catalog(library, server, tracks).unwrap()
}
use crate::testing::{CountingEntropy, FixedClock};
use crate::timekeeping::fixed::FixedTimekeeper;

/// 2026-11-15 21:00:00 UTC: 16:00 in New York.
const T0: i64 = 1_794_776_400_000;
const ROOT: &str = "/invented/music";

/// The boot of the machine the fixed timekeeper starts in.
const MACHINE_BOOT: Id = Id::from_bytes([0xba; 16]);

fn id(byte: u8) -> Id {
    Id::from_bytes([byte; 16])
}

fn copy_database(from: &std::path::Path, to: &std::path::Path) {
    let source = rusqlite::Connection::open(from).unwrap();
    source
        .execute("VACUUM INTO ?1", [to.to_str().unwrap()])
        .unwrap();
}

/// The library as a satellite's player reads it: each appearance in `away`
/// has only a copy elsewhere, to be fetched before it plays, until it is
/// taken out of `away`.
pub(crate) struct Away<'a> {
    library: &'a LibraryStore,
    away: &'a std::collections::HashSet<Id>,
    /// The copies the player said it could not play.
    blamed: std::sync::Mutex<Vec<(Id, i64)>>,
}

impl<'a> Away<'a> {
    pub(crate) fn new(library: &'a LibraryStore, away: &'a std::collections::HashSet<Id>) -> Self {
        Self {
            library,
            away,
            blamed: Default::default(),
        }
    }
}

impl Catalog for Away<'_> {
    fn track(&self, appearance: Id) -> Result<Option<super::TrackDisplay>, crate::Error> {
        self.library.track(appearance)
    }

    fn tracks(&self, appearances: &[Id]) -> Result<Vec<Option<super::TrackDisplay>>, crate::Error> {
        self.library.tracks(appearances)
    }

    fn copies(&self, appearance: Id, server: Id) -> Result<Vec<super::Copy>, crate::Error> {
        let copies = self.library.copies(appearance, server)?;
        if !self.away.contains(&appearance) {
            return Ok(copies);
        }
        Ok(copies
            .into_iter()
            .map(|copy| {
                super::Copy::elsewhere(
                    copy.source_item(),
                    copy.revision_number(),
                    copy.asset(),
                    copy.duration_ms(),
                )
            })
            .collect())
    }

    fn could_not_play(&self, source_item: Id, revision_number: i64) {
        self.blamed
            .lock()
            .unwrap()
            .push((source_item, revision_number));
    }

    fn first_listener(&self) -> Result<Option<Id>, crate::Error> {
        self.library.first_listener()
    }

    fn unknown_appearance(&self, appearances: &[Id]) -> Result<Option<Id>, crate::Error> {
        self.library.unknown_appearance(appearances)
    }

    fn said_again(&self, track: &mut super::TrackDisplay) -> Result<(), crate::Error> {
        self.library.said_again(track)
    }

    fn release_tracks(
        &self,
        release: Id,
    ) -> Result<Option<Vec<super::TrackDisplay>>, crate::Error> {
        self.library.release_tracks(release)
    }
}

/// Everything a player test needs: the stores, the renderer, the clocks.
struct Rig {
    /// The playing server's wall clock.
    clock: Arc<FixedClock>,
    /// The hub's clock: the library's.
    hub_clock: Arc<FixedClock>,
    keeper: Arc<FixedTimekeeper>,
    entropy: Arc<CountingEntropy>,
    server: ServerStore,
    library: LibraryStore,
    /// The tracks whose masters are elsewhere, as a satellite's not yet
    /// pulled are: see [`Away`].
    away: std::collections::HashSet<Id>,
    identity: ServerIdentity,
    fake: Fake,
    player: Player,
    /// This run of the server.
    run: Id,
    tracks: Vec<Id>,
    items: Vec<i64>,
    next_command: u8,
    /// How long the output plays on during each call to it: see [`Rig::busy`].
    busy: u64,
    /// Each track the player said began to be heard, and its length.
    began: Vec<(Id, i64)>,
}

fn setup(
    identity: &ServerIdentity,
    run: Id,
    clock: &Arc<FixedClock>,
    keeper: &Arc<FixedTimekeeper>,
    entropy: &Arc<CountingEntropy>,
) -> PlayerSetup {
    PlayerSetup {
        server_id: identity.server_id,
        player_id: identity.server_id,
        device: None,
        platform: Some(crate::current_platform()),
        run,
        clock: clock.clone(),
        timekeeper: keeper.clone(),
        entropy: entropy.clone(),
        checkpoint_every_ms: super::CHECKPOINT_EVERY_MS,
        close_output_after_ms: super::CLOSE_OUTPUT_AFTER_MS,
    }
}

impl Rig {
    fn new() -> Self {
        Self::with_server(|clock, entropy| ServerStore::open_in_memory(clock, entropy))
    }

    /// With `server.db` at `path`, which a backup can copy.
    fn on_disk(path: &std::path::Path) -> Self {
        Self::with_server(|clock, entropy| ServerStore::open(path, clock, entropy))
    }

    fn with_server<F>(open: F) -> Self
    where
        F: FnOnce(Arc<FixedClock>, Arc<CountingEntropy>) -> Result<ServerStore, crate::Error>,
    {
        let clock = Arc::new(FixedClock::at(T0));
        let hub_clock = Arc::new(FixedClock::at(T0));
        let keeper = Arc::new(FixedTimekeeper::new(1_000_000, Some("America/New_York")));
        let entropy = Arc::new(CountingEntropy::default());
        let server = open(clock.clone(), entropy.clone()).unwrap();
        let (identity, _) = server.ensure_identity("desk").unwrap();
        let (library, _) = LibraryStore::create_in_memory(
            &identity,
            WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            hub_clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        server.claim_library(library.library_id()).unwrap();
        server.add_root("music", ROOT).unwrap();
        let (tracks, items) = catalog(&library, identity.server_id, &ALBUM);
        let fake = Fake::default();
        fake.clocked(keeper.clone());
        for track in &ALBUM {
            fake.track(
                format!("{ROOT}/{}", track.file),
                u64::try_from(track.length_ms).unwrap(),
            );
        }
        let run = id(0xb0);
        let (player, crashed) = Player::restore(
            setup(&identity, run, &clock, &keeper, &entropy),
            fake.renderer(),
            &server,
            Some(&library),
        )
        .unwrap();
        assert!(crashed.is_empty());
        Self {
            clock,
            hub_clock,
            keeper,
            entropy,
            server,
            library,
            away: std::collections::HashSet::new(),
            identity,
            fake,
            player,
            run,
            tracks,
            items,
            next_command: 0,
            busy: 0,
            began: Vec::new(),
        }
    }

    /// Keeps what the player said began.
    fn note(&mut self, events: &[super::PlayerEvent]) {
        for event in events {
            if let super::PlayerEvent::Began {
                appearance,
                duration_ms,
            } = event
            {
                self.began.push((*appearance, *duration_ms));
            }
        }
    }

    /// Ticks the player and keeps what it said began.
    fn tick(&mut self) {
        let catalog = Away::new(&self.library, &self.away);
        let events = self.player.tick(&self.server, Some(&catalog)).unwrap();
        self.note(&events);
    }

    fn request(&mut self, method: &'static str) -> Request {
        self.next_command += 1;
        Request {
            command: Command {
                id: Id::from_bytes([self.next_command; 16]),
                fingerprint: Fingerprint::of(method, &[self.next_command]),
            },
            method,
            answer: Box::new(|summary| format!("{}", summary.queue_revision)),
        }
    }

    /// Lets `ms` pass, a second at a time, ticking the player after each.
    fn pass(&mut self, ms: i64) {
        let mut left = ms;
        while left > 0 {
            let step = left.min(1000);
            self.fake.advance(u64::try_from(step).unwrap());
            self.clock.set(self.clock.now_ms() + step);
            self.hub_clock.set(self.hub_clock.now_ms() + step);
            self.keeper.advance(step);
            self.tick();
            left -= step;
        }
    }

    /// Lets `ms` pass with the output stopped: a pause.
    fn wait(&mut self, ms: i64) {
        self.clock.set(self.clock.now_ms() + ms);
        self.hub_clock.set(self.hub_clock.now_ms() + ms);
        self.keeper.advance(ms);
        self.tick();
    }

    fn play(&mut self, start: usize) {
        self.play_as(start, (ContextKind::Album, Some(id(0xa1))));
    }

    fn play_as(&mut self, start: usize, context: (ContextKind, Option<Id>)) {
        let request = self.request("playback.play");
        let what = PlayTracks {
            tracks: self.tracks.clone(),
            start: Some(start),
            context,
            actor: self.server.local_session().unwrap(),
            shuffle: None,
            known: false,
        };
        let catalog = Away::new(&self.library, &self.away);
        let done = self
            .player
            .play(request, what, &self.server, Some(&catalog))
            .unwrap();
        self.note(&done.events);
        // The first frames are heard on the next tick.
        self.tick();
    }

    fn pause(&mut self) {
        let request = self.request("playback.pause");
        let done = self.player.pause(request, &self.server).unwrap();
        self.note(&done.events);
    }

    fn resume(&mut self) {
        let request = self.request("playback.resume");
        let done = self
            .player
            .resume(
                request,
                &self.server,
                Some(&Away::new(&self.library, &self.away)),
            )
            .unwrap();
        self.note(&done.events);
        self.tick();
    }

    fn entry(&self) -> Id {
        self.player.state().current.unwrap().entry_id
    }

    fn seek(&mut self, position_ms: i64) {
        let request = self.request("playback.seek");
        let entry = self.entry();
        let catalog = Away::new(&self.library, &self.away);
        let done = self
            .player
            .seek(request, entry, position_ms, &self.server, Some(&catalog))
            .unwrap();
        self.note(&done.events);
    }

    fn skip(&mut self, direction: Direction) {
        let request = self.request("playback.skip");
        let entry = self.entry();
        let done = self
            .player
            .skip(
                request,
                entry,
                direction,
                &self.server,
                Some(&Away::new(&self.library, &self.away)),
            )
            .unwrap();
        self.note(&done.events);
        self.tick();
    }

    /// The listens staged now, oldest first.
    fn staged(&self) -> Vec<Staged> {
        let ids: Vec<[u8; 16]> = self
            .server
            .read(|connection| {
                let mut statement = connection
                    .prepare("SELECT observation_uuid FROM observation_outbox ORDER BY id")?;
                let rows = statement.query_map([], |row| row.get(0))?;
                Ok(rows.collect::<Result<_, _>>()?)
            })
            .unwrap();
        ids.into_iter()
            .map(|listen| {
                staged_listen(&self.server, Id::from_bytes(listen))
                    .unwrap()
                    .unwrap()
            })
            .collect()
    }

    fn session_position(&self) -> i64 {
        playback_session(&self.server, self.identity.server_id)
            .unwrap()
            .position_ms
    }

    /// The queue in queue order: each entry, its track and why it failed.
    fn queue(&self) -> Vec<(Id, Id, Option<String>)> {
        self.player
            .window(super::Order::Queue, 0, usize::MAX)
            .entries
    }

    fn stamps(&self) -> ritornel_history::SendStamps {
        ritornel_history::SendStamps {
            sent_at_ms: self.clock.now_ms(),
            sent_mono_ms: crate::timekeeping::Timekeeper::mono_ms(&*self.keeper),
            sent_boot: crate::timekeeping::clock_boot(&*self.keeper, self.run),
        }
    }

    /// Delivers every staged listen that has ended to the library.
    fn deliver(&self) -> super::Delivered {
        let stamps = self.stamps();
        deliver_to_history(
            &self.server,
            &self.library,
            &*self.clock,
            &|| stamps,
            &|| Ok(()),
        )
        .unwrap()
    }

    fn plays(&self) -> Vec<PlayRow> {
        let history = History::new(&self.library);
        let listener = history.default_listener().unwrap().unwrap();
        let mut plays = history.recent_plays(listener, 100, None).unwrap();
        plays.reverse();
        plays
    }

    /// Makes every write of `server.db` that `when` names fail until
    /// [`heal`](Self::heal), as a full disk would: a trigger on the
    /// writer's own connection.
    fn break_writes(&self, when: &str) {
        let sql = format!(
            "CREATE TEMP TRIGGER injected {when} \
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END;"
        );
        self.server
            .transact(move |transaction, _, _| Ok(transaction.execute_batch(&sql)?))
            .unwrap();
    }

    fn heal(&self) {
        self.server
            .transact(|transaction, _, _| {
                Ok(transaction.execute_batch("DROP TRIGGER temp.injected")?)
            })
            .unwrap();
    }

    /// The server restarts: a new run, from what `server.db` holds, on the
    /// same boot of the machine unless the test reboots the timekeeper. A
    /// crash is a restart with nothing closed first.
    fn restart(&mut self, run: u8) -> Vec<Id> {
        self.run = id(run);
        self.fake = Fake::default();
        self.fake.clocked(self.keeper.clone());
        for track in &ALBUM {
            self.fake.track(
                format!("{ROOT}/{}", track.file),
                u64::try_from(track.length_ms).unwrap(),
            );
        }
        let (player, crashed) = Player::restore(
            setup(
                &self.identity,
                self.run,
                &self.clock,
                &self.keeper,
                &self.entropy,
            ),
            self.fake.renderer(),
            &self.server,
            Some(&self.library),
        )
        .unwrap();
        self.player = player;
        crashed
    }
}

#[test]
fn a_listen_of_40_percent_is_stored_and_does_not_count_and_one_of_60_percent_counts() {
    let mut rig = Rig::new();
    rig.play(0);
    // 40% of the first track, a 4:00 one, then next.
    rig.pass(96_000);
    rig.skip(Direction::Next);
    // 60% of the second, a 5:00 one, then next.
    rig.pass(180_000);
    rig.skip(Direction::Next);
    rig.pause();
    let delivered = rig.deliver();
    assert_eq!(delivered.delivered.len(), 2);
    let plays = rig.plays();
    assert_eq!(plays.len(), 2);
    assert_eq!(
        (
            plays[0].played_ms,
            plays[0].counts,
            plays[0].outcome.as_str()
        ),
        (Some(96_000), false, "skipped")
    );
    assert_eq!(
        (
            plays[1].played_ms,
            plays[1].counts,
            plays[1].outcome.as_str()
        ),
        (Some(180_000), true, "listened")
    );
    assert_eq!(plays[0].title.as_deref(), Some("Paper Kites"));
    assert_eq!(plays[0].artist.as_deref(), Some("Moss Arcade"));
    assert_eq!(plays[0].album.as_deref(), Some("Tin Weather"));
    // Delivered, the rows in server.db are gone.
    assert!(rig.staged().iter().all(|staged| staged.ended.is_none()));
    assert_eq!(undelivered_listens(&rig.server).unwrap(), 0);
}

#[test]
fn a_track_of_30_seconds_or_less_played_whole_does_not_count_and_the_album_plays_on() {
    let mut rig = Rig::new();
    rig.play(2);
    rig.pass(25_000);
    // The interlude ended and the next track began on its own.
    rig.pass(1_000);
    let staged = rig.staged();
    assert_eq!(staged.len(), 2);
    let ended = staged[0].ended.as_ref().unwrap();
    assert_eq!(ended.end_reason.as_str(), "finished");
    assert_eq!(staged[0].heard.played_ms, 25_000);
    assert_eq!(staged[1].started.start_reason.as_str(), "auto_advance");
    rig.deliver();
    let plays = rig.plays();
    assert_eq!(
        (plays[0].counts, plays[0].outcome.as_str()),
        (false, "partial")
    );
}

#[test]
fn the_recording_example_pause_seek_and_next_with_its_checkpoints_and_its_crash() {
    // Recording a 4:00 track queued from an album, with checkpoints every 5 s,
    // a pause, a seek, and a skip. Times below are minutes after 21:00:00.
    let mut rig = Rig::new();
    rig.play(0);
    // Written once its first frame is heard, dated then, with what was
    // heard by the time the player took it in.
    rig.pass(1_000);
    let [first] = rig.staged().try_into().unwrap();
    assert_eq!(first.heard.played_ms, 1_000);
    assert_eq!(first.started.started_at_ms, T0);
    assert_eq!(first.started.context_kind.as_str(), "album");
    assert_eq!(first.started.context_uuid, Some(id(0xa1)));
    assert_eq!(first.started.zone_name.as_deref(), Some("America/New_York"));
    // The machine's boot, which its monotonic clock counts from.
    assert_eq!(first.started.boot, MACHINE_BOOT);
    assert_eq!(first.started.played_on_server, rig.identity.server_id);
    assert_eq!(first.started.start_reason.as_str(), "user_pick");
    // Checkpoints every five seconds from the first frame.
    rig.pass(11_000);
    assert_eq!(rig.staged()[0].heard.played_ms, 10_000);
    // 21:00:40 pause.
    rig.pass(28_000);
    rig.pause();
    let paused = &rig.staged()[0];
    assert_eq!(
        (paused.heard.played_ms, paused.heard.pause_count),
        (40_000, 1)
    );
    // Five paused minutes add nothing.
    rig.wait(300_000);
    rig.resume();
    assert_eq!(rig.staged()[0].heard.played_ms, 40_000);
    // 21:06:00: twenty seconds later, seek to 3:00.
    rig.pass(20_000);
    rig.seek(180_000);
    let sought = &rig.staged()[0];
    assert_eq!(
        (sought.heard.played_ms, sought.heard.seek_count),
        (60_000, 1)
    );
    // Had the server died at 21:06:11, the row would hold the checkpoint of
    // 21:06:10: 70,000.
    rig.pass(11_000);
    assert_eq!(rig.staged()[0].heard.played_ms, 70_000);
    assert_eq!(rig.session_position(), 190_000);
    // 21:06:12 next.
    rig.pass(1_000);
    rig.skip(Direction::Next);
    let done = &rig.staged()[0];
    let ended = done.ended.as_ref().unwrap();
    assert_eq!(done.heard.played_ms, 72_000);
    assert_eq!(done.heard.max_position_ms, 192_000);
    assert_eq!(ended.end_reason.as_str(), "next");
    assert_eq!(ended.end_position_ms, 192_000);
    assert_eq!(done.heard.ranges_json, "[[0,60000],[180000,192000]]");
}

#[test]
fn a_crash_at_2_40_with_a_checkpoint_at_2_35_is_closed_as_a_crash_and_resumed_as_one_play() {
    // A 5:00 track crashes at 2:40 after a 2:35 checkpoint and resumes as one
    // play.
    let mut rig = Rig::new();
    rig.play(1);
    rig.pass(159_000);
    let started_at = rig.staged()[0].started.started_at_ms;
    assert_eq!(started_at, T0);
    assert_eq!(rig.staged()[0].heard.played_ms, 155_000);
    // The server dies at 2:40, a second later, before its next
    // checkpoint. Nothing is closed.
    rig.fake.advance(1_000);
    let crashed_at = rig.clock.now_ms() + 1_000;
    rig.clock.set(crashed_at + 30_000);
    rig.hub_clock.set(crashed_at + 30_000);
    // The machine's clock ran on through the restart.
    rig.keeper.advance(31_000);
    let crashed = rig.restart(0xb1);
    assert_eq!(crashed.len(), 1);
    // The queue and the position are back, and nothing plays.
    let state = rig.player.state();
    assert_eq!(state.status, Status::Paused);
    assert_eq!(state.current.as_ref().unwrap().index, 1);
    assert_eq!(state.position_ms, 155_000);
    assert!(!rig.fake.playing());
    // Listen 1 is closed as a crash with what its last checkpoint saved:
    // five seconds at most are lost.
    let closed = &rig.staged()[0];
    let ended = closed.ended.as_ref().unwrap();
    assert_eq!(ended.end_reason.as_str(), "crash");
    assert_eq!(closed.heard.played_ms, 155_000);
    assert_eq!(ended.end_position_ms, 155_000);
    // It ended, as far as anything says, at its last checkpoint.
    assert_eq!(ended.ended_at_ms, T0 + 155_000);
    // The next run delivers it.
    assert_eq!(rig.deliver().delivered, [closed.started.listen_id]);

    // The track resumes and finishes: listen 2 is 145 seconds and
    // continues listen 1, even though listen 1 has been delivered.
    rig.resume();
    rig.pass(1_000);
    let resumed = rig.staged()[0].clone();
    assert_eq!(resumed.started.start_reason.as_str(), "resume");
    assert_eq!(resumed.started.continues, Some(closed.started.listen_id));
    assert_eq!(resumed.started.start_position_ms, 155_000);
    assert_eq!(rig.fake.loads().last().unwrap().1, 155_000);
    rig.pass(144_000);
    rig.deliver();
    let plays = rig.plays();
    let play = plays
        .iter()
        .find(|play| play.listens.len() == 2)
        .expect("one play with both listens");
    assert_eq!(play.played_ms, Some(300_000));
    assert!(play.counts);
    assert_eq!(play.at_ms, Some(started_at));
    assert_eq!(play.listens[0].end_reason, "crash");
    assert_eq!(play.listens[1].start_reason, "resume");
    // The next track began on its own: a play of its own, not this one's.
    assert!(
        plays
            .iter()
            .all(|other| other.play_id == play.play_id || other.listens.len() == 1)
    );
}

impl Rig {
    /// The server restarts on `copy` beside the library as it now is, as a
    /// hub restored from a backup does. Returns the resumes forgotten.
    fn restore(&mut self, copy: &std::path::Path, run: u8) -> Vec<Id> {
        self.server = ServerStore::open(copy, self.clock.clone(), self.entropy.clone()).unwrap();
        close_crashed_listens(&self.server).unwrap();
        let forgotten = forget_resumes_in(&self.server, &self.library).unwrap();
        self.restart(run);
        forgotten
    }
}

fn deliver_to_history(
    server: &ServerStore,
    library: &LibraryStore,
    clock: &dyn Clock,
    stamps: &dyn Fn() -> ritornel_history::SendStamps,
    before_forget: &dyn Fn() -> Result<(), crate::Error>,
) -> Result<super::Delivered, crate::Error> {
    let history = History::new(library);
    deliver_listens_to(
        server,
        &Destination {
            library: library.library_id(),
            ingest: &|record| match history.ingest_listen(record, stamps(), None)? {
                ritornel_history::Ingested::Stored(_) => Ok(DeliveryOutcome::Stored),
                ritornel_history::Ingested::Duplicate => Ok(DeliveryOutcome::Duplicate),
                ritornel_history::Ingested::Conflict => Ok(DeliveryOutcome::Conflict),
            },
        },
        clock,
        before_forget,
        super::MAX_BACKOFF_MS,
        &|| false,
    )
}

fn forget_resumes_in(
    server: &ServerStore,
    library: &LibraryStore,
) -> Result<Vec<Id>, crate::Error> {
    let history = History::new(library);
    forget_superseded_resumes(server, &|record| history.holds_another_record(record))
}

#[test]
fn a_listen_finished_between_the_snapshots_of_a_backup_takes_no_play_after_a_restore() {
    // `server.db` is copied ten seconds into a 4:00 track. It then plays to
    // its end and is delivered, and `library.db` is copied.
    let scratch = tempfile::Builder::new()
        .prefix("ritornel-engine-restore-")
        .tempdir()
        .unwrap();
    let (path, copy) = (
        scratch.path().join("server.db"),
        scratch.path().join("copy.db"),
    );
    let mut rig = Rig::on_disk(&path);
    rig.play(0);
    rig.pass(10_000);
    copy_database(&path, &copy);
    let finished = rig.staged()[0].started.listen_id;
    rig.pass(230_000);
    assert_eq!(rig.deliver().delivered, [finished]);
    let before = rig.plays();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].played_ms, Some(240_000));

    // Restored, the copy closes the listen as a crash, and no resume
    // continues it. Its entry is resumed and played to its end.
    assert_eq!(rig.restore(&copy, 0xb1), [finished]);
    assert_eq!(rig.staged()[0].started.listen_id, finished);
    assert_eq!(rig.player.state().position_ms, 10_000);
    rig.resume();
    rig.pass(1_000);
    let again = rig.staged().last().unwrap().clone();
    assert_eq!(again.started.continues, None);
    rig.pass(229_000);
    rig.deliver();

    // Two plays, and the first is as it was.
    let plays = rig.plays();
    let of_the_track: Vec<_> = plays
        .iter()
        .filter(|play| {
            play.listens
                .iter()
                .any(|listen| [finished, again.started.listen_id].contains(&listen.listen_id))
        })
        .collect();
    assert_eq!(of_the_track.len(), 2);
    assert_eq!(of_the_track[0], &before[0]);
    assert_eq!(of_the_track[1].played_ms, Some(230_000));
}

#[test]
fn a_listen_the_library_has_not_got_is_continued_after_a_restore() {
    let scratch = tempfile::Builder::new()
        .prefix("ritornel-engine-restore-")
        .tempdir()
        .unwrap();
    let (path, copy) = (
        scratch.path().join("server.db"),
        scratch.path().join("copy.db"),
    );
    let mut rig = Rig::on_disk(&path);
    rig.play(0);
    rig.pass(10_000);
    copy_database(&path, &copy);
    let open = rig.staged()[0].started.listen_id;
    assert!(rig.restore(&copy, 0xb1).is_empty());
    rig.resume();
    rig.pass(1_000);
    let resumed = rig.staged().last().unwrap().clone();
    assert_eq!(resumed.started.continues, Some(open));
}

#[test]
fn resume_whose_id_another_endpoint_holds_is_forgotten() {
    // A 4:00 track crashes ten seconds in, and the library already holds
    // that listen's ID as another server's listen.
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(10_000);
    close_crashed_listens(&rig.server).unwrap();
    let crashed = rig.staged()[0].clone();
    let listen = crashed.started.listen_id;
    let mut elsewhere = rig
        .server
        .read(|db| super::store::staged_record(db, &crashed))
        .unwrap();
    elsewhere.played_on_server_id = id(0xab).into();
    elsewhere.player_id = None;
    rig.library
        .register_server(elsewhere.played_on_server_id.into(), "Room", None)
        .unwrap();
    let stored = History::new(&rig.library)
        .ingest_listen(&elsewhere, rig.stamps(), None)
        .unwrap();
    assert!(matches!(stored, ritornel_history::Ingested::Stored(_)));
    let theirs = rig.plays();
    assert_eq!(theirs.len(), 1);

    // At the start no resume continues it, and its entry is played to its
    // end as a play of its own.
    assert_eq!(
        forget_resumes_in(&rig.server, &rig.library).unwrap(),
        [listen]
    );
    rig.restart(0xb1);
    rig.resume();
    rig.pass(1_000);
    let again = rig.staged().last().unwrap().clone();
    assert_eq!(again.started.continues, None);
    rig.pass(229_000);
    let done = rig.deliver();
    assert_eq!(done.delivered, [again.started.listen_id]);
    let quarantined: Vec<_> = done.quarantined.iter().map(|(id, _)| *id).collect();
    assert_eq!(quarantined, [Some(listen)]);

    // The crashed listen is quarantined, and the other server's play is as
    // it was.
    let plays = rig.plays();
    assert_eq!(plays.len(), 2);
    assert_eq!(plays[0], theirs[0]);
    assert_eq!(plays[1].listens.len(), 1);
    assert_eq!(plays[1].listens[0].listen_id, again.started.listen_id);
    assert_eq!(plays[1].played_ms, Some(230_000));
}

#[test]
fn forgetting_a_resume_clears_in_memory_pointer_before_next_resume() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(10_000);
    let listen = rig.staged()[0].started.listen_id;
    rig.restart(0xb1);
    rig.player.forget_resume(listen);
    rig.resume();
    rig.pass(1_000);
    let again = rig.staged().last().unwrap().clone();
    assert_eq!(again.started.continues, None);
    assert_eq!(
        again.started.start_reason,
        ritornel_domain::history::StartReason::UserPick
    );
}

#[test]
fn forgetting_a_resume_clears_paused_held_and_unsaved_continuations() {
    // 1. PausedHeld: resume, pause before first frame, idle-close output,
    // forget the superseded predecessor, then reopen and play.
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(10_000);
    let first = rig.staged()[0].started.listen_id;
    rig.restart(0xb2);
    rig.resume();
    // Pause before any frame of the resumed span is rendered, then idle-close.
    rig.pause();
    rig.keeper.advance(super::CLOSE_OUTPUT_AFTER_MS + 1);
    rig.tick();
    rig.player.forget_resume(first);
    rig.resume();
    rig.pass(1_000);
    let reopened = rig.staged().last().unwrap().clone();
    assert_eq!(reopened.started.continues, None);

    // 2. Unsaved Recorder open listen: resume, hear audio while saving fails,
    // forget the predecessor, then let the save succeed.
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(10_000);
    let first = rig.staged()[0].started.listen_id;
    rig.restart(0xb3);
    rig.player = rig.player.with_save_failure(Some(0));
    rig.resume();
    rig.pass(1_000);
    rig.player.forget_resume(first);
    rig.player = rig.player.with_save_failure(None);
    rig.stop();
    let saved = rig.staged().last().unwrap().clone();
    assert_eq!(saved.started.continues, None);
}

#[test]
fn handoff_take_replay_strips_forgotten_observation_id() {
    use ritornel_contract::{HandoffResult, LinkHandoffParams, PlaybackMoveParams};
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(10_000);
    let listen = rig.staged()[0].started.listen_id;
    rig.restart(0xb4);
    let take = LinkHandoffParams::Take {
        movement: PlaybackMoveParams {
            command_id: id(0xd1).into(),
            from_player_id: rig.identity.server_id.into(),
            to_player_id: id(0xa9).into(),
            entry_id: rig.entry().into(),
        },
    };
    let HandoffResult::Taken { snapshot } = rig
        .player
        .handoff(take.clone(), &rig.server, &mut Vec::new())
        .unwrap()
    else {
        panic!("expected Taken snapshot");
    };
    assert_eq!(snapshot.observation_id, Some(listen.into()));

    rig.player.forget_resume(listen);
    let HandoffResult::Taken { snapshot: replayed } = rig
        .player
        .handoff(take, &rig.server, &mut Vec::new())
        .unwrap()
    else {
        panic!("expected Taken snapshot on replay");
    };
    assert_eq!(replayed.observation_id, None);
}

#[test]
fn a_crash_delivered_and_not_yet_removed_is_continued_at_the_next_start() {
    // The run ends between the library's commit and the removal here, so
    // the next finds the listen staged and the library holding that record.
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(10_000);
    let open = rig.staged()[0].started.listen_id;
    rig.restart(0xb1);
    let stamps = rig.stamps();
    let cut_off = deliver_to_history(&rig.server, &rig.library, &*rig.clock, &|| stamps, &|| {
        Err(crate::Error::Invalid("injected"))
    });
    assert!(cut_off.is_err());
    assert_eq!(rig.plays().len(), 1);
    assert!(
        forget_resumes_in(&rig.server, &rig.library)
            .unwrap()
            .is_empty()
    );
    rig.restart(0xb2);
    rig.resume();
    rig.pass(1_000);
    let resumed = rig.staged().last().unwrap().clone();
    assert_eq!(resumed.started.continues, Some(open));
}

#[test]
fn a_place_saved_after_the_last_checkpoint_resumes_from_the_checkpoint() {
    // At 2:39, four seconds after the 2:35 checkpoint, the volume changes,
    // which saves the place and not the listen. Then the server dies.
    let mut rig = Rig::new();
    rig.play(1);
    rig.pass(159_000);
    assert_eq!(rig.staged()[0].heard.played_ms, 155_000);
    let request = rig.request("playback.setVolume");
    rig.player
        .set_volume(request, Some(0.5), None, &rig.server)
        .unwrap();
    assert_eq!(
        playback_session(&rig.server, rig.identity.server_id)
            .unwrap()
            .position_ms,
        159_000
    );
    rig.restart(0xb1);
    // The listen ends at its checkpoint, and the player waits there, so
    // the four seconds are heard again and counted.
    let closed = rig.staged()[0].clone();
    assert_eq!(closed.ended.unwrap().end_position_ms, 155_000);
    assert_eq!(rig.player.state().position_ms, 155_000);
    rig.deliver();
    rig.resume();
    rig.pass(1_000);
    let resumed = rig.staged()[0].clone();
    assert_eq!(resumed.started.continues, Some(closed.started.listen_id));
    assert_eq!(resumed.started.start_position_ms, 155_000);
    rig.pass(144_000);
    rig.deliver();
    let plays = rig.plays();
    let play = plays
        .iter()
        .find(|play| play.listens.len() == 2)
        .expect("one play with both listens");
    assert_eq!(play.played_ms, Some(300_000));
}

#[test]
fn a_stop_whose_listen_was_not_saved_stands_after_a_crash() {
    // Stopped at 0:20, which saves the place at the start, and the listen
    // cannot be closed. The server dies before it is tried again.
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(20_000);
    rig.break_writes("BEFORE UPDATE OF end_reason ON observation_outbox");
    let request = rig.request("playback.stop");
    rig.player.stop(request, &rig.server).unwrap();
    rig.heal();
    rig.restart(0xb1);
    // The listen ends at its checkpoint, and the place is still the start.
    let closed = rig.staged()[0].clone();
    assert_eq!(closed.ended.unwrap().end_position_ms, 20_000);
    assert_eq!(rig.player.state().position_ms, 0);
}

#[test]
fn a_listen_not_saved_as_the_player_left_its_library_goes_to_no_other() {
    let (theirs, other) = (id(0x71), id(0x72));
    let due = |rig: &Rig, library| {
        let now = rig.clock.now_ms();
        let (due, next) = due_deliveries(&rig.server, library, now, 100).unwrap();
        (due.len(), next)
    };
    for saved_once in [false, true] {
        let mut rig = Rig::new();
        if !saved_once {
            rig.break_writes("BEFORE INSERT ON observation_outbox");
        }
        rig.play(0);
        rig.pass(20_000);
        if saved_once {
            // Saved as it began, and not as it closes.
            rig.break_writes("BEFORE UPDATE OF ended_at_ms ON observation_outbox");
        }
        rig.player.leave_library(&rig.server, Some(theirs)).unwrap();
        assert!(rig.player.save_failing().is_some());
        rig.heal();
        // The save that works, once the player has left, marks it.
        rig.pass(1_000);
        assert_eq!(rig.player.save_failing(), None);
        assert_eq!(due(&rig, other), (0, None));
        assert_eq!(due(&rig, theirs), (1, None));
    }
}

#[test]
fn a_clean_shutdown_closes_the_listen_as_shutdown_and_a_resume_continues_it() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(30_000);
    rig.player.shutdown(&rig.server).unwrap();
    let [closed] = rig.staged().try_into().unwrap();
    assert_eq!(
        closed.ended.as_ref().unwrap().end_reason.as_str(),
        "shutdown"
    );
    assert_eq!(closed.heard.played_ms, 30_000);
    assert!(rig.restart(0xb1).is_empty());
    assert_eq!(rig.player.state().position_ms, 30_000);
    rig.resume();
    rig.pass(1_000);
    let resumed = &rig.staged()[1];
    assert_eq!(resumed.started.continues, Some(closed.started.listen_id));
}

#[test]
fn three_passes_by_hand_are_three_listens_and_three_plays() {
    let mut rig = Rig::new();
    let only = rig.tracks[0];
    rig.tracks = vec![only];
    rig.play(0);
    rig.pass(240_000);
    rig.pass(1_000);
    assert_eq!(rig.player.state().status, Status::Stopped);
    for _ in 0..2 {
        rig.resume();
        rig.pass(240_000);
        rig.pass(1_000);
    }
    let staged = rig.staged();
    assert_eq!(staged.len(), 3);
    assert!(
        staged
            .iter()
            .all(|listen| listen.ended.as_ref().unwrap().end_reason.as_str() == "finished")
    );
    rig.deliver();
    let plays = rig.plays();
    assert_eq!(plays.len(), 3);
    assert!(plays.iter().all(|play| play.counts));
}

#[test]
fn next_and_previous_end_a_listen_and_previous_restarts_after_three_seconds() {
    let mut rig = Rig::new();
    rig.play(1);
    rig.pass(10_000);
    // Ten seconds in: previous starts the track again, inside the listen.
    rig.skip(Direction::Previous);
    assert_eq!(rig.player.state().current.unwrap().index, 1);
    rig.pass(2_000);
    // Two seconds in: previous goes back an entry.
    rig.skip(Direction::Previous);
    assert_eq!(rig.player.state().current.unwrap().index, 0);
    rig.pass(5_000);
    rig.skip(Direction::Next);
    rig.pause();
    let staged = rig.staged();
    let reasons: Vec<&str> = staged
        .iter()
        .filter_map(|listen| listen.ended.as_ref())
        .map(|ended| ended.end_reason.as_str())
        .collect();
    assert_eq!(reasons, ["previous", "next"]);
    // The restart was a seek back inside the first listen.
    assert_eq!(staged[0].heard.seek_count, 1);
    assert_eq!(staged[0].heard.played_ms, 12_000);
    assert_eq!(staged[0].heard.ranges_json, "[[0,10000]]");
    // A skip that names an entry the player has left changes nothing.
    let request = rig.request("playback.skip");
    let gone = staged[0].started.appearance;
    let before = rig.player.state();
    rig.player
        .skip(
            request,
            gone,
            Direction::Next,
            &rig.server,
            Some(&rig.library),
        )
        .unwrap();
    assert_eq!(rig.player.state().current, before.current);
}

/// Sends Previous from `entry` as `command`.
fn previous(rig: &mut Rig, command: Command, entry: Id) -> Result<super::Done, crate::Error> {
    let request = Request {
        command,
        method: "playback.skip",
        answer: Box::new(|summary| format!("{}", summary.queue_revision)),
    };
    let library = Some(&rig.library as &dyn Catalog);
    rig.player
        .skip(request, entry, Direction::Previous, &rig.server, library)
}

/// Ten seconds into the second track, a Previous restarts it but its
/// receipt cannot be written. Returns the command and the entry.
fn restart_unrecorded(rig: &mut Rig) -> (Command, Id) {
    rig.play(1);
    rig.pass(10_000);
    let (command, entry) = (rig.request("playback.skip").command, rig.entry());
    rig.break_writes("BEFORE INSERT ON command_receipt");
    assert!(previous(rig, command, entry).is_err());
    rig.heal();
    (command, entry)
}

#[test]
fn previous_whose_receipt_failed_restarts_once_when_sent_again() {
    let mut rig = Rig::new();
    let (command, entry) = restart_unrecorded(&mut rig);
    // Sent again, it restarts the track rather than going back an entry.
    let done = previous(&mut rig, command, entry).unwrap();
    assert!(!done.replayed);
    let state = rig.player.state();
    assert_eq!((state.current.unwrap().index, state.position_ms), (1, 0));
    assert_eq!(rig.session_position(), 0);
    // And a third time, it is answered from its receipt.
    assert!(previous(&mut rig, command, entry).unwrap().replayed);
    assert_eq!(rig.player.state().current.unwrap().index, 1);
}

#[test]
fn previous_whose_receipt_failed_outlasts_a_skip_that_changed_nothing() {
    let mut rig = Rig::new();
    let (command, entry) = restart_unrecorded(&mut rig);
    // A late Next, naming an entry the player has left, is recorded.
    let gone = rig.queue()[0].0;
    let request = rig.request("playback.skip");
    let library = Some(&rig.library as &dyn Catalog);
    rig.player
        .skip(request, gone, Direction::Next, &rig.server, library)
        .unwrap();
    previous(&mut rig, command, entry).unwrap();
    assert_eq!(rig.player.state().current.unwrap().index, 1);
}

#[test]
fn previous_whose_receipt_failed_outlasts_another_that_failed() {
    let mut rig = Rig::new();
    let (first, entry) = restart_unrecorded(&mut rig);
    // Five seconds on, another Previous restarts the track, unrecorded too.
    rig.pass(5_000);
    let second = rig.request("playback.skip").command;
    rig.break_writes("BEFORE INSERT ON command_receipt");
    assert!(previous(&mut rig, second, entry).is_err());
    rig.heal();
    previous(&mut rig, first, entry).unwrap();
    assert_eq!(rig.player.state().current.unwrap().index, 1);
    previous(&mut rig, second, entry).unwrap();
    assert_eq!(rig.player.state().current.unwrap().index, 1);
}

#[test]
fn previous_whose_receipt_failed_outlasts_restarts_that_were_recorded() {
    let mut rig = Rig::new();
    let (first, entry) = restart_unrecorded(&mut rig);
    // As many more restarts as are remembered fail to record; then one
    // records.
    let remembered = super::player::RESTARTS_REMEMBERED;
    for unrecorded in (1..=remembered).map(|n| n < remembered) {
        rig.seek(10_000);
        let command = rig.request("playback.skip").command;
        if unrecorded {
            rig.break_writes("BEFORE INSERT ON command_receipt");
        }
        assert_eq!(previous(&mut rig, command, entry).is_err(), unrecorded);
        if unrecorded {
            rig.heal();
        }
    }
    previous(&mut rig, first, entry).unwrap();
    assert_eq!(rig.player.state().current.unwrap().index, 1);
}

#[test]
fn previous_cancelled_before_restarting_keeps_its_place() {
    let mut rig = Rig::new();
    rig.play(1);
    rig.pass(10_000);
    rig.fake.cancel_next();
    rig.skip(Direction::Previous);
    // The seek never happened: the receipt saves where the track is.
    assert_eq!(rig.player.state().position_ms, 10_000);
    assert_eq!(rig.session_position(), 10_000);
}

#[test]
fn previous_whose_restart_fails_answers_with_the_queue_after_it() {
    let mut rig = Rig::new();
    rig.set(Some(true), Some(super::Repeat::All));
    rig.play(0);
    for _ in 1..rig.tracks.len() {
        rig.skip(Direction::Next);
    }
    rig.pass(10_000);
    let revision = rig.player.state().queue_revision;
    // The last entry cannot be moved in: the player moves on, round to a
    // new order.
    rig.fake.rewrite_loaded();
    let request = rig.request("playback.skip");
    let command = request.command;
    let entry = rig.entry();
    let skip = |rig: &mut Rig, request| {
        rig.player
            .skip(
                request,
                entry,
                Direction::Previous,
                &rig.server,
                Some(&rig.library),
            )
            .unwrap()
    };
    let done = skip(&mut rig, request);
    assert_eq!(rig.player.state().queue_revision, revision + 1);
    assert_eq!(done.answer, (revision + 1).to_string());
    let again = Request {
        command,
        method: "playback.skip",
        answer: Box::new(|_| "not this".to_owned()),
    };
    let replayed = skip(&mut rig, again);
    assert!(replayed.replayed);
    assert_eq!(replayed.answer, done.answer);
}

#[test]
fn a_command_sent_again_is_answered_from_its_receipt_and_does_nothing() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(5_000);
    let request = rig.request("playback.skip");
    let (command, entry) = (request.command, rig.entry());
    let first = rig
        .player
        .skip(
            request,
            entry,
            Direction::Next,
            &rig.server,
            Some(&rig.library),
        )
        .unwrap();
    assert!(!first.replayed);
    let index = rig.player.state().current.unwrap().index;
    let again = Request {
        command,
        method: "playback.skip",
        answer: Box::new(|_| "not this".to_owned()),
    };
    let second = rig
        .player
        .skip(
            again,
            entry,
            Direction::Next,
            &rig.server,
            Some(&rig.library),
        )
        .unwrap();
    assert!(second.replayed);
    assert_eq!(second.answer, first.answer);
    assert_eq!(rig.player.state().current.unwrap().index, index);
}

#[test]
fn an_entry_none_of_whose_copies_opens_is_marked_failed_and_three_in_a_row_stop_the_player() {
    let mut rig = Rig::new();
    for track in &ALBUM[..3] {
        rig.fake
            .broken(format!("{ROOT}/{}", track.file), "unsupported_format");
    }
    rig.play(0);
    let queue = rig.queue();
    let failed: Vec<Option<String>> = queue.iter().map(|(_, _, failed)| failed.clone()).collect();
    assert_eq!(
        failed,
        [
            Some("unsupported_format".to_owned()),
            Some("unsupported_format".to_owned()),
            Some("unsupported_format".to_owned()),
            None
        ]
    );
    assert_eq!(rig.player.state().status, Status::Stopped);
    // No listen is written for a track that was never heard.
    assert!(rig.staged().is_empty());

    let mut rig = Rig::new();
    rig.fake
        .broken(format!("{ROOT}/{}", ALBUM[0].file), "unsupported_format");
    rig.play(0);
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(rig.player.state().current.unwrap().index, 1);
}

mod consecutive_failures {
    use super::{Direction, EndReason, Rig, Status, file, playback_session, queue};
    use crate::{PlayerEvent, Repeat};

    #[test]
    fn repeat_all_stops_on_the_third_unheard_decode_failure() {
        let mut rig = Rig::new();
        rig.fake.cut(file(0), 0);
        rig.fake.cut(file(1), 0);
        rig.set(None, Some(Repeat::All));
        rig.play_tracks(&[0, 1]);
        let entries = rig.queue();
        for index in [0, 1, 0] {
            assert_eq!(rig.player.status(), Status::Playing);
            assert_eq!(rig.entry(), entries[index].0);
            rig.fake.advance(10);
            let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
            assert_eq!(Rig::failed(&events), 1);
            assert!(events.contains(&PlayerEvent::State));
        }
        assert_eq!(rig.player.status(), Status::Stopped);
        assert_eq!(rig.entry(), entries[0].0);
        assert_eq!(rig.fake.loads(), [(file(0), 0), (file(1), 0), (file(0), 0)]);
        assert!(rig.staged().is_empty());

        let stored = queue(&rig.server, rig.identity.server_id).unwrap();
        let session = playback_session(&rig.server, rig.identity.server_id).unwrap();
        assert_eq!(session.current, Some(stored[0].row));
        assert_eq!(session.position_ms, 0);
        let live = rig.queue();
        assert_eq!(stored.len(), entries.len());
        for (i, entry) in stored.iter().enumerate() {
            assert_eq!(entry.failed_reason.as_deref(), Some("unreadable"));
            assert_eq!(live[i].2, entry.failed_reason);
        }
        assert!(rig.restart(0xb1).is_empty());
        assert_eq!(rig.player.status(), Status::Paused);
        assert_eq!(rig.entry(), entries[0].0);
        assert_eq!(rig.queue(), live);
    }

    #[test]
    fn open_and_decode_failures_share_the_limit_in_either_order() {
        for (tracks, ticks) in [([0, 1, 0, 2], 1), ([1, 0, 1, 2], 2)] {
            let mut rig = Rig::new();
            rig.fake.gapless();
            rig.fake.broken(file(0), "missing");
            rig.fake.cut(file(1), 0);
            rig.play_tracks(&tracks);
            for _ in 0..ticks {
                assert_eq!(rig.player.status(), Status::Playing);
                rig.pass(10);
            }
            assert_eq!(rig.player.status(), Status::Stopped);
            let entries = rig.queue();
            assert_eq!(rig.entry(), entries[2].0);
            assert!(entries[..3].iter().all(|entry| entry.2.is_some()));
            assert_eq!(entries[3].2, None);
            assert!(rig.staged().is_empty());
        }
    }

    #[test]
    fn audible_decode_error_counts_after_open_and_unheard_failures() {
        let mut rig = Rig::new();
        rig.fake.broken(file(0), "missing");
        rig.fake.cut(file(1), 0);
        rig.fake.cut(file(2), 5);
        rig.play_tracks(&[0, 1, 2, 1, 0, 3]);
        rig.pass(10);
        rig.pass(10);
        assert_eq!(rig.player.status(), Status::Stopped);
        assert_eq!(rig.entry(), rig.queue()[2].0);
        assert_eq!(rig.queue()[2].2, None);
        let [listen] = rig.staged().try_into().unwrap();
        assert_eq!(listen.heard.played_ms, 5);
        assert_eq!(listen.ended.unwrap().end_reason, EndReason::Error);
        rig.skip(Direction::Next);
        rig.resume();
        rig.pass(10);
        assert_eq!(rig.player.status(), Status::Playing);
        assert_eq!(rig.appearance(), rig.tracks[3]);
    }

    #[test]
    fn repeat_all_stops_after_three_errors_regardless_of_audio_duration() {
        for ms in [5, 1_200, 60_000] {
            let mut rig = Rig::new();
            rig.fake.cut(file(0), ms);
            rig.fake.cut(file(1), ms);
            rig.set(None, Some(Repeat::All));
            rig.play_tracks(&[0, 1]);
            let elapsed = i64::try_from(ms).unwrap();
            for index in [0, 1, 0] {
                assert_eq!(rig.player.status(), Status::Playing);
                assert_eq!(rig.appearance(), rig.tracks[index]);
                rig.fake.advance(ms);
                rig.between_ticks(elapsed);
                rig.tick();
            }
            assert_eq!(rig.player.status(), Status::Stopped, "failed after {ms} ms");
            assert_eq!(rig.entry(), rig.queue()[0].0);
            assert!(rig.queue().iter().all(|entry| entry.2.is_none()));
            let listens = rig.staged();
            assert_eq!(listens.len(), 3);
            for listen in listens {
                assert_eq!(listen.heard.played_ms, elapsed);
                assert_eq!(listen.ended.unwrap().end_reason, EndReason::Error);
            }
        }
    }

    #[test]
    fn short_finish_between_pairs_of_errors_keeps_playing() {
        let mut rig = Rig::new();
        rig.fake.cut(file(0), 5);
        rig.fake.track(file(1), 5);
        rig.play_tracks(&[0, 0, 1, 0, 0, 2]);
        for _ in 0..5 {
            rig.pass(10);
        }
        assert_eq!(rig.player.status(), Status::Playing);
        assert_eq!(rig.appearance(), rig.tracks[2]);
        let listens = rig.staged();
        assert_eq!(listens.len(), 5);
        assert_eq!(
            listens[2].ended.as_ref().unwrap().end_reason,
            EndReason::Finished
        );
    }

    #[test]
    fn gapless_join_alone_does_not_reset_the_count() {
        for (length, status, current) in [(0, Status::Stopped, 2), (5, Status::Playing, 3)] {
            let mut rig = Rig::new();
            rig.fake.gapless();
            rig.fake.broken(file(0), "missing");
            rig.fake.track(file(1), length);
            rig.fake.cut(file(2), 0);
            rig.play_tracks(&[0, 0, 1, 2, 3]);
            assert_eq!(rig.fake.queued(), Some(file(2)));
            rig.pass(10);
            assert_eq!(rig.player.status(), status);
            assert_eq!(rig.appearance(), rig.tracks[current]);
        }
    }

    #[test]
    fn resume_after_a_stop_gets_three_fresh_attempts() {
        let mut rig = Rig::new();
        rig.fake.cut(file(0), 0);
        rig.set(None, Some(Repeat::All));
        rig.play_tracks(&[0, 0]);
        for _ in 0..3 {
            rig.pass(10);
        }
        assert_eq!(rig.player.status(), Status::Stopped);
        rig.resume();
        for _ in 0..3 {
            assert_eq!(rig.player.status(), Status::Playing);
            rig.pass(10);
        }
        assert_eq!(rig.player.status(), Status::Stopped);
    }

    #[test]
    fn resuming_before_the_first_frame_starts_a_new_run() {
        for remote in [false, true] {
            let mut rig = Rig::new();
            rig.fake.broken(file(0), "missing");
            rig.fake.cut(file(1), 0);
            rig.play_tracks(&[0, 0, 1, 2]);
            rig.pause();
            if remote {
                rig.fake.remote(crate::Event::RemoteResumed);
                rig.tick();
            } else {
                rig.resume();
            }
            rig.pass(10);
            assert_eq!(rig.player.status(), Status::Playing, "remote: {remote}");
            assert_eq!(rig.appearance(), rig.tracks[2]);
        }
    }

    #[test]
    fn redundant_resume_does_not_extend_the_run() {
        let mut rig = Rig::new();
        rig.fake.broken(file(0), "missing");
        rig.fake.cut(file(1), 5);
        rig.play_tracks(&[0, 0, 1, 2]);
        rig.resume();
        rig.fake.remote(crate::Event::RemoteResumed);
        rig.pass(10);
        assert_eq!(rig.player.status(), Status::Stopped);
        assert_eq!(rig.entry(), rig.queue()[2].0);
    }

    #[test]
    fn seeking_starts_a_fresh_run_without_changing_the_listen() {
        for remote in [false, true] {
            let mut rig = Rig::new();
            rig.fake.broken(file(0), "missing");
            rig.fake.cut(file(1), 50);
            rig.play_tracks(&[0, 0, 1, 2]);
            rig.pass(5);
            let listen = rig.player.open_listen().unwrap();
            if remote {
                let progress = rig.fake.renderer().progress();
                rig.fake.remote(crate::Event::RemoteSeek {
                    span: progress.span,
                    played: progress.played,
                    position_ms: 20,
                });
                rig.tick();
            } else {
                rig.seek(20);
            }
            rig.pass(50);
            assert_eq!(rig.player.status(), Status::Playing);
            assert_eq!(rig.appearance(), rig.tracks[2]);
            let [staged] = rig.staged().try_into().unwrap();
            assert_eq!(staged.started.listen_id, listen);
            assert_eq!(staged.started.start_reason.as_str(), "auto_advance");
            assert_eq!(staged.ended.unwrap().end_reason, EndReason::Error);
        }
    }

    #[test]
    fn removing_the_current_entry_starts_a_new_run() {
        let mut rig = Rig::new();
        rig.fake.broken(file(0), "missing");
        rig.fake.cut(file(2), 0);
        rig.play_tracks(&[0, 0, 1, 2, 3]);
        let request = rig.request("queue.remove");
        let playing = [rig.entry()];
        rig.player
            .remove(request, None, &playing, &rig.server, Some(&rig.library))
            .unwrap();
        rig.pass(10);
        assert_eq!(rig.player.status(), Status::Playing);
        assert_eq!(rig.appearance(), rig.tracks[3]);
    }

    #[test]
    fn stale_output_reopen_counts_an_unheard_failure() {
        let mut rig = Rig::new();
        rig.fake.broken(file(0), "missing");
        rig.play_tracks(&[0, 0, 1, 2]);
        rig.fake.go_stale();
        rig.fake.broken(file(1), "unreadable");
        rig.pass(1_000);
        assert_eq!(rig.queue()[2].2.as_deref(), Some("unreadable"));
        assert!(rig.staged().is_empty());
        assert_eq!(rig.player.status(), Status::Stopped);
        assert_eq!(rig.entry(), rig.queue()[2].0);
    }

    #[test]
    fn failed_reopen_after_audio_counts_once() {
        for reason in ["unreadable", "missing"] {
            let mut rig = Rig::new();
            rig.fake.broken(file(1), "missing");
            rig.play_tracks(&[0, 1, 1, 2]);
            rig.pass(1_000);
            rig.fake.go_stale();
            rig.fake.broken(file(0), reason);
            rig.pass(1_000);
            let [listen] = rig.staged().try_into().unwrap();
            assert_eq!(listen.ended.unwrap().end_reason, EndReason::Error);
            assert_eq!(listen.heard.played_ms, 1_000);
            assert_eq!(rig.player.status(), Status::Stopped, "{reason}");
            assert_eq!(rig.entry(), rig.queue()[2].0);
        }
    }

    #[test]
    fn failed_reopen_after_drain_counts_once() {
        for reason in ["missing", "unreadable"] {
            let mut rig = Rig::new();
            rig.fake.broken(file(1), "missing");
            rig.play_tracks(&[0, 1, 1, 2]);
            rig.fake.advance(240_000);
            rig.between_ticks(240_000);
            rig.pause();
            rig.fake.go_stale();
            // A tick here would move on from the drained track before resume.
            rig.between_ticks(1_000);
            rig.fake.broken(file(0), reason);
            rig.resume();
            assert_eq!(rig.fake.closes(), 1);
            assert_eq!(rig.queue()[0].2.as_deref(), Some(reason));
            assert_eq!(rig.player.status(), Status::Stopped);
            assert_eq!(rig.entry(), rig.queue()[2].0);
            let [listen] = rig.staged().try_into().unwrap();
            assert_eq!(listen.heard.played_ms, 240_000);
            assert_eq!(listen.ended.unwrap().end_reason, EndReason::Finished);
        }
    }

    #[test]
    fn removing_a_track_as_it_joins_keeps_the_previous_finish() {
        for seek in [false, true] {
            let mut rig = Rig::new();
            rig.fake.gapless();
            rig.fake.broken(file(2), "missing");
            if seek {
                rig.play_tracks(&[0, 1, 2, 2, 3]);
            } else {
                // An earlier error must not carry across the completed track.
                rig.play_tracks(&[2, 0, 1, 2, 2, 3]);
            }
            let queue = rig.queue();
            let entries = &queue[queue.len() - 5..];
            rig.fake.advance(239_995);
            rig.between_ticks(239_995);
            // The output crosses the join inside cancel_next, after remove's sync.
            rig.busy(10);
            let request = rig.request("queue.remove");
            rig.player
                .remove(
                    request,
                    None,
                    &[entries[1].0],
                    &rig.server,
                    Some(&rig.library),
                )
                .unwrap();
            rig.busy(0);
            assert_eq!(rig.fake.in_hand(), Some(file(1)));
            assert_eq!(rig.entry(), entries[0].0);
            if seek {
                rig.fake.rewrite_loaded();
                rig.seek(5_000);
                assert_eq!(rig.queue()[0].2.as_deref(), Some("file_changed"));
                assert_eq!(rig.player.status(), Status::Stopped);
                assert_eq!(rig.entry(), entries[3].0);
            } else {
                rig.tick();
                assert_eq!(rig.player.status(), Status::Playing);
                assert_eq!(rig.entry(), entries[4].0);
            }
            assert_eq!(rig.player.state().position_ms, 0);
            let [first, removed] = rig.staged().try_into().unwrap();
            assert_eq!(first.heard.played_ms, 240_000);
            assert_eq!(first.ended.unwrap().end_reason, EndReason::Finished);
            assert_eq!(removed.started.appearance, rig.tracks[1]);
            assert_eq!(removed.heard.played_ms, 5);
            let reason = if seek {
                EndReason::Error
            } else {
                EndReason::Removed
            };
            assert_eq!(removed.ended.unwrap().end_reason, reason);
        }
    }

    #[test]
    fn failed_seek_counts_even_if_the_previous_listen_already_ended() {
        for (elapsed, reason) in [(1_000, EndReason::Error), (240_000, EndReason::Finished)] {
            let mut rig = Rig::new();
            rig.fake.broken(file(1), "missing");
            rig.play_tracks(&[0, 1, 1, 2]);
            // The seek can be the first call to learn the track drained.
            rig.fake.advance(elapsed);
            rig.between_ticks(elapsed.try_into().unwrap());
            rig.fake.rewrite_loaded();
            rig.seek(5_000);
            assert_eq!(rig.queue()[0].2.as_deref(), Some("file_changed"));
            let [listen] = rig.staged().try_into().unwrap();
            assert_eq!(listen.ended.unwrap().end_reason, reason);
            assert_eq!(rig.player.status(), Status::Stopped, "elapsed: {elapsed}");
            assert_eq!(rig.entry(), rig.queue()[2].0);
        }
    }

    #[test]
    fn failed_refetch_after_a_drained_seek_counts_once() {
        let mut rig = Rig::new();
        rig.elsewhere(&[0]);
        rig.fake.track(file(0), 5);
        rig.fake.broken(file(1), "missing");
        rig.fake.broken(file(2), "missing");
        rig.play(0);
        rig.hand_back_arriving(rig.player.wanted().unwrap(), 10);
        rig.fake.advance(5);
        rig.between_ticks(5);
        rig.seek(5_000);
        let fetch = rig.player.wanted().unwrap();
        assert_eq!(fetch.position_ms, 5_000);
        rig.fetched(fetch, Err("missing".into()));
        let [listen] = rig.staged().try_into().unwrap();
        assert_eq!(listen.ended.unwrap().end_reason, EndReason::Finished);
        assert_eq!(rig.player.status(), Status::Stopped);
        assert_eq!(rig.entry(), rig.queue()[2].0);
    }

    #[test]
    fn automatic_refetch_preserves_the_run_and_listen() {
        let mut rig = Rig::new();
        rig.fake.broken(file(0), "missing");
        rig.fake.broken(file(1), "missing");
        rig.elsewhere(&[2]);
        rig.play(0);
        rig.hand_back_arriving(rig.player.wanted().unwrap(), 5);
        rig.fake.cut_off("interrupted");
        rig.pass(10);
        let fetch = rig.player.wanted().unwrap();
        assert_eq!(fetch.position_ms, 5);
        rig.fetched(fetch, Err("missing".into()));
        let [listen] = rig.staged().try_into().unwrap();
        assert_eq!(listen.started.start_reason.as_str(), "auto_advance");
        assert_eq!(listen.heard.played_ms, 5);
        assert_eq!(listen.ended.unwrap().end_reason, EndReason::Error);
        assert_eq!(rig.player.status(), Status::Stopped);
        assert_eq!(rig.entry(), rig.queue()[2].0);
    }

    #[test]
    fn manual_skip_starts_a_new_run() {
        let mut rig = Rig::new();
        rig.fake.broken(file(0), "missing");
        rig.fake.cut(file(2), 0);
        rig.play_tracks(&[0, 0, 1, 2, 3]);
        rig.skip(Direction::Next);
        rig.pass(10);
        assert_eq!(rig.player.status(), Status::Playing);
        assert_eq!(rig.appearance(), rig.tracks[3]);
    }
}

#[test]
fn a_listen_delivered_twice_is_written_once() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(200_000);
    rig.pause();
    rig.skip(Direction::Next);
    // The hub takes it, and the server dies before it removes its rows.
    let staged = rig.staged()[0].clone();
    let stamps = rig.stamps();
    let cut = deliver_to_history(&rig.server, &rig.library, &*rig.clock, &|| stamps, &|| {
        Err(crate::Error::FailPoint)
    });
    assert!(matches!(cut, Err(crate::Error::FailPoint)), "{cut:?}");
    assert!(
        staged_listen(&rig.server, staged.started.listen_id)
            .unwrap()
            .is_some()
    );
    let revision = rig.library.meta().unwrap().revision;
    // The next run sends it again, stamped afresh.
    rig.clock.set(rig.clock.now_ms() + 60_000);
    let again = rig.deliver();
    assert_eq!((again.delivered.len(), again.duplicates), (1, 1));
    assert_eq!(rig.library.meta().unwrap().revision, revision);
    assert_eq!(rig.plays().len(), 1);
    let observations: i64 = rig
        .library
        .read(|connection| {
            Ok(
                connection.query_row("SELECT count(*) FROM history_observation", [], |row| {
                    row.get(0)
                })?,
            )
        })
        .unwrap();
    assert_eq!(observations, 1);
}

#[test]
fn a_pass_told_to_stop_leaves_the_listens_it_has_not_sent_staged_and_due() {
    let mut rig = Rig::new();
    let only = rig.tracks[0];
    rig.tracks = vec![only];
    rig.play(0);
    rig.pass(240_000);
    rig.pass(1_000);
    for _ in 0..2 {
        rig.resume();
        rig.pass(240_000);
        rig.pass(1_000);
    }
    assert_eq!(rig.staged().len(), 3);
    // The server stops after the first is sent.
    let sent = std::cell::Cell::new(0);
    let stamps = rig.stamps();
    let ingest = |record: &_| {
        sent.set(sent.get() + 1);
        match History::new(&rig.library).ingest_listen(record, stamps, None)? {
            ritornel_history::Ingested::Stored(_) => Ok(DeliveryOutcome::Stored),
            ritornel_history::Ingested::Duplicate => Ok(DeliveryOutcome::Duplicate),
            ritornel_history::Ingested::Conflict => Ok(DeliveryOutcome::Conflict),
        }
    };
    let pass = |stop: &dyn Fn() -> bool| {
        deliver_listens_to(
            &rig.server,
            &Destination {
                library: rig.library.library_id(),
                ingest: &ingest,
            },
            &*rig.clock,
            &|| Ok(()),
            super::MAX_BACKOFF_MS,
            stop,
        )
        .unwrap()
    };
    let first = pass(&|| sent.get() >= 1);
    assert_eq!((first.delivered.len(), first.failed.len()), (1, 0));
    assert_eq!(first.next_due_ms, None);
    // The two left are as they were: not tried, so not put off.
    let (due, _) = due_deliveries(
        &rig.server,
        rig.library.library_id(),
        rig.clock.now_ms(),
        100,
    )
    .unwrap();
    assert_eq!(due.len(), 2);
    assert!(due.iter().all(|delivery| delivery.attempts == 0));
    assert_eq!(rig.staged().len(), 2);

    // The next run sends them, and each listen is taken once.
    let next = pass(&|| false);
    assert_eq!((next.delivered.len(), next.duplicates), (2, 0));
    assert_eq!(sent.get(), 3);
    assert!(rig.staged().is_empty());
    assert_eq!(rig.plays().len(), 3);
}

/// A send the stop cuts short may have reached the hub or not. It is not
/// counted as a failure: its row is left as it was, and the next run sends
/// it again, to be taken once.
#[test]
fn a_send_the_stop_cuts_short_is_left_as_it_was_and_taken_once_by_the_next_run() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(240_000);
    rig.skip(Direction::Next);
    assert_eq!(rig.staged().len(), 1);
    let stamps = rig.stamps();
    let stopping = std::cell::Cell::new(false);
    // The hub takes it, and the stop cuts the wait for its answer short.
    let cut = |record: &_| {
        History::new(&rig.library).ingest_listen(record, stamps, None)?;
        stopping.set(true);
        Err(crate::Error::Playback("the server is stopping".to_owned()))
    };
    let pass = deliver_listens_to(
        &rig.server,
        &Destination {
            library: rig.library.library_id(),
            ingest: &cut,
        },
        &*rig.clock,
        &|| Ok(()),
        super::MAX_BACKOFF_MS,
        &|| stopping.get(),
    )
    .unwrap();
    assert_eq!(pass, super::Delivered::default());
    let (due, _) = due_deliveries(
        &rig.server,
        rig.library.library_id(),
        rig.clock.now_ms(),
        100,
    )
    .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].attempts, 0);
    assert!(
        ritornel_history::failing_deliveries(&rig.server)
            .unwrap()
            .is_none()
    );

    let next = rig.deliver();
    assert_eq!((next.delivered.len(), next.duplicates), (1, 1));
    assert!(rig.staged().is_empty());
    assert_eq!(rig.plays().len(), 1);
}

#[test]
fn the_zone_is_captured_at_the_start_of_each_listen() {
    let mut rig = Rig::new();
    rig.keeper.set_zone(Some("Europe/Lisbon"));
    rig.play(0);
    rig.pass(10_000);
    // The zone is the one the server is in when a listen begins.
    rig.keeper.set_zone(None);
    rig.skip(Direction::Next);
    rig.pass(1_000);
    let staged = rig.staged();
    assert_eq!(
        staged[0].started.zone_name.as_deref(),
        Some("Europe/Lisbon")
    );
    assert_eq!(staged[1].started.zone_name, None);
    let request = rig.request("playback.stop");
    rig.player.stop(request, &rig.server).unwrap();
    rig.deliver();
    let plays = rig.plays();
    assert_eq!(plays[0].zone_name.as_deref(), Some("Europe/Lisbon"));
    // 21:00 UTC is 21:00 in Lisbon in November.
    assert_eq!(plays[0].local_hour, Some(21));
    assert_eq!(plays[1].zone_name, None);
    assert_eq!(plays[1].local_date, None);
    let zone: Option<String> = rig
        .library
        .read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT zone_basis FROM history_observation ORDER BY id LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?)
        })
        .unwrap();
    assert_eq!(zone.as_deref(), Some("captured"));
}

#[test]
fn stop_ends_the_listen_and_play_again_starts_the_entry_from_its_beginning() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(20_000);
    let request = rig.request("playback.stop");
    rig.player.stop(request, &rig.server).unwrap();
    assert_eq!(rig.player.state().status, Status::Stopped);
    assert_eq!(rig.player.state().position_ms, 0);
    rig.resume();
    rig.pass(1_000);
    let staged = rig.staged();
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "stopped"
    );
    assert_eq!(staged[1].started.start_reason.as_str(), "user_pick");
    assert_eq!(staged[1].started.start_position_ms, 0);
    assert_eq!(staged[1].started.continues, None);
}

#[test]
fn replacing_the_queue_ends_the_open_listen_as_replaced() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(20_000);
    rig.play(3);
    let staged = rig.staged();
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "replaced"
    );
    assert_eq!(rig.player.state().current.unwrap().index, 3);
    assert_eq!(rig.player.state().queue_revision, 2);
    let _ = rig.items.len();
}

/// Kills the server two minutes and forty seconds into the five-minute
/// track, between checkpoints, with the player's wall clock an hour fast,
/// and starts the next run 30 seconds later. Returns the crashed listen's
/// play once the next run has delivered it.
fn crash_and_deliver(rig: &mut Rig, before_restart: impl FnOnce(&Rig)) -> PlayRow {
    rig.clock.set(T0 + 3_600_000);
    rig.play(1);
    rig.pass(159_000);
    rig.fake.advance(1_000);
    for clock in [&rig.clock, &rig.hub_clock] {
        clock.set(clock.now_ms() + 31_000);
    }
    rig.keeper.advance(31_000);
    before_restart(rig);
    assert_eq!(rig.restart(0xb1).len(), 1);
    assert_eq!(rig.deliver().delivered.len(), 1);
    let [play] = rig.plays().try_into().unwrap();
    assert_eq!(play.listens[0].end_reason, "crash");
    play
}

#[test]
fn a_listen_closed_by_a_crash_and_sent_by_the_next_run_on_the_same_boot_is_dated_by_its_age() {
    let mut rig = Rig::new();
    let play = crash_and_deliver(&mut rig, |_| {});
    // The hub's clock less the listen's age, whatever the sender's wall
    // clock said: T0, 16:00 in New York.
    assert_eq!(play.clock_basis, "hub_age");
    assert_eq!(play.at_ms, Some(T0));
    assert_eq!(play.local_hour, Some(16));
}

#[test]
fn across_a_reboot_of_the_machine_the_crashed_listen_falls_back_to_the_wall_clock_and_skew() {
    let mut rig = Rig::new();
    let play = crash_and_deliver(&mut rig, |rig| {
        rig.keeper.reboot(Some(Id::from_bytes([0xbb; 16])), 9_000);
    });
    assert_eq!(play.clock_basis, "server_wall");
    // The wall clock was an hour fast at the send too, and the skew
    // measured then is taken off.
    assert_eq!(play.at_ms, Some(T0));
}

#[test]
fn where_the_machines_boot_cannot_be_read_the_run_stands_in_and_a_restart_breaks_the_age() {
    let mut rig = Rig::new();
    rig.keeper.reboot(None, 1_000_000);
    let play = crash_and_deliver(&mut rig, |rig| {
        // The crashed listen was stamped with the run it was heard in.
        let [staged] = rig.staged().try_into().unwrap();
        assert_eq!(staged.started.boot, id(0xb0));
    });
    assert_eq!(play.clock_basis, "server_wall");
    assert_eq!(play.at_ms, Some(T0));
    // In one run the run is as good as the machine's boot.
    rig.play(0);
    rig.pass(240_000);
    rig.pause();
    rig.skip(Direction::Next);
    rig.deliver();
    let newest = &rig.plays()[1];
    assert_eq!(newest.clock_basis, "hub_age");
}

#[test]
fn a_file_replaced_since_the_scan_is_not_played_and_its_entry_says_why() {
    let mut rig = Rig::new();
    let first = format!("{ROOT}/{}", ALBUM[0].file);
    rig.fake.replace(
        &first,
        crate::renderer::FileFacts {
            size_bytes: 1234,
            mtime_ms: 99,
        },
    );
    rig.play(0);
    // The first entry is marked, nothing was staged for it, and the second
    // plays.
    let queue = rig.queue();
    assert_eq!(queue[0].2.as_deref(), Some("file_changed"));
    assert_eq!(rig.player.state().current.unwrap().index, 1);
    rig.pass(10_000);
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].started.appearance, rig.tracks[1]);
}

#[test]
fn a_file_written_to_while_it_plays_ends_its_listen_at_the_next_seek_and_the_player_moves_on() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(20_000);
    rig.fake.rewrite_loaded();
    rig.seek(100_000);
    // What it played is kept, under the file that played it, and closed as
    // an error; the entry says why and the next one plays.
    let staged = rig.staged();
    let ended = staged[0].ended.clone().unwrap();
    assert_eq!(
        (
            ended.end_reason,
            ended.end_position_ms,
            staged[0].heard.played_ms
        ),
        (ritornel_domain::history::EndReason::Error, 20_000, 20_000)
    );
    assert_eq!(rig.queue()[0].2.as_deref(), Some("file_changed"));
    assert_eq!(rig.player.state().current.unwrap().index, 1);
    assert_eq!(rig.player.state().status, Status::Playing);
}

#[test]
fn a_close_that_cannot_be_saved_is_kept_whole_and_the_next_save_closes_it_as_it_ended() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(20_000);
    let stopped_at = rig.clock.now_ms();
    rig.break_writes("BEFORE UPDATE OF end_reason ON observation_outbox");
    // The stop is carried out; only the save of its listen waits.
    let request = rig.request("playback.stop");
    rig.player.stop(request, &rig.server).unwrap();
    assert!(rig.staged()[0].ended.is_none());
    rig.heal();
    rig.wait(3_000);

    // Closed as it ended, when it ended, and on its way to the hub.
    let [first] = rig.staged().try_into().unwrap();
    let ended = first.ended.unwrap();
    assert_eq!(
        (ended.end_reason, ended.ended_at_ms, first.heard.played_ms),
        (
            ritornel_domain::history::EndReason::Stopped,
            stopped_at,
            20_000
        )
    );
    assert_eq!(undelivered_listens(&rig.server).unwrap(), 1);

    // Another track, a shutdown and a restart: the resume continues that
    // track's listen, and nothing was left open to close as a crash.
    rig.play(1);
    rig.pass(10_000);
    rig.player.shutdown(&rig.server).unwrap();
    let second = rig.staged()[1].started.listen_id;
    assert!(rig.restart(0xb1).is_empty());
    assert_eq!(
        playback_session(&rig.server, rig.identity.server_id)
            .unwrap()
            .resume_listen,
        Some(second)
    );
}

/// A second of time on every clock, and a tick. Whether its save failed.
fn second(rig: &mut Rig) -> bool {
    rig.fake.advance(1000);
    rig.clock.set(rig.clock.now_ms() + 1000);
    rig.hub_clock.set(rig.hub_clock.now_ms() + 1000);
    rig.keeper.advance(1000);
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    rig.player.save_failing().is_some()
}

#[test]
fn frames_heard_while_the_listen_cannot_be_written_are_kept_with_its_start() {
    let mut rig = Rig::new();
    rig.break_writes("BEFORE INSERT ON observation_outbox");
    rig.play(0);
    // A second is heard and the listen cannot be written; then it can.
    assert!(second(&mut rig));
    rig.heal();
    assert!(!second(&mut rig));
    let request = rig.request("playback.stop");
    rig.player.stop(request, &rig.server).unwrap();
    // Two seconds were heard, from when the track began.
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(
        (listen.started.started_at_ms, listen.heard.played_ms),
        (T0, 2_000)
    );
    assert_eq!(listen.heard.ranges_json, "[[0,2000]]");
}

#[test]
fn a_track_left_while_its_listen_cannot_be_written_keeps_what_it_played() {
    let mut rig = Rig::new();
    rig.break_writes("BEFORE INSERT ON observation_outbox");
    rig.play(0);
    assert!(second(&mut rig));
    // Stopped before the listen could be written: what was heard is kept
    // for the next save.
    let request = rig.request("playback.stop");
    rig.player.stop(request, &rig.server).unwrap();
    assert!(rig.staged().is_empty());
    rig.heal();
    rig.wait(50);
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(
        (listen.started.started_at_ms, listen.heard.played_ms),
        (T0, 1_000)
    );
    assert!(listen.ended.is_some());
}

#[test]
fn a_crash_after_a_seek_back_closes_the_listen_where_its_last_checkpoint_was() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(100_000);
    rig.player.shutdown(&rig.server).unwrap();
    rig.restart(0xb1);
    // Resumed at 1:40, a second heard, back to the start, ten seconds
    // heard, and a crash.
    rig.resume();
    rig.pass(1_000);
    rig.seek(0);
    rig.pass(10_000);
    rig.clock.set(rig.clock.now_ms() + 2_000);
    rig.restart(0xb2);
    let resumed = rig.staged().pop().unwrap();
    assert_eq!(resumed.started.start_position_ms, 100_000);
    let ended = resumed.ended.unwrap();
    assert_eq!(
        (ended.end_reason, ended.end_position_ms),
        (ritornel_domain::history::EndReason::Crash, 10_000)
    );
}

#[test]
fn whether_the_heard_ranges_are_approximate_is_a_fact_kept_through_staging_and_delivery() {
    use super::listen::{Listen, MAX_RANGES};
    use super::store::{Ended, Saved};
    let cap = i64::try_from(MAX_RANGES).unwrap();
    // One range past the cap, then all of them heard again as one; and
    // exactly as many ranges as the cap, none joined.
    for (ranges, heard_whole, approximate) in [(cap + 1, true, true), (cap, false, false)] {
        let mut rig = Rig::new();
        rig.play(0);
        rig.pass(1_000);
        let started = rig.staged()[0].started.clone();
        let mut listen = Listen::new(started.clone());
        let rate = super::renderer::fake::RATE;
        for at in 0..ranges {
            listen.seek(at * 30);
            listen.heard(super::Played::frames(10, rate));
        }
        if heard_whole {
            listen.seek(0);
            listen.heard(super::Played::frames(200_000, rate));
        }
        let ended = Ended {
            end_position_ms: listen.position_ms(super::Played::frames(0, rate)),
            end_reason: ritornel_domain::history::EndReason::Stopped,
            ended_at_ms: rig.clock.now_ms(),
            ended_mono_ms: Some(2_000_000),
            handoff_mono_ms: None,
        };
        let saved = Saved {
            started,
            heard: listen.snapshot(super::Played::frames(0, rate)),
            position_ms: listen.position_ms(super::Played::frames(0, rate)),
            ended: Some(ended),
        };
        super::store::save_listens(
            &rig.server,
            rig.identity.server_id,
            vec![saved],
            (None, 0, None),
            2_000_000,
        )
        .unwrap();
        assert_eq!(rig.deliver().delivered.len(), 1);
        let (flag, count): (bool, i64) = rig
            .library
            .read(|connection| {
                Ok(connection.query_row(
                    "SELECT coalesce(json_extract(record, '$.heardRangesApproximate'), 0),
                            json_array_length(record, '$.heardRanges')
                     FROM history_observation WHERE kind = 'capture'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })
            .unwrap();
        let expected_count = if heard_whole { 1 } else { cap };
        assert_eq!(
            (flag, count),
            (approximate, expected_count),
            "{ranges} ranges"
        );
    }
}

#[test]
fn an_output_that_goes_away_ends_the_listen_as_output_lost_and_play_continues_it() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(30_000);
    rig.fake.lose_output();
    rig.wait(1_000);
    // The listen ended where the output went, and the player waits, paused
    // at that place.
    let [lost] = rig.staged().try_into().unwrap();
    let ended = lost.ended.clone().unwrap();
    assert_eq!(
        (
            ended.end_reason,
            ended.end_position_ms,
            lost.heard.played_ms
        ),
        (
            ritornel_domain::history::EndReason::OutputLost,
            30_000,
            30_000
        )
    );
    // The output is let go, and with it its rate: the place is saved where
    // the track was heard to, not at its end.
    let state = rig.player.state();
    assert_eq!((state.status, state.position_ms), (Status::Paused, 30_000));
    assert_eq!(rig.session_position(), 30_000);
    // Play opens the output again, from there, as a listen that continues
    // the lost one: one play.
    rig.resume();
    assert_eq!(rig.fake.loads().last().unwrap().1, 30_000);
    rig.pass(120_000);
    let staged = rig.staged();
    assert_eq!(staged[1].started.continues, Some(lost.started.listen_id));
    rig.skip(Direction::Next);
    rig.deliver();
    let plays = rig.plays();
    assert_eq!(plays[0].played_ms, Some(150_000));
    assert_eq!(plays[0].listens.len(), 2);
}

fn file(track: usize) -> std::path::PathBuf {
    format!("{ROOT}/{}", ALBUM[track].file).into()
}

#[test]
fn an_album_plays_gaplessly_and_each_track_is_a_listen_of_its_own_with_nothing_between() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    // The second track is opened as the first starts.
    assert_eq!(rig.fake.queued(), Some(file(1)));
    // The first ends half way through a step: the output goes straight on
    // into the second, which was never loaded on its own.
    rig.pass(239_500);
    rig.pass(1_000);
    assert_eq!(rig.fake.loads(), [(file(0), 0)]);
    let state = rig.player.state();
    assert_eq!(state.current.as_ref().unwrap().index, 1);
    assert_eq!((state.status, state.position_ms), (Status::Playing, 500));
    let [first, second] = rig.staged().try_into().unwrap();
    let ended = first.ended.as_ref().unwrap();
    assert_eq!(
        (ended.end_reason.as_str(), first.heard.played_ms),
        ("finished", 240_000)
    );
    // The second began the instant the first ended.
    assert_eq!(ended.ended_at_ms, T0 + 240_000);
    assert_eq!(second.started.started_at_ms, T0 + 240_000);
    assert_eq!(second.started.start_reason.as_str(), "auto_advance");
    assert_eq!(second.started.start_position_ms, 0);
    // And so on to the end of the album, which stops the player.
    rig.pass(300_000 + 25_000 + 200_000);
    let staged = rig.staged();
    assert_eq!(staged.len(), 4);
    assert_eq!(
        staged
            .iter()
            .map(|staged| staged.heard.played_ms)
            .collect::<Vec<_>>(),
        [240_000, 300_000, 25_000, 200_000]
    );
    assert_eq!(rig.fake.loads().len(), 1);
    assert_eq!(rig.player.state().status, Status::Stopped);
}

#[test]
fn a_track_is_said_to_begin_when_it_is_first_heard_joined_to_and_resumed_but_not_on_a_seek() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    let first = (rig.tracks[0], ALBUM[0].length_ms);
    let second = (rig.tracks[1], ALBUM[1].length_ms);
    // Not when it is asked for, but when it is first heard.
    assert_eq!(rig.began, []);
    rig.pass(10_000);
    assert_eq!(rig.began, [first]);
    // A pause says nothing; a resume says it again.
    rig.pause();
    rig.wait(5_000);
    assert_eq!(rig.began, [first]);
    rig.resume();
    assert_eq!(rig.began, [first, first]);
    // A seek within the track is the same listen.
    rig.seek(100_000);
    rig.pass(1_000);
    assert_eq!(rig.began, [first, first]);
    // The output runs straight on into the next track.
    rig.pass(140_000);
    assert_eq!(rig.player.state().current.unwrap().index, 1);
    assert_eq!(rig.began, [first, first, second]);
    // A skip begins the one after, once it is heard.
    rig.skip(Direction::Next);
    rig.pass(1_000);
    assert_eq!(rig.began.len(), 4);
    assert_eq!(rig.began[3].0, rig.tracks[2]);
}

#[test]
fn seek_before_first_frame_is_taken_in_carries_its_listen_on() {
    let mut rig = Rig::new();
    rig.play(0);
    // The output plays the track's first second while the seek is handed
    // down, after the player last took in what it said, and a second from
    // the new place while the seek prepares the next track.
    rig.busy(1_000);
    rig.seek(100_000);
    rig.busy(0);
    rig.pass(5_000);
    rig.skip(Direction::Next);
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(listen.started.appearance, rig.tracks[0]);
    assert_eq!(listen.started.start_position_ms, 0);
    assert_eq!(
        (
            listen.heard.played_ms,
            listen.heard.ranges_json.as_str(),
            listen.heard.seek_count,
        ),
        (7_000, "[[0,1000],[100000,106000]]", 1)
    );
    assert_eq!(listen.ended.unwrap().end_reason, EndReason::Next);
}

#[test]
fn a_jump_asked_for_within_the_entry_is_counted_and_playing_on_is_not() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(10_000);
    assert_eq!(rig.player.state().seeks, 0);
    // However small the jump.
    rig.seek(10_500);
    assert_eq!(rig.player.state().seeks, 1);
    // A seek that names an entry the player has left does nothing.
    let request = rig.request("playback.seek");
    let gone = id(0xee);
    rig.player
        .seek(request, gone, 1_000, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().seeks, 1);
    // A previous that starts the track again is a jump; a skip is not.
    rig.pass(5_000);
    rig.skip(Direction::Previous);
    assert_eq!(rig.player.state().seeks, 2);
    rig.skip(Direction::Next);
    assert_eq!(rig.player.state().seeks, 2);
}

#[test]
fn an_album_plays_at_its_album_gain_and_a_mix_at_each_tracks_own() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(2);
    rig.pass(5_000);
    let album = gain_names(&rig.fake.gains());
    assert_eq!(album, [(file(2), "album"), (file(3), "album")]);
    // The same tracks shuffled into a mix, or queued by hand.
    for context in [ContextKind::Query, ContextKind::Manual] {
        let mut rig = Rig::new();
        rig.fake.gapless();
        rig.play_as(2, (context, None));
        rig.pass(5_000);
        let mix = gain_names(&rig.fake.gains());
        assert_eq!(mix, [(file(2), "track"), (file(3), "track")]);
    }
}

fn gain_names(
    gains: &[(std::path::PathBuf, super::renderer::ReplayGain)],
) -> Vec<(std::path::PathBuf, &'static str)> {
    use super::renderer::ReplayGain;
    gains
        .iter()
        .map(|(path, gain)| {
            let gain = match gain {
                ReplayGain::Off => "off",
                ReplayGain::Track => "track",
                ReplayGain::Album => "album",
            };
            (path.clone(), gain)
        })
        .collect()
}

#[test]
fn a_short_track_has_the_next_prepared_as_it_starts_and_not_a_tick_later() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    let request = rig.request("playback.play");
    let what = PlayTracks {
        tracks: rig.tracks.clone(),
        start: Some(2),
        context: (ContextKind::Album, None),
        actor: None,
        shuffle: None,
        known: false,
    };
    rig.player
        .play(request, what, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.fake.queued(), Some(file(3)));
}

#[test]
fn a_seek_lets_the_prepared_track_go_and_it_is_prepared_again_at_once() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    rig.pass(215_000);
    assert_eq!(rig.fake.queued(), Some(file(1)));
    rig.seek(10_000);
    assert_eq!(rig.fake.queued(), Some(file(1)));
    let opened = |rig: &Rig| {
        let gains = rig.fake.gains();
        gains.iter().filter(|(path, _)| *path == file(1)).count()
    };
    assert_eq!(opened(&rig), 2);
    // A skip lets it go too, loads the next entry, and prepares the one
    // after it.
    rig.skip(Direction::Next);
    assert_eq!(rig.fake.loads().last(), Some(&(file(1), 0)));
    assert_eq!(rig.fake.queued(), Some(file(2)));
}

#[test]
fn the_volume_is_set_kept_and_given_to_the_output_again_after_a_restart() {
    let mut rig = Rig::new();
    let request = rig.request("playback.set");
    rig.player
        .set_volume(request, Some(0.4), None, &rig.server)
        .unwrap();
    assert_eq!(rig.fake.volume(), Some(0.4));
    let state = rig.player.state();
    assert_eq!((state.volume, state.muted), (0.4, false));
    // Muted, the output is given nothing, and the volume is kept.
    let request = rig.request("playback.set");
    rig.player
        .set_volume(request, None, Some(true), &rig.server)
        .unwrap();
    assert_eq!(rig.fake.volume(), Some(0.0));
    assert_eq!(rig.player.state().volume, 0.4);
    // Out of range is refused, and changes nothing.
    let request = rig.request("playback.set");
    assert!(matches!(
        rig.player.set_volume(request, Some(1.5), None, &rig.server),
        Err(crate::Error::Invalid(_))
    ));
    // A restart gives the output the volume it had.
    let fake = Fake::default();
    let (player, _) = Player::restore(
        setup(
            &rig.identity,
            rig.run,
            &rig.clock,
            &rig.keeper,
            &rig.entropy,
        ),
        fake.renderer(),
        &rig.server,
        Some(&rig.library),
    )
    .unwrap();
    let state = player.state();
    assert_eq!((state.volume, state.muted), (0.4, true));
    assert_eq!(fake.volume(), Some(0.0));
}

#[test]
fn a_join_taken_late_saves_what_the_next_track_has_played_so_a_crash_loses_no_more_than_five_seconds()
 {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    rig.pass(239_500);
    // The control thread stalls but the output keeps playing, crossing the
    // boundary and handing out eight seconds of the next track.
    rig.fake.advance(8_500);
    rig.clock.set(rig.clock.now_ms() + 8_500);
    rig.keeper.advance(8_500);
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert_eq!(rig.player.state().position_ms, 8_000);
    let [first, next] = rig.staged().try_into().unwrap();
    assert_eq!(first.ended.unwrap().ended_at_ms, T0 + 240_000);
    assert_eq!(next.started.started_at_ms, T0 + 240_000);
    rig.restart(0xb1);
    let [_, next] = rig.staged().try_into().unwrap();
    assert_eq!(next.ended.unwrap().end_reason.as_str(), "crash");
    assert!(
        8_000 - next.heard.played_ms <= 5_000,
        "heard 8000 ms but crash preserved only {} ms",
        next.heard.played_ms
    );
}

#[test]
fn pauses_and_seeks_after_a_join_checkpoint_what_was_heard() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    rig.pass(240_500);
    rig.pass(2_000);
    rig.pause();
    let [_, next] = rig.staged().try_into().unwrap();
    assert_eq!(next.heard.played_ms, 2_500);
    rig.wait(60_000);
    rig.resume();
    rig.pass(2_000);
    rig.seek(100_000);
    let [_, next] = rig.staged().try_into().unwrap();
    assert_eq!(next.heard.played_ms, 4_500);
    assert_eq!(next.heard.seek_count, 1);
    rig.pass(4_900);
    rig.restart(0xb1);
    let [_, next] = rig.staged().try_into().unwrap();
    assert!(9_400 - next.heard.played_ms <= 5_000);
}

#[test]
fn a_pause_and_resume_before_the_join_is_taken_lose_no_more_than_five_seconds_to_a_crash() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    rig.pass(239_500);
    rig.fake.advance(1_000);
    rig.clock.set(rig.clock.now_ms() + 1_000);
    rig.keeper.advance(1_000);
    rig.pause();
    rig.resume();
    rig.pass(4_600);
    assert_eq!(rig.player.state().position_ms, 5_100);
    rig.restart(0xb1);
    let [_, next] = rig.staged().try_into().unwrap();
    assert!(
        5_100 - next.heard.played_ms <= 5_000,
        "heard 5100 ms around pause/resume but crash preserved only {} ms",
        next.heard.played_ms
    );
}

#[test]
fn a_pause_at_the_very_end_of_a_track_starts_the_next_listen_when_it_is_heard() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    rig.pass(239_000);
    // The first ends exactly as this step does, and nothing of the next
    // is heard before the pause.
    rig.fake.advance(1_000);
    rig.clock.set(rig.clock.now_ms() + 1_000);
    rig.keeper.advance(1_000);
    rig.pause();
    rig.wait(2_000);
    rig.resume();
    rig.pass(1_000);
    let [first, next] = rig.staged().try_into().unwrap();
    assert_eq!(first.ended.unwrap().ended_at_ms, T0 + 240_000);
    assert_eq!(next.started.started_at_ms, T0 + 242_000);
    assert_eq!(rig.player.state().position_ms, 1_000);
}

// -------------------------------------------------------------- output closed while nothing plays

impl Rig {
    /// Pauses at `at_ms` into the first track, and waits until the output
    /// has been closed under it.
    fn paused_with_output_closed(&mut self, at_ms: i64) {
        self.play(0);
        self.pass(at_ms);
        self.pause();
        self.wait(super::CLOSE_OUTPUT_AFTER_MS);
        assert_eq!(self.fake.closes(), 1);
    }
}

#[test]
fn a_pause_closes_the_output_after_thirty_seconds_and_resume_carries_the_listen_on() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(60_000);
    rig.pause();
    let paused = rig.player.state();
    rig.wait(29_999);
    assert_eq!(rig.fake.closes(), 0);
    rig.wait(1);
    assert_eq!(rig.fake.closes(), 1);
    // Nothing the state says changes: the track, its format, the place
    // and the output are as they were, and the listen is still open.
    let closed = rig.player.state();
    assert_eq!(closed.revision, paused.revision);
    assert_eq!(closed.status, Status::Paused);
    assert_eq!(closed.position_ms, 60_000);
    assert_eq!(closed.current, paused.current);
    assert_eq!(closed.output, paused.output);
    let [open] = rig.staged().try_into().unwrap();
    assert_eq!(open.ended, None);
    // Play opens it again and loads the track where it was paused: the
    // same listen plays on to the end, one play.
    rig.resume();
    assert_eq!(rig.fake.loads(), [(file(0), 0), (file(0), 60_000)]);
    assert_eq!(rig.player.state().status, Status::Playing);
    rig.pass(180_000);
    let [listen] = rig.staged().try_into().unwrap();
    let ended = listen.ended.unwrap();
    assert_eq!(
        (
            ended.end_reason.as_str(),
            listen.heard.played_ms,
            listen.heard.ranges_json.as_str(),
            listen.heard.seek_count,
            listen.heard.pause_count,
        ),
        ("finished", 240_000, "[[0,240000]]", 0, 1)
    );
    assert_eq!(ended.ended_at_ms, T0 + 270_000);
    rig.deliver();
    assert_eq!(rig.plays().len(), 1);
}

#[test]
fn a_pause_shorter_than_thirty_seconds_keeps_the_output_and_each_pause_counts_afresh() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(10_000);
    rig.pause();
    rig.wait(29_000);
    rig.resume();
    rig.pass(10_000);
    rig.pause();
    rig.wait(29_000);
    assert_eq!(rig.fake.closes(), 0);
    assert_eq!(rig.fake.loads().len(), 1);
    rig.wait(1_000);
    assert_eq!(rig.fake.closes(), 1);
}

#[test]
fn a_seek_while_the_output_is_closed_is_heard_from_there_as_the_same_listen() {
    let mut rig = Rig::new();
    rig.paused_with_output_closed(60_000);
    rig.seek(100_000);
    // Nothing is opened for it until play.
    assert_eq!(rig.fake.loads().len(), 1);
    let state = rig.player.state();
    assert_eq!((state.status, state.position_ms), (Status::Paused, 100_000));
    assert_eq!(rig.session_position(), 100_000);
    rig.resume();
    assert_eq!(rig.fake.loads().last(), Some(&(file(0), 100_000)));
    rig.pass(140_000);
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(
        (
            listen.ended.unwrap().end_reason.as_str(),
            listen.heard.played_ms,
            listen.heard.ranges_json.as_str(),
            listen.heard.seek_count,
        ),
        ("finished", 200_000, "[[0,60000],[100000,240000]]", 1)
    );
}

#[test]
fn leaving_a_track_whose_output_is_closed_ends_its_listen_then() {
    let mut rig = Rig::new();
    rig.paused_with_output_closed(60_000);
    rig.wait(10_000);
    rig.stop();
    let [listen] = rig.staged().try_into().unwrap();
    let ended = listen.ended.unwrap();
    assert_eq!(
        (
            ended.end_reason.as_str(),
            ended.end_position_ms,
            ended.ended_at_ms,
            listen.heard.played_ms
        ),
        ("stopped", 60_000, T0 + 100_000, 60_000)
    );
    // A skip does the same, and waits on the next, paused, until play.
    let mut rig = Rig::new();
    rig.paused_with_output_closed(60_000);
    rig.skip(Direction::Next);
    let [first] = rig.staged().try_into().unwrap();
    assert_eq!(first.ended.unwrap().end_reason.as_str(), "next");
    assert_eq!(rig.player.state().status, Status::Paused);
    rig.resume();
    rig.pass(1_000);
    let [_, second] = rig.staged().try_into().unwrap();
    assert_eq!(second.started.appearance, rig.tracks[1]);
    assert_eq!(rig.fake.loads().last(), Some(&(file(1), 0)));
}

#[test]
fn stopping_or_reaching_the_end_of_the_queue_closes_the_output_after_thirty_seconds() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(10_000);
    rig.stop();
    rig.wait(29_000);
    assert_eq!(rig.fake.closes(), 0);
    rig.wait(1_000);
    assert_eq!(rig.fake.closes(), 1);
    // Play opens it again, from the entry's beginning.
    rig.resume();
    assert_eq!(rig.fake.loads().last(), Some(&(file(0), 0)));
    assert_eq!(rig.player.state().status, Status::Playing);

    let mut rig = Rig::new();
    rig.play(3);
    rig.pass(200_000);
    assert_eq!(rig.player.state().status, Status::Stopped);
    rig.wait(30_000);
    assert_eq!(rig.fake.closes(), 1);
}

#[test]
fn the_track_after_one_whose_output_was_closed_is_joined_again_once_it_plays() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    assert_eq!(rig.fake.queued(), Some(file(1)));
    rig.pass(200_000);
    rig.pause();
    rig.wait(30_000);
    assert_eq!(rig.fake.queued(), None);
    // Ticks while it is closed prepare nothing.
    rig.wait(1_000);
    assert_eq!(rig.fake.queued(), None);
    // The resume opens nothing but the output; the next tick prepares it.
    let request = rig.request("playback.resume");
    let catalog = Away::new(&rig.library, &rig.away);
    rig.player
        .resume(request, &rig.server, Some(&catalog))
        .unwrap();
    assert_eq!(rig.fake.queued(), None);
    rig.tick();
    assert_eq!(rig.fake.queued(), Some(file(1)));
    rig.pass(41_000);
    let state = rig.player.state();
    assert_eq!(state.current.unwrap().index, 1);
    assert_eq!(state.position_ms, 1_000);
    assert_eq!(rig.fake.loads().len(), 2);
}

impl Rig {
    /// Lets `ms` pass on every clock with no tick, as between two ticks.
    fn between_ticks(&mut self, ms: i64) {
        self.clock.set(self.clock.now_ms() + ms);
        self.hub_clock.set(self.hub_clock.now_ms() + ms);
        self.keeper.advance(ms);
    }
}

#[test]
fn a_paused_output_gone_stale_is_closed_a_second_later_and_the_first_resume_plays_on_a_fresh_one() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(60_000);
    rig.pause();
    rig.wait(1_000);
    rig.fake.go_stale();
    rig.wait(999);
    assert_eq!(rig.fake.closes(), 0);
    rig.wait(1);
    assert_eq!(rig.fake.closes(), 1);
    rig.resume();
    rig.pass(1_000);
    let state = rig.player.state();
    assert_eq!((state.status, state.position_ms), (Status::Playing, 61_000));
    assert_eq!(state.output_failing, None);
}

#[test]
fn an_output_gone_stale_just_before_a_resume_is_opened_afresh_once_and_plays_on() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(60_000);
    rig.pause();
    rig.wait(5_000);
    // The stream stops a moment before play: it is not stale yet, and is
    // played through.
    rig.fake.go_stale();
    rig.resume();
    assert_eq!((rig.fake.closes(), rig.fake.loads().len()), (0, 1));
    let began = rig.began.len();
    // It asks for nothing for a second: it is opened afresh, there, and
    // plays on, with nothing said but that it plays.
    rig.pass(1_000);
    assert_eq!(rig.fake.closes(), 1);
    assert_eq!(rig.fake.loads().last(), Some(&(file(0), 60_000)));
    rig.pass(1_000);
    let state = rig.player.state();
    assert_eq!((state.status, state.position_ms), (Status::Playing, 61_000));
    assert_eq!(state.output_failing, None);
    assert_eq!(rig.began.len(), began);
    rig.pass(179_000);
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(
        (
            listen.ended.unwrap().end_reason.as_str(),
            listen.heard.played_ms,
            listen.heard.pause_count
        ),
        ("finished", 240_000, 1)
    );
}

#[test]
fn an_output_opened_afresh_that_goes_stale_too_is_not_opened_again_and_is_lost() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(60_000);
    rig.pause();
    rig.wait(5_000);
    // Every stream stops as it opens, as on a device that is gone.
    rig.fake.stay_stale();
    rig.resume();
    rig.pass(1_000);
    assert_eq!(rig.fake.loads().len(), 2);
    // The second is not replaced: it stalls, and the player waits on it.
    rig.pass(5_000);
    let state = rig.player.state();
    assert_eq!((state.status, state.position_ms), (Status::Paused, 60_000));
    assert_eq!(
        state.output_failing.unwrap().detail,
        "the output stopped taking sound"
    );
    let [lost] = rig.staged().try_into().unwrap();
    assert_eq!(lost.ended.unwrap().end_reason.as_str(), "output_lost");
    rig.wait(60_000);
    assert_eq!(rig.fake.loads().len(), 2);
}

#[test]
fn a_seek_on_a_paused_output_gone_stale_before_a_tick_closes_it_and_moves_the_place() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(60_000);
    rig.pause();
    rig.wait(1_000);
    rig.fake.go_stale();
    rig.between_ticks(1_000);
    rig.seek(100_000);
    assert_eq!(rig.fake.closes(), 1);
    let state = rig.player.state();
    assert_eq!((state.status, state.position_ms), (Status::Paused, 100_000));
    assert_eq!(state.output_failing, None);
    let [open] = rig.staged().try_into().unwrap();
    assert_eq!(open.ended, None);
    rig.resume();
    assert_eq!(rig.fake.loads().last(), Some(&(file(0), 100_000)));
}

#[test]
fn a_resume_through_an_output_opened_again_is_said_to_begin_once_it_is_heard() {
    let mut rig = Rig::new();
    rig.paused_with_output_closed(60_000);
    let began = rig.began.len();
    rig.resume();
    assert_eq!(rig.began.len(), began);
    rig.pass(1_000);
    assert_eq!(rig.began.len(), began + 1);
    assert_eq!(rig.began.last().unwrap().0, rig.tracks[0]);
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(listen.ended, None);
}

#[test]
fn a_shutdown_with_the_output_closed_ends_the_listen_where_it_was_moved_to() {
    let mut rig = Rig::new();
    rig.paused_with_output_closed(60_000);
    rig.seek(100_000);
    rig.player.shutdown(&rig.server).unwrap();
    let [listen] = rig.staged().try_into().unwrap();
    let ended = listen.ended.clone().unwrap();
    assert_eq!(
        (
            ended.end_reason.as_str(),
            ended.end_position_ms,
            listen.heard.played_ms,
            listen.heard.seek_count
        ),
        ("shutdown", 100_000, 60_000, 1)
    );
    let session = playback_session(&rig.server, rig.identity.server_id).unwrap();
    assert_eq!(
        (session.position_ms, session.resume_listen),
        (100_000, Some(listen.started.listen_id))
    );
    // After the restart, play carries it on from there.
    rig.restart(0xb1);
    rig.resume();
    rig.pass(1_000);
    let [_, resumed] = rig.staged().try_into().unwrap();
    assert_eq!(resumed.started.continues, Some(listen.started.listen_id));
    assert_eq!(resumed.started.start_position_ms, 100_000);
}

#[test]
fn a_mute_while_the_output_is_closed_is_what_it_opens_again_with() {
    let mut rig = Rig::new();
    rig.paused_with_output_closed(60_000);
    let request = rig.request("playback.set");
    rig.player
        .set_volume(request, Some(0.4), Some(true), &rig.server)
        .unwrap();
    rig.resume();
    assert_eq!(rig.fake.volume(), Some(0.0));
    let request = rig.request("playback.set");
    rig.player
        .set_volume(request, None, Some(false), &rig.server)
        .unwrap();
    assert_eq!(rig.fake.volume(), Some(0.4));
}

#[test]
fn a_kept_master_let_go_while_the_output_was_closed_is_fetched_again_and_its_listen_carries_on() {
    let mut rig = Rig::new();
    rig.elsewhere(&[0]);
    rig.play(0);
    let wanted = rig.player.wanted().unwrap();
    rig.hand_back(wanted, Ok(()));
    rig.pass(60_000);
    rig.pause();
    rig.wait(super::CLOSE_OUTPUT_AFTER_MS);
    assert_eq!(rig.fake.closes(), 1);
    // The satellite lets the master it kept go, to make room.
    rig.fake.broken(file(0), "missing");
    rig.resume();
    // Not blamed: it is fetched again, and waited for, its listen open.
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.position_ms),
        (Status::Buffering, 60_000)
    );
    assert_eq!(rig.queue()[0].2, None);
    let [open] = rig.staged().try_into().unwrap();
    assert_eq!(open.ended, None);
    rig.fake.track(file(0), 240_000);
    let wanted = rig.player.wanted().unwrap();
    let began = rig.began.len();
    rig.fetched(wanted, Ok(()));
    assert_eq!(rig.fake.loads().last(), Some(&(file(0), 60_000)));
    // Said to begin again once, as it is heard.
    assert_eq!(rig.began.len(), began);
    rig.pass(1_000);
    assert_eq!(rig.began.len(), began + 1);
    rig.pass(179_000);
    assert_eq!(rig.began.len(), began + 1);
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(
        (
            listen.ended.unwrap().end_reason.as_str(),
            listen.heard.played_ms
        ),
        ("finished", 240_000)
    );
}

impl Rig {
    /// Plays the first track, a master fetched as a satellite fetches it,
    /// pauses it a minute in, closes the output, and lets the master go:
    /// resume then waits for it to be fetched again.
    fn paused_with_master_let_go(&mut self) {
        self.elsewhere(&[0]);
        self.play(0);
        let wanted = self.player.wanted().unwrap();
        self.hand_back(wanted, Ok(()));
        self.pass(60_000);
        self.pause();
        self.wait(super::CLOSE_OUTPUT_AFTER_MS);
        self.fake.broken(file(0), "missing");
        self.resume();
        assert_eq!(self.player.state().status, Status::Buffering);
    }
}

#[test]
fn a_seek_while_a_master_let_go_is_fetched_again_moves_the_listen_it_carries_on() {
    let mut rig = Rig::new();
    rig.paused_with_master_let_go();
    rig.seek(100_000);
    rig.fake.track(file(0), 240_000);
    let wanted = rig.player.wanted().unwrap();
    rig.fetched(wanted, Ok(()));
    assert_eq!(rig.fake.loads().last(), Some(&(file(0), 100_000)));
    rig.pass(140_000);
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(
        (
            listen.ended.unwrap().end_reason.as_str(),
            listen.heard.played_ms,
            listen.heard.ranges_json.as_str(),
            listen.heard.seek_count,
        ),
        ("finished", 200_000, "[[0,60000],[100000,240000]]", 1)
    );
}

#[test]
fn a_file_changed_while_its_output_was_closed_is_not_played_even_where_the_library_knows_it() {
    let mut rig = Rig::new();
    rig.paused_with_output_closed(60_000);
    // Another file of the same length is in its place, and the library
    // already reads it, as a satellite's cache does: it is not played
    // under the listen of the file it replaced.
    let changed = super::FileFacts {
        size_bytes: 1_000,
        mtime_ms: 1,
    };
    rig.fake.replace(file(0), changed);
    let item = rig.items[0];
    rig.library
        .write(
            WriteRequest {
                method: "test.facts",
                command: None,
                client: None,
            }
            .scoped(
                WriteScope::ItemsOnly,
                InvalidationSet::MEMBERSHIP | InvalidationSet::METADATA,
            ),
            move |write| {
                write.connection().execute(
                    "UPDATE source_item SET size_bytes = ?1, mtime_ms = ?2 WHERE id = ?3",
                    (1_000, 1, item),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    rig.resume();
    assert_eq!(rig.queue()[0].2.as_deref(), Some("file_changed"));
    assert_eq!(rig.fake.loads().last(), Some(&(file(1), 0)));
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(listen.ended.unwrap().end_reason.as_str(), "error");
}

#[test]
fn an_output_that_cannot_be_opened_afresh_in_place_of_a_stale_one_says_so() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(60_000);
    rig.pause();
    rig.wait(5_000);
    rig.fake.go_stale();
    rig.resume();
    rig.fake.refuse_output(true);
    let revision = rig.player.state().revision;
    rig.between_ticks(1_000);
    let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(events.contains(&super::PlayerEvent::State), "{events:?}");
    let state = rig.player.state();
    assert!(state.revision > revision);
    assert_eq!((state.status, state.position_ms), (Status::Paused, 60_000));
    assert!(state.output_failing.is_some());
    let [lost] = rig.staged().try_into().unwrap();
    assert_eq!(lost.ended.unwrap().end_reason.as_str(), "output_lost");
}

#[test]
fn an_output_that_cannot_be_opened_again_on_resume_leaves_the_player_paused_where_it_was() {
    let mut rig = Rig::new();
    rig.paused_with_output_closed(60_000);
    rig.fake.refuse_output(true);
    rig.resume();
    let state = rig.player.state();
    assert_eq!((state.status, state.position_ms), (Status::Paused, 60_000));
    assert!(state.output_failing.is_some());
    let [lost] = rig.staged().try_into().unwrap();
    assert_eq!(
        lost.ended.as_ref().unwrap().end_reason.as_str(),
        "output_lost"
    );
    // Nothing is tried again by itself.
    rig.wait(60_000);
    assert_eq!(rig.fake.loads().len(), 1);
    // Once the output is back, play carries the listen on.
    rig.fake.refuse_output(false);
    rig.resume();
    assert_eq!(rig.fake.loads().last(), Some(&(file(0), 60_000)));
    assert_eq!(rig.player.state().output_failing, None);
    rig.pass(1_000);
    let [_, resumed] = rig.staged().try_into().unwrap();
    assert_eq!(resumed.started.continues, Some(lost.started.listen_id));
}

// ---------------------------------------------------------------- the queue's orders and edits

impl Rig {
    fn set(&mut self, shuffle: Option<bool>, repeat: Option<super::Repeat>) {
        let request = self.request("playback.set");
        let settings = super::Settings {
            shuffle,
            repeat,
            ..super::Settings::default()
        };
        self.player.set(request, settings, &self.server).unwrap();
    }

    /// The entries in play order.
    fn play_order(&self) -> Vec<Id> {
        self.player
            .window(super::Order::Play, 0, usize::MAX)
            .entries
            .into_iter()
            .map(|(entry, ..)| entry)
            .collect()
    }

    fn add(
        &mut self,
        track: usize,
        place: super::Place,
        expected: Option<i64>,
    ) -> Result<super::Done, crate::Error> {
        let request = self.request("queue.add");
        let what = super::AddTracks {
            known: false,
            tracks: vec![self.tracks[track]],
            place,
            context: (ContextKind::Manual, None),
            actor: None,
            play_if_empty: false,
        };
        self.player
            .add(request, expected, what, &self.server, Some(&self.library))
    }

    fn appearance(&self) -> Id {
        self.player
            .state()
            .current
            .unwrap()
            .track
            .unwrap()
            .appearance
    }
}

#[test]
fn shuffle_is_a_stored_order_that_a_restart_keeps_and_previous_walks_back_through() {
    let mut rig = Rig::new();
    rig.play(1);
    let playing = rig.entry();
    rig.set(Some(true), None);
    let order = rig.play_order();
    assert_eq!(order.len(), 4);
    assert_eq!(order[0], playing, "the entry on plays first");
    assert!(rig.player.state().shuffle);
    // It plays on in that order.
    rig.pass(300_000);
    assert_eq!(rig.entry(), order[1]);
    rig.pass(2_000);
    // A restart keeps the order, paused.
    rig.player.shutdown(&rig.server).unwrap();
    rig.restart(0xb1);
    assert_eq!(rig.play_order(), order);
    let state = rig.player.state();
    assert!(state.shuffle);
    assert_eq!((state.status, rig.entry()), (Status::Paused, order[1]));
    // Previous goes back through what was heard.
    rig.resume();
    rig.skip(Direction::Previous);
    assert_eq!(rig.entry(), order[0]);
    // Each listen says whether shuffle chose it: the first was chosen by
    // hand before shuffle was on, and every one after by the order.
    let shuffled: Vec<bool> = rig.staged().iter().map(|l| l.started.shuffle).collect();
    assert!(!shuffled[0]);
    assert!(
        shuffled[1..].iter().all(|shuffled| *shuffled),
        "{shuffled:?}"
    );
    // Off goes back to queue order at the entry on.
    rig.set(Some(false), None);
    let state = rig.player.state();
    assert!(!state.shuffle);
    assert_eq!(rig.entry(), playing);
    assert_eq!(state.current.unwrap().index, 1);
}

#[test]
fn repeat_one_plays_the_entry_again_as_a_new_listen_and_next_still_moves_on() {
    let mut rig = Rig::new();
    rig.play(2);
    rig.set(None, Some(super::Repeat::One));
    assert_eq!(rig.player.state().repeat, super::Repeat::One);
    rig.pass(26_000);
    assert_eq!(rig.player.state().current.unwrap().index, 2);
    let staged = rig.staged();
    assert_eq!(staged.len(), 2);
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "finished"
    );
    assert_eq!(staged[1].started.start_reason.as_str(), "repeat");
    rig.skip(Direction::Next);
    assert_eq!(rig.player.state().current.unwrap().index, 3);
}

/// The library has the first song as 240 s, from a guess, and it is 300 s.
#[test]
fn song_longer_than_the_library_has_it_shows_its_length_so_far() {
    let mut rig = Rig::new();
    rig.fake.track(file(0), 300_000);
    rig.play(0);
    let shown = |rig: &Rig| {
        let state = rig.player.state();
        (state.position_ms, state.duration_ms.unwrap())
    };
    rig.pass(239_000);
    assert_eq!(shown(&rig), (239_000, 240_000));
    rig.pass(1_000);
    assert_eq!(shown(&rig), (240_000, 240_000));
    for second in 241..300 {
        let revision = rig.player.state().revision;
        rig.pass(1_000);
        assert_eq!(shown(&rig), (second * 1_000, second * 1_000));
        // Whoever follows the player is told, or its clock would stop.
        assert!(rig.player.state().revision > revision);
    }
    // Sought back in, it keeps the length that is known by now.
    rig.seek(250_000);
    assert_eq!(shown(&rig), (250_000, 299_000));
    rig.pass(51_000);
    assert_eq!(rig.player.state().current.unwrap().index, 1);
    // One listen, of all that was heard. What makes it a play goes by the length
    // the library had.
    let staged = rig.staged();
    let ended = staged[0].ended.as_ref().unwrap();
    assert_eq!(ended.end_reason.as_str(), "finished");
    assert_eq!(staged[0].started.track_duration_ms, 240_000);
    assert_eq!(staged[0].heard.played_ms, 349_000);
    assert_eq!(staged[0].heard.ranges_json, "[[0,300000]]");
    assert_eq!(staged[0].heard.max_position_ms, 300_000);
    assert_eq!(ended.end_position_ms, 300_000);
}

/// Each pause is between two seconds, past the length so far, and long enough for the
/// output to be closed. The song goes on where its listen does.
#[test]
fn song_longer_than_the_library_has_it_goes_on_after_its_output_was_closed() {
    let mut rig = Rig::new();
    rig.fake.track(file(0), 300_000);
    rig.play(0);
    rig.pass(241_000);
    for paused_at in [241_300, 242_600, 243_900] {
        rig.fake.advance(300);
        rig.between_ticks(300);
        rig.pause();
        assert_eq!(rig.player.state().position_ms, paused_at);
        let closes = rig.fake.closes();
        rig.wait(super::CLOSE_OUTPUT_AFTER_MS);
        assert_eq!(rig.fake.closes(), closes + 1);
        rig.resume();
        assert_eq!(rig.fake.loads().last().unwrap().1, paused_at as u64);
        rig.pass(1_000);
    }
    // To its end, 55,100 ms on, and into the next.
    rig.pass(56_000);
    assert_eq!(rig.player.state().current.unwrap().index, 1);
    let staged = rig.staged();
    let first = &staged[0];
    assert_eq!(first.started.track_duration_ms, 240_000);
    assert_eq!(first.heard.ranges_json, "[[0,300000]]");
    assert_eq!(first.heard.played_ms, 300_000);
    assert_eq!(first.heard.max_position_ms, 300_000);
    assert_eq!(first.ended.as_ref().unwrap().end_position_ms, 300_000);
}

#[test]
fn song_longer_than_the_library_has_it_comes_back_after_a_crash_where_it_was() {
    let mut rig = Rig::new();
    rig.fake.track(file(0), 300_000);
    rig.play(0);
    rig.pass(299_000);
    assert_eq!(rig.restart(0xb1).len(), 1);
    let state = rig.player.state();
    assert_eq!(
        (state.position_ms, state.duration_ms),
        (295_000, Some(295_000))
    );
    let closed = &rig.staged()[0];
    assert_eq!(closed.heard.ranges_json, "[[0,295000]]");
    assert_eq!(closed.ended.as_ref().unwrap().end_position_ms, 295_000);
    rig.fake.track(file(0), 300_000);
    rig.resume();
    assert_eq!(rig.fake.loads().last().unwrap().1, 295_000);
    rig.pass(6_000);
    let staged = rig.staged();
    let resumed = staged
        .iter()
        .find(|listen| listen.started.start_position_ms == 295_000)
        .unwrap();
    assert_eq!(resumed.heard.ranges_json, "[[295000,300000]]");
}

#[test]
fn song_longer_than_the_library_has_it_is_sought_as_far_as_it_shows() {
    let mut rig = Rig::new();
    rig.fake.track(file(0), 300_000);
    rig.play(0);
    rig.pass(299_000);
    rig.restart(0xb1);
    rig.fake.track(file(0), 300_000);
    let place = |rig: &Rig| {
        let state = rig.player.state();
        (state.position_ms, state.duration_ms.unwrap())
    };
    // Back from 4:55, before anything is loaded: the library has it end at 4:00.
    rig.seek(285_000);
    assert_eq!(place(&rig).0, 285_000);
    rig.resume();
    assert_eq!(rig.fake.loads().last().unwrap().1, 285_000);
    // Right after, back and forward again, and never past what it shows.
    rig.seek(270_000);
    assert_eq!(place(&rig), (270_000, 285_000));
    rig.seek(280_000);
    assert_eq!(place(&rig), (280_000, 285_000));
    rig.seek(299_000);
    assert_eq!(place(&rig), (285_000, 285_000));
    rig.pass(10_000);
    assert_eq!(place(&rig), (295_000, 295_000));
}

#[test]
fn repeat_all_starts_again_at_the_end_and_with_shuffle_in_a_new_order() {
    let mut rig = Rig::new();
    rig.play(3);
    rig.set(None, Some(super::Repeat::All));
    rig.pass(201_000);
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Playing, 0)
    );
    // Previous from the first goes round to the last.
    rig.skip(Direction::Previous);
    assert_eq!(rig.player.state().current.unwrap().index, 3);

    rig.set(Some(true), None);
    let before = rig.player.state().queue_revision;
    let last = *rig.play_order().last().unwrap();
    for _ in 0..3 {
        rig.skip(Direction::Next);
    }
    assert_eq!(rig.entry(), last);
    rig.skip(Direction::Next);
    let state = rig.player.state();
    assert_eq!(state.status, Status::Playing);
    assert_eq!(state.queue_revision, before + 1, "a new order was written");
    let order = rig.play_order();
    assert_eq!(rig.entry(), order[0]);
    assert_ne!(
        order[0], last,
        "what just ended does not open the new order"
    );
}

#[test]
fn a_song_added_to_play_next_plays_next_in_queue_order_and_shuffled() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.add(3, super::Place::Next, None).unwrap();
    let up = rig.player.window(super::Order::UpNext, 0, 10);
    assert_eq!(up.total, 4);
    rig.pass(241_000);
    assert_eq!(rig.appearance(), rig.tracks[3]);

    rig.set(Some(true), None);
    rig.add(2, super::Place::Next, None).unwrap();
    rig.skip(Direction::Next);
    assert_eq!(rig.appearance(), rig.tracks[2]);
    // At the end while shuffled, it is among what is still to play.
    let played = rig.entry();
    let added = rig.add(1, super::Place::End, None).unwrap();
    assert!(!added.replayed);
    let order = rig.play_order();
    let at = order.iter().position(|entry| *entry == played).unwrap();
    let up: Vec<Id> = rig
        .player
        .window(super::Order::UpNext, 0, 10)
        .entries
        .into_iter()
        .map(|(entry, ..)| entry)
        .collect();
    assert_eq!(up, order[at + 1..]);
    assert_eq!(rig.queue().len(), 7);
}

#[test]
fn a_stale_queue_edit_is_refused_with_a_conflict_and_changes_nothing() {
    let mut rig = Rig::new();
    rig.play(0);
    let seen = rig.player.state().queue_revision;
    rig.add(3, super::Place::End, Some(seen)).unwrap();
    let now = rig.player.state().queue_revision;
    assert_eq!(now, seen + 1);
    let queue = rig.queue();

    let stale = rig.add(2, super::Place::Next, Some(seen));
    assert!(matches!(stale, Err(crate::Error::StaleQueue { current }) if current == now));
    let request = rig.request("queue.remove");
    let entries = [queue[1].0];
    let stale = rig.player.remove(
        request,
        Some(seen),
        &entries,
        &rig.server,
        Some(&rig.library),
    );
    assert!(matches!(stale, Err(crate::Error::StaleQueue { .. })));
    let request = rig.request("queue.move");
    let stale = rig.player.move_entries(
        request,
        Some(seen),
        &entries,
        super::Place::Next,
        &rig.server,
    );
    assert!(matches!(stale, Err(crate::Error::StaleQueue { .. })));
    let request = rig.request("queue.clear");
    let stale = rig.player.clear(request, Some(seen), &rig.server);
    assert!(matches!(stale, Err(crate::Error::StaleQueue { .. })));
    // Nothing changed, in memory or in the file.
    assert_eq!(rig.queue(), queue);
    assert_eq!(rig.player.state().queue_revision, now);
    assert_eq!(
        playback_session(&rig.server, rig.identity.server_id)
            .unwrap()
            .queue_revision,
        now
    );
    assert_eq!(
        super::store::queue(&rig.server, rig.identity.server_id)
            .unwrap()
            .len(),
        queue.len()
    );
    // An edit on the revision there is goes through.
    let request = rig.request("queue.remove");
    rig.player
        .remove(
            request,
            Some(now),
            &entries,
            &rig.server,
            Some(&rig.library),
        )
        .unwrap();
    assert_eq!(rig.queue().len(), 4);
}

#[test]
fn taking_out_the_playing_entry_ends_its_listen_as_removed_and_plays_the_next() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(10_000);
    let request = rig.request("queue.remove");
    let playing = [rig.entry()];
    rig.player
        .remove(request, None, &playing, &rig.server, Some(&rig.library))
        .unwrap();
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    let state = rig.player.state();
    assert_eq!(state.status, Status::Playing);
    assert_eq!(state.queue_length, 3);
    assert_eq!(rig.appearance(), rig.tracks[1]);
    let staged = rig.staged();
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "removed"
    );
    // The place saved is the new entry's.
    let session = playback_session(&rig.server, rig.identity.server_id).unwrap();
    let rows = queue(&rig.server, rig.identity.server_id).unwrap();
    assert_eq!(
        session.current,
        rows.iter()
            .find(|entry| entry.entry_id == rig.entry())
            .map(|entry| entry.row)
    );
}

#[test]
fn moved_entries_play_in_their_new_place_and_jump_plays_one_now() {
    let mut rig = Rig::new();
    rig.play(0);
    let queue = rig.queue();
    // The last to straight after the one playing.
    let request = rig.request("queue.move");
    rig.player
        .move_entries(
            request,
            None,
            &[queue[3].0],
            super::Place::Next,
            &rig.server,
        )
        .unwrap();
    rig.pass(5_000);
    rig.skip(Direction::Next);
    assert_eq!(rig.entry(), queue[3].0);
    rig.pass(5_000);
    // After itself is refused.
    let request = rig.request("queue.move");
    let refused = rig.player.move_entries(
        request,
        None,
        &[queue[1].0],
        super::Place::After(queue[1].0),
        &rig.server,
    );
    assert!(matches!(refused, Err(crate::Error::Invalid(_))));
    // Jump plays the one named now, and the listen it left ends as jump.
    let request = rig.request("playback.jump");
    rig.player
        .jump(request, queue[2].0, &rig.server, Some(&rig.library))
        .unwrap();
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert_eq!(rig.entry(), queue[2].0);
    let reasons: Vec<&str> = rig
        .staged()
        .iter()
        .filter_map(|listen| listen.ended.as_ref())
        .map(|ended| ended.end_reason.as_str())
        .collect();
    assert_eq!(reasons, ["next", "jump"]);
}

#[test]
fn clearing_the_queue_stops_the_player_and_adding_to_none_waits_on_the_first() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(5_000);
    let request = rig.request("queue.clear");
    rig.player.clear(request, None, &rig.server).unwrap();
    let state = rig.player.state();
    assert_eq!((state.status, state.queue_length), (Status::Stopped, 0));
    assert!(state.current.is_none());
    assert_eq!(queue(&rig.server, rig.identity.server_id).unwrap().len(), 0);
    rig.add(2, super::Place::Next, None).unwrap();
    let state = rig.player.state();
    assert_eq!(state.status, Status::Stopped);
    assert_eq!(rig.appearance(), rig.tracks[2]);
    rig.resume();
    assert_eq!(rig.player.state().status, Status::Playing);
}

#[test]
fn a_replayed_edit_is_answered_from_its_receipt_and_adds_nothing_twice() {
    let mut rig = Rig::new();
    rig.play(0);
    let request = rig.request("queue.add");
    let command = request.command;
    let what = super::AddTracks {
        known: false,
        tracks: vec![rig.tracks[2]],
        place: super::Place::Next,
        context: (ContextKind::Manual, None),
        actor: None,
        play_if_empty: false,
    };
    let first = rig
        .player
        .add(request, None, what.clone(), &rig.server, Some(&rig.library))
        .unwrap();
    let again = Request {
        command,
        method: "queue.add",
        answer: Box::new(|_| String::from("never")),
    };
    let second = rig
        .player
        .add(again, None, what, &rig.server, Some(&rig.library))
        .unwrap();
    assert!(second.replayed);
    assert_eq!(second.answer, first.answer);
    assert_eq!(rig.queue().len(), 5);
}

#[test]
fn the_track_prepared_for_a_join_is_the_one_shuffle_and_repeat_say_follows_and_an_edit_lets_it_go()
{
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    rig.set(Some(true), None);
    let order = rig.play_order();
    let second = rig
        .queue()
        .iter()
        .position(|entry| entry.0 == order[1])
        .unwrap();
    // Thirty seconds from the end, what is prepared is what plays next in
    // the shuffled order.
    rig.pass(215_000);
    assert_eq!(rig.fake.queued(), Some(file(second)));
    // Adding a song to play next changes what follows: the one prepared
    // goes, and the added one is prepared in its place.
    rig.add(2, super::Place::Next, None).unwrap();
    assert_eq!(rig.fake.queued(), None);
    rig.pass(1_000);
    assert_eq!(rig.fake.queued(), Some(file(2)));
    // Repeat one: the same track follows, and joins as a repeat.
    rig.set(None, Some(super::Repeat::One));
    assert_eq!(rig.fake.queued(), None);
    rig.pass(1_000);
    assert_eq!(rig.fake.queued(), Some(file(0)));
    rig.pass(30_000);
    let state = rig.player.state();
    assert_eq!(state.current.unwrap().index, 0);
    let staged = rig.staged();
    assert_eq!(staged.len(), 2);
    assert_eq!(staged[1].started.start_reason.as_str(), "repeat");
}

impl Rig {
    /// Plays these tracks of the album, in this order, from the first.
    fn play_tracks(&mut self, tracks: &[usize]) {
        let request = self.request("playback.play");
        let what = PlayTracks {
            tracks: tracks.iter().map(|track| self.tracks[*track]).collect(),
            start: Some(0),
            context: (ContextKind::Album, Some(id(0xa1))),
            actor: None,
            shuffle: None,
            known: false,
        };
        let catalog = Away::new(&self.library, &self.away);
        self.player
            .play(request, what, &self.server, Some(&catalog))
            .unwrap();
        self.player.tick(&self.server, Some(&catalog)).unwrap();
    }
}

#[test]
fn with_repeat_all_an_entry_that_fails_never_comes_round_to_itself() {
    let mut rig = Rig::new();
    rig.play_tracks(&[0]);
    rig.set(None, Some(super::Repeat::All));
    rig.pass(20_000);
    rig.fake.rewrite_loaded();
    rig.seek(100_000);
    rig.pass(2_000);
    // Its only entry failed: the player stops rather than open it again.
    assert_eq!(rig.player.state().status, Status::Stopped);
    assert_eq!(rig.fake.loads(), [(file(0), 0)]);
    let [failed] = rig.staged().try_into().unwrap();
    assert_eq!(
        failed.ended.unwrap().end_reason,
        ritornel_domain::history::EndReason::Error
    );

    // With another entry, the failed last one goes round to it.
    let mut rig = Rig::new();
    rig.play_tracks(&[0, 1]);
    rig.set(None, Some(super::Repeat::All));
    rig.skip(Direction::Next);
    rig.pass(20_000);
    rig.fake.rewrite_loaded();
    rig.seek(100_000);
    rig.pass(1_000);
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Playing, 0)
    );
}

#[test]
fn adding_to_an_empty_queue_selects_the_first_entry_in_the_same_write_as_its_receipt() {
    let mut rig = Rig::new();
    let command = Command {
        id: id(0x77),
        fingerprint: Fingerprint::of("queue.add", &[0x77]),
    };
    let request = || Request {
        command,
        method: "queue.add",
        answer: Box::new(|summary| summary.queue_revision.to_string()),
    };
    let what = super::AddTracks {
        known: false,
        tracks: vec![rig.tracks[2]],
        place: super::Place::Next,
        context: (ContextKind::Manual, None),
        actor: None,
        play_if_empty: false,
    };
    // Choosing the entry fails, as a crash there would leave it.
    rig.break_writes(
        "BEFORE UPDATE OF current_entry_id ON playback_session \
         WHEN NEW.current_entry_id IS NOT NULL",
    );
    let failed = rig.player.add(
        request(),
        None,
        what.clone(),
        &rig.server,
        Some(&rig.library),
    );
    assert!(failed.is_err());
    rig.heal();
    // Sent again, the add leaves the player waiting on its entry, and the
    // file says so too.
    rig.player
        .add(request(), None, what, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.appearance(), rig.tracks[2]);
    let session = playback_session(&rig.server, rig.identity.server_id).unwrap();
    let rows = queue(&rig.server, rig.identity.server_id).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(session.current, Some(rows[0].row));
}

#[test]
fn a_new_order_at_the_wrap_is_saved_with_the_entry_that_opens_it() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.set(Some(true), Some(super::Repeat::All));
    for _ in 0..3 {
        rig.skip(Direction::Next);
    }
    let before = rig.play_order();
    assert_eq!(rig.entry(), before[3]);
    // Choosing the entry that opens the new order fails, as a crash just
    // after the order was written would leave it.
    rig.break_writes(
        "BEFORE UPDATE OF current_entry_id ON playback_session \
         WHEN NEW.current_entry_id IS NOT OLD.current_entry_id",
    );
    for _ in 0..400 {
        rig.fake.advance(1_000);
        rig.clock.set(rig.clock.now_ms() + 1_000);
        rig.hub_clock.set(rig.hub_clock.now_ms() + 1_000);
        rig.keeper.advance(1_000);
        let _ = rig.player.tick(&rig.server, Some(&rig.library));
    }
    rig.heal();
    rig.restart(0xb3);
    // Either the queue is as it was before the wrap, on its last entry, or
    // the new order and the entry that opens it were saved together.
    let after = rig.play_order();
    let on = rig.entry();
    assert!(
        (after == before && on == before[3]) || (after[0] == on && rig.session_position() == 0),
        "restored on {on} in {after:?}, where the order was {before:?}"
    );
}

#[test]
fn entries_moved_to_the_end_go_last_in_queue_order_and_in_play_order() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.set(Some(true), None);
    let order = rig.play_order();
    let request = rig.request("queue.move");
    rig.player
        .move_entries(request, None, &[order[1]], super::Place::End, &rig.server)
        .unwrap();
    assert_eq!(rig.play_order().last(), Some(&order[1]));
    assert_eq!(rig.queue().last().map(|entry| entry.0), Some(order[1]));
    let up = rig.player.window(super::Order::UpNext, 0, 10);
    assert_eq!(up.entries.last().map(|entry| entry.0), Some(order[1]));
}

#[test]
fn with_repeat_all_a_last_entry_that_cannot_open_goes_round_to_the_first() {
    let mut rig = Rig::new();
    rig.fake.broken(file(1), "unreadable");
    rig.set(None, Some(super::Repeat::All));
    rig.play_tracks(&[0, 1]);
    rig.pass(241_000);
    // The second could not open: the first plays again, and the second
    // says why.
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Playing, 0)
    );
    assert_eq!(rig.queue()[1].2.as_deref(), Some("unreadable"));

    // A queue of one that cannot open does not come round to itself.
    let mut rig = Rig::new();
    rig.fake.broken(file(1), "unreadable");
    rig.set(None, Some(super::Repeat::All));
    rig.play_tracks(&[1]);
    assert_eq!(rig.player.state().status, Status::Stopped);
}

#[test]
fn a_repeat_already_joined_keeps_its_reason_when_repeat_is_turned_off_before_the_tick() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    rig.set(None, Some(super::Repeat::One));
    rig.pass(239_000);
    // The track ends into itself, and is heard 100 ms before repeat is
    // turned off and the player next looks.
    rig.fake.advance(1_100);
    rig.clock.set(rig.clock.now_ms() + 1_100);
    rig.hub_clock.set(rig.hub_clock.now_ms() + 1_100);
    rig.keeper.advance(1_100);
    rig.set(None, Some(super::Repeat::Off));
    rig.pass(1_000);
    let staged = rig.staged();
    assert_eq!(staged.len(), 2);
    assert_eq!(staged[1].started.start_reason.as_str(), "repeat");
    assert_eq!(rig.player.state().current.unwrap().index, 0);
}

// --------------------------------------------------------------- schedules held to fake timeline

/// One step of a schedule.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// The output plays on and the player does not look: a command may
    /// come in the meantime.
    Play(i64),
    /// As `Play`, to this many milliseconds before the end of the track in
    /// hand: a command next comes as it ends.
    Near(i64),
    /// Time passes with the player ticking, a second at a time.
    Tick(i64),
    Pause,
    Resume,
    Seek(i64),
    Skip(Direction),
    /// A song of the album added to play next, or last.
    Add(usize, bool),
    /// The entry this many places on in play order taken out, or jumped to.
    Remove(usize),
    Jump(usize),
    Shuffle(bool),
    Repeat(super::Repeat),
    Stop,
}

/// What a schedule did that its listens are held to: when shuffle was
/// turned on or off, by how many spans had been given; the entries it
/// took out, with when each removal returned; and when each command
/// ran, by the monotonic clock.
#[derive(Debug, Default)]
struct Ran {
    shuffles: Vec<(usize, bool)>,
    removed: Vec<(Id, i64)>,
    commands: Vec<(i64, i64)>,
}

impl Ran {
    fn and(mut self, then: Self) -> Self {
        self.shuffles.extend(then.shuffles.into_iter().skip(1));
        self.removed.extend(then.removed);
        self.commands.extend(then.commands);
        self
    }
}

impl Rig {
    /// While the player is busy with each call to the renderer, the output
    /// plays on for `ms`, and the clocks move on with it, as a callback
    /// runs during a command.
    fn busy(&mut self, ms: u64) {
        self.busy = ms;
        let (clock, hub, keeper) = (
            self.clock.clone(),
            self.hub_clock.clone(),
            self.keeper.clone(),
        );
        self.fake.meanwhile(ms, move |ms| {
            clock.set(clock.now_ms() + ms);
            hub.set(hub.now_ms() + ms);
            keeper.advance(ms);
        });
    }

    /// Runs `steps`, and after every command holds the player to the fake:
    /// the entry it is on is the one whose track the output plays. With the
    /// output busy during commands, the player may have been left behind
    /// by the time one returns, and only its listens are held.
    fn run(&mut self, steps: &[Step]) -> Ran {
        let mut ran = Ran {
            shuffles: vec![(0, self.player.state().shuffle)],
            ..Ran::default()
        };
        let mono = |rig: &Self| crate::timekeeping::Timekeeper::mono_ms(&*rig.keeper);
        for step in steps {
            let from = mono(self);
            let on = self.player.state().current.map(|current| current.entry_id);
            let left = self.fake.left().map(|left| i64::try_from(left).unwrap());
            match *step {
                Step::Play(ms) | Step::Near(ms) => {
                    let ms = match step {
                        Step::Near(_) => left.map_or(0, |left| (left - ms).max(0)),
                        _ => ms,
                    };
                    self.fake.advance(u64::try_from(ms).unwrap());
                    for clock in [&self.clock, &self.hub_clock] {
                        clock.set(clock.now_ms() + ms);
                    }
                    self.keeper.advance(ms);
                    continue;
                }
                Step::Tick(ms) => {
                    self.pass(ms);
                    continue;
                }
                Step::Pause => self.pause(),
                Step::Resume => {
                    let request = self.request("playback.resume");
                    self.player
                        .resume(request, &self.server, Some(&self.library))
                        .unwrap();
                }
                Step::Seek(ms) if on.is_some() => self.seek(ms),
                Step::Skip(direction) => {
                    let (Some(entry), request) = (on, self.request("playback.skip")) else {
                        continue;
                    };
                    let (server, library): (_, Option<&dyn Catalog>) =
                        (&self.server, Some(&self.library));
                    self.player
                        .skip(request, entry, direction, server, library)
                        .unwrap();
                }
                Step::Add(track, next) => {
                    let place = if next {
                        super::Place::Next
                    } else {
                        super::Place::End
                    };
                    self.add(track, place, None).unwrap();
                }
                Step::Remove(ahead) | Step::Jump(ahead) => {
                    let order = self.play_order();
                    let slot = self.player.window(super::Order::Play, 0, 0).current;
                    let Some(entry) = order.get((slot.unwrap_or(0) + ahead) % order.len().max(1))
                    else {
                        continue;
                    };
                    let request = self.request("queue.edit");
                    let (server, library): (_, Option<&dyn Catalog>) =
                        (&self.server, Some(&self.library));
                    if matches!(step, Step::Jump(_)) {
                        self.player.jump(request, *entry, server, library).unwrap();
                    } else {
                        self.player
                            .remove(request, None, &[*entry], server, library)
                            .unwrap();
                        ran.removed.push((*entry, mono(self)));
                    }
                }
                Step::Shuffle(on) => {
                    self.set(Some(on), None);
                    let decided = self.fake.timeline().1.len();
                    ran.shuffles.push((decided, on));
                }
                Step::Repeat(repeat) => self.set(None, Some(repeat)),
                Step::Stop => {
                    let request = self.request("playback.stop");
                    self.player.stop(request, &self.server).unwrap();
                }
                Step::Seek(_) => continue,
            }
            ran.commands.push((from, mono(self)));
            let state = self.player.state();
            let Some(playing) = self.fake.in_hand() else {
                continue;
            };
            if self.busy > 0 || self.player.moving_on() || state.status == Status::Stopped {
                continue;
            }
            let track = state
                .current
                .as_ref()
                .and_then(|current| current.track.as_ref());
            let index =
                track.and_then(|track| self.tracks.iter().position(|t| *t == track.appearance));
            assert_eq!(
                index.map(file),
                Some(playing),
                "after {step:?} the player is on another track than the output: {state:?}"
            );
        }
        ran
    }

    /// Holds every listen to what the fake says it played: no frame lost
    /// or counted twice, each listen dated by its own first frame and its
    /// last, of the track that span played, recording shuffle as it was
    /// when its span was decided, and ended as removed only if its entry
    /// was, or if all of it was heard while one command ran. A removed
    /// entry never begins after its removal has returned.
    fn listens_hold(&self, ran: &Ran) {
        let (said, given) = self.fake.timeline();
        let staged = self.staged();
        let heard: i64 = said
            .iter()
            .map(|event| match event {
                super::Event::Ended { played, .. } => played.to_ms(),
                _ => 0,
            })
            .sum();
        let kept: i64 = staged.iter().map(|listen| listen.heard.played_ms).sum();
        assert_eq!(kept, heard, "frames heard and kept differ");
        let mono = |at: &u64| i64::try_from(at / 1_000_000).unwrap();
        let mut before = i64::MIN;
        for listen in &staged {
            let ended = listen.ended.as_ref().expect("a listen was left open");
            let (start, end) = (listen.started.started_mono_ms, ended.ended_mono_ms.unwrap());
            assert!(before <= start && start <= end, "{listen:?} after {before}");
            before = end;
            let span = said.iter().find_map(|event| match event {
                super::Event::Began { span, at } if mono(at) == start => Some(*span),
                _ => None,
            });
            let span = span.unwrap_or_else(|| panic!("no span began as {listen:?} did"));
            assert!(
                said.iter().any(|event| matches!(event,
                    super::Event::Ended { at, .. } if mono(at) == end)),
                "no span ended as {listen:?} did"
            );
            let removed = ran
                .removed
                .iter()
                .find(|(entry, _)| Some(*entry) == listen.started.entry);
            if let Some((_, at)) = removed {
                assert!(start <= *at, "{listen:?} began after its removal at {at}");
            } else if ended.end_reason.as_str() == "removed" {
                assert!(
                    ran.commands
                        .iter()
                        .any(|(from, to)| *from <= start && end <= *to),
                    "{listen:?} ended as removed, its entry in the queue"
                );
            }
            // Its span, and the one it was decided with: a seek's track's.
            let index = |span: u64| given.iter().position(|given| given.span == span).unwrap();
            let mut decided = index(span);
            let track = self
                .tracks
                .iter()
                .position(|t| *t == listen.started.appearance);
            assert_eq!(
                track.map(file).as_ref(),
                Some(&given[decided].path),
                "{listen:?}"
            );
            while let Some(of) = given[decided].seek_of {
                decided = index(of);
            }
            let (_, shuffled) = ran
                .shuffles
                .iter()
                .rev()
                .find(|(spans, _)| *spans <= decided)
                .unwrap();
            assert_eq!(
                listen.started.shuffle, *shuffled,
                "{listen:?} decided as span {decided}"
            );
        }
    }
}

/// Plays the album gaplessly to a second before the end of its first
/// track, and on into the second for 100 ms with nothing looking.
fn just_after_a_join() -> (Rig, Vec<Step>) {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    (rig, vec![Step::Tick(239_000), Step::Play(1_100)])
}

#[test]
fn shuffle_turned_on_just_after_a_join_reorders_around_the_track_playing_and_not_its_listen() {
    let (mut rig, mut steps) = just_after_a_join();
    steps.extend([Step::Shuffle(true), Step::Tick(1_000)]);
    let ran = rig.run(&steps);
    // The new order opens with the entry the output is playing.
    assert_eq!(rig.play_order()[0], rig.queue()[1].0);
    // Its listen was decided with shuffle off.
    let [first, second] = rig.staged().try_into().unwrap();
    assert!(!first.started.shuffle && !second.started.shuffle);
    rig.run(&[Step::Stop, Step::Tick(1)]);
    rig.listens_hold(&ran);
}

#[test]
fn a_song_added_to_play_next_just_after_a_join_plays_after_the_track_playing() {
    let (mut rig, mut steps) = just_after_a_join();
    steps.extend([Step::Add(3, true), Step::Tick(300_000)]);
    let ran = rig.run(&steps);
    // The second track played out, and the song added is what followed.
    assert_eq!(rig.appearance(), rig.tracks[3]);
    let played: Vec<Id> = rig.staged().iter().map(|l| l.started.appearance).collect();
    assert_eq!(played, [rig.tracks[0], rig.tracks[1], rig.tracks[3]]);
    rig.run(&[Step::Stop, Step::Tick(1)]);
    rig.listens_hold(&ran);
}

#[test]
fn a_join_made_while_an_edit_lets_the_next_go_keeps_the_track_it_ran_into() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    rig.run(&[Step::Tick(239_000), Step::Play(998)]);
    // The output runs into the second track while the edit is written,
    // after the player last looked.
    rig.busy(2);
    let ran = rig.run(&[Step::Add(3, false), Step::Tick(1_000)]);
    // The second plays on from the join: never let go, never loaded again.
    assert_eq!(rig.fake.loads(), [(file(0), 0)]);
    let [first, second] = rig.staged().try_into().unwrap();
    assert_eq!(first.ended.unwrap().end_reason.as_str(), "finished");
    assert_eq!(second.ended, None);
    assert_eq!(rig.player.state().current.unwrap().index, 1);
    rig.run(&[Step::Stop, Step::Tick(1)]);
    rig.listens_hold(&ran);
}

#[test]
fn a_song_taken_out_of_up_next_in_the_last_half_second_is_never_heard() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    // 400 ms from the end of the first: its decoder has the second.
    let ran = rig.run(&[Step::Tick(239_000), Step::Play(600), Step::Remove(1)]);
    let ran = ran.and(rig.run(&[Step::Tick(2_000), Step::Stop, Step::Tick(1)]));
    // The first ended where it would have, the second was never heard, and
    // the third started as any track does.
    let (said, given) = rig.fake.timeline();
    let second: Vec<u64> = given
        .iter()
        .filter(|given| given.path == file(1))
        .map(|given| given.span)
        .collect();
    assert!(!second.is_empty());
    let began = |span: &u64| {
        said.iter()
            .any(|event| matches!(event, super::Event::Began { span: s, .. } if s == span))
    };
    assert!(!second.iter().any(began), "{said:?}");
    assert_eq!(rig.fake.loads(), [(file(0), 0), (file(2), 0)]);
    let [first, third] = rig.staged().try_into().unwrap();
    let ended = first.ended.as_ref().unwrap();
    assert_eq!(
        (ended.end_reason.as_str(), first.heard.played_ms),
        ("finished", 240_000)
    );
    assert_eq!(ended.ended_at_ms, T0 + 240_000);
    assert_eq!(third.started.appearance, rig.tracks[2]);
    assert_eq!(third.started.start_reason.as_str(), "auto_advance");
    rig.listens_hold(&ran);
}

#[test]
fn no_schedule_of_play_commands_and_ticks_parts_the_player_from_the_output_or_a_listen_from_it() {
    use crate::testing::Draws;
    for seed in 1..=150 {
        let mut draws = Draws::seeded(seed);
        let mut rig = Rig::new();
        rig.fake.gapless();
        // A few seconds each: joins in time are the rule, as in use.
        for track in 0..ALBUM.len() {
            rig.fake.track(file(track), 2_000 + draws.below(6_000));
        }
        let cut = |draws: &mut Draws| usize::try_from(draws.below(4)).unwrap();
        // Now and then a file that cannot be read to its end.
        if draws.below(3) == 0 {
            rig.fake
                .cut(file(cut(&mut draws)), 300 + draws.below(4_000));
        }
        // In half the schedules the output plays on while a command is
        // busy, so that joins and ends fall inside commands.
        if draws.below(2) == 0 {
            rig.busy(draws.below(3) + 1);
        }
        let steps: Vec<Step> = (0..60)
            .map(|_| match draws.below(29) {
                0..=7 => Step::Play(i64::try_from(draws.below(1_500)).unwrap() + 1),
                8..=10 => Step::Tick(i64::try_from(draws.below(1_200)).unwrap() + 1),
                11 => Step::Pause,
                12 | 13 => Step::Resume,
                14 => Step::Seek(i64::try_from(draws.below(8_000)).unwrap()),
                15 => Step::Skip(Direction::Next),
                16 => Step::Skip(Direction::Previous),
                17 => Step::Add(cut(&mut draws), draws.below(2) == 0),
                18 => Step::Remove(cut(&mut draws)),
                19 => Step::Jump(cut(&mut draws)),
                20 => Step::Shuffle(draws.below(2) == 0),
                21 => Step::Repeat(match draws.below(3) {
                    0 => super::Repeat::Off,
                    1 => super::Repeat::All,
                    _ => super::Repeat::One,
                }),
                22 => Step::Stop,
                23..=25 => Step::Near(i64::try_from(draws.below(4)).unwrap()),
                // The song after the one playing, taken out of Up next,
                // often just before the one playing ends.
                26 | 27 => Step::Remove(1),
                _ => Step::Tick(50),
            })
            .collect();
        rig.play(usize::try_from(draws.below(4)).unwrap());
        let ran = rig.run(&steps).and(rig.run(&[Step::Stop, Step::Tick(1)]));
        assert_eq!(rig.player.open_listen(), None, "seed {seed}");
        let held = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rig.listens_hold(&ran);
        }));
        assert!(held.is_ok(), "seed {seed}: {steps:?}");
    }
}

#[test]
fn an_output_that_cannot_be_opened_pauses_in_place_and_blames_no_song() {
    let mut rig = Rig::new();
    rig.play(1);
    rig.pass(30_000);
    rig.fake.lose_output();
    rig.wait(1_000);
    let lost_at = rig.clock.now_ms();
    rig.fake.refuse_output(true);
    // Play tries the output, again and again: the player stays on the
    // song, where it was, and no song is marked.
    for _ in 0..4 {
        rig.resume();
        rig.wait(60_000);
    }
    let state = rig.player.state();
    assert_eq!(
        (
            state.status,
            state.current.unwrap().index,
            state.position_ms
        ),
        (Status::Paused, 1, 30_000)
    );
    assert_eq!(rig.session_position(), 30_000);
    assert!(rig.queue().iter().all(|(_, _, failed)| failed.is_none()));
    // It says why, since the output first went.
    let failing = state.output_failing.unwrap();
    assert_eq!(failing.since_ms, lost_at);
    assert_eq!(failing.detail, "no output device is there");
    // Once it opens, the song carries on where the output went, as the
    // listen it cut off.
    rig.fake.refuse_output(false);
    rig.resume();
    assert_eq!(rig.fake.loads().last().unwrap(), &(file(1), 30_000));
    rig.pass(5_000);
    let staged = rig.staged();
    let lost = staged
        .iter()
        .find(|listen| listen.ended.is_some())
        .unwrap()
        .started
        .listen_id;
    assert_eq!(staged.last().unwrap().started.continues, Some(lost));
    assert_eq!(rig.player.state().output_failing, None);
    rig.fake.refuse_output(true);
    // A queue played anew waits on its first song, from its start.
    rig.play(2);
    let state = rig.player.state();
    assert_eq!(
        (
            state.status,
            state.current.unwrap().index,
            state.position_ms
        ),
        (Status::Paused, 2, 0)
    );
    assert!(rig.queue().iter().all(|(_, _, failed)| failed.is_none()));
    // Once it opens, the song plays from where it waited.
    rig.fake.refuse_output(false);
    rig.resume();
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Playing, 2)
    );
    assert_eq!(state.output_failing, None);
    assert_eq!(rig.fake.loads().last().unwrap().0, file(2));
}

#[test]
fn an_add_to_an_empty_queue_can_play_it_and_one_to_a_queue_never_replaces_it() {
    let mut rig = Rig::new();
    let add = |rig: &mut Rig, track: usize, play_if_empty: bool| {
        let request = rig.request("queue.add");
        let what = super::AddTracks {
            known: false,
            tracks: vec![rig.tracks[track]],
            place: super::Place::Next,
            context: (ContextKind::Manual, None),
            actor: None,
            play_if_empty,
        };
        let done = rig
            .player
            .add(request, None, what, &rig.server, Some(&rig.library))
            .unwrap();
        rig.note(&done.events);
    };
    // Left out, the player waits on what was added, as before.
    add(&mut rig, 0, false);
    assert_eq!(rig.player.state().status, Status::Stopped);
    let clear = rig.request("queue.clear");
    rig.player.clear(clear, None, &rig.server).unwrap();
    // Asked, an empty queue plays.
    add(&mut rig, 1, true);
    rig.tick();
    let state = rig.player.state();
    assert_eq!((state.status, state.queue_length), (Status::Playing, 1));
    assert_eq!(rig.fake.in_hand(), Some(file(1)));
    assert!(rig.fake.playing());
    // A second add asking the same, made before its window heard of the
    // first, goes in after it and changes nothing else.
    add(&mut rig, 2, true);
    rig.pass(1_000);
    let state = rig.player.state();
    assert_eq!(
        (
            state.status,
            state.current.unwrap().index,
            state.queue_length
        ),
        (Status::Playing, 0, 2)
    );
    assert_eq!(rig.fake.in_hand(), Some(file(1)));
    assert_eq!(
        rig.queue().iter().map(|entry| entry.1).collect::<Vec<_>>(),
        [rig.tracks[1], rig.tracks[2]]
    );
}

#[test]
fn a_tick_says_what_it_did_while_saves_fail() {
    let mut rig = Rig::new();
    rig.player = rig.player.with_save_failure(Some(10_000));
    rig.play(2);
    // The 25 seconds of the interlude, and on into the next song.
    let mut moved = None;
    for _ in 0..30 {
        rig.fake.advance(1_000);
        rig.clock.set(rig.clock.now_ms() + 1_000);
        rig.keeper.advance(1_000);
        let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
        let index = rig.player.state().current.unwrap().index;
        if index == 3 && moved.is_none() {
            moved = Some((
                events.contains(&super::PlayerEvent::State),
                rig.player.save_failing().is_some(),
            ));
        }
    }
    // The tick that moved on said so, though its save failed.
    assert_eq!(moved, Some((true, true)));
}

#[test]
fn a_seek_with_nothing_open_stays_inside_the_song() {
    let mut rig = Rig::new();
    rig.play(0);
    let stop = rig.request("playback.stop");
    rig.player.stop(stop, &rig.server).unwrap();
    let (seek, entry) = (rig.request("playback.seek"), rig.entry());
    rig.player
        .seek(seek, entry, 600_000, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().position_ms, ALBUM[0].length_ms);
    assert_eq!(rig.session_position(), ALBUM[0].length_ms);
}

#[test]
fn a_song_none_of_which_is_heard_is_marked_at_once_in_the_live_queue() {
    let mut rig = Rig::new();
    rig.fake.cut(file(0), 0);
    rig.play(0);
    rig.fake.advance(10);
    let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, super::PlayerEvent::Queue(_)))
    );
    assert_eq!(rig.queue()[0].2.as_deref(), Some("unreadable"));
}

impl Rig {
    /// Settles the player after a call that failed, as the server does:
    /// whether that said the state changed.
    fn settle(&mut self) -> bool {
        self.player
            .settle(false)
            .contains(&super::PlayerEvent::State)
    }

    /// Plays `tracks` with every mark of an entry as failed refused, and
    /// ticks once `ms` in: what that tick said.
    fn fail_unmarked(&mut self, tracks: &[usize], ms: u64) -> Vec<super::PlayerEvent> {
        self.break_writes("BEFORE UPDATE OF failed_reason ON queue_entry");
        self.play_tracks(tracks);
        self.fake.advance(ms);
        self.player.tick(&self.server, Some(&self.library)).unwrap()
    }

    fn failed(events: &[super::PlayerEvent]) -> usize {
        let failed = |event: &&_| matches!(event, super::PlayerEvent::Failed { .. });
        events.iter().filter(failed).count()
    }
}

#[test]
fn unmarkable_failed_song_pauses_instead_of_buffering() {
    let mut rig = Rig::new();
    rig.fake.cut(file(0), 0);
    // The song fails unheard and cannot be marked: the player pauses on
    // it rather than waiting on a fetch that never comes, and says so.
    let events = rig.fail_unmarked(&[0, 1], 10);
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Paused, 0)
    );
    assert!(events.contains(&super::PlayerEvent::State));
    assert_eq!(Rig::failed(&events), 1);

    // Play tries it again, marks it, and moves on to the next.
    rig.heal();
    rig.resume();
    rig.pass(1_000);
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Playing, 1)
    );
    assert_eq!(rig.queue()[0].2.as_deref(), Some("unreadable"));
}

#[test]
fn unmarkable_next_song_pauses_keeping_closed_listen() {
    let mut rig = Rig::new();
    rig.fake.cut(file(0), 5_000);
    rig.fake.broken(file(1), "unreadable");
    // The first is heard before it fails, and the next cannot open nor be
    // marked: the listen closed is still said, as both failures are.
    let events = rig.fail_unmarked(&[0, 1, 2], 6_000);
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Paused, 1)
    );
    assert!(events.contains(&super::PlayerEvent::ListenClosed));
    assert_eq!(Rig::failed(&events), 2);
}

#[test]
fn an_output_that_stops_answering_after_running_on_into_the_next_song_waits_in_that_song() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    rig.pass(239_000);
    // The seek runs the last second of the first song and a tenth of the
    // next before the output stops answering.
    rig.fake.stall_at_seek(1_100);
    rig.seek(10_000);
    let state = rig.player.state();
    assert_eq!(
        (
            state.status,
            state.current.unwrap().index,
            state.position_ms
        ),
        (Status::Paused, 1, 100)
    );
    let lost = rig
        .staged()
        .into_iter()
        .find(|listen| {
            listen.ended.as_ref().is_some_and(|ended| {
                ended.end_reason == ritornel_domain::history::EndReason::OutputLost
            })
        })
        .unwrap();
    assert_eq!(lost.started.appearance, rig.tracks[1]);
    let session = playback_session(&rig.server, rig.identity.server_id).unwrap();
    assert_eq!(
        (session.resume_listen, session.position_ms),
        (Some(lost.started.listen_id), 100)
    );
}

#[test]
fn a_song_the_output_could_not_open_is_where_a_restart_finds_the_player() {
    let mut rig = Rig::new();
    rig.fake.broken(file(0), "missing");
    rig.fake.refuse_output(true);
    rig.play(0);
    // The first is marked and passed over; the second waits on the output.
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Paused, 1)
    );
    assert!(rig.restart(0xb1).is_empty());
    assert_eq!(rig.player.state().current.unwrap().index, 1);
}

impl Rig {
    /// The master the player waits for is here, kept as a satellite keeps
    /// what it pulls, or could not be fetched.
    fn fetched(&mut self, fetch: super::Fetch, outcome: Result<(), String>) {
        if outcome.is_ok() {
            self.away.remove(&fetch.appearance);
        }
        self.hand_back(fetch, outcome);
    }

    /// As [`fetched`](Self::fetched), with the library still saying the
    /// master is elsewhere, as it does while the hub does not answer.
    fn hand_back(&mut self, fetch: super::Fetch, outcome: Result<(), String>) {
        let outcome = outcome.map(|()| {
            let mut copies = self
                .library
                .copies(fetch.appearance, self.identity.server_id)
                .unwrap();
            copies.remove(0)
        });
        let catalog = Away::new(&self.library, &self.away);
        let events = self
            .player
            .fetched(fetch, outcome, &self.server, Some(&catalog))
            .unwrap();
        self.note(&events);
    }

    /// Hands back the master the player waits for while it still arrives,
    /// come as far as `arrived` milliseconds into its track.
    /// What is left of it once the player has been handed it.
    fn hand_back_arriving(
        &mut self,
        fetch: super::Fetch,
        arrived: u64,
    ) -> std::sync::Weak<super::arriving::Arriving> {
        let scratch = crate::testing::scratch();
        let part = scratch.path().join("master.part");
        let arriving = super::arriving::Arriving::made(&part, 1_000, 1, 512);
        let arriving = Arc::new(arriving);
        let held = Arc::downgrade(&arriving);
        let mut copies = self
            .library
            .copies(fetch.appearance, self.identity.server_id)
            .unwrap();
        let whole = copies.remove(0);
        let roots = super::player::roots(&self.server).unwrap();
        let copy = super::Copy::fetching(
            whole.source_item(),
            whole.revision_number(),
            whole.asset(),
            whole.duration_ms(),
            whole.path(&roots).unwrap(),
            arriving,
        );
        self.fake.arrived(arrived);
        let catalog = Away::new(&self.library, &self.away);
        let events = self
            .player
            .fetched(fetch, Ok(copy), &self.server, Some(&catalog))
            .unwrap();
        self.note(&events);
        held
    }

    /// The tracks at `at` in the album are elsewhere.
    fn elsewhere(&mut self, at: &[usize]) {
        self.away.extend(at.iter().map(|at| self.tracks[*at]));
    }
}

#[test]
fn a_track_whose_master_is_elsewhere_buffers_and_plays_once_it_is_fetched() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.elsewhere(&[0, 1]);
    rig.play(0);
    // It answers at once, waiting for the first master, and nothing is
    // heard or recorded meanwhile.
    assert_eq!(rig.player.state().status, Status::Buffering);
    let first = rig.entry();
    let wanted = rig.player.wanted().unwrap();
    assert_eq!((wanted.entry, wanted.appearance), (first, rig.tracks[0]));
    rig.wait(5_000);
    assert_eq!(rig.player.state().status, Status::Buffering);
    assert!(rig.began.is_empty());
    assert!(rig.staged().is_empty());

    // Here: it plays.
    rig.fetched(wanted, Ok(()));
    assert_eq!(rig.player.state().status, Status::Playing);
    // The next master is not asked for until the first is heard.
    assert_eq!(rig.player.wanted(), None);
    rig.pass(1_000);
    let next = rig.player.wanted().unwrap();
    assert_eq!(next.appearance, rig.tracks[1]);
    rig.fetched(next, Ok(()));
    // Joined to the first, it follows with nothing more asked.
    rig.pass(240_000);
    assert_eq!(rig.player.wanted(), None);
    assert_eq!(rig.player.state().status, Status::Playing);
    // The first's listen is the user's pick and ended as it finished, and
    // the second's began from it.
    let [listen, second] = rig.staged().try_into().unwrap();
    assert_eq!(listen.started.start_reason.as_str(), "user_pick");
    assert_eq!(listen.ended.unwrap().end_reason.as_str(), "finished");
    assert_eq!(listen.heard.played_ms, 240_000);
    assert_eq!(second.started.start_reason.as_str(), "auto_advance");
    assert_eq!(
        rig.began
            .iter()
            .map(|(track, _)| *track)
            .collect::<Vec<_>>(),
        rig.tracks[..2]
    );
}

impl Rig {
    /// Plays the first of the album on a satellite, with the second fetched and
    /// joined to it.
    fn second_fetched_ahead() -> Self {
        let mut rig = Self::new();
        rig.fake.gapless();
        rig.elsewhere(&[0, 1, 2]);
        rig.play(0);
        rig.hand_back(rig.player.wanted().unwrap(), Ok(()));
        rig.pass(1_000);
        let next = rig.player.wanted().unwrap();
        assert_eq!(next.appearance, rig.tracks[1]);
        rig.hand_back(next, Ok(()));
        assert_eq!(rig.player.wanted(), None);
        rig
    }

    fn waits_for(&self) -> Option<Id> {
        self.player.wanted().map(|fetch| fetch.appearance)
    }
}

#[test]
fn skip_to_a_track_fetched_ahead_plays_it_unasked() {
    let mut rig = Rig::second_fetched_ahead();
    rig.skip(Direction::Next);
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(rig.entry(), rig.entry_at(1));
    assert_eq!(rig.fake.loads().last(), Some(&(file(1), 0)));

    // It is recorded as any skip, and what follows is fetched as ever.
    rig.pass(1_000);
    let [first, second] = rig.staged().try_into().unwrap();
    assert_eq!(first.ended.unwrap().end_reason.as_str(), "next");
    assert_eq!(first.heard.played_ms, 1_000);
    assert_eq!(second.started.start_reason.as_str(), "user_pick");
    assert_eq!(second.started.appearance, rig.tracks[1]);
    assert_eq!(rig.waits_for(), Some(rig.tracks[2]));

    // Only the once: gone back to, both are asked for.
    rig.skip(Direction::Previous);
    assert_eq!(rig.waits_for(), Some(rig.tracks[0]));
    rig.skip(Direction::Next);
    assert_eq!(rig.waits_for(), Some(rig.tracks[1]));
}

#[test]
fn jump_plays_unasked_only_the_track_fetched_to_follow() {
    let mut rig = Rig::second_fetched_ahead();
    rig.jump(rig.entry_at(1));
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(rig.player.wanted(), None);

    let mut rig = Rig::second_fetched_ahead();
    rig.jump(rig.entry_at(2));
    assert_eq!(rig.waits_for(), Some(rig.tracks[2]));
    rig.jump(rig.entry_at(1));
    assert_eq!(rig.waits_for(), Some(rig.tracks[1]));

    // Nor is it kept to follow the first when that is started again.
    let mut rig = Rig::second_fetched_ahead();
    rig.jump(rig.entry_at(0));
    rig.hand_back(rig.player.wanted().unwrap(), Ok(()));
    rig.pass(1_000);
    assert_eq!(rig.waits_for(), Some(rig.tracks[1]));
}

#[test]
fn skip_round_to_the_first_track_plays_it_unasked_when_fetched_ahead() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.elsewhere(&[0]);
    rig.play(3);
    rig.set(None, Some(super::Repeat::All));
    rig.pass(1_000);
    let first = rig.player.wanted().unwrap();
    assert_eq!(first.appearance, rig.tracks[0]);
    rig.hand_back(first, Ok(()));
    rig.skip(Direction::Next);
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(rig.entry(), rig.entry_at(0));
}

/// Two entries of one track, one after the other for ever. What was fetched to play
/// one joins the other, and is asked for again after that.
#[test]
fn two_entries_of_a_track_do_not_hand_one_copy_to_each_other_for_ever() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.elsewhere(&[0]);
    rig.play_tracks(&[0, 0]);
    rig.set(None, Some(super::Repeat::All));
    for on in [0, 1, 0] {
        assert_eq!(rig.waits_for(), Some(rig.tracks[0]), "for {on}");
        rig.hand_back(rig.player.wanted().unwrap(), Ok(()));
        assert_eq!(rig.entry(), rig.entry_at(on));
        rig.pass(1_000);
        assert_eq!(rig.waits_for(), None, "for what follows {on}");

        rig.skip(Direction::Next);
        assert_eq!(rig.player.state().status, Status::Playing);
        assert_eq!(rig.entry(), rig.entry_at(1 - on));
        rig.pass(1_000);
    }
}

#[test]
fn track_that_follows_since_the_queue_changed_is_asked_for() {
    let mut rig = Rig::second_fetched_ahead();
    let request = rig.request("queue.remove");
    let second = [rig.entry_at(1)];
    let catalog = Away::new(&rig.library, &rig.away);
    rig.player
        .remove(request, None, &second, &rig.server, Some(&catalog))
        .unwrap();
    rig.skip(Direction::Next);
    assert_eq!(rig.waits_for(), Some(rig.tracks[2]));
}

#[test]
fn track_skipped_to_while_paused_is_asked_for_when_it_plays() {
    let mut rig = Rig::second_fetched_ahead();
    rig.pause();
    rig.skip(Direction::Next);
    assert_eq!(rig.player.state().status, Status::Paused);
    rig.resume();
    assert_eq!(rig.waits_for(), Some(rig.tracks[1]));
}

#[test]
fn track_fetched_ahead_that_no_longer_opens_is_asked_for_again() {
    let mut rig = Rig::second_fetched_ahead();
    rig.fake.broken(file(1), "unsupported_format");
    rig.skip(Direction::Next);
    assert_eq!(rig.entry(), rig.entry_at(1));
    let again = rig.player.wanted().unwrap();
    assert_eq!(again.appearance, rig.tracks[1]);
    rig.fake.track(file(1), ALBUM[1].length_ms.unsigned_abs());
    rig.hand_back(again, Ok(()));
    assert_eq!(rig.player.state().status, Status::Playing);
}

#[test]
fn replacement_that_opened_once_may_be_replaced_again() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.elsewhere(&[1]);
    rig.play(0);
    rig.pass(1_000);
    rig.fake.broken(file(1), "unsupported_format");
    rig.hand_back(rig.player.wanted().unwrap(), Ok(()));
    rig.fake.track(file(1), ALBUM[1].length_ms.unsigned_abs());
    rig.hand_back(rig.player.wanted().unwrap(), Ok(()));
    assert_eq!(rig.player.wanted(), None);

    rig.fake.broken(file(1), "unsupported_format");
    rig.skip(Direction::Next);
    assert_eq!(rig.entry(), rig.entry_at(1));
    assert_eq!(rig.waits_for(), Some(rig.tracks[1]));
}

/// A copy that opens and then cannot be decoded on, after some of it was
/// heard, is named to the catalog, which offers another before it.
#[test]
fn a_copy_that_fails_as_it_plays_is_named_to_the_catalog() {
    let mut rig = Rig::new();
    rig.elsewhere(&[0]);
    rig.fake.cut(file(0), 3_000);
    rig.play(0);
    let wanted = rig.player.wanted().unwrap();
    rig.hand_back(wanted, Ok(()));
    rig.pass(2_000);
    assert_eq!(rig.began.len(), 1);
    rig.fake.advance(1_000);
    let copy = rig
        .library
        .copies(rig.tracks[0], rig.identity.server_id)
        .unwrap()
        .remove(0);
    let catalog = Away::new(&rig.library, &rig.away);
    rig.player.tick(&rig.server, Some(&catalog)).unwrap();
    assert_eq!(
        *catalog.blamed.lock().unwrap(),
        [(copy.source_item(), copy.revision_number())]
    );
    assert_eq!(rig.player.state().current.unwrap().index, 1);
}

#[test]
fn an_undecodable_satellite_master_is_retried_once_then_the_next_entry_plays() {
    let mut rig = Rig::new();
    rig.elsewhere(&[0, 1]);
    rig.fake.broken(file(0), "unsupported_format");
    rig.play(0);
    for _ in 0..2 {
        let wanted = rig.player.wanted().unwrap();
        assert_eq!(wanted.appearance, rig.tracks[0]);
        rig.hand_back(wanted, Ok(()));
    }
    assert_eq!(rig.queue()[0].2.as_deref(), Some("unsupported_format"));
    let next = rig.player.wanted().unwrap();
    assert_eq!(next.appearance, rig.tracks[1]);
    rig.hand_back(next, Ok(()));
    assert_eq!(rig.player.state().status, Status::Playing);
}

#[test]
fn a_playable_replacement_for_a_damaged_prefetch_joins_gaplessly() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.elsewhere(&[1]);
    rig.fake.broken(file(1), "unsupported_format");
    rig.play(0);
    rig.pass(1_000);
    let first = rig.player.wanted().unwrap();
    rig.hand_back(first, Ok(()));
    let retry = rig.player.wanted().unwrap();
    assert_eq!(retry.appearance, rig.tracks[1]);
    rig.fake.track(file(1), ALBUM[1].length_ms.unsigned_abs());
    rig.hand_back(retry, Ok(()));
    assert_eq!(rig.player.wanted(), None);
    rig.pass(239_000);
    assert_eq!(rig.entry(), rig.entry_at(1));
    assert_eq!(rig.fake.loads(), [(file(0), 0)]);
}

#[test]
fn an_undecodable_prefetch_waits_for_its_turn_after_one_replacement() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.elsewhere(&[1]);
    rig.fake.broken(file(1), "unsupported_format");
    rig.play(0);
    rig.pass(1_000);
    for _ in 0..2 {
        let wanted = rig.player.wanted().unwrap();
        assert_eq!(wanted.appearance, rig.tracks[1]);
        rig.hand_back(wanted, Ok(()));
    }
    assert_eq!(rig.player.wanted(), None);
    assert_eq!(rig.entry(), rig.entry_at(0));
    rig.pass(239_000);
    assert_eq!(rig.queue()[1].2.as_deref(), Some("unsupported_format"));
    assert_eq!(rig.entry(), rig.entry_at(2));
}

#[test]
fn a_master_that_cannot_be_fetched_marks_its_entry_and_the_player_moves_on() {
    let mut rig = Rig::new();
    rig.elsewhere(&[0]);
    rig.play(0);
    let wanted = rig.player.wanted().unwrap();
    rig.fetched(wanted, Err("the hub went away".to_owned()));
    // The next is here, and plays.
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_ne!(rig.entry(), wanted.entry);
    let page = rig.player.window(super::Order::Queue, 0, 1);
    assert_eq!(page.entries[0].0, wanted.entry);
    assert_eq!(page.entries[0].2.as_deref(), Some("no_copy_reachable"));
}

#[test]
fn a_pause_while_buffering_waits_and_a_fetch_no_longer_wanted_changes_nothing() {
    let mut rig = Rig::new();
    rig.elsewhere(&[0, 1]);
    rig.play(0);
    let first = rig.player.wanted().unwrap();
    rig.pause();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(rig.player.wanted(), None);
    // Fetched while paused: it waits to be played.
    rig.fetched(first, Ok(()));
    assert_eq!(rig.player.state().status, Status::Paused);
    rig.resume();
    assert_eq!(rig.player.state().status, Status::Playing);

    // A skip to a track elsewhere buffers it, and the first's fetch, late,
    // changes nothing.
    rig.skip(Direction::Next);
    assert_eq!(rig.player.state().status, Status::Buffering);
    let second = rig.player.wanted().unwrap();
    assert_eq!(second.appearance, rig.tracks[1]);
    rig.fetched(first, Ok(()));
    assert_eq!(rig.player.state().status, Status::Buffering);
    assert_eq!(rig.player.wanted(), Some(second));
}

impl Rig {
    /// The entry at `at` in queue order.
    fn entry_at(&self, at: usize) -> Id {
        self.player.window(super::Order::Queue, at, 1).entries[0].0
    }

    fn stop(&mut self) {
        let request = self.request("playback.stop");
        let done = self.player.stop(request, &self.server).unwrap();
        self.note(&done.events);
    }
}

#[test]
fn a_next_master_fetched_too_late_to_join_is_kept_for_its_turn() {
    // No join: the second loads when its turn comes, from the copy fetched,
    // though the library says it is elsewhere, as it does while the hub
    // does not answer.
    let mut rig = Rig::new();
    rig.elsewhere(&[1]);
    rig.play(0);
    rig.pass(1_000);
    let next = rig.player.wanted().unwrap();
    rig.hand_back(next, Ok(()));
    rig.pass(240_000);
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(
        rig.began.get(1).map(|(track, _)| *track),
        Some(rig.tracks[1])
    );
}

#[test]
fn next_master_fetched_but_not_joined_stays_among_files() {
    // Not joined, it is opened only when its turn comes: a satellite's cache
    // must not let it go meanwhile.
    let mut rig = Rig::new();
    rig.elsewhere(&[1]);
    rig.play(0);
    rig.pass(1_000);
    let next = rig.player.wanted().unwrap();
    rig.hand_back_arriving(next, 240_000);
    assert_eq!(rig.entry(), rig.entry_at(0));
    assert!(
        rig.player.files().contains(&file(1)),
        "{:?}",
        rig.player.files()
    );
}

#[test]
fn a_fetch_handed_back_late_answers_only_the_attempt_that_asked_for_it() {
    let mut rig = Rig::new();
    rig.elsewhere(&[0]);
    rig.play(0);
    let first = rig.player.wanted().unwrap();
    rig.stop();
    rig.resume();
    let again = rig.player.wanted().unwrap();
    assert_ne!(first, again);
    assert_eq!(first.entry, again.entry);
    // The first attempt's failure, late, neither marks the entry nor ends
    // the second.
    rig.fetched(first, Err("the hub went away".to_owned()));
    assert_eq!(rig.player.state().status, Status::Buffering);
    assert_eq!(rig.player.wanted(), Some(again));
    let page = rig.player.window(super::Order::Queue, 0, 1);
    assert_eq!(page.entries[0].2, None);
}

#[test]
fn a_fetch_for_an_entry_that_no_longer_follows_cannot_touch_what_is_joined() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.elsewhere(&[1]);
    rig.play(0);
    rig.pass(1_000);
    let next = rig.player.wanted().unwrap();
    assert_eq!(next.appearance, rig.tracks[1]);
    // The second is taken out of the queue: the third, which is here,
    // follows, and is joined.
    let request = rig.request("queue.remove");
    let catalog = Away::new(&rig.library, &rig.away);
    let done = rig
        .player
        .remove(request, None, &[next.entry], &rig.server, Some(&catalog))
        .unwrap();
    rig.note(&done.events);
    // The second's fetch fails, late, before a tick: the third still
    // follows, joined with no load of its own.
    rig.fetched(next, Err("the hub went away".to_owned()));
    rig.tick();
    assert_eq!(rig.player.wanted(), None);
    let third = rig.entry_at(1);
    rig.pass(240_000);
    assert_eq!(rig.entry(), third);
    assert_eq!(rig.fake.loads().len(), 1);
    let [first, joined] = rig.staged().try_into().unwrap();
    assert_eq!(first.ended.unwrap().end_reason.as_str(), "finished");
    assert_eq!(joined.started.appearance, rig.tracks[2]);
    assert_eq!(joined.started.start_reason.as_str(), "auto_advance");
}

#[test]
fn a_pull_that_fails_saves_the_entry_played_in_its_place() {
    let mut rig = Rig::new();
    rig.elsewhere(&[0]);
    rig.play(0);
    let wanted = rig.player.wanted().unwrap();
    let second = rig.entry_at(1);
    rig.fetched(wanted, Err("the hub went away".to_owned()));
    assert_eq!(rig.entry(), second);
    // Down before a frame of it is heard, it comes back on the second.
    rig.restart(0xb1);
    assert_eq!(rig.entry(), second);
}

#[test]
fn a_track_paused_while_it_buffers_starts_for_the_reason_it_was_to() {
    let mut rig = Rig::new();
    rig.elsewhere(&[1]);
    rig.play(0);
    rig.pass(1_000);
    let next = rig.player.wanted().unwrap();
    // Not fetched in time: the first ends, and the second waits.
    rig.pass(239_000);
    assert_eq!(rig.player.state().status, Status::Buffering);
    assert_eq!(
        rig.player.wanted().map(|wanted| wanted.appearance),
        Some(next.appearance)
    );
    rig.pause();
    rig.resume();
    assert_eq!(rig.player.state().status, Status::Buffering);
    // The fetch asked for as the next, late, is the one it plays from.
    rig.fetched(next, Ok(()));
    assert_eq!(rig.player.state().status, Status::Playing);
    rig.pass(1_000);
    let [_, second] = rig.staged().try_into().unwrap();
    assert_eq!(second.started.appearance, rig.tracks[1]);
    assert_eq!(second.started.start_reason.as_str(), "auto_advance");
}

#[test]
fn a_track_paused_while_it_buffers_and_skipped_back_to_starts_as_the_users_pick() {
    let mut rig = Rig::new();
    rig.elsewhere(&[1, 2]);
    rig.play(0);
    // The first ends with the second not fetched: it waits, to start as
    // the queue moved on.
    rig.pass(240_000);
    assert_eq!(rig.player.state().status, Status::Buffering);
    rig.pause();
    rig.skip(Direction::Next);
    rig.skip(Direction::Previous);
    rig.resume();
    let wanted = rig.player.wanted().unwrap();
    assert_eq!(wanted.appearance, rig.tracks[1]);
    rig.fetched(wanted, Ok(()));
    rig.pass(1_000);
    let staged = rig.staged();
    let second = staged.last().unwrap();
    assert_eq!(second.started.appearance, rig.tracks[1]);
    assert_eq!(second.started.start_reason.as_str(), "user_pick");
}

impl Rig {
    fn jump(&mut self, entry: Id) {
        let request = self.request("playback.jump");
        let catalog = Away::new(&self.library, &self.away);
        let done = self
            .player
            .jump(request, entry, &self.server, Some(&catalog))
            .unwrap();
        self.note(&done.events);
    }
}

#[test]
fn a_copy_fetched_during_a_pause_plays_when_the_hub_has_gone() {
    let mut rig = Rig::new();
    rig.elsewhere(&[0]);
    rig.play(0);
    let wanted = rig.player.wanted().unwrap();
    rig.pause();
    // Handed back while paused, with the library still saying it is
    // elsewhere, as it does while the hub does not answer.
    rig.hand_back(wanted, Ok(()));
    assert_eq!(rig.player.state().status, Status::Paused);
    rig.resume();
    assert_eq!(rig.player.state().status, Status::Playing);
    rig.pass(1_000);
    assert_eq!(
        rig.began.first().map(|(track, _)| *track),
        Some(rig.tracks[0])
    );
}

#[test]
fn a_next_fetch_asked_for_before_a_stop_cannot_fail_the_same_entry_played_after() {
    let mut rig = Rig::new();
    rig.elsewhere(&[1]);
    rig.play(0);
    rig.pass(1_000);
    let next = rig.player.wanted().unwrap();
    rig.stop();
    // The same entry, played after the stop, waits for a fetch of its own.
    rig.jump(next.entry);
    assert_eq!(rig.player.state().status, Status::Buffering);
    let fresh = rig.player.wanted().unwrap();
    assert_eq!(fresh.entry, next.entry);
    assert_ne!(fresh, next);
    rig.fetched(next, Err("the hub went away".to_owned()));
    assert_eq!(rig.player.state().status, Status::Buffering);
    assert_eq!(rig.player.wanted(), Some(fresh));
    let page = rig.player.window(super::Order::Queue, 1, 1);
    assert_eq!(page.entries[0].2, None);
}

#[test]
fn a_track_paused_while_it_buffers_and_jumped_to_starts_as_the_users_pick() {
    let mut rig = Rig::new();
    rig.elsewhere(&[2]);
    rig.play(1);
    // The last, reached by the queue moving on, waits, and is paused.
    rig.pass(300_000);
    assert_eq!(rig.player.state().status, Status::Buffering);
    rig.pause();
    // Picked by the listener, it starts as their pick.
    rig.jump(rig.entry_at(2));
    rig.resume();
    let wanted = rig.player.wanted().unwrap();
    rig.fetched(wanted, Ok(()));
    rig.pass(1_000);
    let staged = rig.staged();
    let last = staged.last().unwrap();
    assert_eq!(last.started.appearance, rig.tracks[2]);
    assert_eq!(last.started.start_reason.as_str(), "user_pick");
}

#[test]
fn a_late_failure_for_an_entry_taken_out_does_not_hold_back_another_of_its_track() {
    let mut rig = Rig::new();
    rig.elsewhere(&[1]);
    rig.play(0);
    // The second track again, played next: two entries of it in a row.
    rig.add(1, super::Place::Next, None).unwrap();
    rig.pass(1_000);
    let next = rig.player.wanted().unwrap();
    // The entry asked for is taken out, and its fetch fails before a tick:
    // the other entry of the same track, which now follows, is fetched.
    let request = rig.request("queue.remove");
    let catalog = Away::new(&rig.library, &rig.away);
    let done = rig
        .player
        .remove(request, None, &[next.entry], &rig.server, Some(&catalog))
        .unwrap();
    rig.note(&done.events);
    rig.fetched(next, Err("the hub went away".to_owned()));
    rig.tick();
    rig.tick();
    let wanted = rig.player.wanted().unwrap();
    assert_eq!(wanted.appearance, next.appearance);
    assert_ne!(wanted.entry, next.entry);
}

#[test]
fn a_delayed_handoff_release_closes_at_take_and_replaying_load_keeps_the_same_listen() {
    use ritornel_contract::{HandoffResult, LinkHandoffParams, PlaybackMoveParams};
    let mut src = Rig::new();
    let mut dst = Rig::new();
    src.play(1);
    src.pass(12_000);
    src.set(Some(true), Some(super::Repeat::All));
    dst.play(0);
    dst.pass(1000);
    let replaced = dst.player.open_listen().unwrap();
    let source_listen = src.player.open_listen().unwrap();
    let movement = PlaybackMoveParams {
        command_id: id(0xd0).into(),
        from_player_id: id(0xa0).into(),
        to_player_id: id(0xa2).into(),
        entry_id: src.entry().into(),
    };
    let take = LinkHandoffParams::Take { movement };
    let taken = src
        .player
        .handoff(take.clone(), &src.server, &mut Vec::new())
        .unwrap();
    let HandoffResult::Taken { snapshot } = taken.clone() else {
        panic!("expected snapshot")
    };
    assert_eq!(snapshot.observation_id, Some(Into::into(source_listen)));
    assert_eq!(snapshot.position_ms, 12_000);
    assert_eq!(
        src.player
            .handoff(take, &src.server, &mut Vec::new())
            .unwrap(),
        taken
    );
    let retired = id(0xb3);
    let probe = LinkHandoffParams::Load {
        movement,
        handoff_id: retired.into(),
        snapshot: None,
    };
    assert_eq!(
        dst.player
            .handoff(probe, &dst.server, &mut Vec::new())
            .unwrap(),
        HandoffResult::NotLoaded
    );
    let late = LinkHandoffParams::Load {
        movement,
        handoff_id: retired.into(),
        snapshot: Some(snapshot.clone()),
    };
    assert_eq!(
        dst.player
            .handoff(late, &dst.server, &mut Vec::new())
            .unwrap(),
        HandoffResult::NotLoaded
    );
    assert_eq!(dst.player.open_listen(), Some(replaced));
    let load = LinkHandoffParams::Load {
        movement,
        handoff_id: id(0xb4).into(),
        snapshot: Some(snapshot),
    };
    dst.player
        .handoff(load.clone(), &dst.server, &mut Vec::new())
        .unwrap();
    assert_eq!(dst.player.status(), Status::Buffering);
    assert_eq!(
        dst.staged()
            .iter()
            .find(|s| s.started.listen_id == replaced)
            .unwrap()
            .ended
            .as_ref()
            .unwrap()
            .end_reason
            .as_str(),
        "replaced"
    );
    // A start that fails settles paused, and play carries the listen on.
    assert!(dst.player.tick(&dst.server, None).is_err());
    assert!(dst.settle());
    dst.resume();
    dst.pass(1000);
    let continued = dst.player.open_listen().unwrap();
    let staged = dst
        .staged()
        .into_iter()
        .find(|s| s.started.listen_id == continued)
        .unwrap();
    assert_eq!(staged.started.continues, Some(source_listen));
    assert_eq!(staged.started.start_reason.as_str(), "resume");
    assert_eq!(staged.started.start_position_ms, 12_000);
    dst.player
        .handoff(load, &dst.server, &mut Vec::new())
        .unwrap();
    assert_eq!(dst.player.open_listen(), Some(continued));
    let paused_at = src.clock.now_ms();
    src.wait(120_000);
    // The source closed its output while it waited to be released.
    assert_eq!(src.fake.closes(), 1);
    let release = LinkHandoffParams::Release { movement };
    src.player
        .handoff(release.clone(), &src.server, &mut Vec::new())
        .unwrap();
    src.player
        .handoff(release, &src.server, &mut Vec::new())
        .unwrap();
    assert_eq!(src.player.state().queue_length, 0);
    let end = src.staged().pop().unwrap().ended.unwrap();
    assert_eq!(end.end_reason.as_str(), "stopped");
    assert_eq!(end.ended_at_ms, paused_at);
}

#[test]
fn a_delayed_release_leaves_music_the_listener_resumed_in_place() {
    use ritornel_contract::{LinkHandoffParams, PlaybackMoveParams};
    let mut rig = Rig::new();
    rig.play(1);
    let movement = PlaybackMoveParams {
        command_id: id(0xc0).into(),
        from_player_id: id(1).into(),
        to_player_id: id(2).into(),
        entry_id: rig.entry().into(),
    };
    rig.player
        .handoff(
            LinkHandoffParams::Take { movement },
            &rig.server,
            &mut Vec::new(),
        )
        .unwrap();
    rig.resume();
    rig.pause();
    rig.player
        .handoff(
            LinkHandoffParams::Release { movement },
            &rig.server,
            &mut Vec::new(),
        )
        .unwrap();
    assert_eq!(rig.entry(), movement.entry_id.into());
    assert_eq!(rig.player.status(), Status::Paused);
}

#[test]
fn a_gapless_join_during_take_reports_the_next_track_and_leaves_it_playing() {
    use ritornel_contract::{LinkHandoffParams, PlaybackMoveParams};
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(2);
    rig.pass(ALBUM[2].length_ms - 1);
    let movement = PlaybackMoveParams {
        command_id: id(0xc3).into(),
        from_player_id: id(1).into(),
        to_player_id: id(2).into(),
        entry_id: rig.entry().into(),
    };
    rig.busy(2);
    let take = LinkHandoffParams::Take { movement };
    let taken = rig.player.handoff(take, &rig.server, &mut Vec::new());
    assert!(taken.is_err());
    // What it said before it failed is said as it settles.
    let events = rig.player.settle(false);
    assert_ne!(rig.entry(), movement.entry_id.into());
    assert_eq!(rig.player.status(), Status::Playing);
    assert!(events.iter().any(|e| matches!(
        e,
        super::PlayerEvent::Began { appearance, .. } if *appearance == rig.tracks[3]
    )));
    rig.pass(1000);
    let open = rig.player.open_listen().unwrap();
    assert_eq!(
        rig.staged()
            .iter()
            .find(|s| s.started.listen_id == open)
            .unwrap()
            .heard
            .pause_count,
        0
    );
}

#[test]
fn taking_an_entry_that_already_drained_leaves_its_successor_on_the_source() {
    use ritornel_contract::{LinkHandoffParams, PlaybackMoveParams};
    let mut rig = Rig::new();
    rig.play(2);
    let movement = PlaybackMoveParams {
        command_id: id(0xc4).into(),
        from_player_id: id(1).into(),
        to_player_id: id(2).into(),
        entry_id: rig.entry().into(),
    };
    rig.fake.advance(ALBUM[2].length_ms.unsigned_abs());
    assert!(
        rig.player
            .handoff(
                LinkHandoffParams::Take { movement },
                &rig.server,
                &mut Vec::new()
            )
            .is_err()
    );
    rig.tick();
    assert_ne!(rig.entry(), movement.entry_id.into());
    assert_eq!(rig.player.status(), Status::Playing);
}

#[test]
fn a_shutdown_before_release_delivers_both_the_pause_and_the_actual_close() {
    use ritornel_contract::{LinkHandoffParams, PlaybackMoveParams};
    let mut rig = Rig::new();
    rig.play(1);
    rig.pass(1000);
    let listen = rig.player.open_listen().unwrap();
    let mono = rig.stamps().sent_mono_ms;
    let movement = PlaybackMoveParams {
        command_id: id(0xce).into(),
        from_player_id: id(3).into(),
        to_player_id: id(4).into(),
        entry_id: rig.entry().into(),
    };
    rig.player
        .handoff(
            LinkHandoffParams::Take { movement },
            &rig.server,
            &mut Vec::new(),
        )
        .unwrap();
    rig.wait(90_000);
    rig.player.shutdown(&rig.server).unwrap();
    assert_eq!(rig.deliver().delivered, [listen]);
    let (pause, ended): (i64, i64) = rig
        .library
        .read(|db| {
            Ok(db.query_row(
        "SELECT json_extract(record,'$.handoffMonoMs'), json_extract(record,'$.endedMonoMs')
         FROM history_observation WHERE external_key=?1",
                 [listen.as_bytes()],
                 |r| Ok((r.get(0)?,r.get(1)?)))?)
        })
        .unwrap();
    assert_eq!((pause, ended), (mono, mono + 90_000));
    assert_eq!(
        crate::move_store::handoff_pause(&rig.server, listen).unwrap(),
        None
    );
}

#[test]
fn a_file_rewritten_during_a_short_pause_is_refused_on_resume() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(10_000);
    rig.pause();
    // Stay well below CLOSE_OUTPUT_AFTER_MS (30 s) so the output stays open.
    rig.wait(5_000);
    rig.fake.rewrite_loaded();
    rig.resume();
    let queue = rig.queue();
    assert_eq!(queue[0].2.as_deref(), Some("file_changed"));
    assert_eq!(queue[1].2, None);
    assert_eq!(rig.fake.loads().last(), Some(&(file(1), 0)));
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(listen.ended.unwrap().end_reason.as_str(), "error");
}

#[test]
fn a_stale_failed_reason_is_cleared_once_the_entry_plays() {
    let mut rig = Rig::new();
    rig.fake.broken(file(0), "missing");
    rig.play(0);
    // Entry 0 failed and the player moved on to entry 1.
    assert_eq!(rig.queue()[0].2.as_deref(), Some("missing"));
    assert_eq!(rig.queue()[1].2, None);
    // Restore file 0 and jump back to entry 0.
    rig.fake.track(file(0), ALBUM[0].length_ms.unsigned_abs());
    let first_entry = rig.queue()[0].0;
    let request = rig.request("playback.jump");
    rig.player
        .jump(request, first_entry, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.status(), Status::Playing);
    assert_eq!(rig.queue()[0].2, None);
    // Persisted in server.db as well.
    let stored = queue(&rig.server, rig.identity.server_id).unwrap();
    assert_eq!(stored[0].failed_reason, None);
}

#[test]
fn a_silent_hub_pauses_without_marking_entries_failed_or_tripping_failure_stop() {
    use crate::Error;

    struct SilentCatalog {
        listener: Id,
    }
    impl super::Catalog for SilentCatalog {
        fn track(&self, _: Id) -> Result<Option<super::TrackDisplay>, Error> {
            Ok(None)
        }
        fn tracks(&self, appearances: &[Id]) -> Result<Vec<Option<super::TrackDisplay>>, Error> {
            Ok(vec![None; appearances.len()])
        }
        fn copies(&self, _: Id, _: Id) -> Result<Vec<super::Copy>, Error> {
            Err(Error::HubUnreachable("hub did not answer".to_owned()))
        }
        fn first_listener(&self) -> Result<Option<Id>, Error> {
            Ok(Some(self.listener))
        }
        fn unknown_appearance(&self, _: &[Id]) -> Result<Option<Id>, Error> {
            Ok(None)
        }
        fn said_again(&self, _: &mut super::TrackDisplay) -> Result<(), Error> {
            Ok(())
        }
        fn release_tracks(&self, _: Id) -> Result<Option<Vec<super::TrackDisplay>>, Error> {
            Ok(None)
        }
    }

    let mut rig = Rig::new();
    let listener = rig.library.first_listener().unwrap().unwrap();
    let silent = SilentCatalog { listener };
    let request = rig.request("playback.play");
    let what = super::PlayTracks {
        tracks: rig.tracks.clone(),
        start: Some(0),
        context: (ContextKind::Manual, None),
        actor: None,
        shuffle: None,
        known: true,
    };
    rig.player
        .play(request, what, &rig.server, Some(&silent))
        .unwrap();
    // Paused on entry 0, NOT stopped after 3 failures and NOT marked no_copy_reachable.
    assert_eq!(rig.player.status(), Status::Paused);
    assert_eq!(rig.player.state().current.unwrap().index, 0);
    assert!(rig.queue().iter().all(|(_, _, reason)| reason.is_none()));

    // Once the catalog answers again, resume plays entry 0 cleanly.
    rig.resume();
    assert_eq!(rig.player.status(), Status::Playing);
    assert_eq!(rig.player.state().current.unwrap().index, 0);
}

#[test]
fn fetched_unreachable_pauses_buffering_without_marking_entry_failed() {
    use crate::Error;

    struct ElsewhereCatalog {
        listener: Id,
    }
    impl super::Catalog for ElsewhereCatalog {
        fn track(&self, _: Id) -> Result<Option<super::TrackDisplay>, Error> {
            Ok(None)
        }
        fn tracks(&self, appearances: &[Id]) -> Result<Vec<Option<super::TrackDisplay>>, Error> {
            Ok(vec![None; appearances.len()])
        }
        fn copies(&self, _: Id, _: Id) -> Result<Vec<super::Copy>, Error> {
            Ok(vec![super::Copy::elsewhere(
                Id::from_bytes([1; 16]),
                1,
                Id::from_bytes([2; 16]),
                180_000,
            )])
        }
        fn first_listener(&self) -> Result<Option<Id>, Error> {
            Ok(Some(self.listener))
        }
        fn unknown_appearance(&self, _: &[Id]) -> Result<Option<Id>, Error> {
            Ok(None)
        }
        fn said_again(&self, _: &mut super::TrackDisplay) -> Result<(), Error> {
            Ok(())
        }
        fn release_tracks(&self, _: Id) -> Result<Option<Vec<super::TrackDisplay>>, Error> {
            Ok(None)
        }
    }

    let mut rig = Rig::new();
    let listener = rig.library.first_listener().unwrap().unwrap();
    let elsewhere = ElsewhereCatalog { listener };
    let request = rig.request("playback.play");
    let what = super::PlayTracks {
        tracks: rig.tracks.clone(),
        start: Some(0),
        context: (ContextKind::Manual, None),
        actor: None,
        shuffle: None,
        known: true,
    };
    rig.player
        .play(request, what, &rig.server, Some(&elsewhere))
        .unwrap();
    assert_eq!(rig.player.status(), Status::Buffering);
    let fetch = rig.player.wanted().unwrap();

    let events = rig
        .player
        .fetched_unreachable(fetch, "hub unreachable".to_owned(), &rig.server)
        .unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, super::PlayerEvent::Failed { .. }))
    );
    assert_eq!(rig.player.status(), Status::Paused);
    assert_eq!(rig.player.state().current.unwrap().index, 0);
    assert!(rig.queue().iter().all(|(_, _, reason)| reason.is_none()));
}

#[test]
fn permanently_rejected_listens_are_quarantined_and_stop_retrying() {
    use crate::Error;

    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(60_000);
    rig.stop();
    let [staged] = rig.staged().try_into().unwrap();
    let listen_id = staged.started.listen_id;

    let first = super::deliver_listens_to(
        &rig.server,
        &Destination {
            library: rig.library.library_id(),
            ingest: &|_| Err(Error::RejectedListen("unknown appearance".to_owned())),
        },
        &*rig.clock,
        &|| Ok(()),
        super::MAX_BACKOFF_MS,
        &|| false,
    )
    .unwrap();
    assert_eq!(first.quarantined.len(), 1);
    assert_eq!(first.quarantined[0].0, Some(listen_id));
    assert_eq!(first.next_due_ms, None);

    // Advancing the clock far into the future still schedules zero retries.
    rig.wait(3_600_000);
    let called = std::sync::atomic::AtomicUsize::new(0);
    let second = super::deliver_listens_to(
        &rig.server,
        &Destination {
            library: rig.library.library_id(),
            ingest: &|_| {
                called.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(DeliveryOutcome::Stored)
            },
        },
        &*rig.clock,
        &|| Ok(()),
        super::MAX_BACKOFF_MS,
        &|| false,
    )
    .unwrap();
    assert_eq!(called.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(second.delivered.is_empty());
    assert_eq!(second.next_due_ms, None);
    let listed = outbox_listens(&rig.server, true).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].listen_id, Some(listen_id));
    assert_eq!(listed[0].status, super::OutboxStatus::Quarantined);
}

#[test]
fn listen_whose_id_another_player_holds_is_quarantined() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(60_000);
    rig.stop();
    let [staged] = rig.staged().try_into().unwrap();
    let listen_id = staged.started.listen_id;
    // Another server's player reported a listen under the same ID first.
    let mut elsewhere = crate::outbox::record(&staged, None).unwrap();
    elsewhere.played_on_server_id = id(0xab).into();
    rig.library
        .register_server(elsewhere.played_on_server_id.into(), "Room", None)
        .unwrap();
    let taken = History::new(&rig.library)
        .ingest_listen(&elsewhere, rig.stamps(), None)
        .unwrap();
    assert!(matches!(taken, ritornel_history::Ingested::Stored(_)));

    let done = rig.deliver();
    assert!(done.delivered.is_empty() && done.failed.is_empty());
    assert_eq!(done.quarantined.len(), 1);
    assert_eq!(done.quarantined[0].0, Some(listen_id));
    assert_eq!(done.next_due_ms, None);
    let [listed] = outbox_listens(&rig.server, true)
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(listed.status, super::OutboxStatus::Quarantined);
}

#[test]
fn corrupt_destination_keeps_listen_retriable() {
    use crate::Error;

    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(60_000);
    rig.stop();
    let [staged] = rig.staged().try_into().unwrap();
    let listen_id = staged.started.listen_id;

    let done = super::deliver_listens_to(
        &rig.server,
        &Destination {
            library: rig.library.library_id(),
            ingest: &|_| Err(Error::Corrupt("a stored word the library cannot read")),
        },
        &*rig.clock,
        &|| Ok(()),
        super::MAX_BACKOFF_MS,
        &|| false,
    )
    .unwrap();
    assert!(done.quarantined.is_empty(), "{done:?}");
    assert_eq!(done.failed.len(), 1);
    let [kept] = outbox_listens(&rig.server, false)
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(kept.listen_id, Some(listen_id));
    assert_eq!(kept.status, super::OutboxStatus::Retrying);
}

#[test]
fn failed_read_ends_pass_without_quarantine() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(60_000);
    rig.stop();
    // A read that fails for the store, not for the row, as a poisoned
    // reader pool would.
    rig.server
        .transact(|tx, _, _| {
            tx.execute_batch("ALTER TABLE observation_outbox DROP COLUMN output_name")?;
            Ok(())
        })
        .unwrap();
    let ended = super::deliver_listens_to(
        &rig.server,
        &Destination {
            library: rig.library.library_id(),
            ingest: &|_| panic!("nothing is sent"),
        },
        &*rig.clock,
        &|| Ok(()),
        super::MAX_BACKOFF_MS,
        &|| false,
    );
    assert!(ended.is_err(), "{ended:?}");
    let [kept] = outbox_listens(&rig.server, false)
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(kept.status, super::OutboxStatus::Pending);
}

#[test]
fn in_place_file_rewrite_during_short_pause_fails_on_disk_while_atomic_rename_plays_on() {
    use std::io::Write;
    use std::path::Path;

    use crate::Error;

    struct DiskCatalog {
        listener: Id,
        appearance: Id,
        copy: super::Copy,
    }
    impl super::Catalog for DiskCatalog {
        fn track(&self, _: Id) -> Result<Option<super::TrackDisplay>, Error> {
            Ok(None)
        }
        fn tracks(&self, appearances: &[Id]) -> Result<Vec<Option<super::TrackDisplay>>, Error> {
            Ok(vec![None; appearances.len()])
        }
        fn copies(&self, appearance: Id, _: Id) -> Result<Vec<super::Copy>, Error> {
            if appearance == self.appearance {
                Ok(vec![self.copy.clone()])
            } else {
                Ok(Vec::new())
            }
        }
        fn first_listener(&self) -> Result<Option<Id>, Error> {
            Ok(Some(self.listener))
        }
        fn unknown_appearance(&self, _: &[Id]) -> Result<Option<Id>, Error> {
            Ok(None)
        }
        fn said_again(&self, _: &mut super::TrackDisplay) -> Result<(), Error> {
            Ok(())
        }
        fn release_tracks(&self, _: Id) -> Result<Option<Vec<super::TrackDisplay>>, Error> {
            Ok(None)
        }
    }

    let fixture = Path::new("../../fixtures/audio/a.flac");
    let other_fixture = Path::new("../../fixtures/audio/b.flac");
    let dir = tempfile::Builder::new()
        .prefix("ritornel-resume-check-")
        .tempdir()
        .unwrap();
    let path = dir.path().join("track.flac");
    let before = dir.path().join("before.flac");
    std::fs::copy(fixture, &path).unwrap();
    let initial_facts = super::FileFacts::of(&std::fs::metadata(&path).unwrap());

    let mut rig = Rig::new();
    let listener = rig.library.first_listener().unwrap().unwrap();
    let appearance = rig.tracks[0];
    let setup = super::PlayerSetup {
        server_id: id(1),
        player_id: id(1),
        device: None,
        platform: None,
        run: id(2),
        clock: Arc::clone(&rig.clock) as Arc<dyn Clock>,
        timekeeper: Arc::clone(&rig.keeper) as Arc<dyn crate::Timekeeper>,
        entropy: rig.entropy.clone(),
        checkpoint_every_ms: super::CHECKPOINT_EVERY_MS,
        close_output_after_ms: super::CLOSE_OUTPUT_AFTER_MS,
    };
    let (mut player, _) = super::Player::restore(
        setup,
        Box::new(super::LocalAudioBackend::new(super::Output::Null {
            speed: 1,
        })),
        &rig.server,
        Some(&rig.library),
    )
    .unwrap();
    let catalog = DiskCatalog {
        listener,
        appearance,
        copy: super::Copy::fetched(
            Id::from_bytes([1; 16]),
            1,
            Id::from_bytes([2; 16]),
            500,
            path.clone(),
            initial_facts,
        ),
    };
    let req = rig.request("playback.play");
    player
        .play(
            req,
            super::PlayTracks {
                tracks: vec![appearance],
                start: Some(0),
                context: (ContextKind::Manual, None),
                actor: None,
                shuffle: None,
                known: true,
            },
            &rig.server,
            Some(&catalog),
        )
        .unwrap();
    let req = rig.request("playback.pause");
    player.pause(req, &rig.server).unwrap();

    // Case 1: Moving the open file aside and placing a different file at its
    // path leaves the open handle untouched, so a short-pause resume plays on
    // across every platform (Unix and Windows alike).
    std::fs::rename(&path, &before).unwrap();
    std::fs::copy(other_fixture, &path).unwrap();
    let req = rig.request("playback.resume");
    player.resume(req, &rig.server, Some(&catalog)).unwrap();
    assert_eq!(player.status(), Status::Playing);
    assert_eq!(player.window(super::Order::Queue, 0, 10).entries[0].2, None);

    // Case 2: Pause again and write to the moved-aside open file itself; the
    // open-FD `Opened::unchanged()` check catches it and marks `file_changed`.
    let req = rig.request("playback.pause");
    player.pause(req, &rig.server).unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&before)
        .and_then(|mut file| file.write_all(b"rewritten-bytes"))
        .unwrap();
    let req = rig.request("playback.resume");
    player.resume(req, &rig.server, Some(&catalog)).unwrap();
    assert_eq!(
        player.window(super::Order::Queue, 0, 10).entries[0]
            .2
            .as_deref(),
        Some("file_changed")
    );
}

/// A player that plays the first track as it arrives, a minute of it here and
/// five seconds heard.
fn playing_as_it_arrives() -> Rig {
    let mut rig = Rig::new();
    rig.elsewhere(&[0, 1, 2]);
    rig.play(0);
    let wanted = rig.player.wanted().unwrap();
    assert_eq!((wanted.position_ms, wanted.next), (0, false));
    rig.hand_back_arriving(wanted, 60_000);
    assert_eq!(rig.player.state().status, Status::Playing);
    rig.pass(5_000);
    rig
}

#[test]
fn a_seek_past_what_has_arrived_buffers_and_carries_the_listen_on_from_there() {
    let mut rig = playing_as_it_arrives();
    // Within what is here it is a seek like any other.
    rig.seek(30_000);
    assert_eq!(rig.player.state().status, Status::Playing);
    rig.pass(1_000);
    let before = rig.began.len();
    rig.seek(120_000);
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.position_ms),
        (Status::Buffering, 120_000)
    );
    let wanted = rig.player.wanted().unwrap();
    assert_eq!(
        (wanted.appearance, wanted.position_ms, wanted.next),
        (rig.tracks[0], 120_000, false)
    );
    assert!(rig.player.awaits(wanted));
    // Sought again meanwhile: what was fetched for the first place is not
    // here for the second, which is asked for, and nothing is blamed.
    rig.seek(200_000);
    rig.hand_back_arriving(wanted, 130_000);
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.position_ms),
        (Status::Buffering, 200_000)
    );
    let again = rig.player.wanted().unwrap();
    assert_eq!(again.position_ms, 200_000);
    assert!(!rig.player.awaits(wanted));
    rig.hand_back_arriving(again, 240_000);
    assert_eq!(rig.player.state().status, Status::Playing);
    rig.pass(10_000);
    assert_eq!(rig.player.state().position_ms, 210_000);
    assert_eq!(rig.began.len(), before + 1);
    rig.pause();
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(listen.heard.played_ms, 16_000);
    assert_eq!(listen.heard.seek_count, 3);
    assert_eq!(listen.ended, None);
    assert_eq!(rig.queue()[0].2, None);
}

#[test]
fn a_paused_seek_past_what_has_arrived_waits_for_it_once_played() {
    let mut rig = playing_as_it_arrives();
    rig.pause();
    rig.seek(120_000);
    let state = rig.player.state();
    assert_eq!((state.status, state.position_ms), (Status::Paused, 120_000));
    assert_eq!(rig.player.wanted(), None);
    rig.wait(60_000);
    rig.resume();
    assert_eq!(rig.player.state().status, Status::Buffering);
    let wanted = rig.player.wanted().unwrap();
    assert_eq!(wanted.position_ms, 120_000);
    rig.hand_back_arriving(wanted, 240_000);
    rig.pass(5_000);
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(listen.heard.played_ms, 10_000);
    assert_eq!(listen.heard.pause_count, 1);
    assert_eq!(listen.ended, None);
}

#[test]
fn a_track_that_outruns_its_arrival_buffers_where_it_is_and_goes_on_by_itself() {
    let mut rig = playing_as_it_arrives();
    rig.pass(60_000);
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.position_ms),
        (Status::Buffering, 60_000)
    );
    // It is loaded still, and waits for nothing to be fetched.
    assert!(state.current.unwrap().format.is_some());
    assert!(!rig.player.progress_playing());
    assert_eq!(rig.player.wanted().map(|fetch| fetch.next), Some(true));
    rig.fake.arrived(120_000);
    rig.pass(10_000);
    let state = rig.player.state();
    assert_eq!((state.status, state.position_ms), (Status::Playing, 70_000));
    rig.pause();
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(listen.heard.played_ms, 70_000);
    assert_eq!(rig.began.len(), 1);
}

#[test]
fn a_hub_lost_as_a_track_waits_for_more_pauses_it_there_and_blames_nothing() {
    let mut rig = playing_as_it_arrives();
    rig.fake.cut_off("the hub has gone");
    // What has come plays on.
    rig.pass(50_000);
    assert_eq!(rig.player.state().status, Status::Playing);
    rig.pass(10_000);
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.position_ms),
        (Status::Buffering, 60_000)
    );
    let wanted = rig.player.wanted().unwrap();
    assert_eq!((wanted.position_ms, wanted.next), (60_000, false));
    let events = rig
        .player
        .fetched_unreachable(wanted, "the hub does not answer".to_owned(), &rig.server)
        .unwrap();
    rig.note(&events);
    let state = rig.player.state();
    assert_eq!((state.status, state.position_ms), (Status::Paused, 60_000));
    assert_eq!(rig.queue()[0].2, None);
    assert_eq!(rig.staged()[0].ended, None);

    // Played on once it is back, as the listen it was.
    rig.resume();
    let wanted = rig.player.wanted().unwrap();
    assert_eq!(wanted.position_ms, 60_000);
    rig.hand_back_arriving(wanted, 240_000);
    rig.pass(10_000);
    let state = rig.player.state();
    assert_eq!((state.status, state.position_ms), (Status::Playing, 70_000));
    rig.pause();
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(listen.heard.played_ms, 70_000);
    assert_eq!(listen.ended, None);
}

#[test]
fn a_seek_while_another_is_waited_for_is_fetched_in_its_place() {
    let mut rig = playing_as_it_arrives();
    rig.seek(200_000);
    let far = rig.player.wanted().unwrap();
    assert_eq!(far.position_ms, 200_000);
    // Back to what is here, before anything came of the first.
    rig.seek(30_000);
    assert!(!rig.player.awaits(far));
    let back = rig.player.wanted().unwrap();
    assert_eq!((back.position_ms, back.entry), (30_000, far.entry));
    assert!(rig.player.awaits(back));
    // What comes of the first says nothing of this one.
    rig.fetched(far, Err("no longer waited for".to_owned()));
    assert_eq!(rig.player.state().status, Status::Buffering);
    rig.hand_back_arriving(back, 60_000);
    rig.pass(1_000);
    let state = rig.player.state();
    assert_eq!((state.status, state.position_ms), (Status::Playing, 31_000));
    assert_eq!(rig.queue()[0].2, None);

    // Paused as it waits, too.
    rig.seek(200_000);
    rig.pause();
    let far = rig.player.state().position_ms;
    assert_eq!(far, 200_000);
    rig.seek(20_000);
    rig.resume();
    let wanted = rig.player.wanted().unwrap();
    assert_eq!(wanted.position_ms, 20_000);
}

#[test]
fn a_master_is_awaited_until_it_is_played_or_left() {
    let mut rig = Rig::new();
    rig.elsewhere(&[0, 1, 2]);
    rig.play(0);
    let wanted = rig.player.wanted().unwrap();
    let tracks = rig.tracks.clone();
    assert_eq!(rig.player.awaited(), tracks[..1]);
    rig.pause();
    // A pause goes on waiting for it.
    assert!(rig.player.awaits(wanted));
    assert_eq!(rig.player.awaited(), tracks[..1]);
    rig.stop();
    assert!(!rig.player.awaits(wanted));
    assert_eq!(rig.player.awaited(), []);

    rig.resume();
    let wanted = rig.player.wanted().unwrap();
    rig.skip(Direction::Next);
    assert!(!rig.player.awaits(wanted));
    assert_eq!(rig.player.awaited(), tracks[1..2]);
    let wanted = rig.player.wanted().unwrap();
    rig.hand_back_arriving(wanted, 240_000);
    assert!(!rig.player.awaits(wanted));
    rig.pass(1_000);
    // And the one after it, once this is heard.
    let next = rig.player.wanted().unwrap();
    assert!(rig.player.awaits(next));
    assert_eq!(rig.player.awaited(), tracks[2..3]);
    rig.stop();
    assert!(!rig.player.awaits(next));
    assert_eq!(rig.player.awaited(), []);
}

#[test]
fn a_master_fetched_as_its_track_is_left_is_not_held_when_it_is_handed_over() {
    for leave in [Rig::stop as fn(&mut Rig), |rig: &mut Rig| {
        rig.skip(Direction::Next);
    }] {
        // The one to play, fetched and not handed over yet.
        let mut rig = Rig::new();
        rig.elsewhere(&[0, 1, 2]);
        rig.play(0);
        let wanted = rig.player.wanted().unwrap();
        leave(&mut rig);
        assert!(rig.hand_back_arriving(wanted, 60_000).upgrade().is_none());
        // And the one after it.
        let mut rig = playing_as_it_arrives();
        let next = rig.player.wanted().unwrap();
        assert!(next.next);
        rig.stop();
        assert!(rig.hand_back_arriving(next, 60_000).upgrade().is_none());
    }
    // One paused as it waits is held for when it plays.
    let mut rig = Rig::new();
    rig.elsewhere(&[0]);
    rig.play(0);
    let wanted = rig.player.wanted().unwrap();
    rig.pause();
    assert!(rig.hand_back_arriving(wanted, 60_000).upgrade().is_some());
    rig.resume();
    assert_eq!(rig.player.state().status, Status::Playing);
}

#[test]
fn reopen_error_on_missing_file_leaves_player_paused_so_stop_closes_held_listen() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(5_000);
    let held = rig.player.open_listen().unwrap();
    rig.pause();
    // Idle-close holds the listen open while dropping the renderer's file.
    rig.wait(super::CLOSE_OUTPUT_AFTER_MS);
    rig.tick();
    assert_eq!(rig.player.open_listen(), Some(held));

    // When reopening finds the file missing and no catalog is passed, resume
    // fails with NoLibrary and must remain Paused (not Stopped) so stop()
    // closes the held listen immediately.
    rig.fake.broken(file(0), "missing");
    let req = rig.request("playback.resume");
    assert!(rig.player.resume(req, &rig.server, None).is_err());
    assert_eq!(rig.player.status(), Status::Paused);
    assert_eq!(rig.player.open_listen(), Some(held));

    rig.stop();
    assert_eq!(rig.player.open_listen(), None);
}

/// A player that has loaded what another handed it, playing or paused as
/// that one was, and heard by a listener only if `listened`.
fn handed_over(playing: bool, listened: bool) -> Rig {
    use ritornel_contract::{HandoffResult, LinkHandoffParams, PlaybackMoveParams};

    let mut src = Rig::new();
    let mut dst = Rig::new();
    src.play(0);
    src.pass(2_000);
    if !playing {
        src.pause();
    }
    let entry_id = src.player.state().current.unwrap().entry_id;
    let movement = PlaybackMoveParams {
        from_player_id: src.player.player_id().into(),
        to_player_id: dst.player.player_id().into(),
        entry_id: entry_id.into(),
        command_id: id(0xd1).into(),
    };
    let HandoffResult::Taken { mut snapshot } = src
        .player
        .handoff(
            LinkHandoffParams::Take { movement },
            &src.server,
            &mut Vec::new(),
        )
        .unwrap()
    else {
        panic!("expected Taken");
    };
    if !listened {
        snapshot.listener_id = None;
        dst.player.leave_library(&dst.server, None).unwrap();
    }
    dst.player
        .handoff(
            LinkHandoffParams::Load {
                movement,
                handoff_id: id(0xd2).into(),
                snapshot: Some(snapshot),
            },
            &dst.server,
            &mut Vec::new(),
        )
        .unwrap();
    dst
}

/// Ticks `player` `times` with `catalog`, settling it after a tick that
/// fails, as the server does: all that was said.
fn tick_settling(
    player: &mut Player,
    server: &ServerStore,
    catalog: &dyn Catalog,
    times: usize,
) -> Vec<super::PlayerEvent> {
    let mut events = Vec::new();
    for _ in 0..times {
        match player.tick(server, Some(catalog)) {
            Ok(said) => events.extend(said),
            Err(_) => events.extend(player.settle(false)),
        }
    }
    events
}

mod handoff_start {
    use super::*;

    #[test]
    fn failing_is_tried_once_then_pauses() {
        let mut dst = handed_over(true, true);
        assert_eq!(dst.player.status(), Status::Buffering);
        let catalog = FailSecondTrack {
            inner: &dst.library,
            fail_appearance: dst.tracks[0],
            fail: std::sync::atomic::AtomicBool::new(true),
            refused: std::sync::atomic::AtomicUsize::new(0),
        };

        let events = tick_settling(&mut dst.player, &dst.server, &catalog, 5);

        let attempts = catalog.refused.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(attempts, 1);
        assert_eq!(dst.player.status(), Status::Paused);
        assert!(!dst.player.needs_tick());
        assert!(events.contains(&super::super::PlayerEvent::State));
    }

    #[test]
    fn paused_is_shown_once() {
        let mut dst = handed_over(false, true);
        assert_eq!(dst.player.status(), Status::Paused);
        assert!(dst.player.needs_tick());
        let catalog = FailSecondTrack {
            inner: &dst.library,
            fail_appearance: dst.tracks[0],
            fail: std::sync::atomic::AtomicBool::new(true),
            refused: std::sync::atomic::AtomicUsize::new(0),
        };

        let events = tick_settling(&mut dst.player, &dst.server, &catalog, 5);

        let attempts = catalog.refused.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(attempts, 1);
        assert_eq!(dst.player.status(), Status::Paused);
        assert!(!dst.player.needs_tick());
        assert!(events.contains(&super::super::PlayerEvent::State));
    }

    #[test]
    fn unheard_resumes_for_library_listener() {
        let mut dst = handed_over(true, false);
        assert!(dst.player.tick(&dst.server, None).is_err());
        assert!(dst.settle());
        assert_eq!(dst.player.status(), Status::Paused);

        dst.resume();

        assert_eq!(dst.player.status(), Status::Playing);
    }
}

struct FailSecondTrack<'a> {
    inner: &'a crate::LibraryStore,
    fail_appearance: Id,
    fail: std::sync::atomic::AtomicBool,
    refused: std::sync::atomic::AtomicUsize,
}

impl super::Catalog for FailSecondTrack<'_> {
    fn track(&self, appearance: Id) -> Result<Option<super::TrackDisplay>, crate::Error> {
        if appearance == self.fail_appearance && self.fail.load(std::sync::atomic::Ordering::SeqCst)
        {
            self.refused
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::Error::Playback(
                "transient lookahead error".to_owned(),
            ));
        }
        self.inner.track(appearance)
    }
    fn tracks(&self, appearances: &[Id]) -> Result<Vec<Option<super::TrackDisplay>>, crate::Error> {
        self.inner.tracks(appearances)
    }
    fn copies(&self, appearance: Id, server: Id) -> Result<Vec<super::Copy>, crate::Error> {
        self.inner.copies(appearance, server)
    }
    fn first_listener(&self) -> Result<Option<Id>, crate::Error> {
        self.inner.first_listener()
    }
    fn unknown_appearance(&self, appearances: &[Id]) -> Result<Option<Id>, crate::Error> {
        self.inner.unknown_appearance(appearances)
    }
    fn said_again(&self, track: &mut super::TrackDisplay) -> Result<(), crate::Error> {
        self.inner.said_again(track)
    }
    fn release_tracks(
        &self,
        release: Id,
    ) -> Result<Option<Vec<super::TrackDisplay>>, crate::Error> {
        self.inner.release_tracks(release)
    }
}

#[test]
fn prepare_next_error_during_start_still_plays_and_commits() {
    let mut rig = Rig::new();
    let req = rig.request("playback.play");
    let what = super::PlayTracks {
        tracks: vec![rig.tracks[0], rig.tracks[1]],
        start: Some(0),
        context: (ContextKind::Manual, None),
        actor: None,
        shuffle: None,
        known: true,
    };
    let done = {
        let catalog = FailSecondTrack {
            inner: &rig.library,
            fail_appearance: rig.tracks[1],
            fail: std::sync::atomic::AtomicBool::new(true),
            refused: std::sync::atomic::AtomicUsize::new(0),
        };
        rig.player
            .play(req, what, &rig.server, Some(&catalog))
            .expect("lookahead failure must not fail playback.play once track 0 started")
    };
    assert!(!done.replayed);
    assert!(done.events.contains(&super::PlayerEvent::State));
    assert_eq!(rig.player.status(), Status::Playing);
    assert!(rig.fake.playing());
    rig.pass(1_000);
    assert!(rig.player.state().position_ms > 0);
    rig.tick();
    assert_eq!(rig.player.status(), Status::Playing);
}

#[test]
fn unpreparable_next_song_is_tried_once_per_following_entry() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let mut rig = Rig::new();
    let [play, one, off] =
        ["playback.play", "playback.set", "playback.set"].map(|m| rig.request(m));
    let catalog = FailSecondTrack {
        inner: &rig.library,
        fail_appearance: rig.tracks[1],
        fail: AtomicBool::new(true),
        refused: AtomicUsize::new(0),
    };
    let what = super::PlayTracks {
        tracks: vec![rig.tracks[0], rig.tracks[1]],
        start: Some(0),
        context: (ContextKind::Manual, None),
        actor: None,
        shuffle: None,
        known: true,
    };
    rig.player
        .play(play, what, &rig.server, Some(&catalog))
        .unwrap();
    let (server, fake) = (&rig.server, &rig.fake);
    let ticks = |player: &mut Player| {
        for _ in 0..5 {
            fake.advance(1_000);
            player.tick(server, Some(&catalog)).unwrap();
        }
        catalog.refused.load(Ordering::SeqCst)
    };
    assert_eq!(ticks(&mut rig.player), 1);

    // Another entry follows, then the one that failed again: it is tried
    // anew, once.
    let repeat = |repeat| super::Settings {
        repeat: Some(repeat),
        ..super::Settings::default()
    };
    rig.player
        .set(one, repeat(super::Repeat::One), server)
        .unwrap();
    assert_eq!(ticks(&mut rig.player), 1);
    rig.player
        .set(off, repeat(super::Repeat::Off), server)
        .unwrap();
    assert_eq!(ticks(&mut rig.player), 2);
}

#[test]
fn unreadable_next_track_info_pauses_showing_none() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    let mut rig = Rig::new();
    rig.play_tracks(&[0, 1]);
    rig.pass(239_000);
    let catalog = FailSecondTrack {
        inner: &rig.library,
        fail_appearance: rig.tracks[1],
        fail: AtomicBool::new(true),
        refused: AtomicUsize::new(0),
    };
    // The first ends, and what the second is cannot be read: the player
    // pauses on the second, showing nothing of the first.
    let mut paused = None;
    for _ in 0..3 {
        rig.fake.advance(1_000);
        let events = rig.player.tick(&rig.server, Some(&catalog)).unwrap();
        if events.contains(&super::PlayerEvent::State) && paused.is_none() {
            paused = Some(rig.player.state());
        }
    }
    let state = paused.expect("the player never said it moved on");
    let current = state.current.unwrap();
    assert_eq!((state.status, current.index), (Status::Paused, 1));
    assert!(current.track.is_none());
}

#[test]
fn repeat_all_wrap_failing_on_resume_pauses() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    let mut rig = Rig::new();
    rig.fake.broken(file(1), "unreadable");
    rig.set(None, Some(super::Repeat::All));
    rig.break_writes("BEFORE UPDATE OF failed_reason ON queue_entry");
    rig.play_tracks(&[0, 1]);
    rig.pass(241_000);
    // The second could not open nor be marked: the player waits on it.
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Paused, 1)
    );

    // Play marks it and goes round to the first, which cannot be read.
    rig.heal();
    let request = rig.request("playback.resume");
    let catalog = FailSecondTrack {
        inner: &rig.library,
        fail_appearance: rig.tracks[0],
        fail: AtomicBool::new(true),
        refused: AtomicUsize::new(0),
    };
    let resumed = rig.player.resume(request, &rig.server, Some(&catalog));
    assert!(resumed.is_err());
    assert!(rig.settle());
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Paused, 0)
    );

    rig.resume();
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Playing, 0)
    );
}

#[test]
fn skip_from_fetch_to_unreadable_track_info_pauses() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    let mut rig = Rig::new();
    rig.elsewhere(&[0]);
    rig.play(0);
    let wanted = rig.player.wanted().unwrap();
    let (request, from) = (rig.request("playback.skip"), rig.entry());
    // What the second is cannot be read as the player skips to it from
    // the first's fetch: it pauses there, waiting on no fetch.
    let skipped = {
        let catalog = FailSecondTrack {
            inner: &rig.library,
            fail_appearance: rig.tracks[1],
            fail: AtomicBool::new(true),
            refused: AtomicUsize::new(0),
        };
        rig.player
            .skip(request, from, Direction::Next, &rig.server, Some(&catalog))
    };
    assert!(skipped.is_err());
    assert_eq!(rig.player.wanted(), None);
    assert!(rig.settle());
    // The first's master handed back late changes nothing.
    rig.fetched(wanted, Ok(()));
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Paused, 1)
    );

    rig.resume();
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Playing, 1)
    );
}

#[test]
fn unmarkable_file_changed_on_seek_pauses() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(20_000);
    rig.fake.rewrite_loaded();
    rig.break_writes("BEFORE UPDATE OF failed_reason ON queue_entry");
    let (request, entry) = (rig.request("playback.seek"), rig.entry());
    let sought = rig
        .player
        .seek(request, entry, 100_000, &rig.server, Some(&rig.library));
    assert!(sought.is_err());
    // Settled as the call returns, it pauses on the entry, and says so.
    assert!(rig.settle());
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Paused, 0)
    );

    rig.heal();
    rig.resume();
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Playing, 0)
    );
}

#[test]
fn removed_playing_entry_with_no_library_pauses() {
    let mut rig = Rig::new();
    rig.play_tracks(&[0, 1]);
    let (request, entry) = (rig.request("queue.remove"), rig.entry());
    rig.player
        .remove(request, None, &[entry], &rig.server, None)
        .unwrap();
    // Nothing can open the next without a library: it waits paused on it.
    let state = rig.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Paused, 0)
    );
    assert_eq!(rig.player.wanted(), None);
}

#[test]
fn handoff_start_failing_wrap_settles_paused() {
    use ritornel_contract::{HandoffResult, LinkHandoffParams, PlaybackMoveParams};
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    let (mut src, mut dst) = (Rig::new(), Rig::new());
    let last = ALBUM.len() - 1;
    src.set(None, Some(super::Repeat::All));
    src.play(last);
    let movement = PlaybackMoveParams {
        from_player_id: src.player.player_id().into(),
        to_player_id: dst.player.player_id().into(),
        entry_id: src.entry().into(),
        command_id: id(0xd5).into(),
    };
    let take = LinkHandoffParams::Take { movement };
    let taken = src.player.handoff(take, &src.server, &mut Vec::new());
    let Ok(HandoffResult::Taken { snapshot }) = taken else {
        panic!("expected Taken");
    };
    let load = LinkHandoffParams::Load {
        movement,
        handoff_id: id(0xd6).into(),
        snapshot: Some(snapshot),
    };
    dst.player
        .handoff(load, &dst.server, &mut Vec::new())
        .unwrap();
    // The last cannot open, and the first it goes round to cannot be read:
    // the tick that starts the handoff fails, and settling pauses it.
    dst.fake.broken(file(last), "unreadable");
    let ticked = {
        let catalog = FailSecondTrack {
            inner: &dst.library,
            fail_appearance: dst.tracks[0],
            fail: AtomicBool::new(true),
            refused: AtomicUsize::new(0),
        };
        dst.player.tick(&dst.server, Some(&catalog))
    };
    assert!(ticked.is_err());
    assert_eq!(dst.player.status(), Status::Buffering);
    assert!(dst.settle());
    let state = dst.player.state();
    assert_eq!(
        (state.status, state.current.unwrap().index),
        (Status::Paused, 0)
    );

    dst.resume();
    assert_eq!(dst.player.status(), Status::Playing);
}

#[test]
fn playing_handoff_starts_playing_when_lookahead_prepare_fails_once() {
    use ritornel_contract::{HandoffResult, LinkHandoffParams, PlaybackMoveParams};

    let mut src = Rig::new();
    let mut dst = Rig::new();
    src.play(0);
    src.pass(1_000);
    let entry_id = src.player.state().current.unwrap().entry_id;
    let movement = PlaybackMoveParams {
        from_player_id: src.player.player_id().into(),
        to_player_id: dst.player.player_id().into(),
        entry_id: entry_id.into(),
        command_id: id(0xd3).into(),
    };
    let HandoffResult::Taken { snapshot } = src
        .player
        .handoff(
            LinkHandoffParams::Take { movement },
            &src.server,
            &mut Vec::new(),
        )
        .unwrap()
    else {
        panic!("expected Taken");
    };
    dst.player
        .handoff(
            LinkHandoffParams::Load {
                movement,
                handoff_id: id(0xd4).into(),
                snapshot: Some(snapshot),
            },
            &dst.server,
            &mut Vec::new(),
        )
        .unwrap();

    // First destination tick loads track 0 and hits a transient lookahead error
    // on track 1; track 0 must still begin playing and emit its state transition.
    let events = {
        let catalog = FailSecondTrack {
            inner: &dst.library,
            fail_appearance: dst.tracks[1],
            fail: std::sync::atomic::AtomicBool::new(true),
            refused: std::sync::atomic::AtomicUsize::new(0),
        };
        dst.player
            .tick(&dst.server, Some(&catalog))
            .expect("lookahead failure must not suppress playing handoff start")
    };
    assert!(events.contains(&super::PlayerEvent::State));
    assert_eq!(dst.player.status(), Status::Playing);
    assert!(dst.fake.playing());
    dst.pass(1_000);
    assert!(dst.player.state().position_ms > 1_000);
    dst.tick();
    assert_eq!(dst.player.status(), Status::Playing);
}

#[test]
fn fetched_starts_playing_and_stops_cleanly_when_lookahead_prepare_fails() {
    struct ElsewhereFirst<'a> {
        inner: &'a crate::LibraryStore,
        track_a: Id,
        track_b: Id,
        fail_b: std::sync::atomic::AtomicBool,
    }
    impl super::Catalog for ElsewhereFirst<'_> {
        fn track(&self, appearance: Id) -> Result<Option<super::TrackDisplay>, crate::Error> {
            if appearance == self.track_b && self.fail_b.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(crate::Error::Playback(
                    "transient lookahead error".to_owned(),
                ));
            }
            self.inner.track(appearance)
        }
        fn tracks(
            &self,
            appearances: &[Id],
        ) -> Result<Vec<Option<super::TrackDisplay>>, crate::Error> {
            self.inner.tracks(appearances)
        }
        fn copies(&self, appearance: Id, server: Id) -> Result<Vec<super::Copy>, crate::Error> {
            if appearance == self.track_a {
                return Ok(self
                    .inner
                    .copies(appearance, server)?
                    .into_iter()
                    .map(|c| {
                        super::Copy::elsewhere(
                            c.source_item,
                            c.revision_number,
                            c.asset,
                            c.duration_ms,
                        )
                    })
                    .collect());
            }
            self.inner.copies(appearance, server)
        }
        fn first_listener(&self) -> Result<Option<Id>, crate::Error> {
            self.inner.first_listener()
        }
        fn unknown_appearance(&self, appearances: &[Id]) -> Result<Option<Id>, crate::Error> {
            self.inner.unknown_appearance(appearances)
        }
        fn said_again(&self, track: &mut super::TrackDisplay) -> Result<(), crate::Error> {
            self.inner.said_again(track)
        }
        fn release_tracks(
            &self,
            release: Id,
        ) -> Result<Option<Vec<super::TrackDisplay>>, crate::Error> {
            self.inner.release_tracks(release)
        }
    }

    let mut rig = Rig::new();
    let local_copy = rig
        .library
        .copies(rig.tracks[0], rig.player.player_id())
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let req = rig.request("playback.play");
    let what = super::PlayTracks {
        tracks: vec![rig.tracks[0], rig.tracks[1]],
        start: Some(0),
        context: (ContextKind::Manual, None),
        actor: None,
        shuffle: None,
        known: true,
    };
    let catalog = ElsewhereFirst {
        inner: &rig.library,
        track_a: rig.tracks[0],
        track_b: rig.tracks[1],
        fail_b: std::sync::atomic::AtomicBool::new(true),
    };
    rig.player
        .play(req, what, &rig.server, Some(&catalog))
        .unwrap();
    assert_eq!(rig.player.status(), Status::Buffering);
    let fetch = rig.player.wanted().expect("track A must be requested");

    let events = rig
        .player
        .fetched(fetch, Ok(local_copy), &rig.server, Some(&catalog))
        .expect("lookahead failure must not discard fetched playing track");
    assert!(events.contains(&super::PlayerEvent::State));
    assert_eq!(rig.player.status(), Status::Playing);
    assert!(rig.fake.playing());

    // Advance so a listen opens, then stop and verify both rendering and
    // listen accounting stop cleanly.
    rig.pass(1_000);
    let stop_req = rig.request("playback.stop");
    rig.player.stop(stop_req, &rig.server).unwrap();
    assert_eq!(rig.player.status(), Status::Stopped);
    assert!(!rig.fake.playing());
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "stopped"
    );
}

#[test]
fn pausing_loaded_handoff_before_first_tick_still_reads_track_display() {
    use ritornel_contract::{HandoffResult, LinkHandoffParams, PlaybackMoveParams};

    let mut src = Rig::new();
    let mut dst = Rig::new();
    src.play(0);
    src.pass(1_000);
    let entry_id = src.player.state().current.unwrap().entry_id;
    let movement = PlaybackMoveParams {
        from_player_id: src.player.player_id().into(),
        to_player_id: dst.player.player_id().into(),
        entry_id: entry_id.into(),
        command_id: id(0xd7).into(),
    };
    let HandoffResult::Taken { snapshot } = src
        .player
        .handoff(
            LinkHandoffParams::Take { movement },
            &src.server,
            &mut Vec::new(),
        )
        .unwrap()
    else {
        panic!("expected Taken");
    };
    dst.player
        .handoff(
            LinkHandoffParams::Load {
                movement,
                handoff_id: id(0xd8).into(),
                snapshot: Some(snapshot),
            },
            &dst.server,
            &mut Vec::new(),
        )
        .unwrap();
    assert_eq!(dst.player.status(), Status::Buffering);
    assert!(dst.player.state().current.unwrap().track.is_none());

    // Pausing before the first tick must preserve the pending handoff display
    // lookup so the next tick populates the track metadata while staying Paused.
    dst.pause();
    assert_eq!(dst.player.status(), Status::Paused);
    dst.tick();
    assert_eq!(dst.player.status(), Status::Paused);
    assert!(!dst.fake.playing());
    assert!(
        dst.player.state().current.unwrap().track.is_some(),
        "paused handoff must still populate track display on its first tick"
    );
}

#[test]
fn paused_held_listen_stops_needing_ticks_after_idle_close() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(1_000);
    rig.pause();
    assert!(rig.player.needs_tick());
    // Once the idle output closes, a clean held listen needs no periodic
    // actor polling until the listener resumes or another command arrives.
    rig.wait(super::CLOSE_OUTPUT_AFTER_MS);
    assert!(!rig.player.needs_tick());
}

#[test]
fn open_scope_wait_until_checks_cancel_before_polling() {
    let cancel = super::OpenCancel::default();
    let scope = cancel.enter().unwrap();
    let _guard = cancel.begin_cancel();
    let mut polled = false;
    let out = scope.wait_until_checked(std::time::Duration::from_secs(1), || {
        polled = true;
        Some(1_u8)
    });
    assert_eq!(out, Ok(None));
    assert!(!polled);
}

#[test]
fn open_cancel_lock_unless_opening_rejects_poisoned_mutexes() {
    let cancel = super::OpenCancel::default();
    let mutex = std::sync::Arc::new(std::sync::Mutex::new(7_u8));
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = mutex.lock().unwrap();
        panic!("poison player mutex");
    }));
    assert_eq!(
        cancel.lock_unless_opening(&mutex).unwrap_err(),
        super::OpenPoisoned
    );
    assert!(mutex.is_poisoned());

    // Also fail closed when the coordination mutex itself is poisoned, even
    // while `mutex` is healthy and unlocked on the fast path.
    let healthy_mutex = std::sync::Mutex::new(9_u8);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cancel.with_state_for_test(|| panic!("poison coordination mutex"));
    }));
    assert_eq!(
        cancel.lock_unless_opening(&healthy_mutex).unwrap_err(),
        super::OpenPoisoned
    );

    // Also fail closed if an open scope is active while `mutex` is poisoned.
    let active_cancel = super::OpenCancel::default();
    let _scope = active_cancel.enter().unwrap();
    assert_eq!(
        active_cancel.lock_unless_opening(&mutex).unwrap_err(),
        super::OpenPoisoned
    );
}

#[test]
fn open_scope_treats_poisoned_coordination_mutex_as_fault_not_cancelled() {
    let cancel = std::sync::Arc::new(super::OpenCancel::default());
    let gate = std::sync::Arc::new(super::OpenGate::default());
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cancel.with_state_for_test(|| panic!("poison coordination mutex"));
    }));
    let err = cancel.enter().unwrap_err();
    assert_ne!(err, super::RenderError::cancelled());

    // Even a held scope sees poison as unreachable fault rather than cancelled.
    let scope_cancel = std::sync::Arc::new(super::OpenCancel::default());
    let scope = scope_cancel.enter().unwrap();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        scope_cancel.with_state_for_test(|| panic!("poison coordination mutex"));
    }));
    assert!(!scope.is_cancelled());
    let (_tx, rx) = std::sync::mpsc::sync_channel::<Result<(), super::RenderError>>(1);
    let err = scope
        .recv_until(
            &rx,
            std::time::Instant::now() + std::time::Duration::from_millis(50),
            "stopped",
            "timeout",
        )
        .unwrap_err();
    assert_ne!(err, super::RenderError::cancelled());
    let gate_err = super::OpenGate::acquire(
        &gate,
        &scope_cancel,
        &scope,
        std::time::Instant::now() + std::time::Duration::from_millis(50),
        "busy",
    )
    .unwrap_err();
    assert_ne!(gate_err, super::RenderError::cancelled());
}

#[test]
fn open_gate_timeout_cancel_never_deadlocks_with_drop() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let gate = Arc::new(super::OpenGate::default());
    for round in 0..200_u32 {
        let holder_cancel = Arc::new(super::OpenCancel::default());
        let holder_scope = holder_cancel.enter().unwrap();
        let held = super::OpenGate::acquire(
            &gate,
            &holder_cancel,
            &holder_scope,
            Instant::now() + Duration::from_secs(1),
            "busy",
        )
        .unwrap();

        let cancel_waiter = Arc::new(super::OpenCancel::default());
        std::thread::scope(|threads| {
            let timeout = if round % 3 == 1 {
                Duration::from_millis(1)
            } else {
                Duration::from_secs(60)
            };
            let registered_rx = gate.arm_waiter_signal();
            let (gate_ref, cancel_ref) = (&gate, &cancel_waiter);
            let waiter = threads.spawn(move || {
                let scope = cancel_ref.enter()?;
                super::OpenGate::acquire(
                    gate_ref,
                    cancel_ref,
                    &scope,
                    Instant::now() + timeout,
                    "busy",
                )
            });
            match round % 3 {
                0 => {
                    registered_rx.recv_timeout(Duration::from_secs(60)).unwrap();
                    let _guard = cancel_waiter.begin_cancel();
                    drop(held);
                    assert_eq!(
                        waiter.join().unwrap().unwrap_err(),
                        super::RenderError::cancelled()
                    );
                }
                1 => {
                    assert_eq!(
                        waiter.join().unwrap().unwrap_err(),
                        super::RenderError::output(
                            ritornel_contract::OutputProblemReason::Unreachable,
                            None,
                            "busy",
                        )
                    );
                    assert!(registered_rx.try_recv().is_ok());
                    drop(held);
                }
                _ => {
                    registered_rx.recv_timeout(Duration::from_secs(60)).unwrap();
                    drop(held);
                    waiter.join().unwrap().unwrap();
                }
            }
        });
    }
}

#[test]
fn cancelled_seek_preserves_playing_so_pause_silences_renderer() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(2_000);
    let entry_id = rig.player.state().current.unwrap().entry_id;
    rig.fake.cancel_next();

    let seek_req = rig.request("playback.seek");
    rig.player
        .seek(seek_req, entry_id, 10_000, &rig.server, Some(&rig.library))
        .unwrap();
    // Seek aborted before changing transport, so the renderer is still playing
    // and the player must stay Playing so the pending pause silences it.
    assert_eq!(rig.player.status(), Status::Playing);
    assert!(rig.fake.playing());

    rig.pause();
    assert_eq!(rig.player.status(), Status::Paused);
    assert!(!rig.fake.playing());
    let stop_req = rig.request("playback.stop");
    rig.player.stop(stop_req, &rig.server).unwrap();
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].heard.pause_count, 1);
}

#[test]
fn cancelled_resume_check_unchanged_stays_paused() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(2_000);
    rig.pause();
    assert_eq!(rig.player.status(), Status::Paused);
    assert!(!rig.fake.playing());

    rig.fake.cancel_next();
    let resume_req = rig.request("playback.resume");
    rig.player
        .resume(resume_req, &rig.server, Some(&rig.library))
        .unwrap();
    // Resume's file check was cancelled before calling `renderer.play()`, so
    // the player must roll back to Paused rather than claiming Playing.
    assert_eq!(rig.player.status(), Status::Paused);
    assert!(!rig.fake.playing());
}

#[test]
fn cancelled_auto_advance_load_preserves_auto_advance_start_reason_on_resume() {
    use super::{Repeat, Settings};
    use ritornel_domain::history::StartReason;

    let mut rig = Rig::new();
    let req = rig.request("playback.set");
    rig.player
        .set(
            req,
            Settings {
                shuffle: Some(true),
                repeat: Some(Repeat::All),
                ..Settings::default()
            },
            &rig.server,
        )
        .unwrap();
    rig.play(0);
    // Advance to the final track in the shuffled queue so its end wraps with
    // `Repeat::All` and selects the next entry as `AutoAdvance`.
    for _ in 0..rig.tracks.len() - 1 {
        let entry_id = rig.player.state().current.unwrap().entry_id;
        let skip = rig.request("playback.skip");
        rig.player
            .skip(
                skip,
                entry_id,
                Direction::Next,
                &rig.server,
                Some(&rig.library),
            )
            .unwrap();
    }
    let duration = rig.player.state().duration_ms.unwrap();
    rig.fake.cancel_next();
    rig.pass(duration + 1_000);
    assert_eq!(rig.player.status(), Status::Paused);
    assert!(!rig.fake.playing());

    // Pause arrives right after cancelling the open, then the user resumes.
    rig.pause();
    assert_eq!(rig.player.status(), Status::Paused);

    let resume_req = rig.request("playback.resume");
    rig.player
        .resume(resume_req, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.status(), Status::Playing);
    assert!(rig.fake.playing());

    rig.pass(2_000);
    let stop_req = rig.request("playback.stop");
    rig.player.stop(stop_req, &rig.server).unwrap();
    let staged = rig.staged();
    assert_eq!(
        staged.last().unwrap().started.start_reason,
        StartReason::AutoAdvance
    );
}

#[test]
fn local_capture_carries_output_context_to_history() {
    let mut rig = Rig::new();
    rig.fake.gapless();
    rig.play(0);
    // Track 0 (240s) finishes and gaplessly queues track 1 (`queue_next`).
    rig.pass(245_000);
    // Idle close + resume opens a fresh output (`reopen`) continuing track 1's listen.
    rig.pause();
    rig.wait(super::CLOSE_OUTPUT_AFTER_MS);
    assert_eq!(rig.fake.closes(), 1);
    rig.resume();
    rig.pass(60_000);
    rig.stop();
    assert_eq!(rig.fake.loads().len(), 2);

    // Pause before any frame is heard, idle-close, switch output name, then reopen
    // via `resume()`: `reopen` opens its own fresh listen carrying the new output name.
    let request = rig.request("playback.play");
    let what = PlayTracks {
        tracks: rig.tracks.clone(),
        start: Some(0),
        context: (ContextKind::Album, Some(id(0xa1))),
        actor: rig.server.local_session().unwrap(),
        shuffle: None,
        known: false,
    };
    let catalog = Away::new(&rig.library, &rig.away);
    rig.player
        .play(request, what, &rig.server, Some(&catalog))
        .unwrap();
    rig.pause();
    rig.wait(super::CLOSE_OUTPUT_AFTER_MS);
    assert_eq!(rig.fake.closes(), 2);
    rig.fake.set_name("USB DAC");
    rig.resume();
    rig.pass(60_000);
    rig.stop();

    let expected_names = ["fake", "fake", "USB DAC"];
    let staged = rig.staged();
    assert_eq!(staged.len(), 3);
    assert_eq!(staged[1].started.continues, None);
    for (listen, expected_name) in staged.iter().zip(expected_names) {
        assert_eq!(listen.started.hardware_kind, None);
        assert_eq!(listen.started.via, None);
        assert_eq!(listen.started.platform, Some(crate::current_platform()));
        assert_eq!(listen.started.output_name.as_deref(), Some(expected_name));
    }

    // Outbox listing preserves all four fields in every reconstructed ListenRecord.
    let listed = outbox_listens(&rig.server, false).unwrap();
    assert_eq!(listed.len(), 3);
    for (item, expected_name) in listed.iter().zip(expected_names) {
        let record = item.record.as_ref().unwrap();
        assert_eq!(record.hardware_kind, None);
        assert_eq!(record.via, None);
        assert_eq!(record.platform, Some(crate::current_platform()));
        assert_eq!(record.output_name.as_deref(), Some(expected_name));
    }

    // Delivery into history retains them verbatim in history_observation.record.
    let ids: Vec<Id> = staged.iter().map(|s| s.started.listen_id).collect();
    assert_eq!(rig.deliver().delivered, ids);
    for (listen_id, expected_name) in ids.iter().zip(expected_names) {
        let saved: ritornel_history::ListenRecord = rig
            .library
            .read(|db| {
                let json: String = db.query_row(
                    "SELECT record FROM history_observation WHERE external_key = ?1",
                    [listen_id.as_bytes()],
                    |row| row.get(0),
                )?;
                Ok(serde_json::from_str(&json)?)
            })
            .unwrap();
        assert_eq!(saved.hardware_kind, None);
        assert_eq!(saved.via, None);
        assert_eq!(saved.platform, Some(crate::current_platform()));
        assert_eq!(saved.output_name.as_deref(), Some(expected_name));
    }
}

#[test]
fn all_capture_routes_reach_history_observations() {
    use super::CaptureHardwareKind;

    let routes = [
        (CapturePlayedVia::Bluetooth, "bluetooth"),
        (CapturePlayedVia::Local, "local"),
        (CapturePlayedVia::Usb, "usb"),
        (CapturePlayedVia::Carplay, "carplay"),
    ];
    for (via, via_word) in routes {
        let mut rig = Rig::new();
        let fake = Fake::default();
        fake.clocked(rig.keeper.clone());
        for track in &ALBUM {
            fake.track(
                format!("{ROOT}/{}", track.file),
                u64::try_from(track.length_ms).unwrap(),
            );
        }
        fake.set_name("Studio Phones");
        let setup = PlayerSetup {
            device: Some((CaptureHardwareKind::Headphones, via)),
            ..setup(
                &rig.identity,
                rig.run,
                &rig.clock,
                &rig.keeper,
                &rig.entropy,
            )
        };
        let (mut player, _) =
            Player::restore(setup, fake.renderer(), &rig.server, Some(&rig.library)).unwrap();
        let request = rig.request("playback.play");
        let what = PlayTracks {
            tracks: rig.tracks.clone(),
            start: Some(0),
            context: (ContextKind::Album, Some(id(0xa1))),
            actor: rig.server.local_session().unwrap(),
            shuffle: None,
            known: false,
        };
        player
            .play(request, what, &rig.server, Some(&rig.library))
            .unwrap();
        fake.advance(60_000);
        rig.clock.set(rig.clock.now_ms() + 60_000);
        rig.keeper.advance(60_000);
        player.tick(&rig.server, Some(&rig.library)).unwrap();
        let stop_req = rig.request("playback.stop");
        player.stop(stop_req, &rig.server).unwrap();

        let [staged] = rig.staged().try_into().unwrap();
        let listen_id = staged.started.listen_id;
        assert_eq!(rig.deliver().delivered, [listen_id]);

        let raw: serde_json::Value = rig
            .library
            .read(|db| {
                let json: String = db.query_row(
                    "SELECT record FROM history_observation WHERE external_key = ?1",
                    [listen_id.as_bytes()],
                    |row| row.get(0),
                )?;
                Ok(serde_json::from_str(&json)?)
            })
            .unwrap();
        assert_eq!(raw["hardwareKind"], "headphones");
        assert_eq!(raw["via"], via_word);
        assert_eq!(raw["outputName"], "Studio Phones");
    }
}

#[test]
fn close_crashed_keeps_cleared_listener_null() {
    let mut rig = Rig::new();
    rig.play(0);
    rig.pass(60_000);
    let open = rig.player.open_listen().unwrap();

    crate::store::clear_listener(&rig.server, rig.identity.server_id).unwrap();
    let closed = crate::store::close_crashed_listens(&rig.server).unwrap();
    assert_eq!(closed, [open]);

    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason,
        EndReason::Crash
    );
    let row: (Option<Vec<u8>>, i64, Option<Vec<u8>>) = rig
        .server
        .read(|db| {
            Ok(db.query_row(
                "SELECT listener_uuid, position_ms, resume_observation_uuid
                 FROM playback_session WHERE player_uuid = ?1",
                [rig.identity.server_id.as_bytes()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!(row, (None, 0, None));
}

#[test]
fn skip_while_paused_buffering_clears_stale_fetch() {
    let mut rig = Rig::new();
    rig.elsewhere(&[0]);
    rig.play(0);
    let fetch = rig.player.wanted().unwrap();
    rig.pause();
    assert_eq!(rig.player.status(), Status::Paused);
    assert!(rig.player.awaits(fetch));
    assert_eq!(rig.player.awaited(), vec![rig.tracks[0]]);

    rig.skip(Direction::Next);
    assert_eq!(rig.player.status(), Status::Paused);
    assert!(!rig.player.awaits(fetch));
    assert!(rig.player.awaited().is_empty());
    assert_eq!(rig.player.wanted(), None);
}

#[test]
fn held_track_seek_and_output_recovery_keep_position() {
    let mut rig = Rig::new();
    rig.paused_with_output_closed(10_000);
    rig.seek(45_000);
    assert_eq!(rig.player.state().position_ms, 45_000);
    assert_eq!(rig.player.state().output_failing, None);

    rig.fake.refuse_output(true);
    rig.resume();
    let failed = rig.player.state();
    assert_eq!(
        (failed.status, failed.position_ms),
        (Status::Paused, 45_000)
    );
    assert!(failed.output_failing.is_some());

    rig.fake.refuse_output(false);
    rig.resume();
    let playing = rig.player.state();
    assert_eq!(
        (playing.status, playing.position_ms),
        (Status::Playing, 45_000)
    );
    assert_eq!(playing.output_failing, None);
    assert_eq!(rig.fake.loads().last(), Some(&(file(0), 45_000)));
}

#[test]
fn fetch_after_buffering_seek_preserves_saved_position() {
    let mut rig = Rig::new();
    rig.elsewhere(&[0]);
    rig.play(0);
    rig.seek(45_000);
    let fetch = rig.player.wanted().unwrap();
    rig.fetched(fetch, Ok(()));

    let session = playback_session(&rig.server, rig.player.player_id()).unwrap();
    assert_eq!(session.position_ms, 45_000);
}

#[test]
fn stale_reopen_after_idle_close_still_emits_began() {
    let mut rig = Rig::new();
    rig.paused_with_output_closed(60_000);
    rig.resume();
    rig.fake.go_stale();
    rig.fake.advance(1_000);
    rig.between_ticks(1_000);
    let mut all_events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    // The first tick reopens the stale stream; render a second of audio so
    // the reopened span emits Began and check that the notification fires.
    rig.fake.advance(1_000);
    rig.between_ticks(1_000);
    all_events.extend(rig.player.tick(&rig.server, Some(&rig.library)).unwrap());
    assert!(
        all_events
            .iter()
            .any(|event| matches!(event, super::PlayerEvent::Began { .. })),
        "stale reopen dropped pending Began notification: {all_events:?}"
    );
}

#[test]
fn recovered_output_idle_closes_after_missing_track() {
    #[derive(Debug)]
    struct FailFirstOpen {
        inner: super::LocalAudioBackend,
        fail_open: bool,
    }
    impl super::Renderer for FailFirstOpen {
        fn load(
            &mut self,
            path: &std::path::Path,
            facts: super::FileFacts,
            meta: &super::TrackMeta,
            start_ms: u64,
            span: u64,
        ) -> Result<super::Format, super::RenderError> {
            if self.fail_open {
                self.fail_open = false;
                return Err(super::RenderError::new("output", "no output device"));
            }
            self.inner.load(path, facts, meta, start_ms, span)
        }
        fn play(&mut self) {
            self.inner.play();
        }
        fn pause(&mut self) {
            self.inner.pause();
        }
        fn seek(&mut self, of: u64, position_ms: u64, span: u64) -> Result<(), super::RenderError> {
            self.inner.seek(of, position_ms, span)
        }
        fn unload(&mut self) {
            self.inner.unload();
        }
        fn close(&mut self) -> bool {
            self.inner.close()
        }
        fn check_unchanged(&self, of: u64) -> Result<(), super::RenderError> {
            self.inner.check_unchanged(of)
        }
        fn drain(&mut self) -> Vec<super::Event> {
            self.inner.drain()
        }
        fn progress(&self) -> super::Progress {
            self.inner.progress()
        }
        fn now(&self) -> u64 {
            self.inner.now()
        }
        fn set_volume(&mut self, volume: f32) {
            self.inner.set_volume(volume);
        }
        fn set_replay_gain(&mut self, gain: super::ReplayGain) {
            self.inner.set_replay_gain(gain);
        }
        fn name(&self) -> String {
            self.inner.name()
        }
        fn rate(&self) -> u32 {
            self.inner.rate()
        }
        fn channels(&self) -> u32 {
            self.inner.channels()
        }
        fn output_runtime(&self) -> Option<super::OutputRuntime> {
            self.inner.output_runtime()
        }
    }

    let mut rig = Rig::new();
    let setup = PlayerSetup {
        server_id: rig.identity.server_id,
        player_id: rig.identity.server_id,
        device: None,
        platform: None,
        run: id(0x22),
        clock: Arc::clone(&rig.clock) as Arc<dyn Clock>,
        timekeeper: Arc::clone(&rig.keeper) as Arc<dyn crate::Timekeeper>,
        entropy: rig.entropy.clone(),
        checkpoint_every_ms: super::CHECKPOINT_EVERY_MS,
        close_output_after_ms: super::CLOSE_OUTPUT_AFTER_MS,
    };
    let (mut player, _) = Player::restore(
        setup,
        Box::new(FailFirstOpen {
            inner: super::LocalAudioBackend::new(super::Output::Null { speed: 1 }),
            fail_open: true,
        }),
        &rig.server,
        Some(&rig.library),
    )
    .unwrap();

    // First play fails to open the output; output stays closed with output_failing set.
    let req = rig.request("playback.play");
    player
        .play(
            req,
            PlayTracks {
                tracks: vec![rig.tracks[0]],
                start: Some(0),
                context: (ContextKind::Manual, None),
                actor: None,
                shuffle: None,
                known: true,
            },
            &rig.server,
            Some(&rig.library),
        )
        .unwrap();
    assert!(player.state().output_failing.is_some());
    assert!(player.output_runtime().0.is_none());
    assert!(!player.needs_tick());

    // Resume opens the real null output before hitting the missing file on disk.
    let req = rig.request("playback.resume");
    player.resume(req, &rig.server, Some(&rig.library)).unwrap();
    assert_eq!(player.status(), Status::Stopped);
    assert!(player.state().output_failing.is_some());
    assert!(player.output_runtime().0.is_some());
    assert!(player.needs_tick());

    // After CLOSE_OUTPUT_AFTER_MS, ticking closes the recovered output cleanly.
    rig.between_ticks(super::CLOSE_OUTPUT_AFTER_MS + 1_000);
    player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(player.output_runtime().0.is_none());
    assert!(!player.needs_tick());
}

#[test]
fn idle_close_keeps_next_track_fetch_awaited() {
    let mut rig = Rig::new();
    rig.elsewhere(&[1]);
    rig.play(0);
    rig.pass(1_000);
    let fetch = rig.player.wanted().unwrap();
    assert!(fetch.next);

    rig.pause();
    let closes_before = rig.fake.closes();
    rig.pass(super::CLOSE_OUTPUT_AFTER_MS + 1_000);
    assert_eq!(rig.fake.closes(), closes_before + 1);
    assert!(rig.player.awaits(fetch));
    assert_eq!(rig.player.awaited(), vec![rig.tracks[1]]);

    rig.resume();
    assert!(rig.player.awaits(fetch));
}

#[test]
fn failed_auto_advance_keeps_auto_advance_start_reason() {
    let mut rig = Rig::new();
    let req = rig.request("playback.play");
    let catalog = failed_call_says::refusing(&rig.library, rig.tracks[1]);
    rig.player
        .play(
            req,
            PlayTracks {
                tracks: vec![rig.tracks[0], rig.tracks[1]],
                start: Some(0),
                context: (ContextKind::Album, None),
                actor: None,
                shuffle: None,
                known: true,
            },
            &rig.server,
            Some(&catalog),
        )
        .unwrap();
    rig.fake.advance(240_000);
    rig.between_ticks(240_000);

    let catalog = failed_call_says::refusing(&rig.library, rig.tracks[1]);
    let _ = rig.player.tick(&rig.server, Some(&catalog));
    assert_eq!(rig.player.status(), Status::Paused);
    assert_eq!(rig.player.current_appearance(), Some(rig.tracks[1]));

    rig.resume();
    rig.pass(1_000);
    rig.stop();
    let second = rig
        .staged()
        .into_iter()
        .find(|listen| listen.started.appearance == rig.tracks[1])
        .unwrap();
    assert_eq!(
        second.started.start_reason,
        ritornel_domain::history::StartReason::AutoAdvance
    );
}

#[test]
fn jump_resolves_listener_after_library_creation() {
    let clock = Arc::new(FixedClock::at(T0));
    let hub_clock = Arc::new(FixedClock::at(T0));
    let keeper = Arc::new(FixedTimekeeper::new(1_000_000, Some("America/New_York")));
    let entropy = Arc::new(CountingEntropy::default());
    let server = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (identity, _) = server.ensure_identity("desk").unwrap();
    let fake = Fake::default();
    fake.clocked(keeper.clone());
    let run = id(0xb1);
    let (mut player, crashed) = Player::restore(
        setup(&identity, run, &clock, &keeper, &entropy),
        fake.renderer(),
        &server,
        None,
    )
    .unwrap();
    assert!(crashed.is_empty());

    let (library, _) = LibraryStore::create_in_memory(
        &identity,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        hub_clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    server.claim_library(library.library_id()).unwrap();
    server.add_root("music", ROOT).unwrap();
    let (tracks, _) = catalog(&library, identity.server_id, &ALBUM);
    for track in &ALBUM {
        fake.track(
            format!("{ROOT}/{}", track.file),
            u64::try_from(track.length_ms).unwrap(),
        );
    }

    let add_req = Request {
        command: Command {
            id: id(1),
            fingerprint: Fingerprint::of("queue.edit", &[1]),
        },
        method: "queue.edit",
        answer: Box::new(|summary| format!("{}", summary.queue_revision)),
    };
    player
        .add(
            add_req,
            None,
            super::AddTracks {
                known: false,
                tracks: vec![tracks[0], tracks[1]],
                place: super::Place::End,
                context: (ContextKind::Manual, None),
                actor: server.local_session().unwrap(),
                play_if_empty: false,
            },
            &server,
            Some(&library),
        )
        .unwrap();
    assert_eq!(player.status(), Status::Stopped);
    let entries = player.window(super::Order::Queue, 0, usize::MAX).entries;
    assert_eq!(entries.len(), 2);

    let jump_req = Request {
        command: Command {
            id: id(2),
            fingerprint: Fingerprint::of("playback.jump", &[2]),
        },
        method: "playback.jump",
        answer: Box::new(|summary| format!("{}", summary.queue_revision)),
    };
    let done = player
        .jump(jump_req, entries[1].0, &server, Some(&library))
        .unwrap();
    assert!(!done.replayed);
    assert_eq!(player.status(), Status::Playing);
    assert_eq!(
        player.state().current.as_ref().map(|c| c.entry_id),
        Some(entries[1].0)
    );
    assert_eq!(
        playback_session(&server, identity.server_id)
            .unwrap()
            .listener,
        library.first_listener().unwrap()
    );
}

#[test]
fn jump_preserves_queue_and_current_entry_when_listener_missing() {
    struct NoListener<'a>(&'a LibraryStore);
    impl Catalog for NoListener<'_> {
        fn track(&self, appearance: Id) -> Result<Option<super::TrackDisplay>, crate::Error> {
            self.0.track(appearance)
        }
        fn tracks(
            &self,
            appearances: &[Id],
        ) -> Result<Vec<Option<super::TrackDisplay>>, crate::Error> {
            self.0.tracks(appearances)
        }
        fn copies(&self, appearance: Id, server: Id) -> Result<Vec<super::Copy>, crate::Error> {
            self.0.copies(appearance, server)
        }
        fn could_not_play(&self, source_item: Id, revision_number: i64) {
            self.0.could_not_play(source_item, revision_number);
        }
        fn first_listener(&self) -> Result<Option<Id>, crate::Error> {
            Ok(None)
        }
        fn unknown_appearance(&self, appearances: &[Id]) -> Result<Option<Id>, crate::Error> {
            self.0.unknown_appearance(appearances)
        }
        fn said_again(&self, track: &mut super::TrackDisplay) -> Result<(), crate::Error> {
            self.0.said_again(track)
        }
        fn release_tracks(
            &self,
            release: Id,
        ) -> Result<Option<Vec<super::TrackDisplay>>, crate::Error> {
            self.0.release_tracks(release)
        }
    }

    let clock = Arc::new(FixedClock::at(T0));
    let hub_clock = Arc::new(FixedClock::at(T0));
    let keeper = Arc::new(FixedTimekeeper::new(1_000_000, Some("America/New_York")));
    let entropy = Arc::new(CountingEntropy::default());
    let server = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (identity, _) = server.ensure_identity("desk").unwrap();
    let fake = Fake::default();
    fake.clocked(keeper.clone());
    let (mut player, _) = Player::restore(
        setup(&identity, id(0xb2), &clock, &keeper, &entropy),
        fake.renderer(),
        &server,
        None,
    )
    .unwrap();

    let (library, _) = LibraryStore::create_in_memory(
        &identity,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        hub_clock,
        entropy,
    )
    .unwrap();
    server.claim_library(library.library_id()).unwrap();
    server.add_root("music", ROOT).unwrap();
    let (tracks, _) = catalog(&library, identity.server_id, &ALBUM);
    for track in &ALBUM {
        fake.track(
            format!("{ROOT}/{}", track.file),
            u64::try_from(track.length_ms).unwrap(),
        );
    }

    let add_req = Request {
        command: Command {
            id: id(1),
            fingerprint: Fingerprint::of("queue.edit", &[1]),
        },
        method: "queue.edit",
        answer: Box::new(|summary| format!("{}", summary.queue_revision)),
    };
    player
        .add(
            add_req,
            None,
            super::AddTracks {
                known: false,
                tracks: vec![tracks[0], tracks[1]],
                place: super::Place::End,
                context: (ContextKind::Manual, None),
                actor: server.local_session().unwrap(),
                play_if_empty: false,
            },
            &server,
            Some(&library),
        )
        .unwrap();
    let before_entries = player.window(super::Order::Queue, 0, usize::MAX).entries;
    let before_state = player.state();

    let jump_req = Request {
        command: Command {
            id: id(2),
            fingerprint: Fingerprint::of("playback.jump", &[2]),
        },
        method: "playback.jump",
        answer: Box::new(|summary| format!("{}", summary.queue_revision)),
    };
    let result = player.jump(
        jump_req,
        before_entries[1].0,
        &server,
        Some(&NoListener(&library)),
    );
    assert!(matches!(result, Err(crate::Error::NoLibrary)), "{result:?}");
    assert_eq!(
        player.window(super::Order::Queue, 0, usize::MAX).entries,
        before_entries
    );
    assert_eq!(player.state().current, before_state.current);
    assert_eq!(player.state().status, Status::Stopped);
    assert_eq!(
        playback_session(&server, identity.server_id)
            .unwrap()
            .listener,
        None
    );

    // Jumping to an unknown entry also preserves current and queue.
    let bad_req = Request {
        command: Command {
            id: id(3),
            fingerprint: Fingerprint::of("playback.jump", &[3]),
        },
        method: "playback.jump",
        answer: Box::new(|summary| format!("{}", summary.queue_revision)),
    };
    let missing = player.jump(bad_req, id(0xee), &server, Some(&library));
    assert!(matches!(missing, Err(crate::Error::NotFound(_))));
    assert_eq!(player.state().current, before_state.current);
    assert_eq!(
        player.window(super::Order::Queue, 0, usize::MAX).entries,
        before_entries
    );
}

#[test]
fn skip_resolves_listener_while_buffering_handoff() {
    let mut rig = Rig::new();
    let (mut player, _) = Player::restore(
        setup(
            &rig.identity,
            id(0xb3),
            &rig.clock,
            &rig.keeper,
            &rig.entropy,
        ),
        rig.fake.renderer(),
        &rig.server,
        None,
    )
    .unwrap();
    let _ = player.leave_library(&rig.server, None).unwrap();

    let (e0, e1, e2) = (id(0x31), id(0x32), id(0x33));
    let movement = ritornel_contract::PlaybackMoveParams {
        command_id: id(0x41).into(),
        from_player_id: id(0x42).into(),
        to_player_id: rig.identity.server_id.into(),
        entry_id: e0.into(),
    };
    let snapshot = ritornel_contract::HandoffSnapshot {
        entries: [
            (e0, rig.tracks[0]),
            (e1, rig.tracks[1]),
            (e2, rig.tracks[2]),
        ]
        .into_iter()
        .map(|(entry_id, track_id)| ritornel_contract::HandoffEntry {
            entry_id: entry_id.into(),
            track_id: track_id.into(),
            shuffle_position: None,
            context: ritornel_contract::PlayContext::of(
                ritornel_contract::ContextKind::Manual,
                None,
            ),
        })
        .collect(),
        entry_id: e0.into(),
        position_ms: 0,
        playing: true,
        shuffle: false,
        repeat: ritornel_contract::Repeat::Off,
        observation_id: None,
        listener_id: None,
        queue_revision: 1,
    };
    let mut events = Vec::new();
    player
        .handoff(
            ritornel_contract::LinkHandoffParams::Load {
                movement,
                handoff_id: id(0x43).into(),
                snapshot: Some(snapshot),
            },
            &rig.server,
            &mut events,
        )
        .unwrap();
    assert_eq!(player.status(), Status::Buffering);

    // Skipping before tick resolves the listener instead of failing with NoLibrary.
    let skip_req = rig.request("playback.skip");
    player
        .skip(
            skip_req,
            e0,
            Direction::Next,
            &rig.server,
            Some(&rig.library),
        )
        .unwrap();
    assert_eq!(player.status(), Status::Playing);
    assert_eq!(
        player.state().current.as_ref().map(|c| c.entry_id),
        Some(e1)
    );
}

#[test]
fn remove_resolves_listener_while_buffering_handoff() {
    let mut rig = Rig::new();
    let (mut player, _) = Player::restore(
        setup(
            &rig.identity,
            id(0xb4),
            &rig.clock,
            &rig.keeper,
            &rig.entropy,
        ),
        rig.fake.renderer(),
        &rig.server,
        None,
    )
    .unwrap();
    let _ = player.leave_library(&rig.server, None).unwrap();

    let (e0, e1) = (id(0x51), id(0x52));
    let movement = ritornel_contract::PlaybackMoveParams {
        command_id: id(0x61).into(),
        from_player_id: id(0x62).into(),
        to_player_id: rig.identity.server_id.into(),
        entry_id: e0.into(),
    };
    let snapshot = ritornel_contract::HandoffSnapshot {
        entries: [(e0, rig.tracks[0]), (e1, rig.tracks[1])]
            .into_iter()
            .map(|(entry_id, track_id)| ritornel_contract::HandoffEntry {
                entry_id: entry_id.into(),
                track_id: track_id.into(),
                shuffle_position: None,
                context: ritornel_contract::PlayContext::of(
                    ritornel_contract::ContextKind::Manual,
                    None,
                ),
            })
            .collect(),
        entry_id: e0.into(),
        position_ms: 0,
        playing: true,
        shuffle: false,
        repeat: ritornel_contract::Repeat::Off,
        observation_id: None,
        listener_id: None,
        queue_revision: 1,
    };
    let mut events = Vec::new();
    player
        .handoff(
            ritornel_contract::LinkHandoffParams::Load {
                movement,
                handoff_id: id(0x63).into(),
                snapshot: Some(snapshot),
            },
            &rig.server,
            &mut events,
        )
        .unwrap();
    assert_eq!(player.status(), Status::Buffering);

    // Removing the current entry before tick resolves the listener and plays the next.
    let rem_req = rig.request("queue.edit");
    player
        .remove(rem_req, None, &[e0], &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(player.status(), Status::Playing);
    assert_eq!(
        player.state().current.as_ref().map(|c| c.entry_id),
        Some(e1)
    );
}

/// What a call said before it failed is said by settling the player.
mod failed_call_says {
    use super::super::PlayerEvent;
    use super::*;

    pub(super) fn refusing(library: &LibraryStore, appearance: Id) -> FailSecondTrack<'_> {
        FailSecondTrack {
            inner: library,
            fail_appearance: appearance,
            fail: std::sync::atomic::AtomicBool::new(true),
            refused: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn settled(rig: &mut Rig) -> Vec<PlayerEvent> {
        rig.player.settle(false)
    }

    /// The album, to play from its first track.
    fn album(rig: &Rig) -> PlayTracks {
        PlayTracks {
            tracks: rig.tracks.clone(),
            start: Some(0),
            context: (ContextKind::Album, Some(id(0xa1))),
            actor: None,
            shuffle: None,
            known: false,
        }
    }

    #[test]
    fn state_after_track_began_before_failed_pause() {
        let mut rig = Rig::new();
        let (request, what) = (rig.request("playback.play"), album(&rig));
        let played = rig
            .player
            .play(request, what, &rig.server, Some(&rig.library));
        played.unwrap();
        // The device's volume is changed, then the first frames are heard.
        let volume = super::super::Event::RemoteVolume {
            volume: 0.5,
            muted: false,
        };
        rig.fake.remote(volume);
        rig.fake.advance(100);
        rig.break_writes("BEFORE INSERT ON command_receipt");

        let request = rig.request("playback.pause");
        assert!(rig.player.pause(request, &rig.server).is_err());

        let events = settled(&mut rig);
        let at = |what: fn(&PlayerEvent) -> bool| events.iter().rposition(what);
        let began = at(|event| matches!(event, PlayerEvent::Began { .. })).unwrap();
        let state = at(|event| event == &PlayerEvent::State).unwrap();
        assert!(began < state, "{events:?}");
        assert_eq!(
            Some(state),
            events.iter().position(|e| e == &PlayerEvent::State)
        );
    }

    /// Plays the album, changes the device's volume and lets the first
    /// frames be heard, all said once the output is next asked.
    fn heard_after_volume(rig: &mut Rig) {
        let (request, what) = (rig.request("playback.play"), album(rig));
        let played = rig
            .player
            .play(request, what, &rig.server, Some(&rig.library));
        played.unwrap();
        let volume = super::super::Event::RemoteVolume {
            volume: 0.5,
            muted: false,
        };
        rig.fake.remote(volume);
        rig.fake.advance(100);
    }

    /// Where the state and the track that began are said, once each.
    fn began_then_state(events: &[PlayerEvent]) -> (usize, usize) {
        let state = |event: &&PlayerEvent| event == &&PlayerEvent::State;
        assert_eq!(events.iter().filter(state).count(), 1, "{events:?}");
        let began = events
            .iter()
            .position(|event| matches!(event, PlayerEvent::Began { .. }));
        let state = events.iter().position(|e| e == &PlayerEvent::State);
        (began.unwrap(), state.unwrap())
    }

    #[test]
    fn state_after_track_began_before_failed_leave() {
        let mut rig = Rig::new();
        heard_after_volume(&mut rig);
        rig.break_writes("BEFORE UPDATE ON playback_session");

        let library = Some(rig.library.library_id());
        assert!(rig.player.leave_library(&rig.server, library).is_err());

        let events = rig.player.settle(true);
        let (began, state) = began_then_state(&events);
        assert!(began < state, "{events:?}");
        let playing =
            |event: &PlayerEvent| matches!(event, PlayerEvent::Progress { playing: true, .. });
        assert!(!events.iter().any(playing), "{events:?}");
    }

    #[test]
    fn state_after_track_began_before_stale_jump() {
        let mut rig = Rig::new();
        heard_after_volume(&mut rig);

        let request = rig.request("playback.jump");
        let jumped = rig
            .player
            .jump(request, id(0xee), &rig.server, Some(&rig.library));
        assert!(jumped.is_err());

        let events = settled(&mut rig);
        let (began, state) = began_then_state(&events);
        assert!(began < state, "{events:?}");
    }

    #[test]
    fn no_progress_for_entry_cleared() {
        let mut rig = Rig::new();
        heard_after_volume(&mut rig);

        let request = rig.request("queue.clear");
        let events = rig.player.clear(request, None, &rig.server).unwrap().events;
        let progress = |event: &PlayerEvent| matches!(event, PlayerEvent::Progress { .. });
        assert!(!events.iter().any(progress), "{events:?}");
    }

    #[test]
    fn queue_once_for_failed_play() {
        let mut rig = Rig::new();
        // The first entry cannot be read, and the second cannot be opened.
        rig.fake.broken(file(0), "unreadable");
        let (request, what) = (rig.request("playback.play"), album(&rig));
        let catalog = refusing(&rig.library, rig.tracks[1]);

        let played = rig.player.play(request, what, &rig.server, Some(&catalog));
        assert!(played.is_err());

        let events = settled(&mut rig);
        let queue = |event: &&PlayerEvent| matches!(event, PlayerEvent::Queue(_));
        assert_eq!(events.iter().filter(queue).count(), 1, "{events:?}");
    }

    #[test]
    fn listen_closed_before_jump_that_cannot_start() {
        let mut rig = Rig::new();
        rig.play(0);
        rig.pass(40_000);
        let next = rig.queue()[1].0;
        let request = rig.request("playback.jump");

        let catalog = refusing(&rig.library, rig.tracks[1]);
        let jumped = rig.player.jump(request, next, &rig.server, Some(&catalog));
        assert!(jumped.is_err());

        assert!(settled(&mut rig).contains(&PlayerEvent::ListenClosed));
    }

    #[test]
    fn entry_marked_failed_before_jump_that_cannot_go_on() {
        let mut rig = Rig::new();
        rig.play(0);
        rig.pass(2_000);
        rig.fake.broken(file(1), "unreadable");
        let (target, revision) = (rig.queue()[1].0, rig.player.state().queue_revision);
        let request = rig.request("playback.jump");

        let catalog = refusing(&rig.library, rig.tracks[2]);
        let jumped = rig
            .player
            .jump(request, target, &rig.server, Some(&catalog));
        assert!(jumped.is_err());

        // Marking an entry is no new revision: only the event says it.
        assert_eq!(rig.player.state().queue_revision, revision);
        assert_eq!(rig.queue()[1].2.as_deref(), Some("unreadable"));
        assert!(settled(&mut rig).contains(&PlayerEvent::Queue(revision)));
    }

    #[test]
    fn entry_marked_failed_before_seek_that_cannot_go_on() {
        let mut rig = Rig::new();
        rig.play(0);
        rig.pass(40_000);
        // The track in hand cannot be moved in, and the next cannot be read.
        rig.fake.rewrite_loaded();
        let (entry, revision) = (rig.entry(), rig.player.state().queue_revision);
        let request = rig.request("playback.seek");

        let catalog = refusing(&rig.library, rig.tracks[1]);
        let sought = rig
            .player
            .seek(request, entry, 10_000, &rig.server, Some(&catalog));
        assert!(sought.is_err());

        assert_eq!(rig.player.state().queue_revision, revision);
        let events = settled(&mut rig);
        assert!(events.contains(&PlayerEvent::Queue(revision)));
        assert!(events.contains(&PlayerEvent::ListenClosed));
        assert_eq!(Rig::failed(&events), 1);
    }

    fn failed_entries(events: &[PlayerEvent]) -> Vec<Id> {
        events
            .iter()
            .filter_map(|event| match event {
                PlayerEvent::Failed { entry, .. } => Some(*entry),
                _ => None,
            })
            .collect()
    }

    fn began_appearances(events: &[PlayerEvent]) -> Vec<Id> {
        events
            .iter()
            .filter_map(|event| match event {
                PlayerEvent::Began { appearance, .. } => Some(*appearance),
                _ => None,
            })
            .collect()
    }

    fn seek_rewritten(rig: &mut Rig, entry: Id, advance_ms: u64, busy_ms: u64) -> crate::Done {
        rig.fake.advance(advance_ms);
        rig.between_ticks(advance_ms.try_into().unwrap());
        rig.fake.rewrite_loaded();
        rig.busy(busy_ms);
        let request = rig.request("playback.seek");
        let done = rig
            .player
            .seek(request, entry, 5_000, &rig.server, Some(&rig.library))
            .unwrap();
        rig.busy(0);
        done
    }

    #[test]
    fn failed_seek_crossing_gapless_join_keeps_error_on_first_entry() {
        let mut rig = Rig::new();
        rig.fake.gapless();
        rig.play_tracks(&[0, 1, 2]);
        let entries = rig.queue();
        let done = seek_rewritten(&mut rig, entries[0].0, 239_995, 10);

        assert_eq!(failed_entries(&done.events), vec![entries[0].0]);
        assert_eq!(
            began_appearances(&done.events),
            vec![rig.tracks[0], rig.tracks[1]]
        );
        let queue = rig.queue();
        assert_eq!(queue[0].2.as_deref(), Some("file_changed"));
        assert_eq!(queue[1].2, None);
        assert_eq!(queue[2].2, None);
        assert_eq!(rig.player.status(), Status::Playing);
        assert_eq!(rig.entry(), entries[1].0);

        // Finish the healthy second track (300 s); it also joins gaplessly into
        // the third track because `try_prepare_next` ran after keeping it playing.
        rig.pass(300_000);
        let staged = rig.staged();
        assert_eq!(staged.len(), 3, "{staged:?}");
        assert_eq!(staged[0].started.appearance, rig.tracks[0]);
        assert_eq!(staged[0].heard.played_ms, 240_000);
        assert_eq!(
            staged[0].ended.as_ref().unwrap().end_reason,
            EndReason::Finished
        );
        assert_eq!(staged[1].started.appearance, rig.tracks[1]);
        assert_eq!(staged[1].started.continues, None);
        assert_eq!(staged[1].heard.played_ms, 300_000);
        assert_eq!(
            staged[1].ended.as_ref().unwrap().end_reason,
            EndReason::Finished
        );
        assert_eq!(staged[2].started.appearance, rig.tracks[2]);
        assert_eq!(staged[2].started.continues, None);
        assert_eq!(staged[2].ended, None);
        assert_eq!(rig.entry(), entries[2].0);
    }

    #[test]
    fn failed_seek_joining_during_unload_keeps_error_on_first_entry() {
        let mut rig = Rig::new();
        rig.fake.gapless();
        rig.play_tracks(&[0, 1, 2]);
        let entries = rig.queue();
        // 12 ms left with 10 ms per call: seek leaves 2 ms on entry 0, then
        // unload crosses the gapless boundary into entry 1 for 8 ms.
        let done = seek_rewritten(&mut rig, entries[0].0, 239_988, 10);

        assert_eq!(failed_entries(&done.events), vec![entries[0].0]);
        let queue = rig.queue();
        assert_eq!(queue[0].2.as_deref(), Some("file_changed"));
        assert_eq!(queue[1].2, None);
        assert_eq!(queue[2].2, None);
        assert_eq!(rig.player.status(), Status::Playing);
        assert_eq!(rig.entry(), entries[1].0);

        let [first, second] = rig.staged().try_into().unwrap();
        assert_eq!(first.started.appearance, rig.tracks[0]);
        assert_eq!(first.heard.played_ms, 240_000);
        assert_eq!(first.ended.unwrap().end_reason, EndReason::Finished);
        assert_eq!(second.started.appearance, rig.tracks[1]);
        assert_eq!(second.started.continues, None);
        assert_eq!(second.heard.played_ms, 8);
        assert_eq!(second.ended.unwrap().end_reason, EndReason::Jump);
    }

    #[test]
    fn failed_seek_without_join_ends_first_listen_with_error_and_plays_second() {
        let mut rig = Rig::new();
        rig.fake.gapless();
        rig.play_tracks(&[0, 1, 2]);
        let entries = rig.queue();
        let done = seek_rewritten(&mut rig, entries[0].0, 10_000, 10);

        assert_eq!(failed_entries(&done.events), vec![entries[0].0]);
        let queue = rig.queue();
        assert_eq!(queue[0].2.as_deref(), Some("file_changed"));
        assert_eq!(queue[1].2, None);
        assert_eq!(queue[2].2, None);
        assert_eq!(rig.player.status(), Status::Playing);
        assert_eq!(rig.entry(), entries[1].0);

        rig.pass(300_000);
        let [first, second] = rig.staged().try_into().unwrap();
        assert_eq!(first.started.appearance, rig.tracks[0]);
        assert_eq!(first.ended.unwrap().end_reason, EndReason::Error);
        assert_eq!(second.started.appearance, rig.tracks[1]);
        assert_eq!(second.started.continues, None);
        assert_eq!(second.heard.played_ms, 300_000);
        assert_eq!(second.ended.unwrap().end_reason, EndReason::Finished);
    }

    #[test]
    fn failed_seek_crossing_repeat_one_join_does_not_keep_rewritten_entry_playing() {
        let mut rig = Rig::new();
        rig.fake.gapless();
        rig.set(None, Some(crate::Repeat::One));
        rig.play_tracks(&[0, 1, 2]);
        let entries = rig.queue();
        let done = seek_rewritten(&mut rig, entries[0].0, 239_995, 10);

        assert_eq!(failed_entries(&done.events), vec![entries[0].0]);
        let queue = rig.queue();
        assert_eq!(queue[0].2.as_deref(), Some("file_changed"));
        assert_eq!(queue[1].2, None);
        assert_eq!(rig.player.status(), Status::Playing);
        assert_eq!(rig.entry(), entries[1].0);

        let [first, repeated] = rig.staged().try_into().unwrap();
        assert_eq!(first.started.appearance, rig.tracks[0]);
        assert_eq!(first.ended.unwrap().end_reason, EndReason::Finished);
        assert_eq!(repeated.started.appearance, rig.tracks[0]);
        assert_eq!(repeated.ended.unwrap().end_reason, EndReason::Error);
    }

    #[test]
    fn failed_previous_restart_joining_during_unload_keeps_previous_end_reason() {
        let mut rig = Rig::new();
        rig.fake.gapless();
        rig.play_tracks(&[0, 1, 2]);
        let entries = rig.queue();
        rig.fake.advance(239_988);
        rig.between_ticks(239_988);
        rig.fake.rewrite_loaded();
        rig.busy(10);

        let request = rig.request("playback.skip");
        let done = rig
            .player
            .skip(
                request,
                entries[0].0,
                Direction::Previous,
                &rig.server,
                Some(&rig.library),
            )
            .unwrap();
        rig.busy(0);

        assert_eq!(failed_entries(&done.events), vec![entries[0].0]);
        let queue = rig.queue();
        assert_eq!(queue[0].2.as_deref(), Some("file_changed"));
        assert_eq!(queue[1].2, None);
        assert_eq!(rig.player.status(), Status::Playing);
        assert_eq!(rig.entry(), entries[1].0);

        let [first, second] = rig.staged().try_into().unwrap();
        assert_eq!(first.started.appearance, rig.tracks[0]);
        assert_eq!(first.heard.played_ms, 240_000);
        assert_eq!(first.ended.unwrap().end_reason, EndReason::Finished);
        assert_eq!(second.started.appearance, rig.tracks[1]);
        assert_eq!(second.heard.played_ms, 8);
        assert_eq!(second.ended.unwrap().end_reason, EndReason::Previous);
    }

    #[test]
    fn failed_seek_crossing_into_failing_joined_track_preserves_decode_failure() {
        for cut_ms in [3, 0] {
            let mut rig = Rig::new();
            rig.fake.gapless();
            rig.fake.cut(file(1), cut_ms);
            rig.fake.broken(file(2), "missing");
            rig.play_tracks(&[0, 1, 2, 3]);
            let entries = rig.queue();
            let track_one_copy = rig
                .library
                .copies(rig.tracks[1], rig.identity.server_id)
                .unwrap()
                .remove(0);
            rig.fake.advance(239_995);
            rig.between_ticks(239_995);
            rig.fake.rewrite_loaded();
            rig.busy(10);
            let request = rig.request("playback.seek");
            let (done, blamed) = {
                let catalog = Away::new(&rig.library, &rig.away);
                let done = rig
                    .player
                    .seek(request, entries[0].0, 5_000, &rig.server, Some(&catalog))
                    .unwrap();
                let blamed = catalog.blamed.lock().unwrap().clone();
                (done, blamed)
            };
            rig.busy(0);

            // Track 0's failed seek + track 1's decode failure + track 2's
            // missing open hit FAILURES_BEFORE_STOP (3), stopping before track 3.
            assert_eq!(
                failed_entries(&done.events),
                vec![entries[0].0, entries[1].0, entries[2].0],
                "cut_ms={cut_ms}: {:?}",
                done.events
            );
            let queue = rig.queue();
            assert_eq!(queue[0].2.as_deref(), Some("file_changed"));
            assert_eq!(
                queue[1].2.as_deref(),
                (cut_ms == 0).then_some("unreadable"),
                "cut_ms={cut_ms}"
            );
            assert_eq!(queue[2].2.as_deref(), Some("missing"));
            assert_eq!(queue[3].2, None);
            assert_eq!(rig.player.status(), Status::Stopped);
            assert_eq!(rig.entry(), entries[2].0);
            assert_eq!(
                blamed,
                [(
                    track_one_copy.source_item(),
                    track_one_copy.revision_number()
                )]
            );

            let staged = rig.staged();
            if cut_ms > 0 {
                assert_eq!(
                    began_appearances(&done.events),
                    vec![rig.tracks[0], rig.tracks[1]]
                );
                assert_eq!(staged.len(), 2, "{staged:?}");
                assert_eq!(
                    staged[0].ended.as_ref().unwrap().end_reason,
                    EndReason::Finished
                );
                assert_eq!(staged[1].started.appearance, rig.tracks[1]);
                assert_eq!(staged[1].heard.played_ms, cut_ms as i64);
                assert_eq!(
                    staged[1].ended.as_ref().unwrap().end_reason,
                    EndReason::Error
                );
            } else {
                assert_eq!(staged.len(), 1, "{staged:?}");
                assert_eq!(
                    staged[0].ended.as_ref().unwrap().end_reason,
                    EndReason::Finished
                );
            }
        }
    }

    #[test]
    fn failed_seek_crossing_into_duplicate_entry_revalidates_shared_file() {
        let mut rig = Rig::new();
        rig.fake.gapless();
        rig.play_tracks(&[0, 0, 2]);
        let entries = rig.queue();
        let done = seek_rewritten(&mut rig, entries[0].0, 239_995, 10);

        assert_eq!(
            failed_entries(&done.events),
            vec![entries[0].0, entries[1].0],
            "{:?}",
            done.events
        );
        let queue = rig.queue();
        assert_eq!(queue[0].2.as_deref(), Some("file_changed"));
        assert_eq!(queue[1].2.as_deref(), Some("file_changed"));
        assert_eq!(queue[2].2, None);
        assert_eq!(rig.player.status(), Status::Playing);
        assert_eq!(rig.entry(), entries[2].0);

        let [first, dup] = rig.staged().try_into().unwrap();
        assert_eq!(first.started.appearance, rig.tracks[0]);
        assert_eq!(first.ended.unwrap().end_reason, EndReason::Finished);
        assert_eq!(dup.started.appearance, rig.tracks[0]);
        assert_eq!(dup.ended.unwrap().end_reason, EndReason::Error);
    }

    #[test]
    fn failed_seek_crossing_into_zero_length_track_still_counts_first_failure() {
        let mut rig = Rig::new();
        rig.fake.gapless();
        rig.fake.track(file(1), 0);
        rig.fake.broken(file(2), "missing");
        rig.play_tracks(&[0, 1, 2, 2, 3]);
        let entries = rig.queue();
        let done = seek_rewritten(&mut rig, entries[0].0, 239_995, 10);

        // Track 0's failed seek + two missing track 2 entries hit
        // FAILURES_BEFORE_STOP (3) without track 1's 0-frame drain resetting
        // the run, so track 3 is never reached.
        assert_eq!(
            failed_entries(&done.events),
            vec![entries[0].0, entries[2].0, entries[3].0],
            "{:?}",
            done.events
        );
        let queue = rig.queue();
        assert_eq!(queue[0].2.as_deref(), Some("file_changed"));
        assert_eq!(queue[1].2, None);
        assert_eq!(queue[2].2.as_deref(), Some("missing"));
        assert_eq!(queue[3].2.as_deref(), Some("missing"));
        assert_eq!(rig.player.status(), Status::Stopped);
        assert_eq!(rig.entry(), entries[3].0);
    }

    #[test]
    fn failed_seek_clears_prior_failure_marker_on_joined_entry_that_played() {
        for cut_ms in [Some(3), None] {
            let mut rig = Rig::new();
            rig.fake.gapless();
            rig.fake.broken(file(1), "missing");
            rig.play_tracks(&[0, 1, 2]);
            let entries = rig.queue();
            // Trigger entry 1's initial failure to persist a `missing` marker.
            let jump_one = rig.request("playback.jump");
            rig.player
                .jump(jump_one, entries[1].0, &rig.server, Some(&rig.library))
                .unwrap();
            assert_eq!(rig.queue()[1].2.as_deref(), Some("missing"));

            // Restore track 1 (3 ms drain, or 10 ms track cutting audibly at
            // 3 ms) and jump back to entry 0 so gapless lookahead prepares it.
            rig.fake
                .track(file(1), if cut_ms.is_some() { 10 } else { 3 });
            if let Some(ms) = cut_ms {
                rig.fake.cut(file(1), ms);
            }
            let jump_zero = rig.request("playback.jump");
            rig.player
                .jump(jump_zero, entries[0].0, &rig.server, Some(&rig.library))
                .unwrap();

            let done = seek_rewritten(&mut rig, entries[0].0, 239_995, 10);
            let expected_failed = if cut_ms.is_some() {
                vec![entries[0].0, entries[1].0]
            } else {
                vec![entries[0].0]
            };
            assert_eq!(
                failed_entries(&done.events),
                expected_failed,
                "cut_ms={cut_ms:?}"
            );
            let live_queue = rig.queue();
            assert_eq!(live_queue[0].2.as_deref(), Some("file_changed"));
            assert_eq!(live_queue[1].2, None, "cut_ms={cut_ms:?}");
            assert_eq!(live_queue[2].2, None);

            // Verify persisted `queue_entry.failed_reason` in `server.db` too.
            let persisted = crate::store::queue(&rig.server, rig.player.player_id()).unwrap();
            assert_eq!(persisted[0].failed_reason.as_deref(), Some("file_changed"));
            assert_eq!(persisted[1].failed_reason, None, "cut_ms={cut_ms:?}");
            assert_eq!(persisted[2].failed_reason, None);
            let staged = rig.staged();
            assert_eq!(
                staged[1].ended.as_ref().unwrap().end_reason,
                if cut_ms.is_some() {
                    EndReason::Error
                } else {
                    EndReason::Finished
                }
            );
        }
    }

    #[test]
    fn state_after_track_began_during_handoff_probe() {
        use ritornel_contract::{HandoffResult, LinkHandoffParams, PlaybackMoveParams};
        let mut rig = Rig::new();
        rig.fake.gapless();
        rig.play_tracks(&[0, 1]);
        rig.pass(1_000);
        // Cross the gapless boundary before the handoff probe calls `sync`.
        rig.fake.advance(239_050);
        rig.between_ticks(239_050);

        let movement = PlaybackMoveParams {
            command_id: id(0xe1).into(),
            from_player_id: id(0xa0).into(),
            to_player_id: id(0xa2).into(),
            entry_id: rig.entry().into(),
        };
        let probe = LinkHandoffParams::Load {
            movement,
            handoff_id: id(0xe2).into(),
            snapshot: None,
        };
        let mut events = Vec::new();
        assert_eq!(
            rig.player.handoff(probe, &rig.server, &mut events).unwrap(),
            HandoffResult::NotLoaded
        );

        let (began, state) = began_then_state(&events);
        assert!(began < state, "{events:?}");
        let progress = events
            .iter()
            .position(|event| matches!(event, PlayerEvent::Progress { .. }))
            .unwrap();
        assert!(began < progress, "{events:?}");
    }
}

mod listen_end_guards {
    use super::*;

    #[test]
    fn explicit_stop_while_output_lost_preserves_noted_reason() {
        let mut rig = Rig::new();
        rig.play_tracks(&[0]);
        rig.pass(5_000);
        // The renderer reports lost while still holding the span so `leave`
        // notes `Stopped`, unloads (`Ended(Replaced)`), and folds while
        // `progress.lost` is `Some`.
        rig.fake.lose_output();
        let req = rig.request("playback.stop");
        rig.player.stop(req, &rig.server).unwrap();

        let staged = rig.staged();
        assert_eq!(staged.len(), 1, "staged: {staged:?}");
        assert_eq!(
            staged[0].ended.as_ref().unwrap().end_reason,
            EndReason::Stopped
        );
        assert_eq!(
            crate::store::playback_session(&rig.server, rig.player.player_id())
                .unwrap()
                .resume_listen,
            None
        );
    }

    #[test]
    fn non_resumable_fold_end_does_not_set_resume_listen() {
        use crate::timekeeping::Timekeeper;
        use crate::{End, Event, Played};

        for (end, expected_reason) in [
            (End::Failed("decode error".to_owned()), EndReason::Error),
            (End::Replaced, EndReason::Stopped),
        ] {
            let mut rig = Rig::new();
            rig.play_tracks(&[0]);
            rig.pass(5_000);
            let now = u64::try_from(rig.keeper.mono_ms()).unwrap() * 1_000_000;
            rig.fake.remote(Event::Ended {
                span: 1,
                played: Played::frames(5 * 48_000, 48_000),
                at: now,
                end,
            });
            // `set_volume` runs `sync()` -> `take_in()` + `save()` without
            // calling `leave()`, directly pinning `take_in()`'s `resumable`
            // guard.
            let req = rig.request("playback.set_volume");
            rig.player
                .set_volume(req, Some(0.5), None, &rig.server)
                .unwrap();

            let staged = rig.staged();
            assert_eq!(staged.len(), 1, "staged: {staged:?}");
            assert_eq!(
                staged[0].ended.as_ref().unwrap().end_reason,
                expected_reason
            );
            assert_eq!(
                crate::store::playback_session(&rig.server, rig.player.player_id())
                    .unwrap()
                    .resume_listen,
                None
            );
        }
    }

    #[test]
    fn removed_track_output_loss_in_same_drain_does_not_become_current_continuation() {
        use crate::timekeeping::Timekeeper;
        use crate::{End, Event, Played};

        let mut rig = Rig::new();
        rig.fake.gapless();
        rig.play_tracks(&[0, 1]);
        let entries = rig.queue();
        let removed = entries[1].0;
        rig.fake.advance(239_995);
        rig.between_ticks(239_995);
        // Output crosses into the removed next track during `cancel_next`, so
        // `entries[1]` leaves the queue while `entries[0]` stays current.
        rig.busy(10);
        let req = rig.request("queue.remove");
        rig.player
            .remove(req, None, &[removed], &rig.server, Some(&rig.library))
            .unwrap();
        rig.busy(0);
        assert_eq!(rig.entry(), entries[0].0);

        // Output is lost and ends span 2 in the same drain as the join.
        let now = u64::try_from(rig.keeper.mono_ms()).unwrap() * 1_000_000;
        rig.fake.lose_output();
        rig.fake.remote(Event::Ended {
            span: 2,
            played: Played::frames(5 * 48, 48_000),
            at: now,
            end: End::Replaced,
        });
        rig.tick();

        let staged = rig.staged();
        assert_eq!(staged.len(), 2, "staged: {staged:?}");
        assert_eq!(
            staged[0].ended.as_ref().unwrap().end_reason,
            EndReason::Finished
        );
        assert_eq!(
            staged[1].ended.as_ref().unwrap().end_reason,
            EndReason::OutputLost
        );
        assert_eq!(
            crate::store::playback_session(&rig.server, rig.player.player_id())
                .unwrap()
                .resume_listen,
            None
        );

        let seek = rig.request("playback.seek");
        rig.player
            .seek(seek, entries[0].0, 1_000, &rig.server, Some(&rig.library))
            .unwrap();
        let req = rig.request("playback.resume");
        rig.player
            .resume(req, &rig.server, Some(&rig.library))
            .unwrap();
        rig.pass(1_000);
        let staged = rig.staged();
        assert_eq!(staged.len(), 3, "staged: {staged:?}");
        assert_eq!(staged[2].started.appearance, rig.tracks[0]);
        assert_eq!(staged[2].started.continues, None);
    }

    #[test]
    fn stale_close_joining_into_removed_track_does_not_transfer_hold() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use crate::{End, Event, Played};

        #[derive(Debug)]
        struct StaleJoinOnClose {
            inner: Box<dyn crate::Renderer>,
            refuse_cancel: Arc<AtomicBool>,
            stale: Arc<AtomicBool>,
            pending: Vec<Event>,
        }

        impl crate::Renderer for StaleJoinOnClose {
            fn rate(&self) -> u32 {
                self.inner.rate()
            }
            fn name(&self) -> String {
                self.inner.name()
            }
            fn channels(&self) -> u32 {
                self.inner.channels()
            }
            fn load(
                &mut self,
                path: &std::path::Path,
                facts: crate::FileFacts,
                meta: &crate::TrackMeta,
                start_ms: u64,
                span: u64,
            ) -> Result<crate::Format, crate::RenderError> {
                self.stale.store(false, Ordering::SeqCst);
                self.inner.load(path, facts, meta, start_ms, span)
            }
            fn play(&mut self) {
                self.inner.play();
            }
            fn pause(&mut self) {
                self.inner.pause();
            }
            fn seek(
                &mut self,
                of: u64,
                position_ms: u64,
                span: u64,
            ) -> Result<(), crate::RenderError> {
                self.inner.seek(of, position_ms, span)
            }
            fn unload(&mut self) {
                self.inner.unload();
            }
            fn drain(&mut self) -> Vec<Event> {
                let mut out = self.inner.drain();
                out.append(&mut self.pending);
                out
            }
            fn progress(&self) -> crate::Progress {
                self.inner.progress()
            }
            fn now(&self) -> u64 {
                self.inner.now()
            }
            fn close(&mut self) -> bool {
                self.inner.close()
            }
            fn close_for_reopen(&mut self) -> bool {
                let at = self.inner.now();
                assert!(self.inner.close());
                let _ = self.inner.drain();
                self.pending.extend([
                    Event::Ended {
                        span: 1,
                        played: Played::frames(10 * 48_000, 48_000),
                        at,
                        end: End::Joined { next: 2 },
                    },
                    Event::Began { span: 2, at },
                    Event::Ended {
                        span: 2,
                        played: Played::frames(11 * 48, 48_000),
                        at,
                        end: End::Replaced,
                    },
                ]);
                true
            }
            fn stale(&self) -> bool {
                self.stale.load(Ordering::SeqCst)
            }
            fn set_volume(&mut self, volume: f32) {
                self.inner.set_volume(volume);
            }
            fn queue_next(
                &mut self,
                path: &std::path::Path,
                facts: crate::FileFacts,
                meta: &crate::TrackMeta,
                span: u64,
            ) -> Result<Option<crate::Format>, crate::RenderError> {
                self.inner.queue_next(path, facts, meta, span)
            }
            fn cancel_next(&mut self) -> bool {
                if self.refuse_cancel.load(Ordering::SeqCst) {
                    return false;
                }
                self.inner.cancel_next()
            }
        }

        let mut rig = Rig::new();
        rig.fake.gapless();
        let refuse_cancel = Arc::new(AtomicBool::new(false));
        let stale = Arc::new(AtomicBool::new(false));
        let wrapped = StaleJoinOnClose {
            inner: rig.fake.renderer(),
            refuse_cancel: Arc::clone(&refuse_cancel),
            stale: Arc::clone(&stale),
            pending: Vec::new(),
        };
        rig.player = Player::restore(
            setup(
                &rig.identity,
                rig.run,
                &rig.clock,
                &rig.keeper,
                &rig.entropy,
            ),
            Box::new(wrapped),
            &rig.server,
            Some(&rig.library),
        )
        .unwrap()
        .0;

        rig.play_tracks(&[0, 1]);
        rig.pass(1_000);
        let removed = rig.queue()[1].0;
        refuse_cancel.store(true, Ordering::SeqCst);
        let req = rig.request("queue.remove");
        rig.player
            .remove(req, None, &[removed], &rig.server, Some(&rig.library))
            .unwrap();

        // Stale reopen closes the output while a join into the removed track
        // lands during close; hold must NOT transfer to the removed track's
        // listen, and the reopened output for track 0 must not continue it.
        stale.store(true, Ordering::SeqCst);
        rig.tick();
        rig.pass(1_000);

        let staged = rig.staged();
        assert_eq!(staged.len(), 3, "staged: {staged:?}");
        assert_eq!(staged[0].started.appearance, rig.tracks[0]);
        assert_eq!(
            staged[0].ended.as_ref().unwrap().end_reason,
            EndReason::Finished
        );
        assert_eq!(staged[1].started.appearance, rig.tracks[1]);
        assert!(
            staged[1].ended.is_some(),
            "removed track's listen must not stay held across stale reopen: {staged:?}"
        );
        assert_eq!(staged[2].started.appearance, rig.tracks[0]);
        assert_eq!(
            staged[2].started.continues, None,
            "reopened track 0 must not continue removed track 1's listen: {staged:?}"
        );
        assert_eq!(staged[2].ended, None);
    }
}
