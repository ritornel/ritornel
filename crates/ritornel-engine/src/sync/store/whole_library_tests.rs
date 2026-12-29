//! Plans made from the songs they need, against plans made from a read of the
//! whole library, over a library, a device and rules that change at random.

use std::collections::BTreeMap;
use std::sync::Arc;

use ritornel_contract::{
    AlbumRef, DeviceBasis, DeviceChoice, DeviceHiRes, DeviceLossyTarget, Filter, ListParams,
    Predicate, QueryCollection, Sort, SortKey, SyncActionKind as Kind, SyncActionReason as Reason,
};
use ritornel_device::{DeviceDriver, Storage};

use super::*;
use crate::sync::{
    Action, Choice, Destination, FolderDriver, Inputs, Naming, Plan, Seen, Speed, SyncLabel,
};
use crate::testing::{CountingEntropy, FixedClock, Scratch};

const TARGET: Id = Id::from_bytes([0xd1; 16]);
const PLAYS: [&str; 2] = ["flac", "mp3"];
/// Songs, their albums, and the files there are, some of them second copies.
const SONGS: i64 = 84;
const ALBUMS: i64 = 16;
const FILES: i64 = 112;

/// The public ID of the row `row`, as the library made here gives it.
fn id(row: i64) -> Id {
    Id::from_bytes(i128::from(row).to_be_bytes())
}

/// xorshift64*: the same choices for the same seed everywhere.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: i64) -> i64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let roll = self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33;
        i64::try_from(roll).unwrap() % n
    }

    fn one_in(&mut self, n: i64) -> bool {
        self.below(n) == 0
    }

    fn song(&mut self) -> i64 {
        1_000 + self.below(SONGS)
    }

    fn album(&mut self) -> i64 {
        300 + self.below(ALBUMS)
    }
}

struct Rig {
    scratch: Scratch,
    library: LibraryStore,
    server: Id,
    dice: Dice,
    /// Songs and albums merged into others.
    merged: BTreeMap<i64, i64>,
    objects: i64,
}

fn request() -> WriteRequest {
    WriteRequest {
        method: "test.whole",
        command: None,
        client: None,
    }
}

impl Rig {
    fn new(seed: u64) -> Self {
        let clock = Arc::new(FixedClock::at(1_794_776_400_000));
        let entropy = Arc::new(CountingEntropy::default());
        let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
        let (server, _) = servers.ensure_identity("desk").unwrap();
        let (library, _) =
            LibraryStore::create_in_memory(&server, request(), |_| String::new(), clock, entropy)
                .unwrap();
        let rig = Self {
            scratch: Scratch::new(),
            library,
            server: server.server_id,
            dice: Dice(seed),
            merged: BTreeMap::new(),
            objects: 0,
        };
        std::fs::create_dir(rig.root()).unwrap();
        rig.sql(CATALOG);
        for file in 0..FILES {
            rig.write_file(file, 10 + usize::try_from(file).unwrap());
        }
        rig
    }

    fn sql(&self, sql: &str) {
        let sql = sql.to_owned();
        let scoped = request().scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
        let written = self.library.write(scoped, move |write| {
            write.connection().execute_batch(&sql)?;
            Ok(String::new())
        });
        written.unwrap();
    }

    fn root(&self) -> PathBuf {
        self.scratch.path().join("music")
    }

    /// Writes a master, and records its length and time as a scan does.
    fn write_file(&self, file: i64, bytes: usize) {
        let path = self.root().join(format!("{file}.flac"));
        std::fs::write(&path, vec![b'a'; bytes]).unwrap();
        let facts = FileFacts::of(&std::fs::metadata(path).unwrap());
        self.sql(&format!(
            "UPDATE source_item SET size_bytes = {}, mtime_ms = {} WHERE id = {}",
            facts.size_bytes,
            facts.mtime_ms,
            4_000 + file
        ));
    }

    fn merge(&mut self, kind: &str, from: i64, into: i64) {
        if from == into || self.merged.contains_key(&from) || self.merged.contains_key(&into) {
            return;
        }
        // A successor is one hop away.
        for next in self.merged.values_mut().filter(|next| **next == from) {
            *next = into;
        }
        self.merged.insert(from, into);
        self.sql(&format!(
            "UPDATE entity_successor SET successor_id = {into} WHERE successor_id = {from};
             INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
             VALUES ({from}, '{kind}', {into}, 1);"
        ));
    }

