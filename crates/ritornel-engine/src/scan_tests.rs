//! The scan against copies of the audio fixtures in a temporary root: what
//! a first scan records and resolves, the rescan cases in "Rescans and file
//! moves" in docs/internals/identity.md, that a root is only ever read, and
//! that a scan cut off after any step converges to what an uninterrupted one
//! makes.
//!
//! `a.flac`, `b.flac`, `a.mp3` and `a.m4a` are tagged as one invented song,
//! "Paper Kites", and `b.flac` holds other audio than the rest. The
//! `retagged` files hold the audio of `a` under the tags of another song.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use ritornel_contract::ScanSummary;

use crate::media_fixtures::fixtures;
use crate::platform::{mode_of, seal};
use crate::testing::{CountingEntropy, FixedClock, Scratch};
use crate::{
    Command, Error, Fingerprint, Id, JobState, LibraryStore, NewJob, Role, ScanSettings,
    ServerIdentity, ServerStore, Source, WriteRequest, Written, run_scan,
};

const T0: i64 = 1_763_000_000_000;

fn id(byte: u8) -> Id {
    Id::from_bytes([byte; 16])
}

/// A server with a library in memory, and one root in a temporary folder.
pub(crate) struct Rig {
    pub(crate) scratch: Scratch,
    pub(crate) clock: Arc<FixedClock>,
    pub(crate) server: ServerStore,
    pub(crate) library: LibraryStore,
    pub(crate) main: Source,
    commands: u8,
    boot: u8,
}

impl Rig {
    pub(crate) fn new() -> Self {
        Self::holding(|_, hub, creation, clock, entropy| {
            LibraryStore::create_in_memory(hub, creation, |_| String::new(), clock, entropy)
        })
    }

    /// With its library in a file, for [`Self::restart`].
    pub(crate) fn on_disk() -> Self {
        Self::holding(|folder, hub, creation, clock, entropy| {
            let path = folder.join("library.db");
            LibraryStore::create(&path, hub, creation, |_| String::new(), clock, entropy)
        })
    }

    /// Opens the library of [`Self::on_disk`] again, as the next start does.
    pub(crate) fn restart(&mut self) {
        let path = self.scratch.path().join("library.db");
        let (clock, entropy) = (self.clock.clone(), Arc::new(crate::OsEntropy));
        self.library = LibraryStore::open(&path, id(0x11), clock, entropy).unwrap();
    }

    fn holding(
        create: impl FnOnce(
            &Path,
            &ServerIdentity,
            WriteRequest,
            Arc<FixedClock>,
            Arc<CountingEntropy>,
        ) -> Result<(LibraryStore, Written), Error>,
    ) -> Self {
        let scratch = Scratch::new();
        let clock = Arc::new(FixedClock::at(T0));
        let entropy = Arc::new(CountingEntropy::default());
        let server = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
        let hub = ServerIdentity {
            server_id: id(0x11),
            public_key: [0; 32],
            name: "desk".to_owned(),
            role: Role::Unassigned,
            library_id: None,
            created_at_ms: T0,
        };
        let creation = WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let created = create(scratch.path(), &hub, creation, clock.clone(), entropy);
        let (library, _) = created.unwrap();
        let mut rig = Self {
            scratch,
            clock,
            server,
            library,
            main: Source {
                row: 0,
                public_id: id(0),
                name: String::new(),
                kind: String::new(),
                on_this_server: true,
            },
            commands: 0,
            boot: 0xb0,
        };
        rig.main = rig.add_root("main");
        rig
    }

    fn command(&mut self) -> Command {
        self.commands += 1;
        Command {
            id: id(self.commands),
            fingerprint: Fingerprint::of("test", &[self.commands]),
        }
    }

    /// Adds a root named `name` in a folder of that name.
    pub(crate) fn add_root(&mut self, name: &str) -> Source {
        let path = self.scratch.path().join(name);
        std::fs::create_dir_all(&path).unwrap();
        self.server.add_root(name, path.to_str().unwrap()).unwrap();
        let request = WriteRequest {
            method: "sources.add",
            command: Some(self.command()),
            client: None,
        };
        self.library
            .add_source(request, name, |source, _| source.public_id.to_string())
            .unwrap();
        self.library
            .sources()
            .unwrap()
            .into_iter()
            .find(|source| source.name == name)
            .unwrap()
    }

    pub(crate) fn root(&self) -> PathBuf {
        self.scratch.path().join("main")
    }

    /// Puts a copy of a fixture at a path under the main root, with a time
    /// of its own, so that a file replaced within a millisecond still
    /// reads as changed.
    pub(crate) fn put(&mut self, path: &str, fixture: &str) {
        let to = self.root().join(path);
        self.put_at(&to, fixture);
    }

    fn put_at(&mut self, to: &Path, fixture: &str) {
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(fixtures().join(fixture), to).unwrap();
        self.stamp(to);
    }

