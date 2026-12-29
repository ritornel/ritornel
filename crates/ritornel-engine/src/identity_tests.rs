//! Recording resolution and the review listing for a scanned library.
//!
//! `02 Paper Kites.flac` (`a.flac`) and `copy.mp3` (`a.mp3`) are tagged as
//! one invented song, with audio of their own, so the copy binds to the
//! flac's recording by its tags and its length. `a.retagged.mp3` is the
//! copy's audio under the tags of another song. `b.compilation.flac` is the
//! same song by its tags, with audio of its own, on a compilation: another
//! album. Its length is the flac's to the millisecond, so policy 2 binds it
//! to the flac by the exception for an all but equal length, and 64 ms
//! shorter than the AAC's (`a.m4a`), which policy 1 binds it to and policy
//! 2 does not.

use ritornel_contract::ReviewCause;
use ritornel_domain::key::SourceItemKey;
use ritornel_domain::library::{ItemOut, Method, Ref, Resolution};
use ritornel_domain::{Policy, resolve};
use ritornel_store::{InvalidationSet, WriteScope};

use crate::proposal_tests::aiff;
use crate::scan_tests::Rig;
use crate::{Error, JobState, ScanSettings, WriteRequest};

const FLAC: &str = "Moss Arcade/Tin Weather/02 Paper Kites.flac";
const COPY: &str = "Moss Arcade/Tin Weather/copy.mp3";
const AAC: &str = "Moss Arcade/Tin Weather/copy.m4a";

fn item_key(rig: &Rig, path: &str) -> SourceItemKey {
    rig.library
        .read(|conn| {
            Ok(SourceItemKey::from_raw(conn.query_row(
                "SELECT id FROM source_item WHERE provider_key = ?1",
                [path],
                ritornel_store::sql_row::scalar,
            )?))
        })
        .unwrap()
}

fn only_change(resolution: &Resolution) -> &ItemOut {
    let mut changed = resolution.items.iter().filter(|out| out.changed);
    let change = changed.next().expect("one item should change");
    assert_eq!(changed.next(), None);
    change
}

fn scanned() -> Rig {
    let mut rig = Rig::new();
    rig.put(FLAC, "a.flac");
    rig.put(COPY, "a.mp3");
    rig.put("Elsewhere/broken.m4a", "no-packets.m4a");
    rig.scan();
    assert_eq!(
        rig.rows(
            "SELECT si.provider_key, a.method FROM source_item si
             JOIN placement a ON a.source_item_id = si.id ORDER BY si.provider_key"
        ),
        [format!("{FLAC}|new"), format!("{COPY}|tags_duration")]
    );
    rig
}

#[test]
fn resolving_scanned_files_preserves_the_catalog() {
    let rig = scanned();
    let (before, revision) = (rig.dump(), rig.revision());
    assert!(!rig.library.needs_resolving().unwrap());
    assert!(rig.library.plan().unwrap().is_none());
    let (library, _) = rig.library.load().unwrap();
    let resolution = resolve(&library, &Policy::current());
    assert_eq!(resolution.items.len(), 3);
    assert!(resolution.items.iter().all(|out| !out.changed));
    assert_eq!(resolution.recordings.len(), 1);
    assert_eq!(resolution.releases.len(), 1);
    let unreadable = item_key(&rig, "Elsewhere/broken.m4a");
    let held = resolution
        .items
        .iter()
        .find(|out| out.item == unreadable)
        .unwrap();
    assert!(held.recording.is_none());
    assert!(held.decision.is_none());
    assert_eq!(rig.library.review().unwrap().reviews, []);
    // Every row of every table is as it was, and no revision was taken.
    assert_eq!(rig.dump(), before);
    assert_eq!(rig.revision(), revision);
}

#[test]
fn retag_splits_only_the_copy() {
    let mut rig = scanned();
    let (library, _) = rig.library.load().unwrap();
    let copy = item_key(&rig, COPY);
    let original = library
        .items
        .iter()
        .find(|item| item.id == copy)
        .unwrap()
        .current
        .unwrap();
    assert_eq!(original.method, Method::TagsDuration);
    // The copy is retagged as another song, and a scan records its new
    // tags and is cut off before it resolves the library.
    rig.put(COPY, "a.retagged.mp3");
    let source = rig.main.clone();
    let cut = rig.try_scan(
        &source,
        ScanSettings {
            fail_after_step: Some(1),
            ..ScanSettings::default()
        },
    );
    assert!(matches!(cut, Err(Error::FailPoint)), "{cut:?}");

    let (library, _) = rig.library.load().unwrap();
    let retagged = library.items.iter().find(|item| item.id == copy).unwrap();
    assert_eq!(
        retagged.facts.title.as_deref(),
        Some("Another Name Entirely")
    );
    assert_eq!(retagged.current, Some(original));
    let resolution = resolve(&library, &Policy::current());
    assert!(rig.library.plan().unwrap().is_some());
    let change = only_change(&resolution);
    assert_eq!(change.item, copy);
    assert!(matches!(change.recording, Some(Ref::New(_))));
    let decision = change.decision.as_ref().unwrap();
    assert_eq!(decision.method, Method::New);
    assert!(!decision.needs_review);
    assert!(
        resolution
            .recordings
            .iter()
            .any(|out| out.r == Ref::Row(original.recording))
    );

    // The resumed scan applies the split.
    let summary = rig.resume(ScanSettings::default()).unwrap();
    assert_eq!((summary.assignments, summary.recordings), (1, 1));
    assert!(rig.library.plan().unwrap().is_none());
}

#[test]
fn strict_duration_match_splits_the_aac_copy_for_review() {
    let mut rig = scanned();
    // The AAC copy reads 64 ms longer than the flac, which policy 1's free
    // band of two seconds lets bind.
    rig.put(AAC, "a.m4a");
    rig.scan();
    let before = rig.dump();
    assert!(rig.library.plan().unwrap().is_none());
    // With no free band, and nothing above a distance of 0 binding, it
    // would be a recording of its own and marked for review.
    let strict = Policy {
        bind_max: 0.0,
        duration_grace_ms: 0,
        ..Policy::current()
    };
    let (library, _) = rig.library.load().unwrap();
    let resolution = resolve(&library, &strict);
    let change = only_change(&resolution);
    assert_eq!(change.item, item_key(&rig, AAC));
    assert!(matches!(change.recording, Some(Ref::New(_))));
    let decision = change.decision.as_ref().unwrap();
    assert_eq!(decision.method, Method::New);
    assert!(decision.needs_review);
    let nearest = &decision.evidence.candidates[0];
    assert_eq!(nearest.item, item_key(&rig, FLAC));
    let penalties = nearest.penalties.as_ref().unwrap();
    assert!(penalties.duration > 0.0);
    assert_eq!(
        (penalties.title, penalties.artist, penalties.album),
        (0.0, 0.0, 0.0)
    );

    // Switches that find nothing to do here change nothing.
    let switched = Policy {
        fold_accents: true,
        discs_from_folders: true,
        disc_from_album_title: true,
        ..Policy::current()
    };
    assert!(rig.library.plan_by(&switched).unwrap().is_none());
    assert_eq!(rig.dump(), before);
}

#[test]
fn an_artist_row_is_known_by_the_id_its_files_claim() {
    let mut rig = Rig::new();
    // Tagged by Picard: one artist ID, credited as the track artist.
    rig.put(FLAC, "a.flac");
    rig.put("Loose/tone.ogg", "a.retagged.ogg");
    rig.scan();
    let (library, _) = rig.library.load().unwrap();
    let mbid_keys: Vec<_> = library
        .artist_keys
        .iter()
        .filter(|entry| entry.kind == ritornel_domain::library::ArtistKeyKind::Mbid)
        .collect();
    let name_keys: Vec<_> = library
        .artist_keys
        .iter()
        .filter(|entry| entry.kind == ritornel_domain::library::ArtistKeyKind::Name)
        .collect();
    assert_eq!(mbid_keys.len(), 1);
    assert_eq!(mbid_keys[0].value, "12121212-3434-4565-8787-909090909090");
    // The artist with no ID has a durable name key and no MBID key.
    assert_eq!(name_keys.len(), 1);
    // And a library resolved again keeps every row where it is.
    assert!(rig.library.plan().unwrap().is_none());
}