    /// Something happens to the library, its files or the device.
    fn change(&mut self) {
        let (song, other) = (self.dice.song(), self.dice.song());
        let (album, onto) = (self.dice.album(), self.dice.album());
        let file = self.dice.below(FILES);
        let item = 4_000 + file;
        match self.dice.below(15) {
            0 => {
                self.merge("track", song, other);
                // Its own row leaves the lists, as a rule at the same time.
                if self.merged.contains_key(&song) && !self.dice.one_in(4) {
                    self.sql(&format!(
                        "UPDATE track SET listed = 0, filed_title = NULL WHERE id = {song}"
                    ));
                }
            }
            1 => {
                self.merge("release", album, onto);
                if self.merged.contains_key(&album) {
                    self.sql(&format!("UPDATE release SET listed = 0 WHERE id = {album}"));
                }
            }
            // One that was merged is split off again.
            2 | 3 => {
                let nth = self.dice.below(8);
                let split = self.merged.keys().nth(usize::try_from(nth).unwrap());
                if let Some(split) = split.copied() {
                    self.merged.remove(&split);
                    self.sql(&format!(
                        "DELETE FROM entity_successor WHERE entity_id = {split};
                         UPDATE track SET listed = 1, filed_title = display_title
                         WHERE id = {split};
                         UPDATE release SET listed = 1 WHERE id = {split} AND tile_key IS NOT NULL
                           AND NOT EXISTS (SELECT 1 FROM release o WHERE o.listed = 1
                                           AND o.tile_key = release.tile_key)"
                    ));
                }
            }
            4 => self.sql(&format!(
                "UPDATE track SET release_id = {album} WHERE id = {song}"
            )),
            5 => self.sql(&format!(
                "UPDATE track SET release_id = NULL WHERE id = {song}"
            )),
            6 => {
                let (disc, number) = (self.dice.below(4), self.dice.below(9));
                self.sql(&format!(
                    "UPDATE track SET display_title = 'Song {file}', filed_title =
                       CASE WHEN filed_title IS NOT NULL THEN 'song {file}' END,
                       display_disc_number = nullif({disc}, 0),
                       display_track_number = nullif({number}, 0) WHERE id = {song}"
                ));
            }
            7 => self.sql(&format!(
                "UPDATE source_item SET retired_at_ms = CASE WHEN retired_at_ms IS NULL THEN 5 END
                 WHERE id = {item}"
            )),
            8 => self.sql(&format!(
                "UPDATE source_item SET missing_since_ms =
                   CASE WHEN missing_since_ms IS NULL THEN 5 END WHERE id = {item}"
            )),
            // The file is another song's copy, which leaves its own with less.
            9 => self.sql(&format!(
                "UPDATE placement SET (track_id, recording_id) =
                   (SELECT id, recording_id FROM track WHERE id = {song})
                 WHERE source_item_id = {item}"
            )),
            // Its file goes, or is written over with no scan since.
            10 => {
                let path = self.root().join(format!("{file}.flac"));
                let goes = self.dice.one_in(2);
                if goes {
                    let _ = std::fs::remove_file(path);
                } else {
                    std::fs::write(path, vec![b'b'; 300]).unwrap();
                }
            }
            11 => {
                let bytes = 10 + self.dice.below(200);
                self.write_file(file, usize::try_from(bytes).unwrap());
            }
            // A group shows its other edition, or one that has none goes.
            12 => {
                let group = 200 + self.dice.below(12);
                self.sql(&format!(
                    "UPDATE release SET listed = 1 - listed,
                       tile_key = CASE WHEN tile_key IS NULL THEN {group} END
                     WHERE release_group_id = {group} AND (tile_key IS NULL OR tile_key > 0)
                       AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = id)"
                ));
            }
            // The device has one more album, or loses the record of some songs.
            13 => {
                self.objects += 1;
                self.sql(&format!(
                    "INSERT INTO device_object
                       (device_id, epoch_id, track_id, source_item_id, source_revision_id,
                        object_key, projection_key, size_bytes, sampled_hash, file_hash,
                        written_at_ms, rev)
                     SELECT 1, 1, t.id, min(p.source_item_id),
                            1000 + min(p.source_item_id), 'Music/{0}/' || t.id || '.flac',
                            randomblob(32), 1000 + t.id, randomblob(32), randomblob(32), 1, 1
                     FROM track t JOIN placement p ON p.track_id = t.id
                     WHERE t.release_id = {album} OR t.id = {song} GROUP BY t.id",
                    self.objects
                ));
            }
            _ => {
                let nth = self.dice.below(7);
                self.sql(&format!(
                    "UPDATE device_object SET ended_at_ms = 9, end_reason = 'removed'
                     WHERE ended_at_ms IS NULL AND track_id % 7 = {nth}"
                ));
            }
        }
    }

    fn query(&mut self, list: &ListKind) -> Query {
        let songs = *list == ListKind::Tracks;
        let key = match self.dice.below(3) {
            0 => SortKey::Title,
            1 if songs => SortKey::Album,
            1 => SortKey::Artist,
            _ if songs => SortKey::Title,
            _ => SortKey::Year,
        };
        let artist = id(100 + self.dice.below(4)).into();
        let predicate = match self.dice.below(6) {
            0 => Some(Predicate::ByArtist { artist_id: artist }),
            1 | 2 if songs => Some(Predicate::Tracks {
                track_ids: (0..12).map(|_| id(self.dice.song()).into()).collect(),
            }),
            1 | 2 => Some(Predicate::Albums {
                albums: (0..5)
                    .map(|_| AlbumRef::ReleaseGroup {
                        id: id(200 + self.dice.below(12)).into(),
                    })
                    .collect(),
            }),
            3 => Some(Predicate::Albums {
                albums: (0..4)
                    .map(|_| AlbumRef::Release {
                        id: id(self.dice.album()).into(),
                    })
                    .collect(),
            }),
            _ => None,
        };
        Query {
            sort: Some(vec![Sort { key }]),
            filter: predicate.map(|predicate| Filter {
                version: 1,
                predicate,
            }),
            ..Query::default()
        }
    }

    /// Other rules and settings for the device.
    fn rule(&mut self) {
        self.sql("DELETE FROM sync_rule");
        for position in 0..self.dice.below(5) {
            let list = if self.dice.one_in(2) {
                ListKind::Albums
            } else {
                ListKind::Tracks
            };
            let query = self.query(&list);
            let role = ["in_order", "in_order", "always", "exclude"][self.dice.below(4) as usize];
            let unit = ["albums", "tracks"][self.dice.below(2) as usize];
            let limit = self.dice.below(12);
            let saved = SavedQuery { list, query }.json().unwrap();
            self.sql(&format!(
                "INSERT INTO sync_rule
                   (public_uuid, device_id, role, position, query_json, unit, row_limit, rev)
                 VALUES (unhex(printf('%032x', 8000 + {position})), 1, '{role}', {position},
                         '{saved}', '{unit}', nullif({limit}, 0), 1)"
            ));
        }
        let format = match self.dice.below(3) {
            0 => DeviceFormat::Encode {
                target: DeviceLossyTarget::Mp3 {
                    mode: ritornel_contract::transcode::Mp3::V0,
                },
            },
            1 => DeviceFormat::Lossless {
                hi_res: DeviceHiRes::Cd,
            },
            _ => DeviceFormat::Lossless {
                hi_res: DeviceHiRes::AsIs,
            },
        };
        let format = serde_json::to_string(&format).unwrap();
        let full = ["ask", "fill"][self.dice.below(2) as usize];
        let most = self.dice.below(3) * 9_000;
        self.sql(&format!(
            "UPDATE device SET format_json = '{format}', when_full = '{full}',
               limit_bytes = nullif({most}, 0)"
        ));
    }

    /// The device's rules, worked out from the public lists and every song.
    fn whole_rules(&self) -> Vec<Rule> {
        type Stored = (Id, String, String, String, Option<u32>);
        let (stored, songs, rows): (Vec<Stored>, RowsOf, HashMap<Id, i64>) = self
            .library
            .read_snapshot(|connection| {
                let mut rules = connection.prepare(
                    "SELECT public_uuid, role, unit, query_json, row_limit FROM sync_rule
                     ORDER BY position",
                )?;
                let rules = rules.query_map([], |row| {
                    let id = Id::from_bytes(row.get(0)?);
                    Ok((id, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
                })?;
                let mut songs = connection.prepare(
                    "SELECT ta.id,
                            CASE WHEN ta.release_id IS NOT NULL
                                 THEN coalesce(srel.successor_id, ta.release_id) END
                     FROM track ta
                     LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
                     WHERE ta.filed_title IS NOT NULL
                     ORDER BY ta.display_disc_number IS NULL, ta.display_disc_number,
                              ta.display_track_number IS NULL, ta.display_track_number, ta.id",
                )?;
                let songs = songs.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
                let mut rows = connection.prepare(
                    "SELECT public_uuid, id FROM track
                     UNION ALL SELECT public_uuid, id FROM release",
                )?;
                let rows =
                    rows.query_map([], |row| Ok((Id::from_bytes(row.get(0)?), row.get(1)?)))?;
                Ok((
                    rules.collect::<Result<_, _>>()?,
                    songs.collect::<Result<_, _>>()?,
                    rows.collect::<Result<_, _>>()?,
                ))
            })
            .unwrap();
        let worked_out = stored.into_iter().map(|(id, role, unit, saved, limit)| {
            let SavedQuery { list, query } = serde_json::from_str(&saved).unwrap();
            let albums = list == ListKind::Albums;
            let sort = query.sort.map(|sort| sort[0].key.clone());
            let named: Vec<Id> = if albums {
                let params = ListParams {
                    filter: query.filter,
                    sort,
                    limit: Some(limit.unwrap_or(500).into()),
                    ..ListParams::default()
                };
                let page = self.library.list_albums(&params, false).unwrap();
                page.items
                    .into_iter()
                    .map(|tile| tile.shown_release_id.unwrap().into())
                    .collect()
            } else {
                // The list of songs leaves out one that was merged and is
                // filed still, which a rule names.
                let filter = query.filter.as_ref();
                let (named, _) = self
                    .library
                    .resolve_playback_query(QueryCollection::Tracks, sort, filter, None, None)
                    .unwrap();
                let most = limit.map_or(usize::MAX, |limit| usize::try_from(limit).unwrap());
                named.into_iter().take(most).collect()
            };
            Rule {
                id,
                role: match role.as_str() {
                    "always" => DeviceRole::Always,
                    "exclude" => DeviceRole::Exclude,
                    _ => DeviceRole::InOrder,
                },
                unit: match unit.as_str() {
                    "albums" => DeviceUnit::Albums,
                    _ => DeviceUnit::Tracks,
                },
                rows: named
                    .iter()
                    .map(|named| {
                        let row = rows[named];
                        let of = |(song, album): &&(i64, Option<i64>)| match albums {
                            true => *album == Some(row),
                            false => *song == row,
                        };
                        songs.iter().filter(of).copied().collect()
                    })
                    .collect(),
            }
        });
        worked_out.collect()
    }

    /// What a plan is made from, with every song of the library read.
    fn whole(&self) -> Read {
        let units = claim(&self.whole_rules());
        let server = self.server;
        let read = self.library.read_snapshot(move |connection| {
            let row = target_row(connection, TARGET)?;
            let mut every = connection.prepare("SELECT id FROM track")?;
            let every: Vec<i64> = every
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            let mut copies = whole_copies(connection, server)?;
            let revision = "SELECT rev FROM library_meta";
            Ok(Read {
                revision: connection.query_row(revision, [], |row| row.get(0))?,
                settings: settings(connection, row)?,
                epoch: epoch(connection, row)?.map(|(_, number, root)| (number, root)),
                baselines: baselines(connection, row, ObjectKeyKind::Path)?,
                doubted: doubted(connection, row, ObjectKeyKind::Path)?,
                copies: every
                    .iter()
                    .map(|song| (*song, copies.remove(song).unwrap_or_default()))
                    .collect(),
                shown: whole_shown(connection)?,
                units,
            })
        });
        read.unwrap()
    }

    /// What is recorded as on the device.
    fn recorded(&self) -> Vec<Baseline> {
        let recorded = self.library.sync_recorded(TARGET, ObjectKeyKind::Path);
        recorded.unwrap().0
    }

    fn snapshot(&self, read: Read) -> SyncSnapshot {
        SyncSnapshot {
            library: self.library.library_id(),
            metadata_mode: MetadataMode::Embedded,
            places: places_of(&read.copies),
            read,
            roots: self.roots(),
        }
    }

    fn roots(&self) -> HashMap<String, PathBuf> {
        HashMap::from([("music".to_owned(), self.root())])
    }

    /// The plan is carried out: what it writes and removes is recorded, so that
    /// the next stands on files as they would be written.
    fn carry_out(&self, plan: &Plan) {
        let (mut ended, mut written) = (String::new(), String::new());
        let mut end = |object: i64, reason: &str| {
            ended += &format!(
                "UPDATE device_object SET ended_at_ms = 9, end_reason = '{reason}'
                 WHERE id = {object};"
            );
        };
        for closing in &plan.close {
            end(closing.object, closing.reason.as_str());
        }
        for action in plan
            .actions
            .iter()
            .filter(|action| matches!(action.kind, Kind::Add | Kind::Replace | Kind::Remove))
        {
            if let Some((object, _)) = &action.old {
                end(*object, "replaced");
            }
            let key = action.destination.as_ref().and_then(Destination::key);
            let (Some(file), Some(key), Some(song)) = (&action.file, key, action.appearance) else {
                continue;
            };
            if action.kind == Kind::Remove {
                continue;
            }
            let hex: String = file
                .key
                .as_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            written += &format!(
                "INSERT INTO device_object
                   (device_id, epoch_id, track_id, source_item_id, source_revision_id, object_key,
                    projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
                 VALUES (1, 1, {song}, {}, {}, '{}', X'{hex}', {}, randomblob(32), randomblob(32),
                         1, 1);",
                file.item,
                file.revision,
                key.to_storage(),
                file.size.bytes,
            );
        }
        self.sql(&(ended + &written));
    }

    /// What the device was found to hold: what was recorded, but for some that
    /// are gone and some that are other files.
    fn seen(&mut self, baselines: &[Baseline]) -> Seen {
        let mut seen = Seen::as_recorded(baselines, Vec::new());
        let (gone, changed) = (self.dice.below(11), self.dice.below(11));
        for (at, baseline) in (0..).zip(baselines) {
            let key = &baseline.object_key;
            if at % 11 == gone {
                seen.objects.retain(|object| object.key != *key);
                seen.asked.insert(key.clone(), None);
            } else if at % 11 == changed {
                let found = seen.objects.iter_mut().find(|object| object.key == *key);
                found.unwrap().bytes += 1;
                let signature = signature(1, [7; 32]);
                seen.signed.insert(key.clone(), Some(signature));
            }
        }
        seen
    }
}

type RowsOf = Vec<(i64, Option<i64>)>;

/// What is known of an encode: of some, their length.
fn known(_: Profile, asset: AudioAsset, _: GainTags) -> Result<KnownEncode, Error> {
    let first = asset.hash.as_bytes()[0];
    Ok(first
        .is_multiple_of(3)
        .then_some((u64::from(first), first.is_multiple_of(2))))
}

fn plan(inputs: &SyncInputs, seen: &Seen, choices: &[Choice], free_bytes: u64) -> Plan {
    Plan::of(&Inputs {
        target: TARGET,
        key_kind: ObjectKeyKind::Path,
        metadata_mode: MetadataMode::Embedded,
        naming: Naming {
            music_root: "Music",
            prefix_bytes: 0,
            max_bytes: 250,
        },
        units: &inputs.units,
        tracks: &inputs.tracks,
        baselines: &inputs.baselines,
        seen,
        basis: DeviceBasis::Live,
        storage: Storage {
            total_bytes: 1_000_000,
            free_bytes,
            cluster_bytes: 1,
        },
        settings: inputs.settings.room,
        choices,
        speed: Speed {
            write_bps: 1_000,
            encode_rate: 1.0,
        },
        master: &|appearance| inputs.master(appearance),
    })
}

#[test]
fn plans_are_those_made_from_the_whole_library() {
    let mut told: BTreeMap<String, usize> = BTreeMap::new();
    let mut cut = 0;
    for seed in 1..=6 {
        let mut rig = Rig::new(seed);
        let device = FolderDriver::new(PLAYS.to_vec(), None).description();
        for round in 0..60 {
            for _ in 0..4 {
                rig.change();
            }
            rig.rule();
            let at = format!("seed {seed}, round {round}");
            let new = rig
                .library
                .sync_inputs_in(TARGET, rig.server, &rig.roots(), &device, None, known)
                .unwrap();
            let read = rig.whole();
            let format = read.settings.format;
            let mut on_album: HashMap<Id, u64> = HashMap::new();
            for album in read.shown.values().filter_map(|one| one.album) {
                *on_album.entry(album).or_default() += 1;
            }
            let old = rig.snapshot(read);
            let whole = old.inputs_for(&PLAYS, format, known).unwrap();
            assert_eq!(new.units, whole.units, "{at}");
            assert_eq!(new.tracks, whole.tracks, "{at}");
            assert_eq!(new.baselines, whole.baselines, "{at}");
            let recipes = |of: &SyncInputs| format!("{:?}", BTreeMap::from_iter(&of.recipes));
            assert_eq!(recipes(&new), recipes(&whole), "{at}");

            let seen = rig.seen(&new.baselines);
            let free = u64::try_from(rig.dice.below(3) * 9_000).unwrap();
            let first = plan(&whole, &seen, &[], free);
            assert_eq!(plan(&new, &seen, &[], free), first, "{at}");
            // The person says what becomes of some of the conflicts.
            let choices: Vec<Choice> = first
                .actions
                .iter()
                .filter_map(|action| {
                    let signature = action.conflict.as_ref()?.signature?;
                    let choice = match rig.dice.below(3) {
                        0 => DeviceChoice::KeepLibrary,
                        1 => DeviceChoice::KeepDevice,
                        _ => return None,
                    };
                    Some(Choice {
                        action: action.id,
                        signature: signature_text(&signature),
                        choice,
                    })
                })
                .collect();
            let chosen = plan(&whole, &seen, &choices, free);
            assert_eq!(plan(&new, &seen, &choices, free), chosen, "{at}");

            let songs: Vec<i64> = chosen
                .actions
                .iter()
                .filter_map(|one| one.appearance)
                .collect();
            let labels: HashMap<i64, SyncLabel> = songs
                .iter()
                .filter_map(|song| {
                    let one = old.read.shown.get(song)?;
                    let label = SyncLabel {
                        title: one.title.clone(),
                        artist: one.artist.clone(),
                        album: one.album_title.clone(),
                        album_artist: one.album_artist.clone(),
                        art: one.art.map(|(art, _)| art),
                        album_tracks: one.album.map(|album| on_album[&album]),
                    };
                    Some((*song, label))
                })
                .collect();
            assert_eq!(rig.library.sync_labels(&songs).unwrap(), labels, "{at}");

            for action in &chosen.actions {
                *told
                    .entry(format!("{:?} {:?}", action.kind, action.reason))
                    .or_default() += 1;
            }
            if rig.dice.one_in(2) {
                rig.carry_out(&chosen);
            }
            cut += usize::from(!chosen.fits);
        }
    }
    // It is of use only while these come up.
    for way in [
        "Add Rule",
        "Replace Audio",
        "Remove NotWanted",
        "Remove MasterGone",
        "Conflict MasterGone",
        "Blocked MasterUnavailable",
        "Blocked NoMaster",
    ] {
        assert!(told.get(way).is_some_and(|n| *n >= 10), "{way}: {told:?}");
    }
    assert!(cut >= 10, "a device was full {cut} times");
}

/// A fault in what a plan reads that leaves out songs the rules want: the
/// device keeps every one of them, whatever a person chose for its file before.
#[test]
fn wanted_song_that_a_fault_leaves_out_is_not_removed() {
    let mut without_the_check = 0;
    for seed in 1..=4 {
        let mut rig = Rig::new(seed);
        for round in 0..40 {
            for _ in 0..4 {
                rig.change();
            }
            rig.rule();
            let right = rig.whole();
            let format = right.settings.format;
            let held: HashSet<i64> = right.baselines.iter().map(|one| one.appearance).collect();
            let mut left_out: HashSet<i64> = right.shown.keys().copied().collect();
            left_out.retain(|song| held.contains(song) && (song + round) % 2 == 0);
            left_out.retain(|song| right.units.iter().any(|unit| unit.tracks.contains(song)));
            let seen = rig.seen(&right.baselines);
            let right = rig
                .snapshot(right)
                .inputs_for(&PLAYS, format, known)
                .unwrap();
            // Of every conflict there is, the library's file is to be kept.
            let choices: Vec<Choice> = plan(&right, &seen, &[], 9_000)
                .actions
                .iter()
                .filter_map(|action| {
                    Some(Choice {
                        action: action.id,
                        signature: signature_text(&action.conflict.as_ref()?.signature?),
                        choice: DeviceChoice::KeepLibrary,
                    })
                })
                .collect();
            let right = plan(&right, &seen, &choices, 9_000);
            let removed = |checked: bool| {
                let (server, now_ms) = (rig.server, rig.library.clock_now_ms());
                let read = rig.library.read_snapshot(|connection| {
                    let row = target_row(connection, TARGET)?;
                    let read = read_inputs(connection, TARGET, server, ObjectKeyKind::Path, now_ms);
                    let mut read = read.unwrap();
                    for unit in &mut read.units {
                        unit.tracks.retain(|song| !left_out.contains(song));
                    }
                    read.shown.retain(|song, _| !left_out.contains(song));
                    if checked {
                        keep_asked_for(connection, row, now_ms, &mut read).unwrap();
                    }
                    Ok(read)
                });
                let snapshot = rig.snapshot(read.unwrap());
                let inputs = snapshot.inputs_for(&PLAYS, format, known).unwrap();
                let plan = plan(&inputs, &seen, &choices, 9_000);
                let removes = plan
                    .actions
                    .into_iter()
                    .filter(|one| one.kind == Kind::Remove);
                removes.filter_map(|one| one.old).collect::<HashMap<_, _>>()
            };
            let of_left_out = |removed: &HashMap<i64, ObjectKey>| {
                let left_out = |one: &&Baseline| left_out.contains(&one.appearance);
                let lost = rig.recorded().into_iter().filter(|one| left_out(&one));
                lost.filter(|one| removed.contains_key(&one.object)).count()
            };
            let at = format!("seed {seed}, round {round}");
            let kept = removed(true);
            assert_eq!(of_left_out(&kept), 0, "{at}");
            without_the_check += of_left_out(&removed(false));
            // Nor does it cost another song its place, but where room is short.
            if right.fits {
                for object in kept.keys() {
                    let as_well = |one: &Action| {
                        one.kind == Kind::Remove
                            && one.old.as_ref().is_some_and(|(old, _)| old == object)
                    };
                    assert!(right.actions.iter().any(as_well), "{at}: {object}");
                }
            }
        }
    }
    assert!(
        without_the_check >= 100,
        "{without_the_check} would have been removed"
    );
}

/// The same, of a song that is really left out: its recording was merged into
/// one that has no row, so there is nothing to show of it.
#[test]
fn wanted_song_with_nothing_to_show_stays_on_the_device() {
    let rig = Rig::new(1);
    let saved = r#"{"list":"tracks","query":{}}"#;
    rig.sql(&format!(
        "INSERT INTO sync_rule (public_uuid, device_id, role, position, query_json, unit, rev)
         VALUES (randomblob(16), 1, 'in_order', 0, '{saved}', 'tracks', 1);
         INSERT INTO device_object
           (device_id, epoch_id, track_id, source_item_id, source_revision_id, object_key,
            projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
         VALUES (1, 1, 1001, 4001, 5001, 'a.flac', randomblob(32), 1, randomblob(32),
                 randomblob(32), 1, 1);
         INSERT INTO entity (id, kind, public_uuid, rev)
         VALUES (9000, 'recording', randomblob(16), 1);
         INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
         VALUES (2001, 'recording', 9000, 1);"
    ));
    let device = FolderDriver::new(PLAYS.to_vec(), None).description();
    let inputs = rig
        .library
        .sync_inputs_in(TARGET, rig.server, &rig.roots(), &device, None, known)
        .unwrap();
    assert!(!inputs.tracks.contains_key(&1_001));
    let seen = Seen::as_recorded(&rig.recorded(), Vec::new());
    let plan = plan(&inputs, &seen, &[], 9_000);
    assert_eq!((plan.counts.remove.tracks, plan.unmanaged.len()), (0, 1));
}

/// A song whose copies were not asked for is never taken for one that is gone.
#[test]
fn song_that_was_not_asked_for_is_not_removed() {
    let rig = Rig::new(1);
    rig.sql(
        "INSERT INTO device_object
           (device_id, epoch_id, track_id, source_item_id, source_revision_id, object_key,
            projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
         VALUES (1, 1, 1001, 4001, 5001, 'a.flac', randomblob(32), 1, randomblob(32),
                 randomblob(32), 1, 1);",
    );
    let told = |asked_for: bool| {
        let mut read = rig.whole();
        let format = read.settings.format;
        if !asked_for {
            read.copies.remove(&1_001);
        }
        let inputs = rig
            .snapshot(read)
            .inputs_for(&PLAYS, format, known)
            .unwrap();
        let seen = Seen::as_recorded(&inputs.baselines, Vec::new());
        let plan = plan(&inputs, &seen, &[], 9_000);
        let told = plan
            .actions
            .iter()
            .map(|one| (one.kind, one.reason.clone()));
        told.collect::<Vec<_>>()
    };
    assert_eq!(told(true), [(Kind::Remove, Reason::NotWanted)]);
    assert_eq!(told(false), [(Kind::Blocked, Reason::MasterUnavailable)]);
}

/// Four artists, twelve albums of which four have another edition and two show
/// both, songs on them and on none, and files of ours and of another server's.
const CATALOG: &str = "
WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 199)
INSERT INTO entity (id, kind, public_uuid, rev)
SELECT 100 + i, 'artist', unhex(printf('%032x', 100 + i)), 1 FROM n WHERE i < 4
UNION ALL SELECT 200 + i, 'release_group', unhex(printf('%032x', 200 + i)), 1 FROM n WHERE i < 12
UNION ALL SELECT 300 + i, 'release', unhex(printf('%032x', 300 + i)), 1 FROM n WHERE i < 16
UNION ALL SELECT 1000 + i, 'track', unhex(printf('%032x', 1000 + i)), 1 FROM n WHERE i < 84
UNION ALL SELECT 2000 + i, 'recording', unhex(printf('%032x', 2000 + i)), 1 FROM n WHERE i < 84;
INSERT INTO artist (id, public_uuid, display_name, filed_name, listed, rev)
SELECT id, public_uuid, 'Artist ' || id, 'artist ' || id, 1, 1 FROM entity WHERE kind = 'artist';
INSERT INTO artist_credit (id, display_text, rev) SELECT id, display_name, 1 FROM artist;
INSERT INTO artist_credit_name (artist_credit_id, position, artist_id, credited_name, rev)
SELECT id, 0, id, display_name, 1 FROM artist;
INSERT INTO release_group (id, public_uuid, rev)
SELECT id, public_uuid, 1 FROM entity WHERE kind = 'release_group';
INSERT INTO release (id, public_uuid, release_group_id, display_title, display_artist_credit_id,
  display_year, tile_key, listed, filed_artist, filed_title, plain_title, sort_year, rev)
SELECT id, public_uuid, 200 + (id - 300) % 12, 'Album ' || id, 100 + id % 4, 1970 + id % 9,
  CASE WHEN (id - 300) % 12 IN (2, 3) THEN -id WHEN id < 312 THEN id - 100 END,
  id < 312 OR (id - 300) % 12 IN (2, 3), 'artist ' || id % 4, 'album ' || id, 'album ' || id,
  1970 + id % 9, 1 FROM entity WHERE kind = 'release';
INSERT INTO artist_tile_shelf (artist_id, shelf, filed_title, tile_key, rev)
SELECT display_artist_credit_id, 0, filed_title, tile_key, 1
FROM release WHERE tile_key IS NOT NULL;
INSERT INTO recording (id, public_uuid, display_title, display_artist_credit_id, rev)
SELECT id, public_uuid, 'Song ' || id, 100 + id % 4, 1 FROM entity WHERE kind = 'recording';
INSERT INTO track (id, public_uuid, recording_id, release_id, display_title,
  display_artist_credit_id, display_disc_number, display_track_number, listed, filed_title,
  filed_album_artist, album_title, rev)
SELECT id, public_uuid, id + 1000, CASE WHEN id % 14 > 0 THEN 300 + id % 16 END, 'Song ' || id,
  100 + id % 4, nullif(id % 3, 0), id % 7, 1, 'song ' || id, 'artist ' || id % 4, 'album', 1
FROM entity WHERE kind = 'track';
INSERT INTO server (id, public_uuid, name, created_at_ms, rev)
VALUES (9, randomblob(16), 'another', 0, 1);
INSERT INTO source (id, role, public_uuid, server_id, root_id, name, kind, created_at_ms, rev)
VALUES (91, 'root', randomblob(16), (SELECT min(id) FROM server), NULL, 'music', 'master', 0, 1),
       (92, 'items', randomblob(16), NULL, 91, 'music', 'folder', 0, 1),
       (93, 'root', randomblob(16), 9, NULL, 'music', 'master', 0, 1),
       (94, 'items', randomblob(16), NULL, 93, 'music', 'folder', 0, 1);
WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 111)
INSERT INTO audio_asset (id, public_uuid, hash_scheme, audio_hash, codec, sample_rate_hz,
  channel_layout, bit_depth, bitrate_kbps, lossless, duration_ms, rev)
SELECT 3000 + i, randomblob(16), 1, unhex(printf('%02x%062x', i * 37 % 256, i)),
  CASE i % 5 WHEN 0 THEN 'mp3' WHEN 1 THEN 'aac' ELSE 'flac' END,
  CASE i % 4 WHEN 3 THEN 96000 ELSE 44100 END, 'stereo', CASE WHEN i % 5 > 1 THEN 16 END,
  CASE WHEN i % 5 < 2 THEN 256 END, i % 5 > 1, 1000 + i, 1 FROM n;
INSERT INTO source_item (id, public_uuid, source_id, item_kind, provider_key, first_seen_at_ms, rev)
SELECT id + 1000, randomblob(16), CASE WHEN id % 13 = 0 THEN 94 ELSE 92 END, 'file',
  (id - 3000) || '.flac', 0, 1 FROM audio_asset;
INSERT INTO source_item_revision (id, source_item_id, revision_number, payload_hash, payload_zstd,
  container, audio_asset_id, observed_at_ms, rev)
SELECT id + 2000, id + 1000, 1, randomblob(32), x'00', 'flac', id, 0, 1 FROM audio_asset;
UPDATE source_item SET current_revision_id = id + 1000;
INSERT INTO source_item_facts (revision_id, extractor_version, claims_json, has_mbid,
  has_original_date_year, rev, gain_read, track_gain_db)
SELECT id + 2000, 1, '[]', 0, 0, 1, 1, -(id % 9) FROM audio_asset;
INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
SELECT id + 1000, 2000 + (id - 3000) % 84, 1000 + (id - 3000) % 84, 'new', 1 FROM audio_asset;
INSERT INTO device (id, public_uuid, kind, family, removable, name, setup, format_json,
  folder_purpose, cover_px, id3v1, layout, music_root, reserve_bytes, when_full,
  on_library_change, read_plays, scrobble_plays, created_at_ms, rev)
VALUES (1, x'd1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1', 'folder', 'folder', 0, 'Folder', 'ready',
  '{\"type\":\"lossless\",\"hiRes\":\"as_is\"}', 'plain_copy', 500, 0, 'artist_album', 'Music', 0,
  'ask', 'nothing', 0, 0, 1, 1);
INSERT INTO device_epoch (id, device_id, number, root_uuid, started_at_ms, rev)
VALUES (1, 1, 1, randomblob(16), 1, 1);
";

// What follows is how a plan read the library before it read only the songs it
// needs, kept as it was for the comparison above. Both may go once a release
// that plans from the songs it needs has been out and the planner next changes
// on purpose.

fn whole_copies(connection: &Connection, server: Id) -> Result<HashMap<i64, Vec<CopyRow>>, Error> {
    let mut statement = connection.prepare(
        "SELECT coalesce(sta.successor_id, ta.id), si.id, aa.id, aa.lossless, aa.sample_rate_hz,
                aa.bit_depth, aa.bitrate_kbps, si.missing_since_ms IS NOT NULL, aa.codec,
                sr.container, s.public_uuid = ?1, lr.name,
                si.provider_key, aa.hash_scheme, aa.audio_hash, si.size_bytes, si.mtime_ms,
                coalesce(rg.gain_read, 0), rg.track_gain_db, rg.track_peak, rg.album_gain_db,
                rg.album_peak, si.public_uuid, sr.id, aa.duration_ms
         FROM placement a
         JOIN track ta ON ta.id = a.track_id
         LEFT JOIN entity_successor sta ON sta.entity_id = ta.id
         JOIN source_item si ON si.id = a.source_item_id
         JOIN source_item_revision sr ON sr.id = si.current_revision_id
         JOIN audio_asset aa ON aa.id = sr.audio_asset_id
         JOIN source src ON src.id = si.source_id
         JOIN source lr ON lr.id = src.root_id AND lr.kind = 'master'
         JOIN server s ON s.id = lr.server_id
         LEFT JOIN source_item_facts rg ON rg.revision_id = sr.id
         WHERE si.retired_at_ms IS NULL
           AND si.item_kind = 'file'",
    )?;
    let rows = statement.query_map([server.as_bytes()], |row| {
        let ours: bool = row.get(10)?;
        let codec: String = row.get(8)?;
        let facts = facts(row.get(15)?, row.get(16)?);
        let read: bool = row.get(17)?;
        Ok((
            row.get::<_, i64>(0)?,
            CopyRow {
                candidate: Candidate {
                    source_item: ritornel_domain::SourceItemKey::from_raw(row.get(1)?),
                    asset: ritornel_domain::AudioAssetKey::from_raw(row.get(2)?),
                    // By the codec as well: an asset scanned under an earlier
                    // rule keeps what that said of it.
                    lossless: row.get::<_, bool>(3)? && lossless(&codec),
                    sample_rate_hz: row.get(4)?,
                    bit_depth: row.get(5)?,
                    bitrate_kbps: row.get(6)?,
                    missing: row.get::<_, bool>(7)? || !ours,
                },
                codec,
                container: row.get(9)?,
                place: Place {
                    root: ours.then(|| row.get(11)).transpose()?,
                    rel_path: row.get(12)?,
                    facts,
                },
                asset: AudioAsset {
                    scheme: row.get(13)?,
                    hash: row.get::<_, [u8; 32]>(14)?.into(),
                },
                facts,
                gain: if read {
                    Some(crate::replay_gain::columns(row, 18)?)
                } else {
                    None
                },
                item: Id::from_bytes(row.get(22)?),
                revision: row.get(23)?,
                duration_ms: u64::try_from(row.get::<_, i64>(24)?).unwrap_or(0),
            },
        ))
    })?;
    let mut found: HashMap<i64, Vec<CopyRow>> = HashMap::new();
    for row in rows {
        let (appearance, copy) = row?;
        found.entry(appearance).or_default().push(copy);
    }
    Ok(found)
}

fn whole_shown(connection: &Connection) -> Result<HashMap<i64, Shown>, Error> {
    let mut statement = connection.prepare(
        "SELECT ta.id, ta.public_uuid, rel.public_uuid,
                coalesce(ta.display_title, rec.display_title),
                ac.display_text, rel.display_title, rac.display_text, ta.display_disc_number,
                ta.display_track_number, rel.display_year, pic.public_uuid, pic.content_hash,
                (SELECT count(DISTINCT other.display_disc_number) FROM track other
                 WHERE other.release_id = ta.release_id
                   AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = other.id)) > 1
         FROM track ta
         LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
         JOIN recording rec ON rec.id = coalesce(sr.successor_id, ta.recording_id)
         LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
         LEFT JOIN release rel ON rel.id = coalesce(srel.successor_id, ta.release_id)
         LEFT JOIN artist_credit ac
           ON ac.id = coalesce(ta.display_artist_credit_id, rec.display_artist_credit_id)
         LEFT JOIN artist_credit rac ON rac.id = rel.display_artist_credit_id
         LEFT JOIN image pic ON pic.id = rel.display_image_id
         WHERE NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = ta.id)",
    )?;
    let number = |row: &Row<'_>, at: usize| -> rusqlite::Result<Option<u32>> {
        Ok(row
            .get::<_, Option<i64>>(at)?
            .and_then(|n| u32::try_from(n).ok()))
    };
    let rows = statement.query_map([], |row| {
        let art: Option<[u8; 16]> = row.get(10)?;
        let hash: Option<Vec<u8>> = row.get(11)?;
        Ok((
            row.get::<_, i64>(0)?,
            Shown {
                id: Id::from_bytes(row.get(1)?),
                album: row.get::<_, Option<[u8; 16]>>(2)?.map(Id::from_bytes),
                title: row.get(3)?,
                artist: row.get(4)?,
                album_title: row.get(5)?,
                album_artist: row.get(6)?,
                disc: number(row, 7)?,
                track: number(row, 8)?,
                year: number(row, 9)?.and_then(|year| u16::try_from(year).ok()),
                art: art.zip(hash).map(|(art, hash)| {
                    let hash = <[u8; 32]>::try_from(hash.as_slice())
                        .map_or_else(|_| blake3::hash(&hash), blake3::Hash::from_bytes);
                    (Id::from_bytes(art), hash)
                }),
                several_discs: row.get(12)?,
                release: None,
            },
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}