    pub(crate) fn stamp(&mut self, path: &Path) {
        self.commands += 1;
        let time = UNIX_EPOCH + Duration::from_secs(1_700_000_000 + 60 * u64::from(self.commands));
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    /// Runs a scan of a source as a claimed job.
    pub(crate) fn try_scan(
        &mut self,
        source: &Source,
        settings: ScanSettings,
    ) -> Result<ScanSummary, Error> {
        let new = NewJob {
            kind: "scan",
            dedupe_key: source.name.clone(),
            target_kind: "source",
            target: source.public_id,
            params_json: "{}".to_owned(),
            session: None,
        };
        let command = self.command();
        self.server.start_job(command, "library.scan", new).unwrap();
        self.resume(settings)
    }

    /// Claims the queued job under a new run of the server and carries it
    /// on to its end.
    pub(crate) fn resume(&mut self, settings: ScanSettings) -> Result<ScanSummary, Error> {
        self.boot += 1;
        self.clock.set(self.clock_ms() + 1000);
        self.server
            .requeue_jobs_of_other_runs(id(self.boot))
            .unwrap();
        let job = self.server.claim_job(id(self.boot)).unwrap().unwrap();
        let row = job.id;
        let scanned = run_scan(job, &self.server, &self.library, settings);
        match &scanned {
            Ok(_) => self
                .server
                .finish_job(row, JobState::Succeeded, None)
                .unwrap(),
            // A fail point is a crash: the job is left as the run left it.
            Err(Error::FailPoint) => return scanned,
            Err(error) => self
                .server
                .finish_job(row, JobState::Failed, Some(error.to_string()))
                .unwrap(),
        };
        scanned
    }

    fn clock_ms(&self) -> i64 {
        use crate::Clock;
        self.clock.now_ms()
    }

    pub(crate) fn scan(&mut self) -> ScanSummary {
        let source = self.main.clone();
        self.try_scan(&source, ScanSettings::default()).unwrap()
    }

    pub(crate) fn rows(&self, sql: &str) -> Vec<String> {
        self.library
            .read(|connection| {
                let mut statement = connection.prepare(sql)?;
                let columns = statement.column_count();
                let rows = statement.query_map([], |row| {
                    (0..columns)
                        .map(|column| {
                            Ok(match row.get_ref(column)? {
                                rusqlite::types::ValueRef::Null => "-".to_owned(),
                                rusqlite::types::ValueRef::Integer(number) => number.to_string(),
                                rusqlite::types::ValueRef::Real(number) => number.to_string(),
                                rusqlite::types::ValueRef::Text(text) => {
                                    String::from_utf8_lossy(text).into_owned()
                                }
                                rusqlite::types::ValueRef::Blob(bytes) => {
                                    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
                                }
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()
                        .map(|columns| columns.join("|"))
                })?;
                Ok(rows.collect::<Result<_, _>>()?)
            })
            .unwrap()
    }

    pub(crate) fn one(&self, sql: &str) -> String {
        let rows = self.rows(sql);
        assert_eq!(rows.len(), 1, "{sql}: {rows:?}");
        rows.into_iter().next().unwrap()
    }

    pub(crate) fn revision(&self) -> i64 {
        self.library.meta().unwrap().revision
    }

    /// Every row of every table, as text: what a write would change.
    pub(crate) fn dump(&self) -> Vec<String> {
        let tables = self.rows(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'search_text_%' ORDER BY name",
        );
        tables
            .iter()
            .flat_map(|table| {
                self.rows(&format!("SELECT '{table}', * FROM {table} ORDER BY rowid"))
            })
            .collect()
    }

    /// What the library is, with no key and no time in it: each file with
    /// what it is bound to and what that shows.
    fn shape(&self) -> Vec<String> {
        self.rows(
            "SELECT si.provider_key, si.missing_since_ms IS NOT NULL, si.retired_at_ms IS NOT NULL,
                    (SELECT count(*) FROM source_item_revision sr WHERE sr.source_item_id = si.id),
                    a.method, a.needs_review, r.display_title, rc.display_text, ta.display_title,
                    ta.display_disc_number, ta.display_track_number, rel.display_title, relc.display_text,
                    rel.display_date, g.display_primary_type, g.display_first_year,
                    (SELECT count(*) FROM placement o WHERE o.recording_id = a.recording_id),
                    (SELECT count(*) FROM release o WHERE o.release_group_id = g.id)
             FROM source_item si
             LEFT JOIN placement a ON a.source_item_id = si.id
             LEFT JOIN recording r ON r.id = a.recording_id
             LEFT JOIN artist_credit rc ON rc.id = r.display_artist_credit_id
             LEFT JOIN track ta ON ta.id = a.track_id
             LEFT JOIN release rel ON rel.id = ta.release_id
             LEFT JOIN artist_credit relc ON relc.id = rel.display_artist_credit_id
             LEFT JOIN release_group g ON g.id = rel.release_group_id
             ORDER BY si.provider_key, si.id",
        )
    }
}

/// An album folder of the four files tagged as one song, a second song,
/// and two files that are not audio.
fn album(rig: &mut Rig) {
    rig.put("Moss Arcade/Tin Weather/02 Paper Kites.flac", "a.flac");
    rig.put("Moss Arcade/Tin Weather/copy.mp3", "a.mp3");
    rig.put("Elsewhere/another.flac", "a.retagged.ogg");
    rig.put("Elsewhere/broken.m4a", "no-packets.m4a");
    rig.put("Elsewhere/not-audio.flac", "not-audio.flac");
}

#[test]
fn a_first_scan_records_every_file_and_resolves_the_ones_it_can_read() {
    let mut rig = Rig::new();
    album(&mut rig);
    let summary = rig.scan();
    assert_eq!(
        summary,
        ScanSummary {
            files: 5,
            new: 5,
            unreadable: 2,
            bytes_read: summary.bytes_read,
            assignments: 3,
            recordings: 2,
            releases: 1,
            ..ScanSummary::default()
        }
    );
    assert!(summary.bytes_read > 10_000);
    // Three steps: the one batch of files, and the resolution.
    assert_eq!(
        rig.rows("SELECT method FROM library_revision ORDER BY rev"),
        ["library.create", "sources.add", "scan.step", "scan.step"]
    );
    assert_eq!(
        rig.shape(),
        [
            "Elsewhere/another.flac|0|0|1|new|0|Another Name Entirely|Somebody Else|Another Name Entirely|-|-|-|-|-|-|-|1|0",
            "Elsewhere/broken.m4a|0|0|1|-|-|-|-|-|-|-|-|-|-|-|-|0|0",
            "Elsewhere/not-audio.flac|0|0|1|-|-|-|-|-|-|-|-|-|-|-|-|0|0",
            "Moss Arcade/Tin Weather/02 Paper Kites.flac|0|0|1|new|0|Paper Kites|Moss Arcade|Paper Kites|1|2|Tin Weather|Moss Arcade|2019-03-08|ep|2004|2|1",
            "Moss Arcade/Tin Weather/copy.mp3|0|0|1|tags_duration|0|Paper Kites|Moss Arcade|Paper Kites|-|2|Tin Weather|Moss Arcade|2019-03-08|ep|2004|2|1",
        ]
    );
    // A file that cannot be read stays, with the error in its payload.
    assert_eq!(
        rig.rows(
            "SELECT si.provider_key, sr.scan_error_kind, sr.audio_asset_id
             FROM source_item si JOIN source_item_revision sr ON sr.id = si.current_revision_id
             WHERE sr.audio_asset_id IS NULL ORDER BY 1"
        ),
        [
            "Elsewhere/broken.m4a|malformed|-",
            "Elsewhere/not-audio.flac|unsupported|-"
        ]
    );
    // Claims are this extractor's, and the embedded picture is the cover.
    assert_eq!(
        rig.one(
            "SELECT count(DISTINCT extractor_version), min(extractor_version)
             FROM source_item_facts",
        ),
        format!("1|{}", ritornel_domain::EXTRACTOR_VERSION)
    );
    assert_eq!(
        rig.rows(
            "SELECT json_extract(c.value, '$.name'), json_extract(c.value, '$.value')
             FROM source_item_facts f, json_each(f.claims_json) c
             WHERE json_extract(c.value, '$.identifier') = 1
               AND json_extract(c.value, '$.scope') = 'ReleaseGroup'"
        ),
        ["mb_release_group|99999999-8888-4777-8666-555555555555"]
    );
    assert_eq!(
        rig.one(
            "SELECT p.mime_type, p.width, p.height, rp.source_kind, r.display_image_id = p.id
             FROM image p JOIN revision_image rp ON rp.image_id = p.id, release r"
        ),
        "image/png|8|8|embedded|1"
    );
    // The text search index holds each appearance.
    assert_eq!(
        rig.rows("SELECT title, artist, album FROM search_text WHERE search_text MATCH 'kites' ORDER BY rowid"),
        ["paper kites|moss arcade|tin weather", "paper kites|moss arcade|tin weather"]
    );
    assert_eq!(
        rig.one("SELECT value_json FROM library_setting"),
        format!(
            r#"{{"extractor":{},"resolver":{},"catalog":{}}}"#,
            ritornel_domain::EXTRACTOR_VERSION,
            ritornel_domain::RESOLVER_VERSION,
            ritornel_domain::CATALOG_VERSION
        )
    );
    assert_eq!(
        rig.one("SELECT normalizer_version FROM library_meta WHERE id = 1"),
        ritornel_domain::NORMALIZER_VERSION.to_string()
    );
    // Every row a scan wrote is stamped with the revision that wrote it.
    assert_eq!(
        rig.one(
            "SELECT count(*) FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.rev <> 4"
        ),
        "0"
    );
    assert_eq!(
        rig.one("SELECT count(*) FROM source_item WHERE rev NOT IN (3, 4)"),
        "0"
    );

    let stats = rig.library.stats().unwrap();
    assert_eq!(
        (stats.files, stats.files_unreadable, stats.files_missing),
        (5, 2, 0)
    );
    assert_eq!(
        (stats.recordings, stats.tracks, stats.loose_tracks),
        (2, 3, 1)
    );
    assert_eq!(
        (stats.releases, stats.release_groups, stats.artists),
        (1, 1, 2)
    );
    assert_eq!(
        (
            stats.groups_with_kind,
            stats.groups_with_first_year,
            stats.groups_with_first_year_from_tag
        ),
        (1, 1, 1)
    );
    assert_eq!(
        (
            stats.needs_review,
            stats.unresolved,
            stats.files_with_musicbrainz_id
        ),
        (0, 0, 2)
    );
    assert_eq!(
        (
            stats.images,
            stats.releases_with_cover,
            stats.library_revision
        ),
        (1, 1, 4)
    );
    let named = |counts: &[ritornel_contract::Count]| -> Vec<String> {
        counts
            .iter()
            .map(|count| format!("{} {}", count.name, count.count))
            .collect()
    };
    assert_eq!(named(&stats.codecs), ["flac 1", "mp3 1", "vorbis 1"]);
    assert_eq!(named(&stats.decisions), ["new 2", "tags_duration 1"]);
    assert_eq!(named(&stats.kinds), ["ep 1"]);
    assert_eq!(stats.unreadable_reasons.len(), 2);
}

#[test]
fn a_rescan_with_no_changes_writes_nothing_and_takes_no_library_revision() {
    let mut rig = Rig::new();
    album(&mut rig);
    rig.scan();
    let (revision, before) = (rig.revision(), rig.dump());

    let summary = rig.scan();
    assert_eq!(
        summary,
        ScanSummary {
            files: 5,
            unchanged: 5,
            ..ScanSummary::default()
        }
    );
    assert_eq!(rig.revision(), revision);
    assert_eq!(rig.dump(), before);
    // And again: quiet is quiet however often.
    rig.scan();
    assert_eq!((rig.revision(), rig.dump()), (revision, before));
}

#[test]
fn a_moved_file_keeps_its_item_and_its_binding() {
    let mut rig = Rig::new();
    album(&mut rig);
    rig.scan();
    let before = rig.one(
        "SELECT si.id, a.track_id, a.recording_id FROM source_item si JOIN placement a
                          ON a.source_item_id = si.id WHERE si.provider_key LIKE '%copy.mp3'",
    );
    let root = rig.root();
    std::fs::create_dir_all(root.join("Sorted/Moss Arcade")).unwrap();
    std::fs::rename(
        root.join("Moss Arcade/Tin Weather/copy.mp3"),
        root.join("Sorted/Moss Arcade/02.mp3"),
    )
    .unwrap();

    let summary = rig.scan();
    assert_eq!(
        (
            summary.moved,
            summary.new,
            summary.missing,
            summary.unchanged
        ),
        (1, 0, 0, 4)
    );
    // The same item, re-keyed, with a new revision, and the same assignment
    // row: nothing about the binding was written.
    assert_eq!(
        rig.one(
            "SELECT si.id, a.track_id, a.recording_id FROM source_item si JOIN placement a
                 ON a.source_item_id = si.id
                 WHERE si.provider_key = 'Sorted/Moss Arcade/02.mp3'"
        ),
        before
    );
    assert_eq!(rig.one("SELECT count(*) FROM source_item"), "5");
    assert_eq!(
        rig.rows("SELECT revision_number,
                         json_extract(CAST(zstd_decompress(payload_zstd) AS TEXT), '$.path')
                  FROM source_item_revision
                  WHERE source_item_id = (SELECT id FROM source_item WHERE provider_key LIKE 'Sorted%') ORDER BY 1"),
        ["1|Moss Arcade/Tin Weather/copy.mp3", "2|Sorted/Moss Arcade/02.mp3"]
    );
    assert_eq!(rig.one("SELECT count(*) FROM placement"), "3");
}

#[test]
fn a_file_moved_to_another_root_is_a_new_item_bound_by_the_same_audio() {
    let mut rig = Rig::new();
    album(&mut rig);
    rig.scan();
    let other = rig.add_root("other");
    let to = rig.scratch.path().join("other/Tin Weather/02.flac");
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::rename(
        rig.root()
            .join("Moss Arcade/Tin Weather/02 Paper Kites.flac"),
        &to,
    )
    .unwrap();

    let summary = rig.try_scan(&other, ScanSettings::default()).unwrap();
    assert_eq!((summary.new, summary.moved), (1, 0));
    let summary = rig.scan();
    assert_eq!((summary.missing, summary.unchanged), (1, 4));
    // The old item is missing and keeps its rows. The new one is the same
    // recording, by the same audio, and the asset is one.
    let moved_recording = rig.one(
        "SELECT a.recording_id FROM source_item si
         JOIN source src ON src.id = si.source_id
         JOIN placement a ON a.source_item_id = si.id
         WHERE src.name = 'main' AND si.provider_key LIKE '%02%.flac'",
    );
    assert_eq!(
        rig.rows(
            "SELECT src.name, si.missing_since_ms IS NOT NULL, a.method, a.recording_id,
                    sr.audio_asset_id
             FROM source_item si JOIN source src ON src.id = si.source_id
             JOIN placement a ON a.source_item_id = si.id
             JOIN source_item_revision sr ON sr.id = si.current_revision_id
             WHERE si.provider_key LIKE '%02%.flac' ORDER BY si.id"
        ),
        [
            format!("main|1|new|{moved_recording}|2"),
            format!("other|0|same_audio|{moved_recording}|2"),
        ]
    );
}

#[test]
fn a_copy_is_a_new_item_with_the_same_asset_and_a_second_location() {
    let mut rig = Rig::new();
    album(&mut rig);
    rig.scan();
    rig.put("Backup/02 Paper Kites.flac", "a.flac");
    let summary = rig.scan();
    assert_eq!((summary.new, summary.moved, summary.unchanged), (1, 0, 5));
    assert_eq!(
        rig.rows(
            "WITH locations AS (
               SELECT si.provider_key, si.missing_since_ms, sr.audio_asset_id FROM source_item si
               JOIN source_item_revision sr ON sr.id = si.current_revision_id
               WHERE si.retired_at_ms IS NULL
             )
             SELECT provider_key, missing_since_ms FROM locations WHERE audio_asset_id =
               (SELECT audio_asset_id FROM locations WHERE provider_key LIKE 'Backup%')
             ORDER BY 1"
        ),
        [
            "Backup/02 Paper Kites.flac|-",
            "Moss Arcade/Tin Weather/02 Paper Kites.flac|-"
        ]
    );
    assert_eq!(
        rig.one("SELECT a.method FROM placement a
                 JOIN source_item si ON si.id = a.source_item_id WHERE si.provider_key LIKE 'Backup%'"),
        "same_audio"
    );
    assert_eq!(rig.one("SELECT count(*) FROM recording"), "2");
}

#[test]
fn a_retagged_file_keeps_its_item_and_asset_and_shows_its_new_tags() {
    let mut rig = Rig::new();
    rig.put("Moss Arcade/Tin Weather/02 Paper Kites.flac", "a.flac");
    rig.put("Loose/tone.wav", "a.wav");
    rig.scan();
    let item = "(SELECT id FROM source_item WHERE provider_key LIKE '%Paper Kites.flac')";
    let before = rig.one(&format!(
        "SELECT si.id, sr.audio_asset_id, si.current_recording_id FROM source_item si
         JOIN source_item_revision sr ON sr.id = si.current_revision_id WHERE si.id = {item}"
    ));
    rig.put(
        "Moss Arcade/Tin Weather/02 Paper Kites.flac",
        "a.retagged.flac",
    );

    let summary = rig.scan();
    assert_eq!((summary.changed, summary.new, summary.retired), (1, 0, 0));
    // The same item, asset and recording: the recording was made for this
    // file, and the file keeps it under its new tags.
    assert_eq!(
        rig.one(&format!(
            "SELECT si.id, sr.audio_asset_id, si.current_recording_id FROM source_item si
             JOIN source_item_revision sr ON sr.id = si.current_revision_id WHERE si.id = {item}"
        )),
        before
    );
    assert_eq!(
        rig.one(&format!(
            "SELECT count(*) FROM source_item_revision WHERE source_item_id = {item}"
        )),
        "2"
    );
    assert_eq!(rig.one("SELECT count(*) FROM audio_asset"), "2");
    // Its claims were rebuilt from the new revision, and what it shows
    // follows them.
    assert_eq!(
        rig.rows(&format!(
            "SELECT json_extract(c.value, '$.value'), f.revision_id = si.current_revision_id
             FROM source_item_facts f
             JOIN source_item si ON si.current_revision_id = f.revision_id
             JOIN json_each(f.claims_json) c
             WHERE si.id = {item}
               AND json_extract(c.value, '$.identifier') = 0
               AND json_extract(c.value, '$.name') = 'title'
               AND json_extract(c.value, '$.source') = 'FileTags'"
        )),
        ["Another Name Entirely|1"]
    );
    assert_eq!(
        rig.one(&format!(
            "SELECT count(*)
             FROM source_item_facts f
             JOIN source_item si ON si.current_revision_id = f.revision_id
             JOIN json_each(f.claims_json) c
             WHERE si.id = {item} AND json_extract(c.value, '$.identifier') = 1"
        )),
        "0"
    );
    assert_eq!(
        rig.one(&format!(
            "SELECT ta.display_title, ta.release_id FROM placement a
             JOIN track ta ON ta.id = a.track_id
             WHERE a.source_item_id = {item}"
        )),
        "Another Name Entirely|-"
    );
    assert_eq!(
        rig.one(&format!(
            "SELECT count(*) FROM placement WHERE source_item_id = {item}"
        )),
        "1"
    );
    assert_eq!(
        rig.rows("SELECT rowid FROM search_text WHERE search_text MATCH 'entirely'")
            .len(),
        1
    );
    assert_eq!(
        rig.rows("SELECT rowid FROM search_text WHERE search_text MATCH 'kites'")
            .len(),
        0
    );
}

/// Puts a copy of a fixture there with one byte in its audio changed, near its end.
fn put_damaged(rig: &mut Rig, path: &str, fixture: &str) {
    rig.put(path, fixture);
    let to = rig.root().join(path);
    let mut bytes = std::fs::read(&to).unwrap();
    let at = bytes.len() - 1_500;
    bytes[at] ^= 0xff;
    std::fs::write(&to, bytes).unwrap();
    rig.stamp(&to);
}

#[test]
fn retagged_flac_is_known_without_reading_its_audio() {
    let hash = "SELECT lower(hex(aa.audio_hash)) FROM source_item si
                JOIN source_item_revision sr ON sr.id = si.current_revision_id
                JOIN audio_asset aa ON aa.id = sr.audio_asset_id WHERE si.retired_at_ms IS NULL";
    let mut rig = Rig::new();
    rig.put("Tin Weather/02.flac", "a.flac");
    rig.scan();
    let whole = rig.one(hash);
    // Damage that only a whole read finds shows that there was none.
    put_damaged(&mut rig, "Tin Weather/02.flac", "a.retagged.flac");
    let summary = rig.scan();
    assert_eq!((summary.changed, summary.retired), (1, 0));
    assert_eq!(rig.one(hash), whole);

    // A file first read when damaged is known as whole again once it is.
    let mut rig = Rig::new();
    put_damaged(&mut rig, "Tin Weather/02.flac", "a.flac");
    rig.scan();
    assert_ne!(rig.one(hash), whole);
    rig.put("Tin Weather/02.flac", "a.flac");
    rig.scan();
    assert_eq!(rig.one(hash), whole);
}

#[test]
fn touched_flac_keeps_the_error_its_last_read_had() {
    let read = "SELECT sr.revision_number, sr.audio_asset_id, sr.scan_error_kind
                FROM source_item si JOIN source_item_revision sr ON sr.id = si.current_revision_id";
    let mut rig = Rig::new();
    rig.put("Tin Weather/02.flac", "a.flac");
    let path = rig.root().join("Tin Weather/02.flac");
    // STREAMINFO promises 8,001 samples, and the frames hold 8,000: 500 ms both.
    let mut bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes[24..26], [0x1f, 0x40]);
    bytes[25] += 1;
    std::fs::write(&path, bytes).unwrap();
    rig.stamp(&path);
    rig.scan();
    assert_eq!(rig.one(read), "1|1|io");

    rig.stamp(&path);
    rig.scan();
    assert_eq!(rig.one(read), "2|1|io");
}

#[test]
fn the_same_song_encoded_again_keeps_its_item_with_a_new_asset() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/02.flac", "b.flac");
    rig.put("Tin Weather/elsewhere.flac", "a.retagged.flac");
    rig.scan();
    let before = rig.one("SELECT si.id, a.track_id, a.recording_id FROM source_item si
                          JOIN placement a
                          ON a.source_item_id = si.id WHERE si.provider_key = 'Tin Weather/02.flac'");
    // Other audio under the same song's tags: a re-rip.
    rig.put("Tin Weather/02.flac", "a.m4a");

    let summary = rig.scan();
    assert_eq!((summary.changed, summary.retired, summary.new), (1, 0, 0));
    assert_eq!(
        rig.one(
            "SELECT si.id, a.track_id, a.recording_id FROM source_item si JOIN placement a
                 ON a.source_item_id = si.id
                 WHERE si.provider_key = 'Tin Weather/02.flac' AND si.retired_at_ms IS NULL"
        ),
        before
    );
    // Only this path's location left the old asset.
    assert_eq!(
        rig.rows(
            "SELECT aa.codec, (SELECT count(*) FROM source_item si
                    JOIN source_item_revision sr ON sr.id = si.current_revision_id
                    WHERE si.retired_at_ms IS NULL AND sr.audio_asset_id = aa.id)
                  FROM audio_asset aa ORDER BY aa.id"
        ),
        ["flac|0", "flac|1", "aac|1"]
    );
    assert_eq!(
        rig.one("SELECT count(*), sum(retired_at_ms IS NOT NULL) FROM source_item"),
        "2|0"
    );
}

#[test]
fn a_different_song_saved_over_an_old_file_name_gets_a_new_source_item() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/02.flac", "b.flac");
    rig.scan();
    let old = rig.one(
        "SELECT si.id, a.track_id, a.recording_id FROM source_item si JOIN placement a
                       ON a.source_item_id = si.id",
    );
    rig.put("Tin Weather/02.flac", "a.retagged.flac");

    let summary = rig.scan();
    assert_eq!((summary.retired, summary.changed, summary.new), (1, 0, 0));
    // The old item is retired with its assignment, and a new item has the
    // path and a recording of its own.
    assert_eq!(
        rig.rows(
            "SELECT si.provider_key, si.retired_at_ms IS NOT NULL, r.display_title
             FROM source_item si JOIN placement a ON a.source_item_id = si.id
             JOIN recording r ON r.id = a.recording_id ORDER BY si.id"
        ),
        [
            "Tin Weather/02.flac|1|Paper Kites",
            "Tin Weather/02.flac|0|Another Name Entirely"
        ]
    );
    assert_eq!(
        rig.one(
            "SELECT si.id, a.track_id, a.recording_id FROM source_item si JOIN placement a
                        ON a.source_item_id = si.id WHERE si.retired_at_ms IS NOT NULL"
        ),
        old
    );
    assert_eq!(
        rig.one(
            "SELECT count(*) FROM source_item si
                 JOIN source_item_revision sr ON sr.id = si.current_revision_id
                 WHERE si.retired_at_ms IS NULL AND sr.audio_asset_id IS NOT NULL"
        ),
        "1"
    );
    // And then nothing: the next scan is quiet.
    let revision = rig.revision();
    rig.scan();
    assert_eq!(rig.revision(), revision);
}

#[test]
fn a_moved_file_keeps_its_item_when_other_audio_takes_its_old_path() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/02.flac", "b.flac");
    rig.scan();
    let before = rig.one(
        "SELECT si.id, a.track_id, a.recording_id FROM source_item si JOIN placement a
                          ON a.source_item_id = si.id",
    );
    let root = rig.root();
    std::fs::rename(
        root.join("Tin Weather/02.flac"),
        root.join("Tin Weather/moved.flac"),
    )
    .unwrap();
    rig.put("Tin Weather/02.flac", "a.retagged.flac");

    let summary = rig.scan();
    assert_eq!(
        (summary.moved, summary.new, summary.retired, summary.changed),
        (1, 1, 0, 0)
    );
    // The item followed its file, with the same assignment, and its
    // revisions say where it has been.
    assert_eq!(
        rig.one(
            "SELECT si.id, a.track_id, a.recording_id FROM source_item si JOIN placement a
                 ON a.source_item_id = si.id
                 WHERE si.provider_key = 'Tin Weather/moved.flac'"
        ),
        before
    );
    assert_eq!(
        rig.rows(
            "SELECT si.id, sr.revision_number,
                    json_extract(CAST(zstd_decompress(sr.payload_zstd) AS TEXT), '$.path')
             FROM source_item_revision sr JOIN source_item si ON si.id = sr.source_item_id
             ORDER BY si.id, sr.revision_number"
        ),
        [
            "1|1|Tin Weather/02.flac",
            "1|2|Tin Weather/moved.flac",
            "2|1|Tin Weather/02.flac"
        ]
    );
    // The audio now at the old path is a new item of its own, and nothing
    // was retired.
    assert_eq!(
        rig.rows(
            "SELECT si.provider_key, si.retired_at_ms IS NOT NULL, r.display_title
             FROM source_item si JOIN placement a ON a.source_item_id = si.id
             JOIN recording r ON r.id = a.recording_id ORDER BY si.id"
        ),
        [
            "Tin Weather/moved.flac|0|Paper Kites",
            "Tin Weather/02.flac|0|Another Name Entirely"
        ]
    );
    // And then nothing: the next scan is quiet.
    let revision = rig.revision();
    rig.scan();
    assert_eq!(rig.revision(), revision);
}

#[test]
fn a_file_copied_twice_with_its_own_gone_moves_to_neither_copy() {
    // However the paths sort, and whichever step reads each copy.
    for (first, second) in [
        ("A Copy/02.flac", "Z Copy/02.flac"),
        ("Tin Weather/one.flac", "Tin Weather/two.flac"),
    ] {
        let mut rig = Rig::new();
        rig.put("Tin Weather/02.flac", "b.flac");
        rig.scan();
        let item = rig.one("SELECT id FROM source_item");
        let root = rig.root();
        for copy in [first, second] {
            std::fs::create_dir_all(root.join(copy).parent().unwrap()).unwrap();
            std::fs::copy(root.join("Tin Weather/02.flac"), root.join(copy)).unwrap();
        }
        std::fs::remove_file(root.join("Tin Weather/02.flac")).unwrap();

        let source = rig.main.clone();
        let settings = ScanSettings {
            batch_files: 1,
            ..ScanSettings::default()
        };
        let summary = rig.try_scan(&source, settings).unwrap();
        assert_eq!(
            (summary.moved, summary.new, summary.missing),
            (0, 2, 1),
            "{first} and {second}"
        );
        // The item stays where it was, missing, with what it had: neither
        // copy takes it.
        assert_eq!(
            rig.rows(
                "SELECT id, provider_key, missing_since_ms IS NOT NULL FROM source_item
                 WHERE retired_at_ms IS NULL ORDER BY id"
            ),
            [
                format!("{item}|Tin Weather/02.flac|1"),
                format!("{}|{first}|0", item.parse::<i64>().unwrap() + 1),
                format!("{}|{second}|0", item.parse::<i64>().unwrap() + 2),
            ]
        );
        assert_eq!(
            rig.one(&format!(
                "SELECT count(*) FROM source_item_revision WHERE source_item_id = {item}"
            )),
            "1"
        );
        // And then nothing: the next scan is quiet.
        let revision = rig.revision();
        rig.scan();
        assert_eq!(rig.revision(), revision);
    }
}

#[test]
fn copies_either_side_of_a_path_other_audio_took_are_both_new() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/02.flac", "b.flac");
    rig.scan();
    let item = rig.one("SELECT id FROM source_item");
    // Other audio takes the item's path, and its own audio is at two new
    // paths, one that sorts before it and one after. The known path is read
    // first, so that both are known to have the audio of an item whose file
    // left its path.
    for copy in ["A Copy/02.flac", "Z Copy/02.flac"] {
        rig.put(copy, "b.flac");
    }
    rig.put("Tin Weather/02.flac", "a.retagged.flac");

    let summary = rig.scan();
    assert_eq!((summary.moved, summary.new), (0, 2));
    // The path's new audio is judged as replaced audio, as with no copy
    // anywhere, and neither copy took the item.
    assert_eq!(
        rig.one(&format!(
            "SELECT count(*) FROM source_item WHERE provider_key LIKE '% Copy/02.flac' AND id = {item}"
        )),
        "0"
    );
    assert_eq!(
        rig.rows(
            "SELECT provider_key FROM source_item WHERE retired_at_ms IS NULL ORDER BY provider_key"
        ),
        ["A Copy/02.flac", "Tin Weather/02.flac", "Z Copy/02.flac"]
    );
}

/// Every item, with where it is, its audio and the song it is bound to.
fn every_item(rig: &Rig) -> Vec<String> {
    rig.rows(
        "SELECT si.id, si.provider_key, si.missing_since_ms IS NOT NULL,
                si.retired_at_ms IS NOT NULL, sr.audio_asset_id, a.recording_id
         FROM source_item si
         JOIN source_item_revision sr ON sr.id = si.current_revision_id
         LEFT JOIN placement a ON a.source_item_id = si.id
         ORDER BY si.id",
    )
}

/// Cuts a scan of `after` off after each of its steps in turn, takes it up
/// again, and holds what it leaves to what one not cut off leaves.
fn cut_off_anywhere(before: &[(&str, &str)], after: &[(&str, Option<&str>)], batch_files: usize) {
    let changed = || {
        let mut rig = Rig::new();
        for (path, fixture) in before {
            rig.put(path, fixture);
        }
        rig.scan();
        for (path, fixture) in after {
            match fixture {
                Some(fixture) => rig.put(path, fixture),
                None => std::fs::remove_file(rig.root().join(path)).unwrap(),
            }
        }
        rig
    };
    let settings = ScanSettings {
        batch_files,
        ..ScanSettings::default()
    };
    let mut whole = changed();
    let source = whole.main.clone();
    let summary = whole.try_scan(&source, settings).unwrap();
    for step in 1.. {
        let mut rig = changed();
        let source = rig.main.clone();
        let cut_off = ScanSettings {
            fail_after_step: Some(step),
            ..settings
        };
        match rig.try_scan(&source, cut_off) {
            Err(Error::FailPoint) => {}
            // The scan has no such step.
            done => {
                done.unwrap();
                assert!(step > 2, "the scan is cut off somewhere");
                return;
            }
        }
        let resumed = rig.resume(settings).unwrap();
        assert_eq!(every_item(&rig), every_item(&whole), "after step {step}");
        assert_eq!(
            (resumed.moved, resumed.new, resumed.retired),
            (summary.moved, summary.new, summary.retired),
            "after step {step}"
        );
    }
}

#[test]
fn a_scan_cut_off_among_unclear_moves_settles_them_as_one_that_was_not() {
    // A file's audio is at a known path and at a new one, its own path gone:
    // neither takes its item, though once the new one is recorded the known
    // one is the only file left with it.
    cut_off_anywhere(
        &[("A/01.flac", "a.flac"), ("B/01.flac", "b.flac")],
        &[
            ("A/01.flac", None),
            ("B/01.flac", Some("a.flac")),
            ("C/01.flac", Some("a.flac")),
        ],
        1,
    );
    // Two items have the audio that is now at a third's path, and another's
    // file moved onto the path of one of them, whose item is retired: the
    // other is then the only one left with it.
    cut_off_anywhere(
        &[
            ("X/01.flac", "a.flac"),
            ("Y/01.flac", "a.flac"),
            ("R/01.flac", "b.flac"),
            ("Z/01.flac", "g2.flac"),
        ],
        &[
            ("X/01.flac", Some("g2.flac")),
            ("Y/01.flac", None),
            ("Z/01.flac", None),
            ("R/01.flac", Some("a.flac")),
        ],
        1,
    );
    // Files replaced by other songs, by the same song again, and by each
    // other's copies, recorded one group at a time.
    cut_off_anywhere(
        &[
            ("A/01.flac", "a.flac"),
            ("B/01.flac", "b.flac"),
            ("C/01.flac", "g2.flac"),
            ("D/01.mp3", "a.mp3"),
        ],
        &[
            ("A/01.flac", Some("b.flac")),
            ("B/01.flac", Some("b.compilation.flac")),
            ("C/01.flac", Some("a.retagged.flac")),
            ("D/01.mp3", Some("a.retagged.mp3")),
        ],
        1,
    );
    // Two copies at new paths, beside a move that is clear.
    cut_off_anywhere(
        &[("A/01.flac", "a.flac"), ("B/01.flac", "b.flac")],
        &[
            ("A/01.flac", None),
            ("C/01.flac", Some("a.flac")),
            ("D/01.flac", Some("a.flac")),
            ("B/01.flac", None),
            ("E/01.flac", Some("b.flac")),
        ],
        1,
    );
}

/// A WAV of its own audio for each `n`.
fn wav(n: u8) -> Vec<u8> {
    let samples: Vec<u8> = (0..800_u16)
        .flat_map(|at| [n, at.to_le_bytes()[0]])
        .collect();
    let mut bytes = b"RIFF".to_vec();
    let size = |len: usize| u32::try_from(len).unwrap().to_le_bytes();
    bytes.extend(size(36 + samples.len()));
    bytes.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    bytes.extend(8000_u32.to_le_bytes());
    bytes.extend(16000_u32.to_le_bytes());
    bytes.extend(b"\x02\0\x10\0data");
    bytes.extend(size(samples.len()));
    bytes.extend(samples);
    bytes
}

/// A rig with a scanned folder of seven files, renamed since.
fn renamed_folder() -> Rig {
    let mut rig = Rig::new();
    let root = rig.root();
    std::fs::create_dir_all(root.join("Old")).unwrap();
    for n in 1..=7 {
        std::fs::write(root.join(format!("Old/{n}.wav")), wav(n)).unwrap();
    }
    assert_eq!(rig.scan().new, 7);
    std::fs::rename(root.join("Old"), root.join("New")).unwrap();
    rig
}

#[test]
fn a_renamed_folder_is_recorded_in_batches_and_holds_no_more_than_it_may() {
    // Held whole, in part, and by their paths alone.
    for staged_bytes in [64 << 20, 2_000, 0] {
        let mut rig = renamed_folder();
        let items = rig.rows("SELECT id FROM source_item ORDER BY id");
        let from = rig.revision();
        let source = rig.main.clone();
        let settings = ScanSettings {
            batch_files: 3,
            staged_bytes,
            ..ScanSettings::default()
        };
        let summary = rig.try_scan(&source, settings).unwrap();
        assert_eq!((summary.moved, summary.new, summary.missing), (7, 0, 0));
        assert_eq!(
            rig.rows("SELECT id FROM source_item ORDER BY id"),
            items,
            "each kept its item"
        );
        assert_eq!(
            rig.rows(&format!(
                "SELECT count(*) FROM source_item_revision WHERE rev > {from}
                 GROUP BY rev ORDER BY rev"
            )),
            ["3", "3", "1"]
        );
        assert_eq!(
            rig.one("SELECT count(*) FROM source_item WHERE provider_key NOT LIKE 'New/%'"),
            "0"
        );
        assert_eq!(rig.scan().unchanged, 7);
    }
}

/// Scans a folder whose files were renamed, holding none of what is read,
/// and runs `edit` once every file is read and before any move is recorded.
fn edited_before_its_move(rig: &mut Rig, edit: impl FnOnce(&mut Rig)) -> ScanSummary {
    let settings = ScanSettings {
        batch_files: 100,
        staged_bytes: 0,
        ..ScanSettings::default()
    };
    let new = NewJob {
        kind: "scan",
        dedupe_key: rig.main.name.clone(),
        target_kind: "source",
        target: rig.main.public_id,
        params_json: "{}".to_owned(),
        session: None,
    };
    let command = rig.command();
    rig.server.start_job(command, "library.scan", new).unwrap();
    let job = rig.server.claim_job(id(0xcc)).unwrap().unwrap();
    let row = job.id;
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut run = crate::ScanRun::open(job, &rig.server, &rig.library, settings).unwrap();
    // The walk, and the read of every file.
    for _ in 0..2 {
        assert!(run.prepare(&stop, &mut |_| {}).unwrap());
        assert_eq!(run.commit(&rig.library).unwrap(), None);
    }
    edit(rig);
    let summary = loop {
        assert!(run.prepare(&stop, &mut |_| {}).unwrap());
        if let Some(summary) = run.commit(&rig.library).unwrap() {
            break summary;
        }
    };
    let skipped = run.take_items();
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    assert_eq!(skipped[0].1, "skipped");
    rig.server
        .finish_job(row, JobState::Succeeded, None)
        .unwrap();
    summary
}

#[test]
fn a_file_changed_before_its_move_is_recorded_is_left_to_the_next_scan() {
    let mut rig = renamed_folder();
    let summary = edited_before_its_move(&mut rig, |rig| {
        std::fs::write(rig.root().join("New/4.wav"), wav(40)).unwrap();
    });
    // Its item is where it was, and not taken for gone.
    assert_eq!((summary.moved, summary.new, summary.missing), (6, 0, 0));
    let item = "SELECT provider_key, missing_since_ms IS NOT NULL FROM source_item
                WHERE provider_key LIKE 'Old/%'";
    assert_eq!(rig.rows(item), ["Old/4.wav|0"]);
    // The next scan finds the file as it is now.
    let summary = rig.scan();
    assert_eq!((summary.moved, summary.new, summary.missing), (0, 1, 1));
    assert_eq!(rig.rows(item), ["Old/4.wav|1"]);
}

#[test]
fn a_file_retagged_before_its_move_is_recorded_is_left_to_the_next_scan() {
    let mut rig = Rig::new();
    rig.put("Old/01.flac", "a.flac");
    rig.scan();
    let rename = |rig: &Rig| {
        std::fs::rename(rig.root().join("Old"), rig.root().join("New")).unwrap();
    };
    rename(&rig);
    // The same audio under other tags: another size and time.
    let summary = edited_before_its_move(&mut rig, |rig| {
        rig.put("New/01.flac", "a.retagged.flac");
    });
    assert_eq!((summary.moved, summary.new, summary.missing), (0, 0, 0));
    let item = "SELECT id, provider_key, missing_since_ms IS NOT NULL FROM source_item";
    assert_eq!(rig.rows(item), ["1|Old/01.flac|0"]);
    // The next scan moves it, with the size and time of what it read.
    assert_eq!(rig.scan().moved, 1);
    assert_eq!(rig.rows(item), ["1|New/01.flac|0"]);
    let file = std::fs::metadata(rig.root().join("New/01.flac")).unwrap();
    assert_eq!(
        rig.one("SELECT size_bytes, mtime_ms FROM source_item"),
        format!("{}|{}", file.len(), crate::walk::mtime_ms(&file))
    );
    assert_eq!(rig.scan().unchanged, 1);

    // One whose time alone changed is not what was read either.
    std::fs::rename(rig.root().join("New"), rig.root().join("Old")).unwrap();
    let summary = edited_before_its_move(&mut rig, |rig| {
        let file = rig.root().join("Old/01.flac");
        rig.stamp(&file);
    });
    assert_eq!((summary.moved, summary.missing), (0, 0));
    assert_eq!(rig.scan().moved, 1);
}

/// A rig of five scanned files, each with other audio at its path since,
/// and a sixth whose audio is at one more path and at a new one.
fn replaced_files() -> Rig {
    let mut rig = Rig::new();
    let root = rig.root();
    std::fs::create_dir_all(root.join("Gone")).unwrap();
    for n in 1..=5 {
        std::fs::write(root.join(format!("{n}.wav")), wav(n)).unwrap();
    }
    rig.put("6.flac", "b.flac");
    rig.put("Gone/01.flac", "a.flac");
    assert_eq!(rig.scan().new, 7);
    for n in 1..=5 {
        let path = root.join(format!("{n}.wav"));
        std::fs::write(&path, wav(n + 100)).unwrap();
        rig.stamp(&path);
    }
    std::fs::remove_file(root.join("Gone/01.flac")).unwrap();
    rig.put("6.flac", "a.flac");
    rig.put("7.flac", "a.flac");
    rig
}

#[test]
fn replaced_files_are_judged_together_and_recorded_in_batches() {
    for staged_bytes in [64 << 20, 0] {
        let mut rig = replaced_files();
        let from = rig.revision();
        let source = rig.main.clone();
        let settings = ScanSettings {
            batch_files: 2,
            staged_bytes,
            ..ScanSettings::default()
        };
        let summary = rig.try_scan(&source, settings).unwrap();
        assert_eq!((summary.moved, summary.new, summary.missing), (0, 1, 1));
        assert_eq!(summary.changed + summary.retired, 6);
        // The copy at the new path goes with the one at the known path.
        assert_eq!(
            rig.rows(&format!(
                "SELECT count(*) FROM source_item_revision WHERE rev > {from}
                 GROUP BY rev ORDER BY rev"
            )),
            ["2", "2", "2", "1"]
        );
        assert_eq!(rig.scan().unchanged, 7);
    }
}

#[test]
fn a_scan_cut_off_among_replaced_files_keeps_what_was_judged_of_the_rest() {
    let settings = ScanSettings {
        batch_files: 2,
        ..ScanSettings::default()
    };
    let mut rig = replaced_files();
    let source = rig.main.clone();
    // The first step marks the file that is gone, and the second records
    // the first of the replaced files.
    let cut_off = ScanSettings {
        fail_after_step: Some(2),
        ..settings
    };
    assert!(matches!(
        rig.try_scan(&source, cut_off),
        Err(Error::FailPoint)
    ));
    assert_eq!(
        rig.one(
            "SELECT json_type(result_json, '$.counts'), json_type(result_json, '$.checkpoint')
         FROM library_revision WHERE method = 'scan.step' ORDER BY rev DESC LIMIT 1"
        ),
        "object|-"
    );
    // Reverse the outstanding judgments in the durable job checkpoint. Recovery
    // must use those judgments even though some files have already been recorded.
    rig.server
        .transact(|tx, _, _| {
            let changed = tx.execute(
                "UPDATE job SET checkpoint_json = replace(checkpoint_json,
                 '\"kept\":false', '\"kept\":true')
             WHERE state = 'running' AND checkpoint_json LIKE '%\"kept\":false%'",
                [],
            )?;
            assert_eq!(changed, 1);
            Ok(())
        })
        .unwrap();
    let retired = "SELECT count(*) FROM source_item
                   WHERE retired_at_ms IS NOT NULL AND provider_key LIKE '%.wav'";
    rig.resume(settings).unwrap();
    assert_eq!(rig.one(retired), "0");
    assert_eq!(rig.scan().unchanged, 7);
}