/// Commits the owner's confirmation of a file's binding, as the call a
/// later slice adds will: a user decision and an assignment to the same
/// recording and appearance, superseding the one in force.
fn confirm(rig: &Rig, path: &str) {
    let request = WriteRequest {
        method: "test.confirm",
        command: None,
        client: None,
    };
    let path = path.to_owned();
    let scoped = request.scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    rig.library
        .write(scoped, move |write| {
            let connection = write.connection();
            connection.execute(
                "UPDATE placement SET method = 'user', by_user = 1
                 WHERE source_item_id = (SELECT id FROM source_item WHERE provider_key = ?1)",
                [&path],
            )?;
            connection.execute(
                "UPDATE source_item SET rev = ?1 WHERE provider_key = ?2",
                (write.rev(), &path),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
}

#[test]
fn a_plan_made_before_the_owner_confirms_a_binding_never_supersedes_it() {
    let mut rig = scanned();
    // The copy is retagged, and recorded without being resolved: a
    // resolution would give it a recording of its own.
    rig.put(COPY, "a.retagged.mp3");
    let source = rig.main.clone();
    let cut = rig.try_scan(
        &source,
        ScanSettings {
            fail_after_step: Some(1),
            ..ScanSettings::default()
        },
    );
    assert!(matches!(cut, Err(Error::FailPoint)), "{cut:?}");
    let plan = rig.library.plan().unwrap().unwrap();

    // Between the plan and its write, the owner confirms the binding the
    // copy has.
    confirm(&rig, COPY);
    let request = || WriteRequest {
        method: "resolve",
        command: None,
        client: None,
    };
    let applied = rig.library.apply_plan(request(), plan);
    let owners = format!(
        "SELECT a.by_user FROM placement a
         JOIN source_item si ON si.id = a.source_item_id
         WHERE si.provider_key = '{COPY}'"
    );
    assert_eq!(rig.one(&owners), "1", "{applied:?}");
    assert!(matches!(applied, Err(Error::PlanStale)), "{applied:?}");

    // Resolving again plans from what is there now, and leaves the
    // owner's assignment in force.
    rig.library.resolve(request()).unwrap();
    assert_eq!(rig.one(&owners), "1");
    assert!(rig.library.plan().unwrap().is_none());
}

#[test]
fn a_retag_recorded_by_a_scan_that_was_cancelled_is_resolved_by_the_next_scan() {
    let mut rig = scanned();
    rig.put(COPY, "a.retagged.mp3");
    let source = rig.main.clone();
    let cut = rig.try_scan(
        &source,
        ScanSettings {
            fail_after_step: Some(1),
            ..ScanSettings::default()
        },
    );
    assert!(matches!(cut, Err(Error::FailPoint)), "{cut:?}");
    // The job is cancelled after the retag was recorded and before the
    // library was resolved, and is never taken up again.
    let job = rig.server.jobs(1).unwrap().remove(0);
    rig.server
        .finish_job(job.id, JobState::Canceled, None)
        .unwrap();
    let (library, _) = rig.library.load().unwrap();
    let resolution = resolve(&library, &Policy::current());
    assert_eq!(only_change(&resolution).item, item_key(&rig, COPY));

    // The next scan finds every file unchanged, and resolves all the same.
    let summary = rig.scan();
    assert_eq!((summary.unchanged, summary.assignments), (3, 1));
    assert!(rig.library.plan().unwrap().is_none());
    assert_eq!(
        rig.one(&format!(
            "SELECT ta.display_title FROM source_item si
             JOIN placement a ON a.source_item_id = si.id
             JOIN track ta ON ta.id = a.track_id WHERE si.provider_key = '{COPY}'"
        )),
        "Another Name Entirely"
    );
    // And the scan after it writes nothing.
    let revision = rig.revision();
    rig.scan();
    assert_eq!(rig.revision(), revision);
}

const COMPILATION: &str = "Various/Night Drives/07 Paper Kites.flac";
const ON_ALBUM: &str = "Moss Arcade/Tin Weather/02 Paper Kites.m4a";

/// The public ID of the recording a file is bound to, as hex.
fn recording_of(rig: &Rig, path: &str) -> String {
    rig.one(&format!(
        "SELECT hex(r.public_uuid)
         FROM source_item si JOIN recording r ON r.id = si.current_recording_id
         WHERE si.provider_key = '{path}'"
    ))
}

fn hex(id: ritornel_contract::Id) -> String {
    id.as_bytes().iter().map(|b| format!("{b:02X}")).collect()
}

/// Changes stored rows as no call does, to reach a state in one step.
fn change(rig: &Rig, sql: &'static str) {
    let request = WriteRequest {
        method: "test.change",
        command: None,
        client: None,
    };
    let scoped = request.scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    rig.library
        .write(scoped, move |write| {
            write.connection().execute_batch(sql)?;
            Ok(String::new())
        })
        .unwrap();
}

/// Two albums, the second of which has a file marked for review, and a loose file.
fn marked() -> Rig {
    let mut rig = Rig::new();
    rig.put(ON_ALBUM, "a.m4a");
    rig.put(COMPILATION, "b.compilation.flac");
    rig.put("Elsewhere/another.ogg", "a.retagged.ogg");
    rig.scan();
    rig
}

const MISSING: &str = "UPDATE source_item SET missing_since_ms = 1
    WHERE id IN (SELECT source_item_id FROM placement WHERE needs_review = 1)";
const RETIRED: &str = "UPDATE source_item SET retired_at_ms = 1
    WHERE id IN (SELECT source_item_id FROM placement WHERE needs_review = 1)";

#[test]
fn empty_review_reads_no_tags() {
    let rig = scanned();
    change(&rig, "UPDATE source_item_facts SET claims_json = '{}'");
    assert!(rig.library.load().is_err(), "these tags cannot be read");
    let review = rig.library.review().unwrap();
    assert_eq!((review.causes, review.reviews), (vec![], vec![]));
    assert_eq!(i64::try_from(review.library_revision), Ok(rig.revision()));
}

#[test]
fn review_lists_marked_files_until_they_are_retired() {
    let rig = marked();
    let listed = || {
        let reviews = rig.library.review().unwrap().reviews;
        let paths = reviews.into_iter().map(|review| review.file.path);
        paths.collect::<Vec<_>>()
    };
    assert_eq!(listed(), [COMPILATION]);
    // One that is offline is in force still.
    change(&rig, MISSING);
    assert_eq!(listed(), [COMPILATION]);
    change(&rig, RETIRED);
    assert!(listed().is_empty());
}

#[test]
fn stats_count_what_files_in_force_became() {
    let rig = marked();
    let held = || {
        let stats = rig.library.stats().unwrap();
        let decisions: u64 = stats.decisions.iter().map(|count| count.count).sum();
        [
            stats.release_groups,
            stats.releases,
            stats.recordings,
            stats.tracks,
            stats.loose_tracks,
            stats.artists,
            stats.needs_review,
            decisions,
        ]
    };
    assert_eq!(held(), [2, 2, 3, 3, 1, 3, 1, 3]);
    change(&rig, MISSING);
    assert_eq!(held(), [2, 2, 3, 3, 1, 3, 1, 3]);
    // The compilation, its song and its track become the album's.
    change(
        &rig,
        "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
         SELECT max(release_id), 'release', min(release_id), 1 FROM track
         UNION ALL SELECT max(id), 'track', min(id), 1 FROM track WHERE release_id IS NOT NULL
         UNION ALL SELECT max(recording_id), 'recording', min(recording_id), 1
           FROM track WHERE release_id IS NOT NULL",
    );
    assert_eq!(held(), [1, 1, 2, 2, 1, 2, 1, 3]);
    change(&rig, RETIRED);
    assert_eq!(held(), [1, 1, 2, 2, 1, 2, 0, 2]);
}

#[test]
fn an_earlier_policy_is_updated_at_the_next_scan() {
    let mut rig = Rig::new();
    rig.put(ON_ALBUM, "a.m4a");
    rig.put(COMPILATION, "b.compilation.flac");
    // The files are recorded by a scan cut off before it resolves, and the
    // library is resolved by policy 1, as the version before this one did.
    let source = rig.main.clone();
    let cut = rig.try_scan(
        &source,
        ScanSettings {
            fail_after_step: Some(1),
            ..ScanSettings::default()
        },
    );
    assert!(matches!(cut, Err(Error::FailPoint)), "{cut:?}");
    let job = rig.server.jobs(1).unwrap().remove(0);
    rig.server
        .finish_job(job.id, JobState::Canceled, None)
        .unwrap();
    let request = || WriteRequest {
        method: "resolve",
        command: None,
        client: None,
    };
    let plan = rig.library.plan_by(&Policy::v1()).unwrap().unwrap();
    rig.library.apply_plan(request(), plan).unwrap();
    let decisions = "SELECT si.provider_key, a.method, a.needs_review
         FROM source_item si
         JOIN placement a ON a.source_item_id = si.id ORDER BY si.provider_key";
    assert_eq!(
        rig.rows(decisions),
        [
            format!("{ON_ALBUM}|new|0"),
            format!("{COMPILATION}|tags_duration|0")
        ]
    );
    assert_eq!(
        recording_of(&rig, COMPILATION),
        recording_of(&rig, ON_ALBUM)
    );
    assert!(rig.library.plan_by(&Policy::v1()).unwrap().is_none());

    // The current policy splits just the compilation file and flags it for review.
    let before = rig.dump();
    assert!(rig.library.plan().unwrap().is_some());
    let (library, _) = rig.library.load().unwrap();
    let resolution = resolve(&library, &Policy::current());
    let change = only_change(&resolution);
    let compilation = item_key(&rig, COMPILATION);
    let album_track = item_key(&rig, ON_ALBUM);
    assert_eq!(change.item, compilation);
    assert!(matches!(change.recording, Some(Ref::New(_))));
    let decision = change.decision.as_ref().unwrap();
    assert_eq!(decision.method, Method::New);
    assert!(decision.needs_review);
    let nearest = &decision.evidence.candidates[0];
    assert_eq!(nearest.item, album_track);
    assert_eq!(nearest.penalties.as_ref().unwrap().album, 1.0);
    let album_recording = library
        .items
        .iter()
        .find(|item| item.id == album_track)
        .unwrap()
        .current
        .unwrap()
        .recording;
    assert_eq!(
        decision.evidence.withheld.unwrap().recording,
        Some(Ref::Row(album_recording))
    );

    let across = Policy {
        tags_bind_across_albums: true,
        ..Policy::current()
    };
    assert!(
        resolve(&library, &across)
            .items
            .iter()
            .all(|out| !out.changed)
    );
    assert_eq!(rig.dump(), before);

    // The next scan finds every file unchanged, and resolves the library by
    // the current policy because the resolver's version changed.
    let summary = rig.scan();
    assert_eq!(
        (summary.unchanged, summary.assignments, summary.recordings),
        (2, 1, 1)
    );
    // The album file keeps its placement, and the compilation now awaits review.
    assert_eq!(
        rig.rows(decisions),
        [format!("{ON_ALBUM}|new|0"), format!("{COMPILATION}|new|1")]
    );
    assert_ne!(
        recording_of(&rig, COMPILATION),
        recording_of(&rig, ON_ALBUM)
    );
    assert_eq!(
        rig.one("SELECT value_json FROM library_setting WHERE key = 'identity.versions'"),
        format!(
            r#"{{"extractor":{},"resolver":3,"catalog":{}}}"#,
            ritornel_domain::EXTRACTOR_VERSION,
            ritornel_domain::CATALOG_VERSION
        )
    );
    assert_eq!(
        rig.one("SELECT normalizer_version FROM library_meta WHERE id = 1"),
        ritornel_domain::NORMALIZER_VERSION.to_string()
    );
    // The review listing groups it by that cause.
    let review = rig.library.review().unwrap();
    assert_eq!(review.causes.len(), 1);
    assert_eq!(
        (review.causes[0].name.as_str(), review.causes[0].count),
        ("other_album", 1)
    );
    let listed = &review.reviews[0];
    assert_eq!(listed.cause, ReviewCause::OtherAlbum);
    assert_eq!(listed.file.path, COMPILATION);
    let nearest = listed.nearest.as_ref().unwrap();
    assert_eq!(nearest.file.path, ON_ALBUM);
    assert_eq!(
        hex(nearest.recording_id.unwrap().into()),
        recording_of(&rig, ON_ALBUM)
    );

    // Another scan is settled. Policy 1 would rebind the compilation to the album recording.
    assert!(rig.library.plan().unwrap().is_none());
    let revision = rig.revision();
    rig.scan();
    assert_eq!(rig.revision(), revision);
    let (library, _) = rig.library.load().unwrap();
    let previous = resolve(&library, &Policy::v1());
    let rebind = only_change(&previous);
    assert_eq!(rebind.item, compilation);
    assert_eq!(rebind.recording, Some(Ref::Row(album_recording)));
}

#[test]
fn policy_2_binds_across_albums_at_an_equal_length_and_says_so() {
    let mut rig = Rig::new();
    rig.put(FLAC, "a.flac");
    rig.put(COMPILATION, "b.compilation.flac");
    rig.scan();
    assert_eq!(recording_of(&rig, COMPILATION), recording_of(&rig, FLAC));
    assert_eq!(
        rig.one(&format!(
            "SELECT across_albums FROM placement JOIN source_item si ON si.id = source_item_id
         WHERE si.provider_key = '{COMPILATION}'"
        )),
        "1"
    );
    assert_eq!(rig.library.review().unwrap().reviews, []);
    // With no exception it would be a recording of its own, for review.
    let strict = Policy {
        across_albums_within_ms: 0,
        ..Policy::current()
    };
    let (library, _) = rig.library.load().unwrap();
    let resolution = resolve(&library, &strict);
    let change = only_change(&resolution);
    assert_eq!(change.item, item_key(&rig, COMPILATION));
    assert!(matches!(change.recording, Some(Ref::New(_))));
    assert!(change.decision.as_ref().unwrap().needs_review);
}

#[test]
fn an_alias_the_owner_taught_under_another_normaliser_is_not_read_as_a_key() {
    let rig = scanned();
    let request = WriteRequest {
        method: "test.alias",
        command: None,
        client: None,
    };
    let scoped = request.scoped(WriteScope::CurationOnly, InvalidationSet::NONE);
    rig.library
        .write(scoped, move |write| {
            let connection = write.connection();
            // The first key was made by normaliser 1, which joined the
            // letters round a dash: it cannot be compared with a key of
            // today's.
            for (a, b, version) in [
                ("moss arcade", "mossarcade", 1),
                (
                    "moss arcade",
                    "the moss arcade",
                    ritornel_domain::NORMALIZER_VERSION,
                ),
            ] {
                connection.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (?1, 'alias', 'actor', 'person',
                             json_object('scope', 'artist', 'nameA', ?2, 'nameB', ?3,
                                         'normalizerVersion', ?4),
                             ?5, ?6)",
                    (
                        write.new_id()?.as_bytes(),
                        a,
                        b,
                        version,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
            }
            Ok(String::new())
        })
        .unwrap();
    let (library, _) = rig.library.load().unwrap();
    assert_eq!(
        library.aliases,
        [(
            ritornel_domain::library::Kind::Artist,
            "moss arcade".to_owned(),
            "the moss arcade".to_owned()
        )]
    );
}

#[test]
fn an_artist_no_file_credits_is_keyed_again_when_the_normaliser_changes() {
    let rig = scanned();
    // Two rows no file credits, as normaliser 1 keyed them; the owner
    // renamed the second.
    let request = WriteRequest {
        method: "test.normaliser",
        command: None,
        client: None,
    };
    let scoped = request.scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    rig.library
        .write(scoped, move |write| {
            let connection = write.connection();
            // The third is the scanned artist under another spelling, which
            // today's normaliser joins to it.
            // The fourth and fifth would share a key.
            for (row, name) in [
                (901, "Lanterns-42"),
                (902, "Tin/Harbour"),
                (903, "Moss/Arcade"),
                (904, "Salt-Road"),
                (905, "Salt Road"),
            ] {
                let key = ritornel_domain::normalize::normalize_by(1, name).unwrap();
                let pid = write.new_id()?;
                connection.execute(
                    "INSERT INTO entity (id, kind, public_uuid, rev)
                     VALUES (?1, 'artist', ?2, ?3)",
                    (row, pid.as_bytes(), write.rev()),
                )?;
                connection.execute(
                    "INSERT INTO artist
                       (id, public_uuid, display_name, display_sort_name, match_name, rev)
                     VALUES (?1, ?2, ?3, ?3, ?4, ?5)",
                    (row, pid.as_bytes(), name, &key, write.rev()),
                )?;
                connection.execute(
                    "INSERT INTO artist_key
                       (key_kind, key_value, artist_id, normalizer_version, rev)
                     VALUES ('name', ?1, ?2, 1, ?3)",
                    (&key, row, write.rev()),
                )?;
            }
            // A row whose name was an edit since withdrawn: its name and
            // its key disagree.
            let pid_906 = write.new_id()?;
            connection.execute(
                "INSERT INTO entity (id, kind, public_uuid, rev)
                 VALUES (906, 'artist', ?1, ?2)",
                (pid_906.as_bytes(), write.rev()),
            )?;
            connection.execute(
                "INSERT INTO artist
                   (id, public_uuid, display_name, display_sort_name, match_name, rev)
                 VALUES (906, ?1, 'Salt Harbour', 'Salt Harbour', 'saltharbor', ?2)",
                (pid_906.as_bytes(), write.rev()),
            )?;
            connection.execute(
                "INSERT INTO artist_key
                       (key_kind, key_value, artist_id, normalizer_version, rev)
                 VALUES ('name', 'saltharbor', 906, 1, ?1)",
                [write.rev()],
            )?;
            connection.execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (?1, 'metadata_edit', 'actor', 'person',
                         json_object('entityKind', 'artist', 'entityId', 902,
                                     'field', 'name', 'value', 'Tin/Harbour', 'ordinal', 0),
                         ?2, ?3)",
                (write.new_id()?.as_bytes(), write.now_ms(), write.rev()),
            )?;
            connection.execute(
                "UPDATE library_meta SET normalizer_version = 1 WHERE id = 1",
                [],
            )?;
            Ok(String::new())
        })
        .unwrap();
    let (library, _) = rig.library.load().unwrap();
    assert_eq!(library.artist_keys_by, Some(1));
    rig.library
        .resolve(WriteRequest {
            method: "test.resolve",
            command: None,
            client: None,
        })
        .unwrap();
    // The first has today's key, so its files find it when they return.
    // The others have none, and are never found: the renamed one, whose
    // files' names are not known; the one whose key today is the scanned
    // artist's; the two that would share a key; and the one whose name its
    // key does not come from.
    assert_eq!(
        rig.rows(
            "SELECT id || '|' || coalesce(match_name, '-') FROM artist WHERE id > 900 ORDER BY id"
        ),
        [
            "901|lanterns 42",
            "902|-",
            "903|-",
            "904|-",
            "905|-",
            "906|-"
        ]
    );
    // A second resolution changes nothing.
    assert!(
        rig.library
            .resolve(WriteRequest {
                method: "test.resolve",
                command: None,
                client: None,
            })
            .unwrap()
            .is_none()
    );
    let (library, _) = rig.library.load().unwrap();
    assert_eq!(library.artist_keys_by, None);
}

#[test]
fn an_artist_keyed_by_normaliser_2_is_keyed_again_with_its_symbol() {
    let rig = scanned();
    rig.library
        .write(
            WriteRequest {
                method: "test.normaliser",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let connection = write.connection();
                let key = ritornel_domain::normalize::normalize_by(2, "Harbour Lights +").unwrap();
                let pid = write.new_id()?;
                connection.execute(
                    "INSERT INTO entity (id, kind, public_uuid, rev)
                     VALUES (911, 'artist', ?1, ?2)",
                    (pid.as_bytes(), write.rev()),
                )?;
                connection.execute(
                    "INSERT INTO artist
                       (id, public_uuid, display_name, display_sort_name, match_name, rev)
                     VALUES (911, ?1, 'Harbour Lights +', 'Harbour Lights +', ?2, ?3)",
                    (pid.as_bytes(), &key, write.rev()),
                )?;
                connection.execute(
                    "INSERT INTO artist_key
                       (key_kind, key_value, artist_id, normalizer_version, rev)
                     VALUES ('name', ?1, 911, 2, ?2)",
                    (&key, write.rev()),
                )?;
                connection.execute(
                    "UPDATE library_meta SET normalizer_version = 2 WHERE id = 1",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    assert_eq!(
        rig.one("SELECT match_name FROM artist WHERE id = 911"),
        "harbour lights"
    );
    let (library, _) = rig.library.load().unwrap();
    assert_eq!(library.artist_keys_by, Some(2));
    rig.library
        .resolve(WriteRequest {
            method: "test.resolve",
            command: None,
            client: None,
        })
        .unwrap();
    assert_eq!(
        rig.one("SELECT match_name FROM artist WHERE id = 911"),
        "harbour lights +"
    );
    assert!(
        rig.library
            .resolve(WriteRequest {
                method: "test.resolve",
                command: None,
                client: None,
            })
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_merged_artist_survives_rescan_and_rebuild_display_and_undoing_gives_both_back() {
    let mut rig = Rig::new();
    rig.put(FLAC, "a.flac");
    rig.put("Other/track.ogg", "a.retagged.ogg");
    rig.scan();

    assert_eq!(rig.library.stats().unwrap().artists, 2);
    let ids: Vec<(i64, String)> = rig
        .library
        .read(|connection| {
            let mut stmt = connection.prepare("SELECT id, display_name FROM artist ORDER BY id")?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(ids.len(), 2);
    let (row_a, row_b) = (ids[0].0, ids[1].0);

    // Merge artist B into artist A.
    let merge_id: i64 = rig
        .library
        .write(
            WriteRequest {
                method: "test.mergeArtist",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let conn = write.connection();
                conn.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (?1, 'entity_merge', 'actor', 'person',
                             json_object(
                               'entityKind', 'artist', 'fromEntityId', ?2, 'toEntityId', ?3
                             ),
                             ?4, ?5)",
                    (
                        write.new_id()?.as_bytes(),
                        row_b,
                        row_a,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                let id = conn.last_insert_rowid();
                write.advance_catalog_revision();
                Ok(id.to_string())
            },
        )
        .unwrap()
        .result_json
        .parse()
        .unwrap();
    assert!(
        rig.library
            .resolve(WriteRequest {
                method: "test.projectMerge",
                command: None,
                client: None,
            })
            .unwrap()
            .is_some()
    );
    assert_eq!(rig.library.stats().unwrap().artists, 1);

    // Rescan / re-resolve changes nothing and keeps the merge intact.
    assert!(rig.library.plan().unwrap().is_none());
    assert!(
        rig.library
            .resolve(WriteRequest {
                method: "test.resolve",
                command: None,
                client: None,
            })
            .unwrap()
            .is_none()
    );
    assert_eq!(rig.library.stats().unwrap().artists, 1);
    assert_eq!(rig.one("SELECT count(*) FROM artist"), "2");

    // rebuild_display wipes display columns and re-projects; merge still holds
    // and no duplicate artist row is created.
    rig.library
        .rebuild_display(WriteRequest {
            method: "library.rebuildDisplay",
            command: None,
            client: None,
        })
        .unwrap();
    assert_eq!(rig.library.stats().unwrap().artists, 1);
    assert_eq!(rig.one("SELECT count(*) FROM artist"), "2");
    assert_eq!(
        rig.one(&format!(
            "SELECT display_name FROM artist WHERE id = {row_a}"
        )),
        ids[0].1
    );
    assert_eq!(
        rig.one(&format!(
            "SELECT display_name FROM artist WHERE id = {row_b}"
        )),
        ids[1].1
    );
    assert!(rig.library.plan().unwrap().is_none());

    // Undo the merge: both artists are back immediately with their original
    // rows, display names, and credits.
    rig.library
        .write(
            WriteRequest {
                method: "test.unmergeArtist",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let conn = write.connection();
                conn.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, withdraws_id,
                        decided_at_ms, rev)
                     VALUES (?1, 'withdraw', 'actor', 'person', '{}', ?2, ?3, ?4)",
                    (
                        write.new_id()?.as_bytes(),
                        merge_id,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    assert!(
        rig.library
            .resolve(WriteRequest {
                method: "test.projectUnmerge",
                command: None,
                client: None,
            })
            .unwrap()
            .is_some()
    );
    assert_eq!(rig.library.stats().unwrap().artists, 2);
    assert!(rig.library.plan().unwrap().is_none());
}

fn write_revision_claims(
    conn: &rusqlite::Connection,
    rev_id: i64,
    rev: i64,
    claims: &[ritornel_domain::extract::Claim],
) -> Result<(), Error> {
    let has_mbid = claims
        .iter()
        .any(|c| c.identifier && c.name.starts_with("mb_"));
    let has_original_date_year = claims
        .iter()
        .any(|c| !c.identifier && c.name == "original_date" && c.value.len() >= 4);
    conn.execute(
        "INSERT INTO source_item_facts
           (revision_id, extractor_version, claims_json, has_mbid, has_original_date_year, rev)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(revision_id) DO UPDATE SET
           extractor_version = excluded.extractor_version,
           claims_json = excluded.claims_json,
           has_mbid = excluded.has_mbid,
           has_original_date_year = excluded.has_original_date_year,
           rev = excluded.rev",
        (
            rev_id,
            ritornel_domain::EXTRACTOR_VERSION,
            serde_json::to_string(claims)?,
            i64::from(has_mbid),
            i64::from(has_original_date_year),
            rev,
        ),
    )?;
    Ok(())
}

#[test]
fn retagging_an_artists_name_and_mbid_keeps_the_old_artist_row_and_public_id() {
    let mut rig = Rig::new();
    rig.put(FLAC, "a.flac");
    rig.scan();
    let (old_id, old_pid): (i64, Vec<u8>) = rig
        .library
        .read(|connection| {
            Ok(
                connection.query_row("SELECT id, public_uuid FROM artist", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?,
            )
        })
        .unwrap();

    // Simulate retagging the file's artist name AND MusicBrainz ID.
    rig.library
        .write(
            WriteRequest {
                method: "test.retagArtist",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                let rev_ids: Vec<i64> = c
                    .prepare(
                        "SELECT current_revision_id FROM source_item
                         WHERE current_revision_id IS NOT NULL",
                    )?
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                for rev_id in rev_ids {
                    let mut claims = crate::resolver_task::claims_for_revision(c, rev_id)?;
                    for claim in &mut claims {
                        let is_artist_name = !claim.identifier
                            && matches!(claim.name.as_str(), "artist" | "album_artist");
                        if is_artist_name {
                            claim.value = "New Band".to_owned();
                        } else if claim.identifier
                            && matches!(claim.name.as_str(), "mb_artist" | "mb_album_artist")
                        {
                            claim.value = "99999999-8888-7777-6666-555555555555".to_owned();
                        }
                    }
                    write_revision_claims(c, rev_id, write.rev(), &claims)?;
                }
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .resolve(WriteRequest {
            method: "test.resolve",
            command: None,
            client: None,
        })
        .unwrap();

    // A brand-new artist row was created for the new MBID; the old row keeps
    // its public ID, display name, and durable MBID key.
    assert_eq!(rig.one("SELECT count(*) FROM artist"), "2");
    let (kept_pid, kept_mbid): (Vec<u8>, String) = rig
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT a.public_uuid, ak.key_value
                 FROM artist a
                 JOIN artist_key ak ON ak.artist_id = a.id AND ak.key_kind = 'mbid'
                 WHERE a.id = ?1",
                [old_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(kept_pid, old_pid);
    assert_eq!(kept_mbid, "12121212-3434-4565-8787-909090909090");
}

#[test]
fn a_tied_mbid_vote_on_one_credit_never_creates_a_new_artist_on_rescan() {
    let mut rig = Rig::new();
    // Two files bound to the same recording and appearance.
    rig.put(FLAC, "a.flac");
    rig.put(COPY, "a.mp3");
    rig.scan();

    // Give the two files competing artist MBIDs: the second has a
    // lexicographically smaller MBID than the first.
    rig.library
        .write(
            WriteRequest {
                method: "test.tiedMbid",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                let copy_item: i64 = c.query_row(
                    "SELECT id FROM source_item WHERE provider_key = ?1",
                    [COPY],
                    |row| row.get(0),
                )?;
                let rev_id: i64 = c.query_row(
                    "SELECT current_revision_id FROM source_item WHERE id = ?1",
                    [copy_item],
                    |row| row.get(0),
                )?;
                let mut claims = crate::resolver_task::claims_for_revision(c, rev_id)?;
                claims.retain(|cl| {
                    !(cl.identifier && matches!(cl.name.as_str(), "mb_artist" | "mb_album_artist"))
                });
                claims.push(ritornel_domain::extract::Claim {
                    identifier: true,
                    scope: ritornel_domain::extract::Scope::Artist,
                    name: "mb_artist".to_owned(),
                    value: "00000000-0000-0000-0000-000000000001".to_owned(),
                    ordinal: 0,
                    source: ritornel_domain::extract::Source::FileTags,
                });
                write_revision_claims(c, rev_id, write.rev(), &claims)?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();

    // First resolve settles the second MBID; subsequent resolves must do
    // nothing and never mint extra artist rows.
    rig.library
        .resolve(WriteRequest {
            method: "test.resolve1",
            command: None,
            client: None,
        })
        .unwrap();
    let artists_after_first = rig.one("SELECT count(*) FROM artist");
    assert!(
        rig.library
            .resolve(WriteRequest {
                method: "test.resolve2",
                command: None,
                client: None,
            })
            .unwrap()
            .is_none()
    );
    assert_eq!(rig.one("SELECT count(*) FROM artist"), artists_after_first);
}

#[test]
fn rebuild_display_preserves_retired_rows_and_migrates_stale_keys_safely() {
    let mut rig = Rig::new();
    rig.put(FLAC, "a.flac");
    rig.put("Other/track.ogg", "a.retagged.ogg");
    rig.scan();

    // Retire the second file so its release, appearance, and artist are only
    // referenced historically; also add an unreached v1 artist row and a
    // merge target with a stale v1 key colliding with a live artist.
    let retired_artist_id: i64 = rig
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT a.id FROM artist a
                 WHERE a.display_name <> 'Moss Arcade'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    let retired_name = rig.one(&format!(
        "SELECT display_name FROM artist WHERE id = {retired_artist_id}"
    ));
    rig.library
        .write(
            WriteRequest {
                method: "test.setupRebuild",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                c.execute(
                    "UPDATE source_item SET retired_at_ms = ?1, rev = ?2
                     WHERE provider_key = 'Other/track.ogg'",
                    (write.now_ms(), write.rev()),
                )?;
                // An unreached artist with a stale v1 key that should safely
                // rekey to "lanterns 42" rather than being wiped to NULL.
                let pid_950 = write.new_id()?;
                c.execute(
                    "INSERT INTO entity (id, kind, public_uuid, rev)
                     VALUES (950, 'artist', ?1, ?2)",
                    (pid_950.as_bytes(), write.rev()),
                )?;
                c.execute(
                    "INSERT INTO artist
                       (id, public_uuid, display_name, display_sort_name, match_name, rev)
                     VALUES (950, ?1, 'Lanterns-42', 'Lanterns-42', 'lanterns42', ?2)",
                    (pid_950.as_bytes(), write.rev()),
                )?;
                c.execute(
                    "INSERT INTO artist_key
                       (key_kind, key_value, artist_id, normalizer_version, rev)
                     VALUES ('name', 'lanterns42', 950, 1, ?1)",
                    [write.rev()],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    rig.library
        .rebuild_display(WriteRequest {
            method: "library.rebuildDisplay",
            command: None,
            client: None,
        })
        .unwrap();

    // The retired file's artist and appearance kept their last-known display.
    assert_eq!(
        rig.one(&format!(
            "SELECT display_name FROM artist WHERE id = {retired_artist_id}"
        )),
        retired_name
    );
    assert_ne!(
        rig.one(
            "SELECT coalesce(ta.display_title, '') FROM source_item si
             JOIN placement a ON a.source_item_id = si.id
             JOIN track ta ON ta.id = a.track_id
             WHERE si.provider_key = 'Other/track.ogg'"
        ),
        ""
    );
    // The unreached v1 artist row was safely migrated to v2 before the wipe.
    assert_eq!(
        rig.one("SELECT key_value FROM artist_key WHERE artist_id = 950"),
        "lanterns 42"
    );
    // Live artist display was rebuilt cleanly.
    assert_eq!(
        rig.one("SELECT display_name FROM artist WHERE display_name = 'Moss Arcade'"),
        "Moss Arcade"
    );
}

#[test]
fn metadata_edits_keep_the_named_entity_across_merge_competing_edits_withdraw_and_undo() {
    use ritornel_domain::library::Kind;

    let mut rig = Rig::new();
    rig.put(FLAC, "a.flac");
    rig.put("Other/track.ogg", "a.retagged.ogg");
    rig.scan();

    let recs: Vec<(i64, crate::Id)> = rig
        .library
        .read(|connection| {
            let mut stmt =
                connection.prepare("SELECT id, public_uuid FROM recording ORDER BY id")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get(0)?, crate::Id::from_bytes(row.get(1)?)))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(recs.len(), 2);
    let ((rec_a, pid_a), (rec_b, pid_b)) = (recs[0], recs[1]);

    // Edit recording A, then merge B into A, then edit B while B redirects to A.
    rig.library
        .set_metadata_edit(
            WriteRequest {
                method: "edit.set",
                command: None,
                client: None,
            },
            Kind::Recording,
            pid_a,
            "title",
            "Title On A",
        )
        .unwrap();
    let merge_rec_id: i64 = rig
        .library
        .write(
            WriteRequest {
                method: "test.mergeRec",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let conn = write.connection();
                conn.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (?1, 'entity_merge', 'actor', 'person',
                             json_object(
                               'entityKind', 'recording', 'fromEntityId', ?2, 'toEntityId', ?3
                             ),
                             ?4, ?5)",
                    (
                        write.new_id()?.as_bytes(),
                        rec_b,
                        rec_a,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                let id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'recording', ?2, ?3)",
                    (rec_b, rec_a, write.rev()),
                )?;
                Ok(id.to_string())
            },
        )
        .unwrap()
        .result_json
        .parse()
        .unwrap();
    rig.library
        .set_metadata_edit(
            WriteRequest {
                method: "edit.set",
                command: None,
                client: None,
            },
            Kind::Recording,
            pid_b,
            "title",
            "Title On B",
        )
        .unwrap();

    // The stored edit row named B (never rewritten to A), and while merged
    // the newest active edit (B's) wins on A's display_title.
    assert_eq!(
        rig.one(
            "SELECT CAST(json_extract(record, '$.entityId') AS INTEGER)
             FROM curation_decision
             WHERE kind = 'metadata_edit' AND json_extract(record, '$.value') = 'Title On B'"
        ),
        rec_b.to_string()
    );
    assert_eq!(
        rig.one(&format!(
            "SELECT display_title FROM recording WHERE id = {rec_a}"
        )),
        "Title On B"
    );

    // Undoing the merge leaves each edit on the recording it named.
    rig.library
        .write(
            WriteRequest {
                method: "test.unmergeRec",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let conn = write.connection();
                conn.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, withdraws_id,
                        decided_at_ms, rev)
                     VALUES (?1, 'withdraw', 'actor', 'person', '{}', ?2, ?3, ?4)",
                    (
                        write.new_id()?.as_bytes(),
                        merge_rec_id,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                conn.execute(
                    "DELETE FROM entity_successor WHERE entity_id = ?1 AND kind = 'recording'",
                    [rec_b],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .resolve(WriteRequest {
            method: "test.resolve",
            command: None,
            client: None,
        })
        .unwrap();
    assert_eq!(
        rig.one(&format!(
            "SELECT display_title FROM recording WHERE id = {rec_a}"
        )),
        "Title On A"
    );
    assert_eq!(
        rig.one(&format!(
            "SELECT display_title FROM recording WHERE id = {rec_b}"
        )),
        "Title On B"
    );

    // Re-merge B into A, then withdraw B's edit: A's earlier active edit stands.
    rig.library
        .write(
            WriteRequest {
                method: "test.remergeRec",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let conn = write.connection();
                conn.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (?1, 'entity_merge', 'actor', 'person',
                             json_object(
                               'entityKind', 'recording', 'fromEntityId', ?2, 'toEntityId', ?3
                             ),
                             ?4, ?5)",
                    (
                        write.new_id()?.as_bytes(),
                        rec_b,
                        rec_a,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                conn.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'recording', ?2, ?3)",
                    (rec_b, rec_a, write.rev()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .withdraw_metadata_edit(
            WriteRequest {
                method: "edit.withdraw",
                command: None,
                client: None,
            },
            Kind::Recording,
            pid_b,
            "title",
        )
        .unwrap();
    assert_eq!(
        rig.one(&format!(
            "SELECT display_title FROM recording WHERE id = {rec_a}"
        )),
        "Title On A"
    );

    // An edit of an unsupported field is refused, and withdrawing when no edit
    // is active returns Ok(None) without taking a rev.
    assert!(matches!(
        rig.library.set_metadata_edit(
            WriteRequest {
                method: "edit.set",
                command: None,
                client: None,
            },
            Kind::Recording,
            pid_a,
            "bogus_field",
            "x",
        ),
        Err(Error::Invalid(_))
    ));
    let rev_before = rig.revision();
    assert!(
        rig.library
            .withdraw_metadata_edit(
                WriteRequest {
                    method: "edit.withdraw",
                    command: None,
                    client: None,
                },
                Kind::Recording,
                pid_b,
                "title",
            )
            .unwrap()
            .is_none()
    );
    assert_eq!(rig.revision(), rev_before);

    // Redirected track appearance edit updates the canonical appearance's
    // display_title even when live assignments still point at the redirected row.
    let apps: Vec<(i64, crate::Id)> = rig
        .library
        .read(|connection| {
            let mut stmt = connection.prepare("SELECT id, public_uuid FROM track ORDER BY id")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get(0)?, crate::Id::from_bytes(row.get(1)?)))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(apps.len(), 2);
    let ((ta_a, ta_pid_a), (ta_b, ta_pid_b)) = (apps[0], apps[1]);
    rig.library
        .write(
            WriteRequest {
                method: "test.mergeApp",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let conn = write.connection();
                conn.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (?1, 'entity_merge', 'actor', 'person',
                             json_object(
                               'entityKind', 'track', 'fromEntityId', ?2, 'toEntityId', ?3
                             ),
                             ?4, ?5)",
                    (
                        write.new_id()?.as_bytes(),
                        ta_b,
                        ta_a,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                conn.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'track', ?2, ?3)",
                    (ta_b, ta_a, write.rev()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .set_metadata_edit(
            WriteRequest {
                method: "edit.set",
                command: None,
                client: None,
            },
            Kind::TrackAppearance,
            ta_pid_b,
            "title",
            "Merged Appearance Title",
        )
        .unwrap();
    assert_eq!(
        rig.one(&format!(
            "SELECT display_title FROM track WHERE id = {ta_a}"
        )),
        "Merged Appearance Title"
    );
    let _ = ta_pid_a;
}

#[test]
fn where_edit_rating_and_play_land_after_recording_split() {
    use ritornel_domain::library::Kind;

    let mut rig = Rig::new();
    // Two files sharing recording R1 (`a.flac` and `copy.mp3`).
    rig.put(FLAC, "a.flac");
    rig.put(COPY, "a.mp3");
    rig.scan();
    let (r1, r1_pid): (i64, crate::Id) = rig
        .library
        .read(|connection| {
            Ok(
                connection.query_row("SELECT id, public_uuid FROM recording", [], |row| {
                    Ok((row.get(0)?, crate::Id::from_bytes(row.get(1)?)))
                })?,
            )
        })
        .unwrap();

    // Put an edit and a native star rating on R1, plus a source-item love on
    // COPY, and record two scrobbles/plays of COPY (one left unpinned, one
    // explicitly pinned to R1 by an observation recording correction).
    rig.library
        .set_metadata_edit(
            WriteRequest {
                method: "edit.set",
                command: None,
                client: None,
            },
            Kind::Recording,
            r1_pid,
            "title",
            "Edited Original",
        )
        .unwrap();
    rig.library
        .history()
        .set_rating(
            WriteRequest {
                method: "library.setRating",
                command: None,
                client: None,
            },
            r1_pid,
            Some(80),
            |rev, _| rev.to_string(),
        )
        .unwrap();
    let listener = rig.library.history().default_listener().unwrap().unwrap();
    let (copy_item, copy_item_pid, copy_asset_pid, copy_app_pid): (
        i64,
        crate::Id,
        crate::Id,
        crate::Id,
    ) = rig
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT si.id, si.public_uuid, aa.public_uuid, ta.public_uuid
                     FROM source_item si
                     JOIN source_item_revision sr ON sr.id = si.current_revision_id
                     JOIN audio_asset aa ON aa.id = sr.audio_asset_id
                     JOIN placement a ON a.source_item_id = si.id
                     JOIN track ta ON ta.id = a.track_id
                     WHERE si.provider_key = ?1",
                [COPY],
                |row| {
                    Ok((
                        row.get(0)?,
                        crate::Id::from_bytes(row.get(1)?),
                        crate::Id::from_bytes(row.get(2)?),
                        crate::Id::from_bytes(row.get(3)?),
                    ))
                },
            )?)
        })
        .unwrap();
    // Source-item love on COPY (from an external endpoint).
    let account = rig
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    rig.library
        .write(
            WriteRequest {
                method: "test.love",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::RATINGS),
            move |write| {
                let c = write.connection();
                let l_id: i64 =
                    c.query_row("SELECT min(id) FROM listener", [], |row| row.get(0))?;
                let ep_id: i64 = c.query_row(
                    "SELECT endpoint_id FROM service_account WHERE public_uuid = ?1",
                    [account.as_bytes().as_slice()],
                    |row| row.get(0),
                )?;
                c.execute(
                    "INSERT INTO listener_rating
                       (listener_id, source_item_id, endpoint_id, kind, cleared, rated_at_ms, rev)
                     VALUES (?1, ?2, ?3, 'love', 0, ?4, ?5)",
                    (l_id, copy_item, ep_id, write.now_ms(), write.rev()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    // Two native listens of COPY; pin the first listen to R1 explicitly.
    let t0 = 1_794_776_400_000_i64;
    let boot = crate::Id::from_bytes([0xb0; 16]);
    let server_id: crate::Id = rig
        .library
        .read(|connection| {
            Ok(
                connection.query_row("SELECT public_uuid FROM server LIMIT 1", [], |row| {
                    Ok(crate::Id::from_bytes(row.get(0)?))
                })?,
            )
        })
        .unwrap();
    for (idx, key_byte) in [(0_i64, 0x71_u8), (1_i64, 0x72_u8)] {
        let start = t0 + idx * 600_000;
        let sent_delay = (2 - idx) * 600_000;
        let record = crate::ListenRecord {
            record_version: crate::LISTEN_RECORD_VERSION,
            observation_id: crate::Id::from_bytes([key_byte; 16]).into(),
            listener_id: listener.into(),
            actor_session_id: None,
            played_on_server_id: server_id.into(),
            track_id: copy_app_pid.into(),
            audio_asset_id: copy_asset_pid.into(),
            copy_kind: "master".to_owned(),
            player_id: None,
            hardware_kind: None,
            via: None,
            source_item_id: copy_item_pid.into(),
            source_revision_number: 1,
            started_at_ms: start,
            zone_name: Some("UTC".to_owned()),
            started_mono_ms: 1_000_000 + idx * 600_000,
            boot_id: boot.into(),
            start_reason: "user_pick".to_owned(),
            continues_observation_id: None,
            start_position_ms: 0,
            track_duration_ms: 180_000,
            played_ms: 180_000,
            heard_ranges: vec![[0, 180_000]],
            heard_ranges_approximate: false,
            max_position_ms: 180_000,
            seek_count: 0,
            pause_count: 0,
            end_position_ms: 180_000,
            end_reason: "finished".to_owned(),
            ended_at_ms: start + 180_000,
            handoff_mono_ms: None,
            ended_mono_ms: Some(1_180_000 + idx * 600_000),
            context_kind: "album".to_owned(),
            context_id: None,
            shuffle: false,
            output_name: None,
            platform: None,
        };
        ritornel_history::test_helpers::ingest_listen_by(
            &rig.library.history(),
            &record,
            crate::SendStamps {
                sent_at_ms: start + sent_delay,
                sent_mono_ms: 1_000_000 + idx * 600_000 + sent_delay,
                sent_boot: boot,
            },
            ritornel_domain::history::PlayRule::V1,
        )
        .unwrap();
    }
    let first_obs: (crate::Id, Vec<u8>) = rig
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT e.public_uuid, o.external_key FROM history_observation o
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 WHERE o.kind = 'capture'
                 ORDER BY o.id LIMIT 1",
                [],
                |row| Ok((crate::Id::from_bytes(row.get(0)?), row.get(1)?)),
            )?)
        })
        .unwrap();
    rig.library
        .history()
        .set_observation_recording(
            WriteRequest {
                method: "history.setRecording",
                command: None,
                client: None,
            },
            crate::CorrectionTargets::Observations(vec![first_obs]),
            Some(r1_pid),
            None,
            None,
        )
        .unwrap();

    // Split: retag COPY to a completely different song -> moves COPY to new R2.
    let told = crate::testing::told(&rig.library);
    rig.put(COPY, "a.retagged.mp3");
    rig.scan();
    // The love that follows COPY is a rating R2's rows show now.
    let told = told.since();
    assert!(
        told.iter()
            .any(|(_, changed)| changed.contains(&ritornel_contract::LibraryChange::Ratings)),
        "{told:?}"
    );

    let (r2, r2_pid): (i64, crate::Id) = rig
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT r.id, r.public_uuid FROM source_item si
                 JOIN recording r ON r.id = si.current_recording_id
                 WHERE si.provider_key = ?1",
                [COPY],
                |row| Ok((row.get(0)?, crate::Id::from_bytes(row.get(1)?))),
            )?)
        })
        .unwrap();
    assert_ne!(r2, r1);

    // 1. Edit: stays on R1; R2 starts unedited with its own tag title.
    assert_eq!(
        rig.one(&format!(
            "SELECT display_title FROM recording WHERE id = {r1}"
        )),
        "Edited Original"
    );
    assert_eq!(
        rig.one(&format!(
            "SELECT display_title FROM recording WHERE id = {r2}"
        )),
        "Another Name Entirely"
    );

    // 2. Rating: native star rating stays on R1; source-item love followed COPY to R2.
    let said = rig.library.said_of(vec![r1, r2]).unwrap();
    assert_eq!(said[&r1].rating, Some(80));
    assert!(!said[&r1].loved);
    assert_eq!(said[&r2].rating, None);
    assert!(said[&r2].loved);

    // 3. Plays: the unpinned listen followed COPY to R2; the pinned listen
    //    stayed on R1, and history rebuild agrees.
    let plays = rig
        .library
        .history()
        .recent_plays(listener, 10, None)
        .unwrap();
    assert_eq!(plays.len(), 2);
    // Newest first: second listen (unpinned -> R2), first listen (pinned -> R1).
    assert_eq!(plays[0].recording, Some(r2_pid));
    assert_eq!(plays[1].recording, Some(r1_pid));
    let dry: i64 = rig
        .library
        .history()
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            true,
            |rebuilt| rebuilt.changed.to_string(),
        )
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(dry, 0);
}

#[test]
fn where_edit_rating_and_play_land_after_release_split_and_regrouping() {
    use ritornel_domain::library::Kind;

    let mut rig = Rig::new();
    // Put two distinct tracks in the same folder/album so they start on ONE
    // release L1.
    rig.put(FLAC, "a.flac");
    rig.put(
        "Moss Arcade/Tin Weather/03 Second Track.ogg",
        "a.retagged.ogg",
    );
    rig.scan();
    rig.library
        .write(
            WriteRequest {
                method: "test.joinOneRelease",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                let second: i64 = c.query_row(
                    "SELECT id FROM source_item
                     WHERE provider_key = 'Moss Arcade/Tin Weather/03 Second Track.ogg'",
                    [],
                    |row| row.get(0),
                )?;
                let second_rev: i64 = c.query_row(
                    "SELECT current_revision_id FROM source_item WHERE id = ?1",
                    [second],
                    |row| row.get(0),
                )?;
                let first_rev: i64 = c.query_row(
                    "SELECT current_revision_id FROM source_item WHERE id != ?1 LIMIT 1",
                    [second],
                    |row| row.get(0),
                )?;
                let rel_mbid = crate::resolver_task::claims_for_revision(c, first_rev)?
                    .into_iter()
                    .find(|cl| cl.identifier && cl.name == "mb_release")
                    .map(|cl| cl.value)
                    .unwrap();
                let mut claims = crate::resolver_task::claims_for_revision(c, second_rev)?;
                claims.retain(|cl| !(!cl.identifier && cl.name == "album"));
                claims.push(ritornel_domain::extract::Claim {
                    identifier: false,
                    scope: ritornel_domain::extract::Scope::Release,
                    name: "album".to_owned(),
                    value: "Tin Weather".to_owned(),
                    ordinal: 0,
                    source: ritornel_domain::extract::Source::FileTags,
                });
                claims.push(ritornel_domain::extract::Claim {
                    identifier: true,
                    scope: ritornel_domain::extract::Scope::Release,
                    name: "mb_release".to_owned(),
                    value: rel_mbid,
                    ordinal: 0,
                    source: ritornel_domain::extract::Source::FileTags,
                });
                write_revision_claims(c, second_rev, write.rev(), &claims)?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .resolve(WriteRequest {
            method: "test.resolveInitial",
            command: None,
            client: None,
        })
        .unwrap();
    assert_eq!(
        rig.one(
            "SELECT count(DISTINCT ta.release_id) FROM placement a
             JOIN track ta ON ta.id = a.track_id"
        ),
        "1"
    );

    let (rel1, rel1_pid, grp1, grp1_pid, rec2, rec2_pid, item2_pid, asset2_pid, app2_pid): (
        i64,
        crate::Id,
        i64,
        crate::Id,
        i64,
        crate::Id,
        crate::Id,
        crate::Id,
        crate::Id,
    ) = rig
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT rel.id, rel.public_uuid, rg.id, rg.public_uuid, r.id, r.public_uuid,
                        si.public_uuid, aa.public_uuid, ta.public_uuid
                 FROM source_item si
                 JOIN source_item_revision sr ON sr.id = si.current_revision_id
                 JOIN audio_asset aa ON aa.id = sr.audio_asset_id
                 JOIN placement a ON a.source_item_id = si.id
                 JOIN recording r ON r.id = a.recording_id
                 JOIN track ta ON ta.id = a.track_id
                 JOIN release rel ON rel.id = ta.release_id
                 JOIN release_group rg ON rg.id = rel.release_group_id
                 WHERE si.provider_key = 'Moss Arcade/Tin Weather/03 Second Track.ogg'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        crate::Id::from_bytes(row.get(1)?),
                        row.get(2)?,
                        crate::Id::from_bytes(row.get(3)?),
                        row.get(4)?,
                        crate::Id::from_bytes(row.get(5)?),
                        crate::Id::from_bytes(row.get(6)?),
                        crate::Id::from_bytes(row.get(7)?),
                        crate::Id::from_bytes(row.get(8)?),
                    ))
                },
            )?)
        })
        .unwrap();

    // Put an edit on L1, an edit on G1, a rating on track 2's recording, and a
    // listen/play on track 2.
    rig.library
        .set_metadata_edit(
            WriteRequest {
                method: "edit.set",
                command: None,
                client: None,
            },
            Kind::Release,
            rel1_pid,
            "date",
            "2019",
        )
        .unwrap();
    rig.library
        .set_metadata_edit(
            WriteRequest {
                method: "edit.set",
                command: None,
                client: None,
            },
            Kind::ReleaseGroup,
            grp1_pid,
            "primary_type",
            "ep",
        )
        .unwrap();
    rig.library
        .history()
        .set_rating(
            WriteRequest {
                method: "library.setRating",
                command: None,
                client: None,
            },
            rec2_pid,
            Some(100),
            |rev, _| rev.to_string(),
        )
        .unwrap();
    let listener = rig.library.history().default_listener().unwrap().unwrap();
    let server_id: crate::Id = rig
        .library
        .read(|connection| {
            Ok(
                connection.query_row("SELECT public_uuid FROM server LIMIT 1", [], |row| {
                    Ok(crate::Id::from_bytes(row.get(0)?))
                })?,
            )
        })
        .unwrap();
    let boot = crate::Id::from_bytes([0xb1; 16]);
    let start = 1_794_776_400_000_i64;
    let listen = crate::ListenRecord {
        record_version: crate::LISTEN_RECORD_VERSION,
        observation_id: crate::Id::from_bytes([0x81; 16]).into(),
        listener_id: listener.into(),
        actor_session_id: None,
        played_on_server_id: server_id.into(),
        track_id: app2_pid.into(),
        audio_asset_id: asset2_pid.into(),
        copy_kind: "master".to_owned(),
        player_id: None,
        hardware_kind: None,
        via: None,
        source_item_id: item2_pid.into(),
        source_revision_number: 1,
        started_at_ms: start,
        zone_name: Some("UTC".to_owned()),
        started_mono_ms: 1_000_000,
        boot_id: boot.into(),
        start_reason: "user_pick".to_owned(),
        continues_observation_id: None,
        start_position_ms: 0,
        track_duration_ms: 180_000,
        played_ms: 180_000,
        heard_ranges: vec![[0, 180_000]],
        heard_ranges_approximate: false,
        max_position_ms: 180_000,
        seek_count: 0,
        pause_count: 0,
        end_position_ms: 180_000,
        end_reason: "finished".to_owned(),
        ended_at_ms: start + 180_000,
        handoff_mono_ms: None,
        ended_mono_ms: Some(1_180_000),
        context_kind: "album".to_owned(),
        context_id: None,
        shuffle: false,
        output_name: None,
        platform: None,
    };
    ritornel_history::test_helpers::ingest_listen_by(
        &rig.library.history(),
        &listen,
        crate::SendStamps {
            sent_at_ms: start + 240_000,
            sent_mono_ms: 1_240_000,
            sent_boot: boot,
        },
        ritornel_domain::history::PlayRule::V1,
    )
    .unwrap();

    // 1. Release split: change track 2's release MBID and album so it splits
    //    onto a new release L2 (in a separate group G2).
    rig.library
        .write(
            WriteRequest {
                method: "test.splitRelease",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                let second_rev: i64 = c.query_row(
                    "SELECT current_revision_id FROM source_item
                     WHERE provider_key = 'Moss Arcade/Tin Weather/03 Second Track.ogg'",
                    [],
                    |row| row.get(0),
                )?;
                let mut claims = crate::resolver_task::claims_for_revision(c, second_rev)?;
                for cl in &mut claims {
                    if cl.identifier && cl.name == "mb_release" {
                        cl.value = "rel-split-l2".to_owned();
                    } else if !cl.identifier && cl.name == "album" {
                        cl.value = "Other Album".to_owned();
                    }
                }
                write_revision_claims(c, second_rev, write.rev(), &claims)?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .resolve(WriteRequest {
            method: "test.resolveAfterSplit",
            command: None,
            client: None,
        })
        .unwrap();

    let (rel2, grp2, new_app2_pid): (i64, i64, crate::Id) = rig
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT rel.id, rel.release_group_id, ta.public_uuid
                 FROM source_item si
                 JOIN placement a ON a.source_item_id = si.id
                 JOIN track ta ON ta.id = a.track_id
                 JOIN release rel ON rel.id = ta.release_id
                 WHERE si.provider_key = 'Moss Arcade/Tin Weather/03 Second Track.ogg'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, crate::Id::from_bytes(row.get(2)?))),
            )?)
        })
        .unwrap();
    assert_ne!(rel2, rel1, "track 2 must have split onto a new release L2");
    assert_ne!(grp2, grp1, "L2 must start in a separate release group G2");
    assert_ne!(
        new_app2_pid, app2_pid,
        "L2 must give track 2 a new appearance"
    );

    // L1 kept its date edit, G1 kept its primary_type edit, rec2 kept its
    // rating, and track 2's play moved to L2's appearance while keeping rec2.
    assert_eq!(
        rig.one(&format!(
            "SELECT display_date FROM release WHERE id = {rel1}"
        )),
        "2019"
    );
    assert_eq!(
        rig.one(&format!(
            "SELECT display_primary_type FROM release_group WHERE id = {grp1}"
        )),
        "ep"
    );
    assert_eq!(
        rig.library.said_of(vec![rec2]).unwrap()[&rec2].rating,
        Some(100)
    );
    let plays = rig
        .library
        .history()
        .recent_plays(listener, 10, None)
        .unwrap();
    assert_eq!(plays.len(), 1);
    assert_eq!(plays[0].recording, Some(rec2_pid));
    assert_eq!(plays[0].appearance, Some(new_app2_pid));
    let dry: i64 = rig
        .library
        .history()
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            true,
            |rebuilt| rebuilt.changed.to_string(),
        )
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(dry, 0);

    // 2. Release regrouping: give L2 a song and the release_group_mbid of L1 so L2
    //    regroups automatically into edited G1. G1 survives with its edit, and
    //    rec2's rating and play stay intact.
    rig.library
        .write(
            WriteRequest {
                method: "test.regroupIntoG1",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                let second: i64 = c.query_row(
                    "SELECT id FROM source_item
                     WHERE provider_key = 'Moss Arcade/Tin Weather/03 Second Track.ogg'",
                    [],
                    |row| row.get(0),
                )?;
                let second_rev: i64 = c.query_row(
                    "SELECT current_revision_id FROM source_item WHERE id = ?1",
                    [second],
                    |row| row.get(0),
                )?;
                let first_rev: i64 = c.query_row(
                    "SELECT current_revision_id FROM source_item WHERE id != ?1 LIMIT 1",
                    [second],
                    |row| row.get(0),
                )?;
                let rg_mbid = crate::resolver_task::claims_for_revision(c, first_rev)?
                    .into_iter()
                    .find(|cl| cl.identifier && cl.name == "mb_release_group")
                    .map(|cl| cl.value)
                    .unwrap();
                let mut claims = crate::resolver_task::claims_for_revision(c, second_rev)?;
                // It has another version of the first one's song.
                let first = crate::resolver_task::claims_for_revision(c, first_rev)?;
                let is_title = |cl: &ritornel_domain::extract::Claim| cl.name == "title";
                claims.retain(|cl| !is_title(cl));
                claims.extend(first.into_iter().filter(is_title).map(|mut cl| {
                    cl.value.push_str(" (Second)");
                    cl
                }));
                claims.push(ritornel_domain::extract::Claim {
                    identifier: true,
                    scope: ritornel_domain::extract::Scope::ReleaseGroup,
                    name: "mb_release_group".to_owned(),
                    value: rg_mbid,
                    ordinal: 0,
                    source: ritornel_domain::extract::Source::FileTags,
                });
                write_revision_claims(c, second_rev, write.rev(), &claims)?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .resolve(WriteRequest {
            method: "test.resolveAfterRegroup",
            command: None,
            client: None,
        })
        .unwrap();
    let regrouped_grp: i64 = rig
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT release_group_id FROM release WHERE id = ?1",
                [rel2],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(regrouped_grp, grp1, "L2 must regroup into edited G1");
    assert_eq!(
        rig.one(&format!(
            "SELECT display_primary_type FROM release_group WHERE id = {grp1}"
        )),
        "ep"
    );
    assert_eq!(
        rig.library.said_of(vec![rec2]).unwrap()[&rec2].rating,
        Some(100)
    );
    let plays_after = rig
        .library
        .history()
        .recent_plays(listener, 10, None)
        .unwrap();
    assert_eq!(plays_after.len(), 1);
    assert_eq!(plays_after[0].recording, Some(rec2_pid));
    assert_eq!(plays_after[0].appearance, Some(new_app2_pid));
}

#[test]
fn learned_alias_stores_raw_spellings_and_owner_aliases_recompute_on_normalizer_bump() {
    let mut rig = Rig::new();
    rig.put(FLAC, "a.flac");
    rig.put(COPY, "a.mp3");
    rig.scan();
    // Give the two same-audio files distinct artist spellings so the resolver
    // learns an alias from their shared audio.
    rig.library
        .write(
            WriteRequest {
                method: "test.sameAudioSpellings",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                let c = write.connection();
                let flac: i64 = c.query_row(
                    "SELECT id FROM source_item WHERE provider_key = ?1",
                    [FLAC],
                    |row| row.get(0),
                )?;
                let copy: i64 = c.query_row(
                    "SELECT id FROM source_item WHERE provider_key = ?1",
                    [COPY],
                    |row| row.get(0),
                )?;
                let audio: i64 = c.query_row(
                    "SELECT sr.audio_asset_id FROM source_item si
                     JOIN source_item_revision sr ON sr.id = si.current_revision_id
                     WHERE si.id = ?1",
                    [flac],
                    |row| row.get(0),
                )?;
                let flac_rev: i64 = c.query_row(
                    "SELECT current_revision_id FROM source_item WHERE id = ?1",
                    [flac],
                    |row| row.get(0),
                )?;
                let copy_rev: i64 = c.query_row(
                    "SELECT current_revision_id FROM source_item WHERE id = ?1",
                    [copy],
                    |row| row.get(0),
                )?;
                // Put COPY on the same audio_asset via a new revision so both
                // files share audio (same_audio learns the artist alias).
                c.execute(
                    "INSERT INTO source_item_revision
                       (source_item_id, revision_number, payload_hash, payload_zstd, audio_asset_id,
                        observed_at_ms, rev)
                     SELECT ?1, 2, randomblob(32), payload_zstd, ?2, 2, ?3
                     FROM source_item_revision WHERE id = ?4",
                    (copy, audio, write.rev(), copy_rev),
                )?;
                let copy_rev2 = c.last_insert_rowid();
                c.execute(
                    "UPDATE source_item SET current_revision_id = ?2, rev = ?3 WHERE id = ?1",
                    (copy, copy_rev2, write.rev()),
                )?;
                for (rev_id, artist) in [(flac_rev, "Ne$ta"), (copy_rev2, "Nesta")] {
                    let claims = vec![
                        ritornel_domain::extract::Claim {
                            identifier: false,
                            scope: ritornel_domain::extract::Scope::Recording,
                            name: "title".to_owned(),
                            value: "Glass Pier".to_owned(),
                            ordinal: 0,
                            source: ritornel_domain::extract::Source::FileTags,
                        },
                        ritornel_domain::extract::Claim {
                            identifier: false,
                            scope: ritornel_domain::extract::Scope::Recording,
                            name: "artist".to_owned(),
                            value: artist.to_owned(),
                            ordinal: 0,
                            source: ritornel_domain::extract::Source::FileTags,
                        },
                    ];
                    write_revision_claims(c, rev_id, write.rev(), &claims)?;
                }
                write.advance_catalog_revision();
                // Force a fresh binding decision on COPY so same_audio runs now.
                c.execute("DELETE FROM placement WHERE source_item_id = ?1", [copy])?;
                c.execute(
                    "UPDATE source_item SET current_recording_id = NULL, rev = ?2 WHERE id = ?1",
                    (copy, write.rev()),
                )?;
                let _ = copy_rev;
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .resolve(WriteRequest {
            method: "test.learnAlias",
            command: None,
            client: None,
        })
        .unwrap();
    // Resolver-learned aliases from same_audio are ephemeral (not written to
    // the durable curation_decision log), while the two files share one recording.
    assert_eq!(
        rig.one(&format!(
            "SELECT count(DISTINCT current_recording_id) FROM source_item
             WHERE provider_key IN ('{FLAC}', '{COPY}')"
        )),
        "1"
    );
    assert_eq!(
        rig.one("SELECT count(*) FROM curation_decision WHERE kind = 'alias'"),
        "0"
    );

    // Now seed an owner alias written under an older normaliser version (v1)
    // with raw spellings. Because curation_decision is immutable, its normalized
    // keys are recomputed dynamically from `spellingA`/`spellingB` on load and
    // used to match two files that differ by that alias.
    rig.put("AliasCheck/1.ogg", "a.retagged.ogg");
    rig.put("AliasCheck/2.ogg", "a.retagged.ogg");
    rig.scan();
    rig.library
        .write(
            WriteRequest {
                method: "test.seedStaleOwnerAlias",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                let c = write.connection();
                let i1: i64 = c.query_row(
                    "SELECT id FROM source_item WHERE provider_key = 'AliasCheck/1.ogg'",
                    [],
                    |row| row.get(0),
                )?;
                let i2: i64 = c.query_row(
                    "SELECT id FROM source_item WHERE provider_key = 'AliasCheck/2.ogg'",
                    [],
                    |row| row.get(0),
                )?;
                let r1: i64 = c.query_row(
                    "SELECT current_revision_id FROM source_item WHERE id = ?1",
                    [i1],
                    |row| row.get(0),
                )?;
                let r2: i64 = c.query_row(
                    "SELECT current_revision_id FROM source_item WHERE id = ?1",
                    [i2],
                    |row| row.get(0),
                )?;
                // Give each its own distinct audio_asset and two unrelated
                // artist spellings so only the owner alias can join them.
                for (idx, (item, rev_id, artist)) in
                    [(i1, r1, "Kestrel-9"), (i2, r2, "R. V. Oakhaven")]
                        .into_iter()
                        .enumerate()
                {
                    c.execute(
                        "INSERT INTO audio_asset
                           (public_uuid, hash_scheme, audio_hash, codec, sample_rate_hz,
                            channel_layout, lossless, duration_ms, rev)
                         VALUES (randomblob(16), 1, ?1, 'ogg', 44100, 'stereo', 0, 180000, ?2)",
                        (vec![0x90 + idx as u8; 32], write.rev()),
                    )?;
                    let asset = c.last_insert_rowid();
                    c.execute(
                        "INSERT INTO source_item_revision
                           (source_item_id, revision_number, payload_hash, payload_zstd,
                            audio_asset_id, observed_at_ms, rev)
                         SELECT ?1, 2, randomblob(32), payload_zstd, ?2, 3, ?3
                         FROM source_item_revision WHERE id = ?4",
                        (item, asset, write.rev(), rev_id),
                    )?;
                    let new_rev = c.last_insert_rowid();
                    c.execute(
                        "UPDATE source_item SET current_revision_id = ?2, current_recording_id = NULL, rev = ?3
                         WHERE id = ?1",
                        (item, new_rev, write.rev()),
                    )?;
                    c.execute(
                        "DELETE FROM placement WHERE source_item_id = ?1",
                    [item],
                    )?;
                    let claims = vec![
                        ritornel_domain::extract::Claim {
                            identifier: false,
                            scope: ritornel_domain::extract::Scope::Recording,
                            name: "title".to_owned(),
                            value: "Harbour Fog".to_owned(),
                            ordinal: 0,
                            source: ritornel_domain::extract::Source::FileTags,
                        },
                        ritornel_domain::extract::Claim {
                            identifier: false,
                            scope: ritornel_domain::extract::Scope::Recording,
                            name: "artist".to_owned(),
                            value: artist.to_owned(),
                            ordinal: 0,
                            source: ritornel_domain::extract::Source::FileTags,
                        },
                        ritornel_domain::extract::Claim {
                            identifier: false,
                            scope: ritornel_domain::extract::Scope::Recording,
                            name: "duration_ms".to_owned(),
                            value: "180000".to_owned(),
                            ordinal: 0,
                            source: ritornel_domain::extract::Source::FileTags,
                        },
                    ];
                    write_revision_claims(c, new_rev, write.rev(), &claims)?;
                    write.advance_catalog_revision();
                    let _ = rev_id;
                }
                c.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (?1, 'alias', 'actor', 'person',
                             json_object('scope', 'artist',
                                         'nameA', 'kestrel-9', 'nameB', 'r. v. oakhaven',
                                         'spellingA', 'Kestrel-9', 'spellingB', 'R. V. Oakhaven',
                                         'normalizerVersion', 1),
                             1, ?2)",
                    (write.new_id()?.as_bytes(), write.rev()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let revision = rig.revision();
    assert!(rig.library.plan().unwrap().is_some());
    assert_eq!(rig.revision(), revision);

    rig.library
        .resolve(WriteRequest {
            method: "test.resolveWithStaleAlias",
            command: None,
            client: None,
        })
        .unwrap();

    // The two tracks matched into the same recording via the dynamically
    // recomputed owner alias from the immutable curation_decision row.
    assert_eq!(
        rig.one(
            "SELECT count(DISTINCT current_recording_id) FROM source_item
             WHERE provider_key IN ('AliasCheck/1.ogg', 'AliasCheck/2.ogg')"
        ),
        "1"
    );
    assert!(rig.library.plan().unwrap().is_none());
}

#[test]
fn emptied_memory_preserves_edit_after_founding_churn() {
    use ritornel_domain::library::Kind;

    let mut rig = Rig::new();
    // Create album with founding file F1 (`b.flac`), add F2 (`b.flac`), then
    // retire F1 so only non-founding F2 holds `orig_rel`.
    const F1: &str = "Moss Arcade/Tin Weather/f1.flac";
    const F2: &str = "Moss Arcade/Tin Weather/f2.flac";
    rig.put(F1, "b.flac");
    rig.scan();
    let (orig_rel, orig_pid): (i64, crate::Id) = rig
        .library
        .read(|c| {
            Ok(c.query_row("SELECT id, public_uuid FROM release", [], |r| {
                Ok((r.get(0)?, crate::Id::from_bytes(r.get(1)?)))
            })?)
        })
        .unwrap();
    // Origin memory is populated on creation.
    assert_eq!(
        rig.one(&format!(
            "SELECT count(*) FROM entity_origin_memory WHERE entity_id = {orig_rel}"
        )),
        "1"
    );

    // Add F2 (`b.flac`, same album `Tin Weather`) to `orig_rel`, plus two
    // compilation files (`b.compilation.flac`) in the same folder forming `comp_rel`
    // (2 native members). Then replace founding file F1 with a different audio
    // file (`a.retagged.mp3`) so F1's original `source_item` is retired and only
    // F2 holds `orig_rel`.
    rig.put(F2, "b.flac");
    rig.put("Moss Arcade/Tin Weather/c1.flac", "b.compilation.flac");
    rig.put("Moss Arcade/Tin Weather/c2.flac", "b.compilation.flac");
    rig.scan();
    rig.put(F1, "a.retagged.mp3");
    rig.scan();
    assert_eq!(
        rig.one(&format!(
            "SELECT count(*) FROM placement a
             JOIN source_item si ON si.id = a.source_item_id
             JOIN track ta ON ta.id = a.track_id
             WHERE si.retired_at_ms IS NULL
               AND ta.release_id = {orig_rel}"
        )),
        "1"
    );

    // Retag F2 to `b.compilation.flac` (identical audio hash -> same `source_item_id`)
    // so it joins `comp_rel` (2 native members > 1), emptying `orig_rel`.
    // `entity_emptied_memory` snapshots F2 and `entity_successor` links `orig_rel` -> `comp_rel`.
    rig.put(F2, "b.compilation.flac");
    rig.scan();
    let other_rel: i64 = rig
        .one(&format!(
            "SELECT successor_id FROM entity_successor WHERE entity_id = {orig_rel}"
        ))
        .parse()
        .unwrap();
    assert_ne!(other_rel, orig_rel);
    assert_eq!(
        rig.one(&format!(
            "SELECT count(*) FROM entity_emptied_memory WHERE entity_id = {orig_rel}"
        )),
        "1"
    );

    // Owner edits `orig_rel` while superseded: edit propagates through `entity_successor`
    // to `comp_rel`.
    rig.library
        .set_metadata_edit(
            WriteRequest {
                method: "edit.set",
                command: None,
                client: None,
            },
            Kind::Release,
            orig_pid,
            "album",
            "Owner Custom Album",
        )
        .unwrap();
    assert_eq!(
        rig.one(&format!(
            "SELECT display_title FROM release WHERE id = {other_rel}"
        )),
        "Owner Custom Album"
    );

    // Retag F2 back to `b.flac`: `orig_rel` reclaims its identity via
    // `entity_emptied_memory` (even though founding F1 is retired), clears its
    // emptied snapshot & successor, keeps the edit, and leaves `comp_rel` unedited.
    rig.put(F2, "b.flac");
    rig.scan();
    assert_eq!(
        rig.one(&format!(
            "SELECT count(*) FROM entity_successor WHERE entity_id = {orig_rel}"
        )),
        "0"
    );
    assert_eq!(
        rig.one(&format!(
            "SELECT count(*) FROM entity_emptied_memory WHERE entity_id = {orig_rel}"
        )),
        "0"
    );
    assert_eq!(
        rig.one(&format!(
            "SELECT display_title FROM release WHERE id = {orig_rel}"
        )),
        "Owner Custom Album"
    );
    assert_ne!(
        rig.one(&format!(
            "SELECT display_title FROM release WHERE id = {other_rel}"
        )),
        "Owner Custom Album"
    );
    let active_rel: i64 = rig
        .one(&format!(
            "SELECT ta.release_id FROM source_item si
             JOIN placement a ON a.source_item_id = si.id
             JOIN track ta ON ta.id = a.track_id
             WHERE si.provider_key = '{F2}'"
        ))
        .parse()
        .unwrap();
    assert_eq!(active_rel, orig_rel);
}

#[test]
fn entity_successor_enforces_same_kind_fk_and_flattens_merge_chains() {
    let mut rig = Rig::new();
    rig.put(FLAC, "a.flac");
    rig.put("Second/other.mp3", "a.retagged.mp3");
    rig.put("Third/comp.flac", "b.compilation.flac");
    rig.scan();
    let recs: Vec<i64> = rig
        .rows("SELECT id FROM recording ORDER BY id")
        .into_iter()
        .map(|s| s.parse().unwrap())
        .collect();
    assert!(recs.len() >= 2);
    let rel_id: i64 = rig.one("SELECT id FROM release LIMIT 1").parse().unwrap();
    let (r_a, r_b) = (recs[0], recs[1]);

    // Self-loop and cross-kind successor are refused by schema CHECK / composite FK.
    rig.library
        .write(
            WriteRequest {
                method: "test.successorConstraints",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                assert!(
                    c.execute(
                        "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                         VALUES (?1, 'recording', ?1, ?2)",
                        (r_a, write.rev()),
                    )
                    .is_err()
                );
                assert!(
                    c.execute(
                        "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                         VALUES (?1, 'recording', ?2, ?3)",
                        (r_a, rel_id, write.rev()),
                    )
                    .is_err()
                );
                Ok(String::new())
            },
        )
        .unwrap();

    // Add a 3rd recording via a distinct artist/title, merge C -> B and B -> A,
    // verify 1-hop flattening (`C -> A`, `B -> A`) after resolve, then withdraw C -> B.
    let (r_c, merge_cb): (i64, i64) = rig
        .library
        .write(
            WriteRequest {
                method: "test.mergeChain",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                let c_uuid = write.new_id()?;
                c.execute(
                    "INSERT INTO entity (kind, public_uuid, rev)
                     VALUES ('recording', ?1, ?2)",
                    (c_uuid.as_bytes(), write.rev()),
                )?;
                let r_c = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO recording (id, public_uuid, display_title, rev)
                     VALUES (?1, ?2, 'Third', ?3)",
                    (r_c, c_uuid.as_bytes(), write.rev()),
                )?;
                c.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (?1, 'entity_merge', 'actor', 'person',
                             json_object(
                               'entityKind', 'recording', 'fromEntityId', ?2, 'toEntityId', ?3
                             ),
                             ?4, ?5)",
                    (
                        write.new_id()?.as_bytes(),
                        r_b,
                        r_a,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                c.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (?1, 'entity_merge', 'actor', 'person',
                             json_object(
                               'entityKind', 'recording', 'fromEntityId', ?2, 'toEntityId', ?3
                             ),
                             ?4, ?5)",
                    (
                        write.new_id()?.as_bytes(),
                        r_c,
                        r_b,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                let merge_cb = c.last_insert_rowid();
                write.advance_catalog_revision();
                Ok(format!("{r_c}:{merge_cb}"))
            },
        )
        .unwrap()
        .result_json
        .split_once(':')
        .map(|(a, b)| (a.parse().unwrap(), b.parse().unwrap()))
        .unwrap();
    rig.library.catch_up_catalog().unwrap();

    assert_eq!(
        rig.one(&format!(
            "SELECT successor_id FROM entity_successor WHERE entity_id = {r_b}"
        )),
        r_a.to_string()
    );
    assert_eq!(
        rig.one(&format!(
            "SELECT successor_id FROM entity_successor WHERE entity_id = {r_c}"
        )),
        r_a.to_string()
    );
    // Zero 2-hop chains anywhere in entity_successor.
    assert_eq!(
        rig.one(
            "SELECT count(*) FROM entity_successor s1
             JOIN entity_successor s2 ON s2.entity_id = s1.successor_id"
        ),
        "0"
    );

    // Withdraw C -> B and re-resolve: C has no successor while B -> A remains.
    rig.library
        .write(
            WriteRequest {
                method: "test.withdrawMerge",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record,
                        withdraws_id, decided_at_ms, rev)
                     VALUES (?1, 'withdraw', 'actor', 'person', '{}', ?2, ?3, ?4)",
                    (
                        write.new_id()?.as_bytes(),
                        merge_cb,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library.catch_up_catalog().unwrap();
    assert_eq!(
        rig.one(&format!(
            "SELECT count(*) FROM entity_successor WHERE entity_id = {r_c}"
        )),
        "0"
    );
    assert_eq!(
        rig.one(&format!(
            "SELECT successor_id FROM entity_successor WHERE entity_id = {r_b}"
        )),
        r_a.to_string()
    );
}

#[test]
fn a_title_edit_reaches_the_commit_hook_and_a_rebuild_advances_the_history_revision() {
    use ritornel_domain::library::Kind;
    use ritornel_store::InvalidationSet;
    use std::sync::{Arc, Mutex};

    let mut rig = Rig::new();
    let commits: Arc<Mutex<Vec<crate::Committed>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&commits);
    rig.library.on_commit(Arc::new(move |committed| {
        seen.lock().unwrap().push(committed)
    }));

    rig.put(FLAC, "a.flac");
    rig.scan();
    let history_rev = |rig: &Rig| -> i64 {
        rig.one("SELECT history_input_revision FROM library_meta WHERE id = 1")
            .parse()
            .unwrap()
    };
    let meta_after_scan = rig.library.meta().unwrap();
    assert_eq!(history_rev(&rig), meta_after_scan.revision);

    let (rec_id, rec_pid): (i64, crate::Id) = rig
        .library
        .read(|c| {
            Ok(
                c.query_row("SELECT id, public_uuid FROM recording LIMIT 1", [], |r| {
                    Ok((r.get(0)?, crate::Id::from_bytes(r.get(1)?)))
                })?,
            )
        })
        .unwrap();

    // A title edit emits `InvalidationSet::METADATA` but leaves `history_input_revision`, which
    // no play's derivation or link reads.
    let edit_written = rig
        .library
        .set_metadata_edit(
            WriteRequest {
                method: "edit.set",
                command: None,
                client: None,
            },
            Kind::Recording,
            rec_pid,
            "title",
            "Renamed Song",
        )
        .unwrap();
    assert!(edit_written.projected);
    let last_commit = *commits.lock().unwrap().last().unwrap();
    assert!(last_commit.touched.contains(InvalidationSet::METADATA));
    assert_eq!(history_rev(&rig), meta_after_scan.revision);

    // Withdraw the edit.
    let decision_id: i64 = rig
        .one(
            "SELECT id FROM curation_decision
             WHERE kind = 'metadata_edit' ORDER BY id DESC LIMIT 1",
        )
        .parse()
        .unwrap();
    rig.library
        .write(
            WriteRequest {
                method: "test.withdrawEdit",
                command: None,
                client: None,
            }
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE),
            move |write| {
                let c = write.connection();
                c.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record,
                        withdraws_id, decided_at_ms, rev)
                     VALUES (?1, 'withdraw', 'actor', 'person', '{}', ?2, ?3, ?4)",
                    (
                        write.new_id()?.as_bytes(),
                        decision_id,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    // `rebuild_display` clears the withdrawn edit and advances `history_input_revision`.
    let rebuilt = rig
        .library
        .rebuild_display(WriteRequest {
            method: "rebuild",
            command: None,
            client: None,
        })
        .unwrap();
    assert_eq!(
        rig.one(&format!(
            "SELECT display_title FROM recording WHERE id = {rec_id}"
        )),
        "Paper Kites"
    );
    assert_eq!(history_rev(&rig), rebuilt.0.revision);
    let seen = commits.lock().unwrap();
    assert!(seen.iter().any(|c| c.method == "edit.set"));
    assert!(
        seen.iter()
            .any(|c| c.method == "catalog.project" && c.touched.contains(InvalidationSet::METADATA))
    );
}

#[test]
fn history_hook_hears_only_what_history_reads() {
    use ritornel_domain::library::Kind;
    use ritornel_store::HistoryInputs;
    use std::sync::{Arc, Mutex};

    let mut rig = Rig::new();
    let heard: Arc<Mutex<Vec<Option<HistoryInputs>>>> = Arc::default();
    let seen = Arc::clone(&heard);
    rig.library
        .on_history_input_change(Arc::new(move |write, inputs| {
            seen.lock().unwrap().push(inputs.cloned());
            ritornel_history::catalog_changed(write, inputs)
        }));
    let drain = || -> Vec<Option<HistoryInputs>> { heard.lock().unwrap().drain(..).collect() };
    rig.put(FLAC, "a.flac");
    rig.scan();
    let (item, release): (i64, i64) = (
        rig.one("SELECT id FROM source_item").parse().unwrap(),
        rig.one("SELECT id FROM release").parse().unwrap(),
    );
    // The first projection binds the file, which reaches its release.
    let first = drain();
    assert!(
        first
            .iter()
            .flatten()
            .any(|inputs| inputs.source_items == [item]
                && inputs.entities.contains(&release)
                && !inputs.everything),
        "{first:?}"
    );
    let pid = |table: &str| -> crate::Id {
        let table = table.to_owned();
        rig.library
            .read(move |c| {
                Ok(
                    c.query_row(&format!("SELECT public_uuid FROM {table}"), [], |row| {
                        Ok(crate::Id::from_bytes(row.get(0)?))
                    })?,
                )
            })
            .unwrap()
    };
    let edit = |kind: Kind, entity: crate::Id, field: &str, value: &str| {
        let request = WriteRequest {
            method: "edit.set",
            command: None,
            client: None,
        };
        let written = rig
            .library
            .set_metadata_edit(request, kind, entity, field, value);
        assert!(written.unwrap().projected);
    };
    // No play's derivation or link reads a title, a date or a type.
    edit(
        Kind::Recording,
        pid("recording"),
        "title",
        "Paper Kites (Live)",
    );
    edit(
        Kind::TrackAppearance,
        pid("track"),
        "title",
        "Paper Kites II",
    );
    edit(Kind::Release, pid("release"), "date", "1999");
    edit(
        Kind::ReleaseGroup,
        pid("release_group"),
        "primary_type",
        "ep",
    );
    assert_eq!(drain(), []);
    // A name heard can be a renamed artist's, or no longer be.
    let old = rig.one("SELECT display_name FROM artist");
    edit(Kind::Artist, pid("artist"), "name", "Wren Hollow");
    let names = HistoryInputs {
        names: vec![old, "Wren Hollow".to_owned()],
        ..HistoryInputs::default()
    };
    assert_eq!(drain(), [Some(names)]);
    // An album's name heard can be a retitled release's.
    edit(Kind::Release, pid("release"), "album", "Second Tide");
    let retitled = HistoryInputs {
        entities: vec![release],
        ..HistoryInputs::default()
    };
    assert_eq!(drain(), [Some(retitled)]);
}

#[test]
fn imported_subject_match_advances_history_input_revision_and_tracks_recording_merges() {
    let mut rig = Rig::new();
    rig.put(FLAC, "a.flac");
    rig.put("Other/track.ogg", "a.retagged.ogg");
    rig.scan();

    let history_rev = |rig: &Rig| -> i64 {
        rig.one("SELECT history_input_revision FROM library_meta WHERE id = 1")
            .parse()
            .unwrap()
    };
    let rec_a: i64 = rig
        .one("SELECT id FROM recording WHERE display_title = 'Paper Kites'")
        .parse()
        .unwrap();
    let rec_b: i64 = rig
        .one(&format!(
            "SELECT id FROM recording WHERE id <> {rec_a} LIMIT 1"
        ))
        .parse()
        .unwrap();

    let account = rig
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let batch = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: b"kites-1".to_vec(),
            played_at_ms: 1_000,
            track: ritornel_source::TrackText {
                artist: "Moss Arcade".to_owned(),
                album: Some("Tin Weather".to_owned()),
                title: "Paper Kites".to_owned(),
            },
            ids: ritornel_source::Identifiers::default(),
            payload_json: "{}".to_owned(),
        }],
        span: ritornel_source::Span {
            from_ms: 0,
            to_ms: 2_000,
        },
        cursor: "{}".to_owned(),
    };
    // Ingesting and binding the imported subject advances `history_input_revision`.
    let before_ingest = history_rev(&rig);
    rig.library
        .history()
        .ingest(crate::Observations::Imports {
            account,
            batch: &batch,
            full: false,
        })
        .unwrap();
    rig.library.history().match_library_for(account).unwrap();
    assert!(history_rev(&rig) > before_ingest);
    let subject_id: i64 = rig
        .one("SELECT id FROM source_item WHERE item_kind = 'scrobble_subject'")
        .parse()
        .unwrap();
    assert_eq!(
        rig.one(&format!(
            "SELECT current_recording_id FROM source_item WHERE id = {subject_id}"
        )),
        rec_a.to_string()
    );

    // Merging `rec_a -> rec_b` updates the imported subject's cached
    // `current_recording_id` too, not only file items.
    rig.library
        .write(
            WriteRequest {
                method: "test.mergeRec",
                command: None,
                client: None,
            }
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE),
            move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (?1, 'entity_merge', 'actor', 'person',
                             json_object(
                               'entityKind', 'recording', 'fromEntityId', ?2, 'toEntityId', ?3
                             ),
                             ?4, ?5)",
                    (
                        write.new_id()?.as_bytes(),
                        rec_a,
                        rec_b,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library.catch_up_catalog().unwrap();
    assert_eq!(
        rig.one(&format!(
            "SELECT current_recording_id FROM source_item WHERE id = {subject_id}"
        )),
        rec_b.to_string()
    );

    // Excluding the subject from `rec_b` and re-matching unbinds it and advances
    // `history_input_revision`; withdrawing the exclusion and re-matching re-binds
    // it and advances `history_input_revision` again.
    let exclude_id: i64 = rig
        .library
        .write(
            WriteRequest {
                method: "test.excludeRec",
                command: None,
                client: None,
            }
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE),
            move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (?1, 'exclude', 'actor', 'person',
                             json_object('sourceItemId', ?2, 'recordingId', ?3, 'reason', NULL),
                             ?4, ?5)",
                    (
                        write.new_id()?.as_bytes(),
                        subject_id,
                        rec_b,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                Ok(write.connection().last_insert_rowid().to_string())
            },
        )
        .unwrap()
        .result_json
        .parse()
        .unwrap();
    let before_unbind = history_rev(&rig);
    assert_eq!(rig.library.history().match_library_for(account).unwrap(), 1);
    assert!(history_rev(&rig) > before_unbind);
    assert_eq!(
        rig.one(&format!(
            "SELECT coalesce(current_recording_id, -1) FROM source_item WHERE id = {subject_id}"
        )),
        "-1"
    );

    rig.library
        .write(
            WriteRequest {
                method: "test.withdrawExclude",
                command: None,
                client: None,
            }
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE),
            move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record,
                        withdraws_id, decided_at_ms, rev)
                     VALUES (?1, 'withdraw', 'actor', 'person', '{}', ?2, ?3, ?4)",
                    (
                        write.new_id()?.as_bytes(),
                        exclude_id,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let before_rebind = history_rev(&rig);
    assert_eq!(rig.library.history().match_library_for(account).unwrap(), 1);
    assert!(history_rev(&rig) > before_rebind);
    assert_eq!(
        rig.one(&format!(
            "SELECT current_recording_id FROM source_item WHERE id = {subject_id}"
        )),
        rec_b.to_string()
    );
}

/// Taggers that write C strings can end a Vorbis comment with its NUL, or
/// write one alone for a name they do not know. The scan keys each artist
/// by the name around the NUL, or by none, and writes no empty key.
#[test]
fn nul_in_an_artist_tag_never_reaches_a_key() {
    use lofty::prelude::{ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};
    let mut rig = Rig::new();
    let names = ["\0", "\0★", "★\0", "Moss Arcade\0"];
    for (at, artist) in names.into_iter().enumerate() {
        let path = format!("{at}/01.flac");
        rig.put(&path, "a.flac");
        let mut tag = Tag::new(TagType::VorbisComments);
        tag.insert_text(ItemKey::TrackTitle, format!("Song {at}"));
        tag.insert_text(ItemKey::AlbumTitle, format!("Album {at}"));
        tag.insert_text(ItemKey::TrackArtist, artist.into());
        tag.insert_text(ItemKey::AlbumArtist, artist.into());
        tag.save_to_path(rig.root().join(&path), Default::default())
            .unwrap();
    }
    let summary = rig.scan();
    assert_eq!((summary.new, summary.unreadable), (4, 0), "{summary:?}");
    assert_eq!(
        rig.rows("SELECT key_value FROM artist_key WHERE key_kind = 'name' ORDER BY key_value"),
        ["moss arcade", "unknown artist", "various artists", "★"]
    );
    assert_eq!(
        rig.rows(
            "SELECT r.display_title, c.display_text FROM release r
             JOIN artist_credit c ON c.id = r.display_artist_credit_id ORDER BY r.display_title"
        ),
        [
            "Album 0|Unknown Artist",
            "Album 1|★",
            "Album 2|★",
            "Album 3|Moss Arcade"
        ]
    );
    assert_eq!(
        rig.one("SELECT count(*) FROM artist_key WHERE instr(key_value, char(0)) > 0"),
        "0"
    );
    assert_eq!(
        rig.one("SELECT count(*) FROM source_item WHERE current_recording_id IS NULL"),
        "0"
    );
}

#[test]
fn malformed_release_date_edit_preserves_prior_edit() {
    use crate::{Command, Fingerprint};
    use ritornel_domain::library::Kind;

    let mut rig = Rig::new();
    rig.put(FLAC, "a.flac");
    rig.scan();

    let (release_id, group_id): (crate::Id, crate::Id) = rig
        .library
        .read(|c| {
            let rel: [u8; 16] =
                c.query_row("SELECT public_uuid FROM release", [], |row| row.get(0))?;
            let grp: [u8; 16] =
                c.query_row("SELECT public_uuid FROM release_group", [], |row| {
                    row.get(0)
                })?;
            Ok((crate::Id::from_bytes(rel), crate::Id::from_bytes(grp)))
        })
        .unwrap();

    let edit =
        |command: Option<Command>, kind: Kind, entity: crate::Id, field: &str, value: &str| {
            rig.library.set_metadata_edit(
                WriteRequest {
                    method: "library.editMetadata",
                    command,
                    client: None,
                },
                kind,
                entity,
                field,
                value,
            )
        };

    let valid_cmd = Command {
        id: crate::Id::from_bytes([0x11; 16]),
        fingerprint: Fingerprint::from_bytes([0x22; 32]),
    };
    let first = edit(
        Some(valid_cmd),
        Kind::Release,
        release_id,
        "date",
        "2024-02-29",
    )
    .unwrap();
    assert!(first.projected);
    assert!(
        edit(
            None,
            Kind::ReleaseGroup,
            group_id,
            "original_date",
            "2000-02-29"
        )
        .unwrap()
        .projected
    );
    assert_eq!(rig.one("SELECT display_date FROM release"), "2024-02-29");
    assert_eq!(
        rig.one("SELECT display_first_date FROM release_group"),
        "2000-02-29"
    );
    let rev_before = rig.one("SELECT rev FROM library_meta WHERE id = 1");
    let decisions_before = rig.one("SELECT count(*) FROM curation_decision");

    for bad in ["2004-13-01", "2023-02-29", "2004-10-11T00:00:00Z", " 2004"] {
        for (kind, entity, field) in [
            (Kind::Release, release_id, "date"),
            (Kind::ReleaseGroup, group_id, "original_date"),
        ] {
            let err = edit(None, kind, entity, field, bad).unwrap_err();
            assert!(
                matches!(err, crate::Error::Invalid(_)),
                "expected Invalid for {field}={bad:?}, got {err:?}"
            );
        }
    }

    // Reusing an existing command ID with a malformed date fails with
    // CommandMismatch rather than Invalid.
    let reused = Command {
        id: valid_cmd.id,
        fingerprint: Fingerprint::from_bytes([0x33; 32]),
    };
    assert!(matches!(
        edit(
            Some(reused),
            Kind::Release,
            release_id,
            "date",
            "2004-13-01"
        ),
        Err(crate::Error::CommandMismatch { .. })
    ));

    // Prior valid edits and revision remain untouched.
    assert_eq!(
        rig.one("SELECT rev FROM library_meta WHERE id = 1"),
        rev_before
    );
    assert_eq!(
        rig.one("SELECT count(*) FROM curation_decision"),
        decisions_before
    );
    assert_eq!(rig.one("SELECT display_date FROM release"), "2024-02-29");
    assert_eq!(
        rig.one("SELECT display_first_date FROM release_group"),
        "2000-02-29"
    );

    // A receipt committed before the stricter validator still replays cleanly
    // when retried with the same command ID and fingerprint.
    let legacy_cmd = Command {
        id: crate::Id::from_bytes([0x44; 16]),
        fingerprint: Fingerprint::from_bytes([0x55; 32]),
    };
    let legacy_written = rig
        .library
        .write(
            WriteRequest {
                method: "library.editMetadata",
                command: Some(legacy_cmd),
                client: None,
            }
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE),
            |write| Ok(serde_json::to_string(&write.rev())?),
        )
        .unwrap();
    let replayed = edit(
        Some(legacy_cmd),
        Kind::Release,
        release_id,
        "date",
        "2004-13-01",
    )
    .unwrap();
    assert!(replayed.written.replayed);
    assert_eq!(replayed.written.revision, legacy_written.revision);

    // Valid reduced-precision edits replace the prior edit cleanly.
    for value in ["2004-10", "2004"] {
        assert!(
            edit(None, Kind::Release, release_id, "date", value)
                .unwrap()
                .projected
        );
        assert!(
            edit(None, Kind::ReleaseGroup, group_id, "original_date", value)
                .unwrap()
                .projected
        );
        assert_eq!(rig.one("SELECT display_date FROM release"), value);
        assert_eq!(
            rig.one("SELECT display_first_date FROM release_group"),
            value
        );
    }
}

/// Puts an album of these songs in a folder, under a release's MusicBrainz ID.
fn put_album(rig: &mut Rig, folder: &str, title: &str, release: u8, songs: &[u32]) {
    let id = format!("MusicBrainz Album Id\0{release}f1c2d4e-5a6b-4c7d-8e9f-000000000001");
    for (at, &song) in songs.iter().enumerate() {
        let (name, number) = (format!("Song {song}"), (at + 1).to_string());
        let tags = [
            ("TIT2", name.as_str()),
            ("TPE1", "Moss Arcade"),
            ("TPE2", "Moss Arcade"),
            ("TALB", title),
            ("TRCK", number.as_str()),
            ("TXXX", id.as_str()),
        ];
        let path = rig.root().join(format!("{folder}/{song}.aiff"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, aiff(1, song, &tags)).unwrap();
    }
}

/// A scan adds an album of the name and artist of one that a person corrected.
/// The half that is read first shares songs with it, so the two are one while a
/// correction made then resolves what is there. The rest parts them again.
#[test]
fn correction_stays_on_its_album_when_half_of_another_joined_it() {
    let mut rig = Rig::new();
    put_album(
        &mut rig,
        "A",
        "Greatest Hits",
        9,
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
    );
    rig.scan();
    put_album(&mut rig, "B", "Greatest Hits", 1, &[1, 2, 3, 31, 32]);
    put_album(&mut rig, "C", "Greatest Hits", 1, &[33, 34, 35, 36, 37]);
    let half = ScanSettings {
        batch_files: 5,
        ..ScanSettings::default()
    };
    let cut_off = ScanSettings {
        fail_after_step: Some(1),
        ..half
    };
    let source = rig.main.clone();
    let cut = rig.try_scan(&source, cut_off);
    assert!(matches!(cut, Err(Error::FailPoint)), "{cut:?}");
    let group = rig.library.read(|connection| {
        let sql = "SELECT e.public_uuid FROM placement p
                   JOIN entity e ON e.id = p.release_group_id
                   JOIN source_item si ON si.id = p.source_item_id
                   WHERE si.provider_key = 'A/1.aiff'";
        Ok(connection.query_row(sql, [], |row| row.get::<_, [u8; 16]>(0))?)
    });
    let request = WriteRequest {
        method: "library.editMetadata",
        command: None,
        client: None,
    };
    let group = crate::Id::from_bytes(group.unwrap());
    let kind = ritornel_domain::library::Kind::ReleaseGroup;
    let edit = rig
        .library
        .set_metadata_edit(request, kind, group, "original_date", "1971");
    assert!(edit.unwrap().projected);
    let corrected = |rig: &Rig| {
        rig.rows(
            "SELECT DISTINCT substr(si.provider_key, 1, 1) FROM placement p
             JOIN source_item si ON si.id = p.source_item_id
             JOIN release_group g ON g.id = p.release_group_id
             WHERE g.display_first_year = 1971 ORDER BY 1",
        )
    };
    assert_eq!(
        corrected(&rig),
        ["A", "B"],
        "half of the other is one with it"
    );
    rig.resume(half).unwrap();
    assert_eq!(corrected(&rig), ["A"]);
}