#[test]
fn a_folder_image_too_large_to_read_leaves_a_rescan_quiet() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "b.flac");
    let image = rig.root().join("Tin Weather/cover.jpg");
    std::fs::write(&image, b"a small picture").unwrap();
    rig.scan();
    let pictures = "SELECT count(*) FROM revision_image rp
                    JOIN source_item si ON si.current_revision_id = rp.revision_id";
    assert_eq!(rig.one(pictures), "1");
    // It grows past what a picture may be: the file is read again without
    // it, once.
    let file = std::fs::File::options().write(true).open(&image).unwrap();
    file.set_len(crate::media::MAX_PICTURE_BYTES as u64 + 1)
        .unwrap();
    drop(file);
    assert_eq!(rig.scan().changed, 1);
    assert_eq!(rig.one(pictures), "0");
    let revision = rig.revision();
    let summary = rig.scan();
    assert_eq!((summary.unchanged, summary.changed), (1, 0));
    assert_eq!(rig.revision(), revision);
}

#[test]
fn files_each_renamed_into_the_next_ones_place_keep_their_items() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "a.flac");
    rig.put("Tin Weather/02.flac", "b.flac");
    rig.put("Tin Weather/03.mp3", "a.mp3");
    rig.scan();
    let items = |rig: &Rig| {
        rig.rows(
            "SELECT si.id, si.provider_key, sr.audio_asset_id FROM source_item si
             JOIN source_item_revision sr ON sr.id = si.current_revision_id ORDER BY si.id",
        )
    };
    let before = items(&rig);
    // Each moves up one, the last first: 03 to 04, 02 to 03, 01 to 02.
    let root = rig.root().join("Tin Weather");
    std::fs::rename(root.join("03.mp3"), root.join("04.mp3")).unwrap();
    std::fs::rename(root.join("02.flac"), root.join("03.mp3")).unwrap();
    std::fs::rename(root.join("01.flac"), root.join("02.flac")).unwrap();

    let summary = rig.scan();
    assert_eq!(
        (summary.moved, summary.new, summary.retired, summary.missing),
        (3, 0, 0, 0)
    );
    let after = items(&rig);
    let renamed = |row: &String, from: &str, to: &str| row.replace(from, to);
    assert_eq!(
        after,
        [
            renamed(&before[0], "01.flac", "02.flac"),
            renamed(&before[1], "02.flac", "03.mp3"),
            renamed(&before[2], "03.mp3", "04.mp3"),
        ]
    );
}

/// Each live item's ID, path, audio and current track, by ID.
fn bound_items(rig: &Rig) -> Vec<String> {
    rig.rows(
        "SELECT si.id, si.provider_key, sr.audio_asset_id, a.track_id FROM source_item si
         JOIN source_item_revision sr ON sr.id = si.current_revision_id
         LEFT JOIN placement a ON a.source_item_id = si.id
         WHERE si.retired_at_ms IS NULL ORDER BY si.id",
    )
}

#[test]
fn files_that_swap_paths_or_move_round_a_ring_keep_their_items() {
    for ring in [2, 3] {
        let mut rig = Rig::new();
        let files = [
            ("01.flac", "a.flac"),
            ("02.flac", "b.flac"),
            ("03.mp3", "a.mp3"),
        ];
        for (file, fixture) in &files[..ring] {
            rig.put(&format!("Tin Weather/{file}"), fixture);
        }
        rig.scan();
        let before = bound_items(&rig);
        // Each file takes the next one's path, and the last the first's.
        let root = rig.root().join("Tin Weather");
        let aside = rig.scratch.path().join("aside");
        std::fs::rename(root.join(files[ring - 1].0), &aside).unwrap();
        for at in (1..ring).rev() {
            std::fs::rename(root.join(files[at - 1].0), root.join(files[at].0)).unwrap();
        }
        std::fs::rename(&aside, root.join(files[0].0)).unwrap();

        let summary = rig.scan();
        assert_eq!(
            (
                summary.moved,
                summary.new,
                summary.retired,
                summary.changed,
                summary.missing
            ),
            (ring as u64, 0, 0, 0, 0),
            "{ring}"
        );
        // The same items and bindings, each at the next path.
        let path = |row: &String| row.split('|').nth(1).unwrap().to_owned();
        let expected: Vec<String> = (0..ring)
            .map(|at| before[at].replace(&path(&before[at]), &path(&before[(at + 1) % ring])))
            .collect();
        assert_eq!(bound_items(&rig), expected, "{ring}");
        assert_eq!(
            rig.one("SELECT count(*) FROM source_item"),
            ring.to_string()
        );
        // And then nothing: the next scan is quiet.
        let revision = rig.revision();
        rig.scan();
        assert_eq!(rig.revision(), revision, "{ring}");
    }
}

#[test]
fn a_file_moved_onto_another_files_path_keeps_its_item_and_retires_the_other() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "a.flac");
    rig.put("Tin Weather/02.flac", "b.flac");
    rig.scan();
    let before = bound_items(&rig);
    // 02 is moved onto 01, in its place.
    let root = rig.root().join("Tin Weather");
    std::fs::rename(root.join("02.flac"), root.join("01.flac")).unwrap();

    let summary = rig.scan();
    assert_eq!(
        (
            summary.moved,
            summary.new,
            summary.retired,
            summary.changed,
            summary.missing
        ),
        (1, 0, 1, 0, 0)
    );
    // The moved file's item is at 01 with its binding. The item whose file
    // it replaced is retired, with everything it had.
    assert_eq!(
        bound_items(&rig),
        [before[1].replace("Tin Weather/02.flac", "Tin Weather/01.flac")]
    );
    assert_eq!(
        rig.rows(
            "SELECT si.id, si.provider_key, si.missing_since_ms IS NULL, a.track_id
             FROM source_item si JOIN placement a ON a.source_item_id = si.id
             WHERE si.retired_at_ms IS NOT NULL"
        ),
        [{
            let row: Vec<&str> = before[0].split('|').collect();
            format!("{}|{}|1|{}", row[0], row[1], row[3])
        }]
    );
    let revision = rig.revision();
    rig.scan();
    assert_eq!(rig.revision(), revision);
}

#[test]
fn a_file_moved_onto_a_path_and_new_audio_at_its_own_keep_apart() {
    for unreadable_first in [false, true] {
        let mut rig = Rig::new();
        let first = if unreadable_first {
            "not-audio.flac"
        } else {
            "a.flac"
        };
        rig.put("Tin Weather/01.flac", first);
        rig.put("Tin Weather/02.flac", "b.flac");
        rig.scan();
        let before = bound_items(&rig);
        // 02 is moved onto 01, and other audio is put where 02 was.
        let root = rig.root().join("Tin Weather");
        std::fs::rename(root.join("02.flac"), root.join("01.flac")).unwrap();
        rig.put("Tin Weather/02.flac", "a.retagged.opus");

        let summary = rig.scan();
        assert_eq!(
            (summary.moved, summary.new, summary.retired, summary.missing),
            (1, 1, 1, 0),
            "{unreadable_first}"
        );
        // 02's item followed its file, 01's is retired, and the audio at
        // 02 is an item of its own.
        let after = bound_items(&rig);
        assert_eq!(
            after[0],
            before[1].replace("Tin Weather/02.flac", "Tin Weather/01.flac"),
            "{unreadable_first}"
        );
        assert_eq!(after.len(), 2, "{unreadable_first}");
        assert!(
            after[1].contains("|Tin Weather/02.flac|"),
            "{unreadable_first}"
        );
        assert_eq!(
            rig.one(&format!(
                "SELECT retired_at_ms IS NOT NULL FROM source_item WHERE id = {}",
                before[0].split('|').next().unwrap()
            )),
            "1"
        );
        let revision = rig.revision();
        rig.scan();
        assert_eq!(rig.revision(), revision, "{unreadable_first}");
    }
}

#[test]
fn an_item_whose_audio_is_now_at_two_known_paths_follows_neither() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "a.flac");
    rig.put("Tin Weather/02.flac", "b.flac");
    rig.put("Tin Weather/03.flac", "b.no-artist.flac");
    rig.scan();
    let first = rig.one("SELECT id FROM source_item WHERE provider_key = 'Tin Weather/01.flac'");
    // 01 is moved onto 02, and a copy of it is put over 03: which one the
    // item went to is not known, whatever order they are read in.
    let root = rig.root().join("Tin Weather");
    std::fs::copy(root.join("01.flac"), root.join("03.flac")).unwrap();
    std::fs::rename(root.join("01.flac"), root.join("02.flac")).unwrap();

    let summary = rig.scan();
    assert_eq!((summary.moved, summary.missing), (0, 1));
    assert_eq!(
        rig.one(&format!(
            "SELECT provider_key, missing_since_ms IS NOT NULL, retired_at_ms IS NULL
             FROM source_item WHERE id = {first}"
        )),
        "Tin Weather/01.flac|1|1"
    );
}

#[test]
fn a_swap_cut_off_after_its_moves_are_written_keeps_its_items_and_its_counts() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "a.flac");
    rig.put("Tin Weather/02.flac", "b.flac");
    rig.scan();
    let before = bound_items(&rig);
    let root = rig.root().join("Tin Weather");
    let aside = rig.scratch.path().join("aside");
    std::fs::rename(root.join("01.flac"), &aside).unwrap();
    std::fs::rename(root.join("02.flac"), root.join("01.flac")).unwrap();
    std::fs::rename(&aside, root.join("02.flac")).unwrap();
    // Both files are read with nothing to write, so the moves are the
    // first step.
    let source = rig.main.clone();
    let settings = ScanSettings {
        fail_after_step: Some(1),
        ..ScanSettings::default()
    };
    assert!(matches!(
        rig.try_scan(&source, settings),
        Err(Error::FailPoint)
    ));
    let resumed = rig.resume(ScanSettings::default()).unwrap();
    assert_eq!((resumed.moved, resumed.retired, resumed.new), (2, 0, 0));
    let path = |row: &String| row.split('|').nth(1).unwrap().to_owned();
    assert_eq!(
        bound_items(&rig),
        [
            before[0].replace(&path(&before[0]), &path(&before[1])),
            before[1].replace(&path(&before[1]), &path(&before[0])),
        ]
    );
}

#[test]
fn a_file_that_vanishes_is_marked_missing_and_reclaims_its_rows_when_it_returns() {
    let mut rig = Rig::new();
    album(&mut rig);
    rig.scan();
    let path = rig.root().join("Moss Arcade/Tin Weather/copy.mp3");
    let kept = rig.scratch.path().join("kept.mp3");
    std::fs::rename(&path, &kept).unwrap();
    let rows = "SELECT si.id, si.current_revision_id, a.track_id FROM source_item si
                JOIN placement a ON a.source_item_id = si.id
                WHERE si.provider_key LIKE '%copy.mp3'";
    let before = rig.one(rows);

    let summary = rig.scan();
    assert_eq!((summary.missing, summary.unchanged), (1, 4));
    assert_eq!(
        rig.one("SELECT count(*) FROM source_item WHERE missing_since_ms IS NOT NULL"),
        "1"
    );
    assert_eq!(rig.one(rows), before);
    assert_eq!(rig.library.stats().unwrap().files_missing, 1);
    // Still gone: nothing more to say.
    let revision = rig.revision();
    assert_eq!(rig.scan().missing, 0);
    assert_eq!(rig.revision(), revision);

    std::fs::rename(&kept, &path).unwrap();
    let summary = rig.scan();
    assert_eq!((summary.returned, summary.new, summary.changed), (1, 0, 0));
    assert_eq!(
        rig.one("SELECT count(*) FROM source_item WHERE missing_since_ms IS NOT NULL"),
        "0"
    );
    assert_eq!(rig.one(rows), before);
}

#[test]
fn a_file_that_goes_or_returns_tells_catalog_changes_at_once() {
    use ritornel_contract::LibraryChange::{Membership, Metadata};

    let mut rig = Rig::new();
    album(&mut rig);
    rig.scan();
    let told = crate::testing::told(&rig.library);
    let path = rig.root().join("Moss Arcade/Tin Weather/copy.mp3");
    let kept = rig.scratch.path().join("kept.mp3");
    for (from, to) in [(&path, &kept), (&kept, &path)] {
        std::fs::rename(from, to).unwrap();
        rig.scan();
        let steps: Vec<_> = told
            .since()
            .into_iter()
            .filter(|(method, changed)| *method == "scan.step" && !changed.is_empty())
            .collect();
        assert_eq!(steps, [("scan.step", vec![Membership, Metadata])]);
    }
}

#[test]
fn a_folder_that_cannot_be_read_is_passed_over_and_its_files_are_not_taken_for_gone() {
    use crate::platform::set_listable;
    let mut rig = Rig::new();
    album(&mut rig);
    let lost = rig.root().join("lost+found");
    std::fs::create_dir(&lost).unwrap();
    // As a disk's `lost+found` is.
    set_listable(&lost, false);
    // The rest of the root is scanned.
    assert_eq!(rig.scan().files, 5);

    // A folder of known files closed since: they are not missing.
    let album = rig.root().join("Moss Arcade");
    set_listable(&album, false);
    let summary = rig.scan();
    set_listable(&album, true);
    set_listable(&lost, true);
    assert_eq!((summary.files, summary.missing), (3, 0));
    assert_eq!(
        rig.one("SELECT count(*) FROM source_item WHERE missing_since_ms IS NOT NULL"),
        "0"
    );
    assert_eq!(rig.scan().unchanged, 5);
}

#[test]
fn a_linked_file_the_walk_cannot_describe_is_not_taken_for_gone() {
    use crate::platform::{link_file, set_listable};
    let mut rig = Rig::new();
    album(&mut rig);
    // A file kept outside the root, linked from a folder inside it.
    let kept = rig.scratch.path().join("kept");
    rig.put_at(&kept.join("song.flac"), "a.flac");
    std::fs::create_dir_all(rig.root().join("Linked")).unwrap();
    link_file(
        &kept.join("song.flac"),
        &rig.root().join("Linked/song.flac"),
    );
    rig.put("Linked/beside.flac", "a.mp3");
    assert_eq!(rig.scan().files, 7);

    // Where the link leads can no longer be read. Where the system then
    // says no, the folder is one that cannot be read; where it still
    // describes the file, it is there. Either way nothing is missing.
    set_listable(&kept, false);
    let summary = rig.scan();
    set_listable(&kept, true);
    assert_eq!(summary.missing, 0);
    assert_eq!(
        rig.one("SELECT count(*) FROM source_item WHERE missing_since_ms IS NOT NULL"),
        "0"
    );
    assert_eq!(rig.scan().unchanged, 7);
}

#[test]
fn a_root_that_is_unreachable_or_empty_fails_the_scan_and_marks_nothing_missing() {
    let mut rig = Rig::new();
    album(&mut rig);
    rig.scan();
    let (revision, before) = (rig.revision(), rig.dump());
    let (root, away) = (rig.root(), rig.scratch.path().join("unmounted"));
    std::fs::rename(&root, &away).unwrap();
    let main = rig.main.clone();

    // Not there; there and empty; there with only what macOS leaves at an
    // unmounted share's mount point; there with no audio at all.
    for step in 0..4 {
        match step {
            1 => std::fs::create_dir(&root).unwrap(),
            2 => std::fs::write(root.join(".DS_Store"), b"Bud1").unwrap(),
            3 => std::fs::write(root.join("notes.txt"), b"not audio").unwrap(),
            _ => {}
        }
        let refused = rig.try_scan(&main, ScanSettings::default());
        assert!(
            matches!(&refused, Err(Error::RootOffline { path }) if *path == root),
            "{refused:?}"
        );
        assert_eq!((rig.revision(), rig.dump()), (revision, before.clone()));
    }
    let failed = rig.server.jobs(1).unwrap().remove(0);
    assert_eq!(failed.state, JobState::Failed);
    assert!(failed.error.unwrap().contains("offline"));

    // Mounted again, everything is where it was.
    std::fs::remove_dir_all(&root).unwrap();
    std::fs::rename(&away, &root).unwrap();
    assert_eq!(rig.scan().unchanged, 5);
    assert_eq!(rig.revision(), revision);
}

#[test]
fn a_folders_image_is_recorded_for_each_file_and_replacing_it_reads_them_again() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "b.flac");
    rig.put("Tin Weather/02.mp3", "a.retagged.mp3");
    let cover = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&cover, test_png(30, 20)).unwrap();
    rig.stamp(&cover);
    rig.scan();
    assert_eq!(
        rig.rows(
            "SELECT rp.source_kind, rp.file_name, p.width, p.height, p.mime_type
                  FROM revision_image rp JOIN image p ON p.id = rp.image_id ORDER BY rp.id"
        ),
        [
            "folder_image|cover.png|30|20|image/png",
            "folder_image|cover.png|30|20|image/png"
        ]
    );
    assert_eq!(rig.one("SELECT count(*) FROM image"), "1");
    assert_eq!(
        rig.one("SELECT count(*) FROM release WHERE display_image_id = 1"),
        "1"
    );
    let revision = rig.revision();
    assert_eq!(rig.scan().unchanged, 2);
    assert_eq!(rig.revision(), revision);

    // A new image writes new revisions for that folder's files.
    std::fs::write(&cover, test_png(40, 40)).unwrap();
    rig.stamp(&cover);
    let summary = rig.scan();
    assert_eq!((summary.changed, summary.unchanged), (2, 0));
    assert_eq!(rig.one("SELECT count(*) FROM source_item_revision"), "4");
    assert_eq!(
        rig.one("SELECT p.width FROM release r JOIN image p ON p.id = r.display_image_id"),
        "40"
    );
}

/// Every file and folder under a path: its name, size, time and mode (on
/// Windows, whether it is read-only).
fn listing(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            let metadata = std::fs::metadata(&path).unwrap();
            found.push(format!(
                "{} {} {:?} {}",
                path.strip_prefix(root).unwrap().display(),
                if metadata.is_dir() { 0 } else { metadata.len() },
                metadata.modified().unwrap(),
                mode_of(&metadata)
            ));
            if metadata.is_dir() {
                folders.push(path);
            }
        }
    }
    found.sort();
    found
}

#[test]
fn a_scan_only_reads_a_root_that_cannot_be_written() {
    let mut rig = Rig::new();
    album(&mut rig);
    rig.put("Moss Arcade/Tin Weather/cover.jpg", "not-audio.flac");
    let root = rig.root();
    // Nothing under the root can be written, renamed or deleted, so a
    // scan that tried to would fail.
    seal(&root, true);
    // Modes do not hold the superuser, which a container's tests may run
    // as. There the listing below is the whole of the check.
    let probe = root.join("Elsewhere/new-file");
    if std::fs::write(&probe, b"x").is_ok() {
        std::fs::remove_file(&probe).unwrap();
        seal(&root, true);
    }
    let before = listing(&root);

    let summary = rig.scan();
    assert_eq!((summary.files, summary.new), (5, 5));
    assert_eq!(rig.scan().unchanged, 5);
    assert_eq!(listing(&root), before);
    assert_eq!(listing(rig.scratch.path()).len(), before.len() + 1);
    seal(&root, false);
}

/// A library of several folders, so that a scan of two files a step has
/// steps to be cut off between.
fn several(rig: &mut Rig) {
    album(rig);
    rig.put("Moss Arcade/Tin Weather/03.m4a", "a.m4a");
    rig.put(
        "Moss Arcade/Tin Weather (copy)/02 Paper Kites.flac",
        "a.flac",
    );
    rig.put("Loose/b.flac", "b.flac");
    rig.put("Loose/tone.wav", "a.wav");
    rig.put("Loose/tone.opus", "a.retagged.opus");
}

#[test]
fn a_scan_cut_off_after_marking_files_missing_still_counts_them() {
    // Cut off straight after marking two files missing, before saving that,
    // and after the resolution that follows, which saved it.
    for cut in [1, 2] {
        let mut rig = Rig::new();
        several(&mut rig);
        rig.scan();
        let root = rig.root();
        std::fs::remove_file(root.join("Loose/b.flac")).unwrap();
        std::fs::remove_file(root.join("Loose/tone.wav")).unwrap();
        let source = rig.main.clone();
        let cut_off = rig.try_scan(
            &source,
            ScanSettings {
                fail_after_step: Some(cut),
                ..ScanSettings::default()
            },
        );
        assert!(
            matches!(cut_off, Err(Error::FailPoint)),
            "{cut}: {cut_off:?}"
        );
        // Started again, its walk finds them missing already.
        let resumed = rig.resume(ScanSettings::default()).unwrap();
        assert_eq!((resumed.missing, resumed.unchanged), (2, 8), "{cut}");
        assert_eq!(
            rig.one("SELECT count(*) FROM source_item WHERE missing_since_ms IS NOT NULL"),
            "2"
        );
    }
}

#[test]
fn a_scan_cut_off_after_any_step_converges_to_what_an_uninterrupted_scan_makes() {
    let small = ScanSettings {
        batch_files: 2,
        ..ScanSettings::default()
    };
    let mut whole = Rig::new();
    several(&mut whole);
    let source = whole.main.clone();
    let uninterrupted = whole.try_scan(&source, small).unwrap();
    let steps = whole
        .rows("SELECT rev FROM library_revision WHERE method = 'scan.step'")
        .len() as i64;
    // Five batches of two files, and the resolution.
    assert_eq!(steps, 6);
    assert_eq!(uninterrupted.new, 10);

    for cut in 1..=steps {
        let mut rig = Rig::new();
        several(&mut rig);
        let source = rig.main.clone();
        // The run dies straight after the library commit of step `cut`,
        // before the step's checkpoint is saved.
        let cut_off = rig.try_scan(
            &source,
            ScanSettings {
                fail_after_step: Some(cut),
                ..small
            },
        );
        assert!(
            matches!(cut_off, Err(Error::FailPoint)),
            "{cut}: {cut_off:?}"
        );
        let left = rig.server.jobs(1).unwrap().remove(0);
        assert_eq!(
            (left.state, left.step),
            (JobState::Running, cut - 1),
            "{cut}"
        );

        // The next run finds the job claimed by a run that is gone, takes
        // it back, and carries on. Cut off after the resolution, it is
        // finished without walking the root, which may be offline by then.
        let root = rig.root();
        let away = rig.scratch.path().join("unmounted");
        if cut == steps {
            std::fs::rename(&root, &away).unwrap();
        }
        let resumed = rig.resume(small).unwrap();
        if cut == steps {
            std::fs::rename(&away, &root).unwrap();
        }
        assert_eq!(rig.shape(), whole.shape(), "{cut}");
        // No step was done twice: the files of a step that had committed
        // were found unchanged, and its command ID was found.
        let unchanged = if cut == steps {
            0
        } else {
            (2 * cut as u64).min(10)
        };
        assert_eq!(resumed.unchanged, unchanged, "{cut}");
        // And what it counted was not lost with its checkpoint.
        assert_eq!(
            ScanSummary {
                unchanged: uninterrupted.unchanged,
                ..resumed
            },
            uninterrupted,
            "{cut}"
        );
        assert_eq!(
            rig.one("SELECT count(*) FROM library_revision WHERE method = 'scan.step'"),
            steps.to_string()
        );
        assert_eq!(
            rig.one("SELECT count(*), count(DISTINCT provider_key) FROM source_item"),
            "10|10"
        );
        assert_eq!(
            rig.one("SELECT count(*) FROM placement"),
            whole.one("SELECT count(*) FROM placement")
        );
        let done = rig.server.jobs(1).unwrap().remove(0);
        assert_eq!(
            (done.state, done.step),
            (JobState::Succeeded, steps),
            "{cut}"
        );
        // And it is settled: the next scan writes nothing.
        let revision = rig.revision();
        assert_eq!(rig.scan().unchanged, 10);
        assert_eq!(rig.revision(), revision);
    }
}

#[test]
fn a_job_names_its_source_and_fails_without_a_path_for_its_root() {
    let mut rig = Rig::new();
    album(&mut rig);
    let request = WriteRequest {
        method: "sources.add",
        command: Some(rig.command()),
        client: None,
    };
    // A source whose root this server was never given a path for.
    rig.library
        .add_source(request, "elsewhere", |source, _| {
            source.public_id.to_string()
        })
        .unwrap();
    let elsewhere = rig.library.sources().unwrap().pop().unwrap();
    let refused = rig.try_scan(&elsewhere, ScanSettings::default());
    assert!(
        matches!(&refused, Err(Error::NoRootPath { name }) if name == "elsewhere"),
        "{refused:?}"
    );

    let request = WriteRequest {
        method: "sources.add",
        command: Some(rig.command()),
        client: None,
    };
    let twice = rig
        .library
        .add_source(request, "main", |_, _| String::new());
    assert!(matches!(twice, Err(Error::SourceExists { source }) if source == rig.main.public_id));
    assert_eq!(rig.library.source(id(0x99)).unwrap(), None);
}

#[test]
fn a_scrobble_bound_to_a_scanned_song_leaves_every_later_scan_and_the_identity_reads_as_they_were()
{
    let mut rig = Rig::new();
    rig.put("Moss Arcade/Tin Weather/a.flac", "a.flac");
    rig.scan();
    let text = rig.one(
        "SELECT ac.display_text || '|' || r.display_title FROM recording r
         JOIN artist_credit ac ON ac.id = r.display_artist_credit_id",
    );
    let (artist, title) = text.split_once('|').unwrap();
    let decisions = rig.library.stats().unwrap().decisions;
    let file_resolution = || {
        let (library, _) = rig.library.load().unwrap();
        ritornel_domain::resolve(&library, &ritornel_domain::Policy::current())
    };
    let before = file_resolution();
    assert_eq!(before.items.len(), 1);
    assert!(rig.library.plan().unwrap().is_none());

    // A scrobble of that song, imported, binds to it.
    let account = rig
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let batch = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: b"one".to_vec(),
            played_at_ms: T0 - 60_000,
            track: ritornel_source::TrackText {
                artist: artist.to_owned(),
                album: None,
                title: title.to_owned(),
            },
            ids: ritornel_source::Identifiers::default(),
            payload_json: "{}".to_owned(),
        }],
        span: ritornel_source::Span {
            from_ms: T0 - 60_000,
            to_ms: T0,
        },
        cursor: "{}".to_owned(),
    };
    rig.library
        .history()
        .ingest(crate::Observations::Imports {
            account,
            batch: &batch,
            full: false,
        })
        .unwrap();
    assert_eq!(
        rig.one("SELECT count(*) FROM placement WHERE method = 'scrobble_text'"),
        "1"
    );

    // The scrobble leaves file resolution, projection and review unchanged.
    assert_eq!(file_resolution(), before);
    assert!(rig.library.plan().unwrap().is_none());
    rig.library.review().unwrap();
    assert_eq!(rig.library.stats().unwrap().decisions, decisions);
    rig.put("Moss Arcade/Tin Weather/b.flac", "b.flac");
    rig.scan();
    rig.scan();
    assert_eq!(
        rig.one(
            "SELECT count(*) FROM placement a
                 WHERE a.method = 'scrobble_text'"
        ),
        "1"
    );
}

/// Starts a scan of the main root and carries it through its walk, as a
/// worker would, and returns it with its job's row.
fn walked(rig: &mut Rig) -> (crate::ScanRun, i64) {
    let new = NewJob {
        kind: "scan",
        dedupe_key: rig.main.name.clone(),
        target_kind: "source",
        target: rig.main.public_id,
        params_json: "{}".to_owned(),
        session: None,
    };
    let command = rig.command();
    rig.server.start_job(command, "library.scan", new).unwrap();
    rig.boot += 1;
    let job = rig.server.claim_job(id(rig.boot)).unwrap().unwrap();
    let row = job.id;
    let mut run =
        crate::ScanRun::open(job, &rig.server, &rig.library, ScanSettings::default()).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    assert!(run.prepare(&stop, &mut |_| {}).unwrap());
    assert_eq!(run.commit(&rig.library).unwrap(), None);
    (run, row)
}

#[test]
fn a_disk_that_goes_away_mid_scan_leaves_every_file_as_it_was_and_the_next_scan_reads_it() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "a.flac");
    rig.put("Tin Weather/02.flac", "b.flac");
    rig.scan();
    let title = "SELECT r.display_title FROM source_item si
                 JOIN placement a ON a.source_item_id = si.id
                 JOIN recording r ON r.id = a.recording_id
                 WHERE si.provider_key = 'Tin Weather/01.flac'";
    assert_eq!(rig.one(title), "Paper Kites");
    // Retagged, and the disk goes away after the walk saw it and before
    // it is read: unmounted, or unmounted with its mount point left behind.
    rig.put("Tin Weather/01.flac", "a.retagged.flac");
    let (root, away) = (rig.root(), rig.scratch.path().join("unmounted"));
    for mount_point_left in [false, true] {
        let (revision, before) = (rig.revision(), rig.dump());
        let (mut run, row) = walked(&mut rig);
        std::fs::rename(&root, &away).unwrap();
        if mount_point_left {
            std::fs::create_dir(&root).unwrap();
        }
        let stop = std::sync::atomic::AtomicBool::new(false);
        let refused = run.prepare(&stop, &mut |_| {});
        assert!(
            matches!(&refused, Err(Error::RootOffline { path }) if *path == root),
            "{refused:?}"
        );
        rig.server
            .finish_job(row, JobState::Failed, Some("offline".to_owned()))
            .unwrap();
        // Nothing is unreadable, missing or changed.
        assert_eq!((rig.revision(), rig.dump()), (revision, before));
        if mount_point_left {
            std::fs::remove_dir(&root).unwrap();
        }
        std::fs::rename(&away, &root).unwrap();
    }

    // Back: the retagged file is read, with its new tags.
    let summary = rig.scan();
    assert_eq!(
        (summary.changed, summary.unreadable, summary.missing),
        (1, 0, 0)
    );
    assert_eq!(rig.one(title), "Another Name Entirely");
    assert_eq!(rig.library.stats().unwrap().files_unreadable, 0);
}

#[test]
fn another_disk_mounted_at_the_root_after_the_walk_is_not_judged_against_it() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "a.flac");
    rig.put("Tin Weather/02.flac", "b.flac");
    rig.scan();
    let (root, away) = (rig.root(), rig.scratch.path().join("unmounted"));
    for (nothing_to_read, swapped_before_judging) in [(false, false), (true, false), (false, true)]
    {
        if swapped_before_judging {
            // The walk sees only other audio at 01, which is read from
            // the disk walked: a copy of 02's, which is there, so no file
            // moved. The swap comes before it is judged.
            rig.put("Tin Weather/02.flac", "b.flac");
            rig.scan();
            rig.put("Tin Weather/01.flac", "b.flac");
        } else if nothing_to_read {
            // The walk sees only a file gone, and the scan goes straight to
            // judging what is missing.
            rig.scan();
            rig.put("Tin Weather/03.mp3", "a.mp3");
            rig.scan();
            std::fs::remove_file(root.join("Tin Weather/03.mp3")).unwrap();
        } else {
            // The walk sees 01 changed and 02 gone.
            rig.put("Tin Weather/01.flac", "a.retagged.flac");
            std::fs::remove_file(root.join("Tin Weather/02.flac")).unwrap();
        }
        let (revision, before) = (rig.revision(), rig.dump());
        let (mut run, row) = walked(&mut rig);
        let stop = std::sync::atomic::AtomicBool::new(false);
        if swapped_before_judging {
            // The batch is read, no file moved, and nothing is missing.
            for _ in 0..3 {
                assert!(run.prepare(&stop, &mut |_| {}).unwrap());
                assert_eq!(run.commit(&rig.library).unwrap(), None);
            }
        }
        // Then the disk is swapped for another whose files all read, with
        // other audio at 01.
        std::fs::rename(&root, &away).unwrap();
        rig.put("Tin Weather/01.flac", "a.retagged.flac");
        let refused = loop {
            match run.prepare(&stop, &mut |_| {}) {
                Ok(_) => assert_eq!(run.commit(&rig.library).unwrap(), None),
                Err(error) => break error,
            }
        };
        assert!(
            matches!(&refused, Error::RootOffline { path } if *path == root),
            "{refused:?}"
        );
        rig.server
            .finish_job(row, JobState::Failed, Some("offline".to_owned()))
            .unwrap();
        // Nothing is replaced, retired, missing or changed.
        assert_eq!((rig.revision(), rig.dump()), (revision, before));
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::rename(&away, &root).unwrap();
    }
}

#[test]
fn a_root_swapped_between_prepare_and_commit_writes_nothing() {
    let stop = std::sync::atomic::AtomicBool::new(false);
    for phase in ["record", "moves", "missing", "replaced", "sidecars"] {
        let mut rig = Rig::new();
        rig.put("Tin Weather/01.flac", "a.flac");
        rig.put("Tin Weather/02.flac", "b.flac");
        rig.scan();
        let (root, away) = (rig.root(), rig.scratch.path().join("unmounted"));
        let steps_before = match phase {
            "record" => {
                rig.put("Tin Weather/03.mp3", "a.mp3");
                0
            }
            "moves" => {
                // Swap both paths: Read holds both in `replaced` with no
                // write, and Moves is the first step that writes.
                rig.put("Tin Weather/01.flac", "b.flac");
                rig.put("Tin Weather/02.flac", "a.flac");
                1
            }
            "missing" => {
                std::fs::remove_file(root.join("Tin Weather/02.flac")).unwrap();
                1
            }
            "replaced" => {
                rig.put("Tin Weather/01.flac", "b.flac");
                3
            }
            "sidecars" => {
                std::fs::write(
                    root.join("Tin Weather/disc.cue"),
                    "FILE \"01.flac\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n",
                )
                .unwrap();
                3
            }
            _ => unreachable!(),
        };
        let (revision, before) = (rig.revision(), rig.dump());
        let (mut run, row) = walked(&mut rig);
        for _ in 0..steps_before {
            assert!(run.prepare(&stop, &mut |_| {}).unwrap(), "{phase}");
            assert_eq!(run.commit(&rig.library).unwrap(), None, "{phase}");
        }
        assert_eq!(
            (rig.revision(), rig.dump()),
            (revision, before.clone()),
            "{phase}: no earlier step wrote"
        );
        // Prepare succeeds for the writing phase, then the root is swapped
        // before commit runs.
        assert!(run.prepare(&stop, &mut |_| {}).unwrap(), "{phase}");
        std::fs::rename(&root, &away).unwrap();
        std::fs::create_dir(&root).unwrap();
        let refused = run.commit(&rig.library);
        assert!(
            matches!(&refused, Err(Error::RootOffline { path }) if *path == root),
            "{phase}: {refused:?}"
        );
        rig.server
            .finish_job(row, JobState::Failed, Some("offline".to_owned()))
            .unwrap();
        assert_eq!(
            (rig.revision(), rig.dump()),
            (revision, before),
            "{phase}: nothing written after swap"
        );
        std::fs::remove_dir(&root).unwrap();
        std::fs::rename(&away, &root).unwrap();
    }
}

#[test]
fn a_file_that_cannot_be_reached_when_it_is_read_keeps_what_was_last_read_of_it() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "a.flac");
    rig.put("Tin Weather/02.flac", "b.flac");
    rig.scan();
    rig.put("Tin Weather/01.flac", "a.retagged.flac");
    let revisions = "SELECT si.current_revision_id FROM source_item si
                     WHERE si.provider_key = 'Tin Weather/01.flac'";
    let before = rig.one(revisions);
    // The root stays, and only this file is gone by the time it is read.
    let (mut run, row) = walked(&mut rig);
    let path = rig.root().join("Tin Weather/01.flac");
    let kept = rig.scratch.path().join("kept.flac");
    std::fs::rename(&path, &kept).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let summary = loop {
        assert!(run.prepare(&stop, &mut |_| {}).unwrap());
        if let Some(summary) = run.commit(&rig.library).unwrap() {
            break summary;
        }
    };
    rig.server
        .finish_job(row, JobState::Succeeded, None)
        .unwrap();
    assert_eq!((summary.changed, summary.unreadable), (0, 0));
    assert_eq!(rig.one(revisions), before, "no revision without audio");
    assert_eq!(rig.library.stats().unwrap().files_unreadable, 0);

    // Back, it is read; gone for good, it is missing.
    std::fs::rename(&kept, &path).unwrap();
    assert_eq!(rig.scan().changed, 1);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(rig.scan().missing, 1);
    assert_eq!(rig.library.stats().unwrap().files_unreadable, 0);
}

#[test]
fn a_file_an_earlier_scan_recorded_as_unreadable_by_a_failed_read_is_read_again() {
    use ritornel_domain::payload::ReadError;
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "a.flac");
    rig.scan();
    // What a scan before the fix wrote when the disk went away mid-read:
    // the file's size and time, no audio, and the system's error.
    let path = "Tin Weather/01.flac";
    let metadata = std::fs::metadata(rig.root().join(path)).unwrap();
    let mut payload = crate::media::read_file(
        &rig.root(),
        path,
        metadata.len(),
        crate::walk::mtime_ms(&metadata),
        Vec::new(),
    );
    payload.audio = None;
    payload.error = Some(ReadError {
        kind: "io".to_owned(),
        message: "Device not configured (os error 6)".to_owned(),
    });
    let item: i64 = rig
        .one("SELECT id FROM source_item WHERE provider_key = 'Tin Weather/01.flac'")
        .parse()
        .unwrap();
    let request = WriteRequest {
        method: "scan.step",
        command: None,
        client: None,
    };
    rig.library
        .record(
            request,
            rig.main.row,
            vec![crate::scan_store::RecordOp::Update { item, payload }],
            String::new(),
        )
        .unwrap();
    assert_eq!(rig.library.stats().unwrap().files_unreadable, 1);

    // Same size and time, and read again all the same.
    let summary = rig.scan();
    assert_eq!((summary.changed, summary.unchanged), (1, 0));
    assert_eq!(rig.library.stats().unwrap().files_unreadable, 0);
    let revision = rig.revision();
    assert_eq!(rig.scan().unchanged, 1);
    assert_eq!(rig.revision(), revision);
}

#[test]
fn a_batch_with_nothing_to_write_still_counts_what_it_found_unchanged() {
    use ritornel_domain::payload::ReadError;
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "a.flac");
    let path = "Tin Weather/02.flac";
    std::fs::write(rig.root().join(path), b"not audio at all").unwrap();
    rig.scan();
    // Its last read failed on I/O, and it reads as nothing again: the
    // only file read, and nothing to write.
    let metadata = std::fs::metadata(rig.root().join(path)).unwrap();
    let mut payload = crate::media::read_file(
        &rig.root(),
        path,
        metadata.len(),
        crate::walk::mtime_ms(&metadata),
        Vec::new(),
    );
    assert!(payload.audio.is_none());
    payload.error = Some(ReadError {
        kind: "io".to_owned(),
        message: "Input/output error (os error 5)".to_owned(),
    });
    let item: i64 = rig
        .one("SELECT id FROM source_item WHERE provider_key = 'Tin Weather/02.flac'")
        .parse()
        .unwrap();
    let request = WriteRequest {
        method: "scan.step",
        command: None,
        client: None,
    };
    rig.library
        .record(
            request,
            rig.main.row,
            vec![crate::scan_store::RecordOp::Update { item, payload }],
            String::new(),
        )
        .unwrap();
    // Each scan counts both files unchanged. The first resolves what was
    // written by hand; the next writes nothing.
    let mut revision = None;
    for _ in 0..2 {
        let summary = rig.scan();
        assert_eq!(
            (summary.files, summary.unchanged, summary.unreadable),
            (2, 2, 0)
        );
        assert!(revision.is_none_or(|revision| revision == rig.revision()));
        revision = Some(rig.revision());
    }
}

#[test]
fn a_file_that_reads_again_after_a_failed_read_keeps_its_item() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "a.flac");
    rig.scan();
    let item = "SELECT si.id, a.track_id, a.recording_id FROM source_item si
                JOIN placement a ON a.source_item_id = si.id
                WHERE si.provider_key = 'Tin Weather/01.flac' AND si.retired_at_ms IS NULL";
    let before = rig.one(item);
    // Its read fails: what is at the path is not audio.
    rig.put("Tin Weather/01.flac", "not-audio.flac");
    assert_eq!(rig.scan().unreadable, 1);
    assert_eq!(rig.library.stats().unwrap().files_unreadable, 1);

    // Whole again, with the audio it had: the same item, not a new one.
    rig.put("Tin Weather/01.flac", "a.flac");
    let summary = rig.scan();
    assert_eq!((summary.changed, summary.retired, summary.new), (1, 0, 0));
    assert_eq!(rig.one(item), before);
    assert_eq!(rig.one("SELECT count(*) FROM source_item"), "1");
    assert_eq!(rig.library.stats().unwrap().files_unreadable, 0);
}

#[test]
fn a_different_song_that_takes_a_path_after_a_failed_read_gets_a_new_source_item() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "a.flac");
    rig.scan();
    rig.put("Tin Weather/01.flac", "not-audio.flac");
    assert_eq!(rig.scan().unreadable, 1);

    // Audio the item has never had: judged as a replacement, not taken as
    // the item's own file read again.
    rig.put("Tin Weather/01.flac", "b.no-artist.flac");
    let summary = rig.scan();
    assert_eq!((summary.retired, summary.changed, summary.new), (1, 0, 0));
    assert_eq!(
        rig.rows(
            "SELECT si.retired_at_ms IS NOT NULL, r.display_title
             FROM source_item si JOIN placement a ON a.source_item_id = si.id
             JOIN recording r ON r.id = a.recording_id ORDER BY si.id"
        ),
        ["1|Paper Kites", "0|Salt Road"]
    );
}

#[test]
fn a_song_an_item_had_before_another_took_its_path_is_judged_after_a_failed_read() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "a.flac");
    // Cut off after the file is recorded and before it is resolved, and
    // unreadable by the time the scan goes on: the item is never given a
    // recording, so the next audio at its path keeps it.
    let source = rig.main.clone();
    let settings = ScanSettings {
        fail_after_step: Some(1),
        ..ScanSettings::default()
    };
    assert!(matches!(
        rig.try_scan(&source, settings),
        Err(Error::FailPoint)
    ));
    rig.put("Tin Weather/01.flac", "not-audio.flac");
    assert_eq!(rig.resume(ScanSettings::default()).unwrap().unreadable, 1);
    rig.put("Tin Weather/01.flac", "b.no-artist.flac");
    assert_eq!(rig.scan().changed, 1);
    rig.put("Tin Weather/01.flac", "not-audio.flac");
    assert_eq!(rig.scan().unreadable, 1);

    // The first song back is not the item's file read again: the item is
    // now the second song's, and the first is judged as a replacement.
    rig.put("Tin Weather/01.flac", "a.flac");
    let summary = rig.scan();
    assert_eq!((summary.retired, summary.changed, summary.new), (1, 0, 0));
    assert_eq!(
        rig.rows(
            "SELECT si.retired_at_ms IS NOT NULL, r.display_title
             FROM source_item si JOIN placement a ON a.source_item_id = si.id
             JOIN recording r ON r.id = a.recording_id ORDER BY si.id"
        ),
        ["1|Salt Road", "0|Paper Kites"]
    );
}

#[test]
fn a_file_unreadable_since_its_first_scan_keeps_its_item_when_it_reads() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "not-audio.flac");
    assert_eq!(rig.scan().unreadable, 1);
    let item = rig.one("SELECT id FROM source_item");

    rig.put("Tin Weather/01.flac", "a.flac");
    let summary = rig.scan();
    assert_eq!((summary.changed, summary.retired, summary.new), (1, 0, 0));
    assert_eq!(rig.one("SELECT id FROM source_item"), item);
    assert_eq!(
        rig.one(
            "SELECT r.display_title FROM placement a JOIN recording r ON r.id = a.recording_id"
        ),
        "Paper Kites"
    );
}

#[test]
fn a_song_the_item_has_since_left_is_judged_after_a_failed_read() {
    let mut rig = Rig::new();
    let path = rig.root().join("Tin Weather/01.flac");
    let cut_off = ScanSettings {
        fail_after_step: Some(1),
        ..ScanSettings::default()
    };
    let source = rig.main.clone();
    // Two songs recorded at the path in turn, each scan cut off before it
    // is resolved and the file unreadable when it goes on, so the item is
    // never given a recording and keeps each.
    rig.put("Tin Weather/01.flac", "a.flac");
    let first = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert!(matches!(
        rig.try_scan(&source, cut_off),
        Err(Error::FailPoint)
    ));
    rig.put("Tin Weather/01.flac", "not-audio.flac");
    rig.resume(ScanSettings::default()).unwrap();
    rig.put("Tin Weather/01.flac", "b.no-artist.flac");
    assert!(matches!(
        rig.try_scan(&source, cut_off),
        Err(Error::FailPoint)
    ));
    rig.put("Tin Weather/01.flac", "not-audio.flac");
    rig.resume(ScanSettings::default()).unwrap();
    // The first file put back as it was: its first revision is current
    // again, and the item is resolved to its song.
    rig.put("Tin Weather/01.flac", "a.flac");
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(first)
        .unwrap();
    rig.scan();
    // Four revisions, two with audio, and the first one current again.
    assert_eq!(
        rig.one(
            "SELECT count(*), sum(sr.audio_asset_id IS NOT NULL),
                    si.current_revision_id = min(sr.id)
             FROM source_item si JOIN source_item_revision sr ON sr.source_item_id = si.id"
        ),
        "4|2|1"
    );
    assert_eq!(
        rig.one(
            "SELECT r.display_title FROM placement a JOIN recording r ON r.id = a.recording_id"
        ),
        "Paper Kites"
    );
    rig.put("Tin Weather/01.flac", "not-audio.flac");
    assert_eq!(rig.scan().unreadable, 1);

    // The second song again: its revision is the item's latest with audio,
    // but the item is no longer that song.
    rig.put("Tin Weather/01.flac", "b.no-artist.flac");
    let summary = rig.scan();
    assert_eq!((summary.retired, summary.changed, summary.new), (1, 0, 0));
    assert_eq!(
        rig.rows(
            "SELECT si.retired_at_ms IS NOT NULL, r.display_title
             FROM source_item si JOIN placement a ON a.source_item_id = si.id
             JOIN recording r ON r.id = a.recording_id ORDER BY si.id"
        ),
        ["1|Paper Kites", "0|Salt Road"]
    );
}

#[test]
fn a_record_bought_later_has_its_scrobbles_and_streams_bound_by_the_scan_that_adds_it() {
    // What the record's file says it is, read from a library of its own.
    let mut first = Rig::new();
    first.put("Moss Arcade/Tin Weather/a.flac", "a.flac");
    first.scan();
    let text = first.one(
        "SELECT ac.display_text || '|' || r.display_title FROM recording r
         JOIN artist_credit ac ON ac.id = r.display_artist_credit_id",
    );
    let (artist, title) = text.split_once('|').unwrap();

    // Before the record is there, its scrobble and its stream are stored
    // and bound to nothing.
    let mut rig = Rig::new();
    let account = rig
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let batch = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: b"one".to_vec(),
            played_at_ms: T0 - 60_000,
            track: ritornel_source::TrackText {
                artist: artist.to_owned(),
                album: None,
                title: title.to_owned(),
            },
            ids: ritornel_source::Identifiers::default(),
            payload_json: "{}".to_owned(),
        }],
        span: ritornel_source::Span {
            from_ms: T0 - 60_000,
            to_ms: T0,
        },
        cursor: "{}".to_owned(),
    };
    rig.library
        .history()
        .ingest(crate::Observations::Imports {
            account,
            batch: &batch,
            full: false,
        })
        .unwrap();
    let mut stream = crate::history_tests::import_store_tests::stream(T0 - 30_000, 20_000, title);
    stream.artist = artist.to_owned();
    stream.album = None;
    rig.library
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            id(7),
            vec![stream],
            "ritornelctl 0.1.0".to_owned(),
        )
        .unwrap();
    let bound = |rig: &Rig| {
        rig.one(
            "SELECT group_concat(si.item_kind, ',' ORDER BY si.item_kind) FROM source_item si
             WHERE si.item_kind IN ('scrobble_subject', 'spotify_track')
               AND si.current_recording_id IS NOT NULL",
        )
    };
    assert_eq!(bound(&rig), "-");
    let plays = ritornel_history::test_helpers::derived_history(&rig.library.history()).unwrap();

    // The scan that adds it binds both, with no sync of Last.fm: the
    // scrobble's play and the stream's both name the song.
    rig.put("Moss Arcade/Tin Weather/a.flac", "a.flac");
    rig.scan();
    assert_eq!(bound(&rig), "scrobble_subject,spotify_track");
    assert_eq!(
        rig.one("SELECT count(*) FROM play_event WHERE recording_id IS NOT NULL"),
        "2"
    );
    assert_eq!(
        ritornel_history::test_helpers::derived_history(&rig.library.history())
            .unwrap()
            .len(),
        plays.len()
    );
}

#[test]
fn a_scan_cut_off_after_its_resolve_judges_the_imported_tracks_when_it_is_taken_up() {
    let mut first = Rig::new();
    first.put("Moss Arcade/Tin Weather/a.flac", "a.flac");
    first.scan();
    let text = first.one(
        "SELECT ac.display_text || '|' || r.display_title FROM recording r
         JOIN artist_credit ac ON ac.id = r.display_artist_credit_id",
    );
    let (artist, title) = text.split_once('|').unwrap();

    let mut rig = Rig::new();
    let account = rig
        .library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let batch = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: b"one".to_vec(),
            played_at_ms: T0 - 60_000,
            track: ritornel_source::TrackText {
                artist: artist.to_owned(),
                album: None,
                title: title.to_owned(),
            },
            ids: ritornel_source::Identifiers::default(),
            payload_json: "{}".to_owned(),
        }],
        span: ritornel_source::Span {
            from_ms: T0 - 60_000,
            to_ms: T0,
        },
        cursor: "{}".to_owned(),
    };
    rig.library
        .history()
        .ingest(crate::Observations::Imports {
            account,
            batch: &batch,
            full: false,
        })
        .unwrap();
    let bound = "SELECT count(*) FROM source_item
                 WHERE item_kind = 'scrobble_subject' AND current_recording_id IS NOT NULL";
    rig.put("Moss Arcade/Tin Weather/a.flac", "a.flac");
    // The run dies straight after the resolve, its second step, has
    // committed: the scrobble is not judged yet.
    let source = rig.main.clone();
    let cut_off = rig.try_scan(
        &source,
        ScanSettings {
            fail_after_step: Some(2),
            ..ScanSettings::default()
        },
    );
    assert!(matches!(cut_off, Err(Error::FailPoint)), "{cut_off:?}");
    assert_eq!(rig.one(bound), "0");
    // Taken up, the scan walks nothing again and judges the tracks.
    rig.resume(ScanSettings::default()).unwrap();
    assert_eq!(rig.one(bound), "1");
}

#[test]
fn a_scan_keeps_each_files_gain_and_a_retag_is_another_revisions() {
    let mut rig = Rig::new();
    rig.put("tagged.flac", "rg.flac");
    rig.put("plain.flac", "b.no-artist.flac");
    rig.scan();
    assert_eq!(rig.library.replay_gain_unread().unwrap(), 0);
    let gains = |rig: &Rig, path: &'static str| {
        rig.library
            .read(move |db| {
                let (item, revision) = db.query_row(
                    "SELECT si.id, sr.revision_number FROM source_item si
                     JOIN source_item_revision sr ON sr.id = si.current_revision_id
                     WHERE si.provider_key = ?1",
                    [path],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                ritornel_catalog::replay_gain::of_revision(db, item, revision)
            })
            .unwrap()
            .unwrap()
    };
    assert!(gains(&rig, "tagged.flac").track.gain_db.is_some());
    let none = ritornel_audio::gain::GainTags::default();
    assert_eq!(gains(&rig, "plain.flac"), none);

    // Its tags go, and the revision that had them keeps what it had.
    rig.put("tagged.flac", "a.flac");
    rig.scan();
    assert_eq!(gains(&rig, "tagged.flac"), none);
    // They come back: the file is the revision it was, with its gain.
    rig.put("tagged.flac", "rg.flac");
    rig.scan();
    assert!(gains(&rig, "tagged.flac").track.gain_db.is_some());
    assert_eq!(rig.library.replay_gain_unread().unwrap(), 0);
}

/// However a file comes to be the current one, the write that makes it so
/// reads its gain, and nothing later would.
#[test]
fn file_made_current_any_way_has_its_gain_read() {
    let mut rig = Rig::new();
    let read = |rig: &Rig, how: &str| {
        let live = "SELECT count(*) FROM source_item WHERE retired_at_ms IS NULL";
        assert_eq!(rig.one(live), "2", "{how}");
        assert_eq!(rig.library.replay_gain_unread().unwrap(), 0, "{how}");
    };
    // One file stays: a folder with none is taken to be offline.
    rig.put("stays.flac", "b.no-artist.flac");
    rig.put("first.flac", "rg.flac");
    let source = rig.main.clone();
    let cut_off = rig.try_scan(
        &source,
        ScanSettings {
            fail_after_step: Some(1),
            ..ScanSettings::default()
        },
    );
    assert!(matches!(cut_off, Err(Error::FailPoint)), "{cut_off:?}");
    read(&rig, "recorded by a scan cut off before it resolved");
    rig.resume(ScanSettings::default()).unwrap();

    let (first, moved) = (rig.root().join("first.flac"), rig.root().join("moved.flac"));
    std::fs::rename(&first, &moved).unwrap();
    assert_eq!(rig.scan().moved, 1);
    read(&rig, "moved");

    let away = rig.scratch.path().join("away.flac");
    std::fs::rename(&moved, &away).unwrap();
    assert_eq!(rig.scan().missing, 1);
    std::fs::rename(&away, &moved).unwrap();
    assert_eq!(rig.scan().returned, 1);
    read(&rig, "brought back");

    rig.put("moved.flac", "b.flac");
    assert_eq!(rig.scan().retired, 1);
    read(&rig, "replaced by another recording");
}

#[cfg(feature = "transcode")]
#[test]
fn an_asset_taken_for_lossless_under_an_earlier_rule_is_ranked_by_its_codec() {
    use crate::transcode::{Dsp, MasterChoice, Mp3, Profile, Target};
    let mut rig = Rig::new();
    rig.put("speech.wav", "a.wav");
    rig.scan();
    let (appearance, root): ([u8; 16], PathBuf) = (
        rig.library
            .read(|db| Ok(db.query_row("SELECT public_uuid FROM track", [], |row| row.get(0))?))
            .unwrap(),
        rig.root(),
    );
    let appearance = Id::from_bytes(appearance);
    let choose = |rig: &Rig| {
        let roots = [("main".to_owned(), root.clone())].into();
        let mp3 = Profile {
            target: Target::Mp3 { mode: Mp3::V2 },
            dsp: Dsp::default(),
        };
        crate::transcode_master(&rig.library, appearance, id(0x11), &roots, mp3, |_| true).unwrap()
    };
    assert!(matches!(choose(&rig), MasterChoice::Encode(_)));
    crate::invent::testing::tamper(
        &rig.library,
        "UPDATE audio_asset SET codec = 'pcm_mulaw', lossless = 1",
    );
    assert!(matches!(choose(&rig), MasterChoice::Blocked(_)));
    let ranked = ritornel_playback::ranked_copies(&rig.library, appearance, id(0x11)).unwrap();
    assert!(ranked.iter().all(|(candidate, _)| !candidate.lossless));
    assert_eq!(ranked.len(), 1);
}

#[cfg(feature = "transcode")]
#[test]
fn standalone_pcm_matches_the_player_with_each_dsp_stage() {
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    use crate::transcode::{Dsp, Pcm};
    use ritornel_audio::FileFacts;
    use ritornel_playback::{Event, LocalAudioBackend, Renderer, ReplayGain, TrackMeta};

    let path = fixtures().join("rg.flac");
    let facts = FileFacts::of(&std::fs::metadata(&path).unwrap());
    let meta = TrackMeta {
        title: None,
        artist: None,
        album: None,
        duration_ms: None,
        art_id: None,
        mime: None,
        size_bytes: facts.size_bytes,
        sample_rate_hz: None,
        bit_depth: None,
        channels: None,
    };
    for gain in [ReplayGain::Off, ReplayGain::Track, ReplayGain::Album] {
        for rate in [16_000, 12_000] {
            let (mut backend, driver) = LocalAudioBackend::stepped(rate, 1);
            backend.set_replay_gain(gain);
            backend.load(&path, facts, &meta, 0, 1).unwrap();
            backend.play();
            let mut played = Vec::new();
            let mut block = [0.0_f32; 256];
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let n = driver.render_into(&mut block);
                played.extend_from_slice(&block[..n]);
                if backend
                    .drain()
                    .iter()
                    .any(|e| matches!(e, Event::Ended { span: 1, .. }))
                {
                    break;
                }
                assert!(Instant::now() < deadline, "stepped output never drained");
                if n == 0 {
                    // sleep: wait briefly for the decoder thread to refill the stepped ring.
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            let mut samples = Vec::new();
            let dsp = Dsp {
                replay_gain: gain,
                max_rate_hz: Some(rate),
                max_bits: None,
            };
            let pcm = Pcm::open(&path, None).unwrap();
            pcm.stream(dsp, &AtomicBool::new(false), &mut |chunk| {
                samples.extend_from_slice(chunk);
                Ok(())
            })
            .unwrap();
            assert_eq!(samples, played);
        }
    }
}

fn test_png(width: u32, height: u32) -> Vec<u8> {
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(width, height)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    png.into_inner()
}

/// Holds a file unreadable while leaving its directory entry listable and
/// stat-able, restoring access on drop.
struct UnreadableFile {
    #[cfg(unix)]
    path: std::path::PathBuf,
    #[cfg(windows)]
    _lock: std::fs::File,
}

impl UnreadableFile {
    /// Returns `None` if the OS user (for example Unix root) still reads mode `0o000`.
    fn block(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::File::open(path).is_ok() {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
                tracing::warn!(
                    "skipping unreadable-file assertions: current user can still open mode 0000"
                );
                return None;
            }
            Some(Self {
                path: path.to_owned(),
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(path)
                .unwrap();
            Some(Self { _lock: lock })
        }
    }
}

#[cfg(unix)]
impl Drop for UnreadableFile {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o644));
    }
}

#[test]
fn unreadable_cover_retains_artwork_and_retries_without_rehashing_audio() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "b.flac");
    rig.put("Tin Weather/02.mp3", "a.retagged.mp3");
    let cover = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&cover, test_png(30, 20)).unwrap();
    rig.stamp(&cover);
    rig.scan();

    let cover_width = "SELECT coalesce(p.width, 0) FROM release r
                       LEFT JOIN image p ON p.id = r.display_image_id";
    assert_eq!(rig.one(cover_width), "30");
    let revisions_before = rig.one("SELECT count(*) FROM source_item_revision");
    let rev_before = rig.revision();

    // Replace the cover with a new image and block reading it for two scans.
    std::fs::write(&cover, test_png(40, 40)).unwrap();
    rig.stamp(&cover);
    let Some(blocked) = UnreadableFile::block(&cover) else {
        return;
    };

    for attempt in 1..=2 {
        let summary = rig.scan();
        assert_eq!(
            (summary.unchanged, summary.changed, summary.bytes_read),
            (2, 0, 0),
            "unreadable cover scan {attempt}: {summary:?}"
        );
        assert_eq!(
            rig.revision(),
            rev_before,
            "unreadable cover scan {attempt} advanced library revision"
        );
        assert_eq!(
            rig.one("SELECT count(*) FROM source_item_revision"),
            revisions_before
        );
        assert_eq!(
            rig.one(cover_width),
            "30",
            "prior cover must remain intact during transient read failure"
        );
        let job_id = rig.server.jobs(1).unwrap().remove(0).id;
        let skipped: i64 = rig
            .server
            .read(move |connection| {
                Ok(connection.query_row(
                    "SELECT count(*) FROM job_item
                     WHERE job_id = ?1 AND item_ref = 'Tin Weather/cover.png'
                       AND state = 'skipped'",
                    [job_id],
                    ritornel_store::sql_row::scalar,
                )?)
            })
            .unwrap();
        assert_eq!(skipped, 1, "unreadable cover should be recorded as skipped");
    }

    // Recovery: the cover becomes readable again and updates without rehashing
    // the unchanged audio files.
    drop(blocked);
    let recovered = rig.scan();
    assert_eq!(
        (recovered.unchanged, recovered.changed, recovered.bytes_read),
        (0, 2, 0),
        "recovery scan should update artwork without rehashing audio: {recovered:?}"
    );
    assert_eq!(rig.one(cover_width), "40");
    let rev_after = rig.revision();

    // Steady state stays quiet.
    let steady = rig.scan();
    assert_eq!(
        (steady.unchanged, steady.changed, steady.bytes_read),
        (2, 0, 0)
    );
    assert_eq!(rig.revision(), rev_after);

    // Genuine cover removal clears the artwork without rehashing audio.
    std::fs::remove_file(&cover).unwrap();
    let removed = rig.scan();
    assert_eq!(
        (removed.unchanged, removed.changed, removed.bytes_read),
        (0, 2, 0),
        "cover removal should update revisions without rehashing audio: {removed:?}"
    );
    assert_eq!(rig.one(cover_width), "0");
}

#[test]
fn unreadable_new_cover_does_not_rehash_unchanged_audio_and_loads_on_recovery() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "b.flac");
    rig.scan();
    let cover_width = "SELECT coalesce(p.width, 0) FROM release r
                       LEFT JOIN image p ON p.id = r.display_image_id";
    assert_eq!(rig.one(cover_width), "0");
    let rev_before = rig.revision();

    // Place a brand-new unreadable cover beside the already-scanned album.
    let cover = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&cover, test_png(32, 32)).unwrap();
    rig.stamp(&cover);
    let Some(blocked) = UnreadableFile::block(&cover) else {
        return;
    };

    for attempt in 1..=2 {
        let summary = rig.scan();
        assert_eq!(
            (summary.unchanged, summary.changed, summary.bytes_read),
            (1, 0, 0),
            "unreadable new cover scan {attempt}: {summary:?}"
        );
        assert_eq!(rig.revision(), rev_before);
        assert_eq!(rig.one(cover_width), "0");
    }

    // Recovery attaches the cover without rehashing the unchanged audio file.
    drop(blocked);
    let recovered = rig.scan();
    assert_eq!(
        (recovered.unchanged, recovered.changed, recovered.bytes_read),
        (0, 1, 0),
        "recovery scan: {recovered:?}"
    );
    assert_eq!(rig.one(cover_width), "32");
}

#[test]
fn audio_update_during_unreadable_cover_retains_prior_artwork() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "a.flac");
    let cover = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&cover, test_png(24, 24)).unwrap();
    rig.stamp(&cover);
    rig.scan();
    let cover_width = "SELECT coalesce(p.width, 0) FROM release r
                       LEFT JOIN image p ON p.id = r.display_image_id";
    assert_eq!(rig.one(cover_width), "24");

    // Retag the audio file while the cover is temporarily unreadable.
    rig.put("Tin Weather/01.flac", "a.retagged.flac");
    let Some(blocked) = UnreadableFile::block(&cover) else {
        return;
    };
    let summary = rig.scan();
    assert_eq!(summary.changed, 1);
    assert!(summary.bytes_read > 0);
    assert_eq!(
        rig.one(cover_width),
        "24",
        "audio retag must keep prior cover when cover read fails"
    );
    drop(blocked);
}

#[test]
fn same_folder_rename_during_unreadable_cover_retains_prior_artwork() {
    for staged_bytes in [64 << 20, 0] {
        let mut rig = Rig::new();
        rig.put("Tin Weather/01.flac", "b.flac");
        let cover = rig.root().join("Tin Weather/cover.png");
        std::fs::write(&cover, test_png(28, 28)).unwrap();
        rig.stamp(&cover);
        rig.scan();
        let cover_width = "SELECT coalesce(p.width, 0) FROM release r
                           LEFT JOIN image p ON p.id = r.display_image_id";
        assert_eq!(rig.one(cover_width), "28");

        std::fs::rename(
            rig.root().join("Tin Weather/01.flac"),
            rig.root().join("Tin Weather/Song.flac"),
        )
        .unwrap();
        let Some(blocked) = UnreadableFile::block(&cover) else {
            return;
        };
        let settings = ScanSettings {
            staged_bytes,
            ..ScanSettings::default()
        };
        let source = rig.main.clone();
        let summary = rig.try_scan(&source, settings).unwrap();
        assert_eq!(summary.moved, 1, "staged_bytes={staged_bytes}: {summary:?}");
        assert_eq!(
            rig.one(cover_width),
            "28",
            "same-folder rename must retain prior cover (staged_bytes={staged_bytes})"
        );
        drop(blocked);

        // Moving into a different folder with an unreadable cover must not carry
        // the old folder's cover across folders.
        let other = rig.root().join("Elsewhere");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::rename(
            rig.root().join("Tin Weather/Song.flac"),
            other.join("Song.flac"),
        )
        .unwrap();
        let other_cover = other.join("cover.png");
        std::fs::write(&other_cover, test_png(48, 48)).unwrap();
        rig.stamp(&other_cover);
        let Some(blocked_other) = UnreadableFile::block(&other_cover) else {
            return;
        };
        let cross = rig.try_scan(&source, settings).unwrap();
        assert_eq!(cross.moved, 1, "staged_bytes={staged_bytes}: {cross:?}");
        assert_eq!(
            rig.one(cover_width),
            "0",
            "cross-folder move must not carry another folder's cover"
        );
        drop(blocked_other);
    }
}

#[test]
fn cover_only_step_resumes_cleanly_after_crash_between_commit_and_checkpoint() {
    let mut rig = Rig::new();
    rig.put("Tin Weather/01.flac", "b.flac");
    rig.put("Tin Weather/02.mp3", "a.retagged.mp3");
    let cover = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&cover, test_png(30, 20)).unwrap();
    rig.stamp(&cover);
    rig.scan();

    std::fs::write(&cover, test_png(44, 44)).unwrap();
    rig.stamp(&cover);
    let settings = ScanSettings {
        batch_files: 1,
        fail_after_step: Some(1),
        ..ScanSettings::default()
    };
    let source = rig.main.clone();
    let err = rig.try_scan(&source, settings).unwrap_err();
    assert!(matches!(err, crate::Error::FailPoint), "{err:?}");

    let resumed = rig
        .resume(ScanSettings {
            batch_files: 1,
            ..ScanSettings::default()
        })
        .unwrap();
    assert_eq!(resumed.changed, 2, "{resumed:?}");
    assert_eq!(resumed.bytes_read, 0, "{resumed:?}");
    assert_eq!(
        rig.one(
            "SELECT coalesce(p.width, 0) FROM release r
             LEFT JOIN image p ON p.id = r.display_image_id"
        ),
        "44"
    );
}

/// A scan before version 2 recorded the PNG header without decoding the pixels.
fn seed_unchecked_cover(rig: &mut Rig, source: &Source, fixture: &str) -> PathBuf {
    use ritornel_domain::payload::FolderImage;

    let root = rig.scratch.path().join(&source.name);
    rig.put_at(&root.join("01.flac"), fixture);
    let cover = root.join("cover.png");
    let png = test_png(400, 400);
    let header = &png[..33];
    std::fs::write(&cover, header).unwrap();
    let image = FolderImage {
        name: "cover.png".to_owned(),
        mtime_ms: crate::walk::mtime_ms(&cover.metadata().unwrap()),
        picture: ritornel_audio::picture(header, None),
    };
    let mut payload = crate::media::read_file(&root, "01.flac", 0, 0, vec![image]);
    payload.v = 1;
    rig.library
        .record(
            WriteRequest {
                method: "scan.step",
                command: None,
                client: None,
            },
            source.row,
            vec![crate::scan_store::RecordOp::New(payload)],
            String::new(),
        )
        .unwrap();
    cover
}

const PAYLOAD_V: &str = "SELECT json_extract(CAST(zstd_decompress(sr.payload_zstd) AS TEXT), '$.v')
     FROM source_item si JOIN source_item_revision sr ON sr.id = si.current_revision_id
     ORDER BY si.id";

#[test]
fn unavailable_cover_defers_upgrade_until_checked() {
    let mut rig = Rig::new();
    let main = rig.main.clone();
    let cover = seed_unchecked_cover(&mut rig, &main, "b.flac");
    rig.library.catch_up_catalog().unwrap();
    let displayed = "SELECT count(display_image_id) FROM release";
    assert_eq!(rig.one(displayed), "1");
    let revision = rig.revision();
    let Some(blocked) = UnreadableFile::block(&cover) else {
        return;
    };
    let scan = rig.scan();
    assert_eq!((scan.changed, scan.unchanged, scan.bytes_read), (0, 1, 0));
    assert_eq!(rig.revision(), revision);
    assert_eq!(rig.one(PAYLOAD_V), "1");
    assert_eq!(rig.one(displayed), "1");

    drop(blocked);
    let scan = rig.scan();
    assert_eq!((scan.changed, scan.bytes_read), (1, 0));
    assert_eq!(rig.one(displayed), "0");
    assert_eq!(rig.one(PAYLOAD_V), "2");
    assert_eq!(rig.scan().unchanged, 1);
}

#[test]
fn unchecked_cover_survives_other_edits_without_claiming_an_upgrade() {
    let mut rig = Rig::new();
    let main = rig.main.clone();
    let cover = seed_unchecked_cover(&mut rig, &main, "b.flac");
    rig.library.catch_up_catalog().unwrap();
    let Some(blocked) = UnreadableFile::block(&cover) else {
        return;
    };
    std::fs::write(rig.root().join("front.png"), test_png(8, 8)).unwrap();
    assert_eq!(rig.scan().changed, 1);
    assert_eq!(rig.one(PAYLOAD_V), "1");
    rig.stamp(&rig.root().join("01.flac"));
    assert_eq!(rig.scan().changed, 1);
    assert_eq!(rig.one(PAYLOAD_V), "1");
    std::fs::rename(rig.root().join("01.flac"), rig.root().join("02.flac")).unwrap();
    assert_eq!(rig.scan().moved, 1);
    assert_eq!(rig.one(PAYLOAD_V), "1");
    drop(blocked);
    assert_eq!(rig.scan().changed, 1);
    assert_eq!(rig.one(PAYLOAD_V), "2");
    assert_eq!(
        rig.one("SELECT width FROM image JOIN release ON image.id = display_image_id"),
        "8"
    );
}

#[test]
fn shared_image_correction_reaches_unscanned_source() {
    let mut rig = Rig::new();
    let main = rig.main.clone();
    let other = rig.add_root("other");
    seed_unchecked_cover(&mut rig, &main, "b.flac");
    seed_unchecked_cover(&mut rig, &other, "b.compilation.flac");
    rig.library.catch_up_catalog().unwrap();
    let displayed = "SELECT count(*), count(display_image_id), count(DISTINCT display_image_id)
                     FROM release";
    assert_eq!(rig.one(displayed), "2|2|1");
    let rehydrates = rig.library.resident_rehydrate_count();
    assert_eq!(rig.scan().changed, 1);
    assert_eq!(rig.library.resident_rehydrate_count(), rehydrates);
    assert_eq!(rig.rows(PAYLOAD_V), ["2", "1"]);
    assert_eq!(rig.one(displayed), "2|0|0");
}

#[test]
fn sibling_discs_read_parent_cover_once_per_scan() {
    let mut rig = Rig::new();
    rig.put("CD1/01.flac", "b.flac");
    rig.put("CD2/02.flac", "a.retagged.flac");
    let path = rig.root().join("cover.png");
    std::fs::write(&path, test_png(320, 320)).unwrap();
    let Some(blocked) = UnreadableFile::block(&path) else {
        return;
    };
    for batch_files in [2, 1] {
        let settings = ScanSettings {
            batch_files,
            ..ScanSettings::default()
        };
        rig.try_scan(&rig.main.clone(), settings).unwrap();
        let job = rig.server.jobs(1).unwrap().remove(0).id;
        let skipped: i64 = rig
            .server
            .read(move |conn| {
                Ok(conn.query_row(
                    "SELECT count(*) FROM job_item
                 WHERE job_id = ?1 AND item_ref = 'cover.png' AND state = 'skipped'",
                    [job],
                    ritornel_store::sql_row::scalar,
                )?)
            })
            .unwrap();
        assert_eq!(skipped, 1);
    }
    drop(blocked);
    assert_eq!(rig.scan().changed, 2);
    assert_eq!(
        rig.rows("SELECT file_name FROM revision_image"),
        ["../cover.png"; 2]
    );
}
