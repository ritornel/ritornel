//! The resolver, the catalog and the projector on invented libraries. A
//! fixture is a few lines of what files claim: no audio file is read.
//!
//! [`World`] stands in for the writer: it gives every row the resolution
//! asks for a key and records each new assignment, so a test can resolve
//! the same library again and see that nothing changes.

use std::collections::{BTreeMap, HashMap, HashSet};

use proptest::prelude::*;

use crate::extract::Facts;
use crate::key::{
    ArtistIdKey, AudioAssetKey, CreditKey, DecisionKey, EntityKey, ImageKey, Key, KeyTag,
    RecordingKey, ReleaseGroupKey, ReleaseKey, SourceItemKey, TrackKey,
};
use crate::library::{
    AcrossAlbums, ArtistKeyKind, Current, Decision, ExistingArtistKey, ExistingCredit,
    ExistingRelease, Item, Kind, Library, MetadataEdit, Method, Ref, Resolution, WithheldCause,
};
use crate::normalize::NORMALIZER_VERSION;
use crate::resolve::{Policy, Replacement, judge_replacements, markers_of};
use crate::{catalog, normalize};

/// One invented file. `path` gives the folder and, with no title, the name.
#[derive(Debug, Clone)]
pub(crate) struct File {
    path: &'static str,
    audio: i64,
    facts: Facts,
}

pub(crate) fn file(path: &'static str, audio: i64) -> File {
    File {
        path,
        audio,
        facts: Facts::default(),
    }
}

impl File {
    pub(crate) fn song(mut self, title: &str, artist: &str, seconds: i64) -> Self {
        self.facts.title = Some(title.to_owned());
        self.facts.artist = vec![artist.to_owned()];
        self.facts.duration_ms = Some(seconds * 1000);
        self
    }

    pub(crate) fn on(mut self, album: &str, disc: Option<i64>, track: i64) -> Self {
        self.facts.album = Some(album.to_owned());
        self.facts.disc = disc;
        self.facts.track = Some(track);
        self
    }

    pub(crate) fn by(mut self, album_artist: &str) -> Self {
        self.facts.album_artist = vec![album_artist.to_owned()];
        self
    }

    pub(crate) fn with(mut self, change: impl FnOnce(&mut Facts)) -> Self {
        change(&mut self.facts);
        self
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct World {
    pub(crate) library: Library,
    next: i64,
    rev: i64,
    next_decision: i64,
    /// Live membership as of the end of the previous settle, so retiring a
    /// file between settles still records its departed entity in
    /// `emptied_memory`.
    last_live: HashMap<(Kind, EntityKey), Vec<SourceItemKey>>,
    /// What each row shows, as the projector last wrote it.
    shown: BTreeMap<(Kind, EntityKey), String>,
    /// The policy it settles by: the one scans use unless a test says
    /// otherwise.
    policy: Policy,
}

impl World {
    /// A world that settles by the given policy.
    pub(crate) fn under(policy: Policy) -> Self {
        Self {
            policy,
            ..Self::default()
        }
    }

    pub(crate) fn add(&mut self, file: File) -> SourceItemKey {
        self.next += 1;
        let id = SourceItemKey::from_raw(self.next);
        let (folder, _) = file.path.rsplit_once('/').unwrap_or(("", file.path));
        self.library.items.push(Item {
            id,
            folder: format!("main/{folder}"),
            audio: Some(AudioAssetKey::from_raw(file.audio)),
            lossless: true,
            retired: false,
            first_seen_ms: self.next,
            cover: None,
            facts: file.facts,
            held: Vec::new(),
            current: None,
        });
        id
    }

    pub(crate) fn edit(
        &mut self,
        kind: Kind,
        entity: impl Into<EntityKey>,
        field: &str,
        value: &str,
    ) {
        self.next_decision += 1;
        let entity = entity.into();
        self.library
            .edits
            .retain(|e| !(e.kind == kind && e.entity == entity && e.field == field));
        self.library.edits.push(MetadataEdit {
            decision_id: DecisionKey::from_raw(self.next_decision),
            kind,
            entity,
            field: field.to_owned(),
            value: value.to_owned(),
        });
    }

    fn row<T: KeyTag>(&mut self, r: Ref<Key<T>>) -> Key<T> {
        match r {
            Ref::Row(row) => row,
            Ref::New(_) => {
                self.next += 1;
                Key::from_raw(self.next)
            }
        }
    }

    fn live_members(&self) -> HashMap<(Kind, EntityKey), Vec<SourceItemKey>> {
        let mut out: HashMap<(Kind, EntityKey), Vec<SourceItemKey>> = HashMap::new();
        for item in &self.library.items {
            if item.retired {
                continue;
            }
            let Some(current) = item.current else {
                continue;
            };
            out.entry((Kind::Recording, current.recording.into()))
                .or_default()
                .push(item.id);
            if let Some(app) = current.appearance {
                out.entry((Kind::TrackAppearance, app.into()))
                    .or_default()
                    .push(item.id);
                if let Some((_, Some(rel))) = self.library.appearances.get(&app) {
                    out.entry((Kind::Release, (*rel).into()))
                        .or_default()
                        .push(item.id);
                    if let Some(existing) = self.library.releases.get(rel) {
                        out.entry((Kind::ReleaseGroup, existing.group.into()))
                            .or_default()
                            .push(item.id);
                    }
                }
            }
        }
        out
    }

    /// Resolves, and writes what the resolution asks for.
    pub(crate) fn settle(&mut self) -> Resolution {
        self.rev += 1;
        let mut before = self.live_members();
        for (key, items) in &self.last_live {
            before.entry(*key).or_insert_with(|| items.clone());
        }
        let resolution = catalog::resolve(&self.library, &self.policy);
        let mut created: HashSet<(Kind, EntityKey)> = HashSet::new();
        let recordings: Vec<RecordingKey> = resolution
            .recordings
            .iter()
            .map(|out| {
                let key = self.row(out.r);
                if matches!(out.r, Ref::New(_)) {
                    created.insert((Kind::Recording, key.into()));
                }
                key
            })
            .collect();
        let artists: Vec<ArtistIdKey> = resolution
            .artists
            .iter()
            .map(|out| self.row(out.r))
            .collect();
        for (out, row) in resolution.artists.iter().zip(&artists) {
            if let Some((kind, value)) = &out.key {
                let normalizer_version =
                    (*kind == ArtistKeyKind::Name).then_some(NORMALIZER_VERSION);
                if *kind == ArtistKeyKind::Name {
                    self.library.artist_keys.retain(|entry| {
                        !(entry.artist == *row
                            && entry.kind == ArtistKeyKind::Name
                            && entry.normalizer_version != Some(NORMALIZER_VERSION))
                    });
                }
                let exists = self.library.artist_keys.iter().any(|entry| {
                    entry.kind == *kind
                        && entry.value == *value
                        && entry.artist == *row
                        && entry.normalizer_version == normalizer_version
                });
                if !exists {
                    self.library.artist_keys.push(ExistingArtistKey {
                        kind: *kind,
                        value: value.clone(),
                        artist: *row,
                        normalizer_version,
                    });
                }
            }
            self.shown
                .insert((Kind::Artist, (*row).into()), out.name.clone());
        }
        let credits: Vec<CreditKey> = resolution
            .credits
            .iter()
            .map(|out| self.row(out.r))
            .collect();
        for (out, row) in resolution.credits.iter().zip(&credits) {
            if matches!(out.r, Ref::New(_)) {
                self.library.credits.push(ExistingCredit {
                    id: *row,
                    text: out.text.clone(),
                    names: out
                        .names
                        .iter()
                        .map(|(artist, name, join)| (artists[*artist], name.clone(), join.clone()))
                        .collect(),
                });
            }
        }
        let groups: Vec<ReleaseGroupKey> = resolution
            .groups
            .iter()
            .map(|out| {
                let key = self.row(out.r);
                if matches!(out.r, Ref::New(_)) {
                    created.insert((Kind::ReleaseGroup, key.into()));
                }
                key
            })
            .collect();
        for (out, row) in resolution.groups.iter().zip(&groups) {
            self.library.groups.entry(*row).or_default();
            self.shown.insert(
                (Kind::ReleaseGroup, (*row).into()),
                format!(
                    "{:?} {:?} {:?} shows {:?}",
                    out.primary_type, out.secondary_types, out.first_date, out.display_release
                ),
            );
        }
        let releases: Vec<ReleaseKey> = resolution
            .releases
            .iter()
            .map(|out| {
                let key = self.row(out.r);
                if matches!(out.r, Ref::New(_)) {
                    created.insert((Kind::Release, key.into()));
                }
                key
            })
            .collect();
        for (out, row) in resolution.releases.iter().zip(&releases) {
            let chosen_group = self
                .library
                .releases
                .get(row)
                .and_then(|release| release.chosen_group);
            self.library.releases.insert(
                *row,
                ExistingRelease {
                    chosen_group,
                    group: groups[out.group],
                },
            );
            self.shown.insert(
                (Kind::Release, (*row).into()),
                format!(
                    "{:?} by {:?} {:?}",
                    out.title,
                    out.credit.map(|at| credits[at]),
                    out.date
                ),
            );
        }
        let recording = |r: Ref<RecordingKey>| match r {
            Ref::Row(row) => row,
            Ref::New(at) => recordings[at],
        };
        let appearances: Vec<TrackKey> = resolution
            .appearances
            .iter()
            .map(|out| {
                let key = self.row(out.r);
                if matches!(out.r, Ref::New(_)) {
                    created.insert((Kind::TrackAppearance, key.into()));
                }
                key
            })
            .collect();
        for (out, row) in resolution.appearances.iter().zip(&appearances) {
            self.library.appearances.insert(
                *row,
                (recording(out.recording), out.release.map(|at| releases[at])),
            );
            self.shown.insert(
                (Kind::TrackAppearance, (*row).into()),
                format!("{:?} {:?}.{:?}", out.title, out.disc, out.track),
            );
        }
        for (item, out) in self.library.items.iter_mut().zip(&resolution.items) {
            if out.changed {
                let app = out.appearance.map(|r| match r {
                    Ref::Row(row) => row,
                    Ref::New(at) => appearances[at],
                });
                let release = app.and_then(|a| self.library.appearances.get(&a)?.1);
                let release_group =
                    release.and_then(|r| Some(self.library.releases.get(&r)?.group));
                item.current = Some(Current {
                    recording: recording(out.recording.unwrap()),
                    appearance: app,
                    release,
                    release_group,
                    method: out.decision.as_ref().unwrap().method,
                    by_user: false,
                    needs_review: out.decision.as_ref().unwrap().needs_review,
                    across_albums: out
                        .decision
                        .as_ref()
                        .unwrap()
                        .evidence
                        .across_albums
                        .is_some(),
                });
            } else if let Some(current) = &mut item.current
                && let Some(rel) = current.release
                && let Some(existing) = self.library.releases.get(&rel)
            {
                current.release_group = Some(existing.group);
            }
        }
        let after = self.live_members();
        for key in created {
            if let Some(items) = after.get(&key) {
                self.library
                    .origin_memory
                    .entry(key)
                    .or_insert_with(|| items.clone());
            }
        }
        for key in after.keys() {
            self.library.emptied_memory.remove(key);
        }
        for (key, departed) in before {
            if !after.contains_key(&key) && !departed.is_empty() {
                self.library
                    .emptied_memory
                    .insert(key, (self.rev, departed));
            }
        }
        self.last_live = after;
        resolution
    }

    /// Fails unless a second resolution asks for nothing: no new
    /// assignment, no new row, and nothing shown differently.
    pub(crate) fn assert_settled(&mut self) {
        let shown = self.shown.clone();
        let again = self.settle();
        assert!(
            again.items.iter().all(|item| !item.changed),
            "{:#?}",
            again.items
        );
        fn is_new<T>(r: &Ref<T>) -> bool {
            matches!(r, Ref::New(_))
        }
        assert!(again.recordings.iter().all(|out| !is_new(&out.r)));
        assert!(again.releases.iter().all(|out| !is_new(&out.r)));
        assert!(again.groups.iter().all(|out| !is_new(&out.r)));
        assert!(again.appearances.iter().all(|out| !is_new(&out.r)));
        assert!(again.artists.iter().all(|out| !is_new(&out.r)));
        assert!(again.credits.iter().all(|out| !is_new(&out.r)));
        assert_eq!(self.shown, shown);
    }

    fn item(&self, id: SourceItemKey) -> &Item {
        self.library
            .items
            .iter()
            .find(|item| item.id == id)
            .unwrap()
    }

    fn recording(&self, id: SourceItemKey) -> RecordingKey {
        self.item(id).current.unwrap().recording
    }

    fn release(&self, id: SourceItemKey) -> Option<ReleaseKey> {
        self.library.appearances[&self.item(id).current.unwrap().appearance.unwrap()].1
    }

    fn group(&self, id: SourceItemKey) -> ReleaseGroupKey {
        self.library.releases[&self.release(id).unwrap()].group
    }
}

fn decision(resolution: &Resolution, id: SourceItemKey) -> &crate::library::Decision {
    resolution
        .items
        .iter()
        .find(|out| out.item == id)
        .unwrap()
        .decision
        .as_ref()
        .unwrap()
}

/// An album of three songs in one folder, each file with audio of its own.
fn album(
    world: &mut World,
    folder: &'static str,
    artist: &str,
    title: &str,
    audio: i64,
) -> Vec<SourceItemKey> {
    let names = ["Paper Kites", "Low Tide", "Harbour Lights"];
    names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let n = index as i64;
            let path: &'static str =
                Box::leak(format!("{folder}/{:02}.flac", n + 1).into_boxed_str());
            world.add(
                file(path, audio + n)
                    .song(name, artist, 200 + 10 * n)
                    .on(title, Some(1), n + 1)
                    .by(artist),
            )
        })
        .collect()
}

#[test]
fn an_album_tagged_with_musicbrainz_ids_is_one_release_of_its_recordings() {
    let mut world = World::default();
    let ids = album(
        &mut world,
        "Moss Arcade/Tin Weather",
        "Moss Arcade",
        "Tin Weather",
        10,
    );
    for item in &mut world.library.items {
        item.facts.recording_mbid = Some(format!("rec-{}", item.id));
        item.facts.release_mbid = Some("rel-1".to_owned());
        item.facts.release_group_mbid = Some("grp-1".to_owned());
        item.facts.artist_mbids = vec!["art-1".to_owned()];
        item.facts.album_artist_mbids = vec!["art-1".to_owned()];
    }
    let resolution = world.settle();
    assert_eq!(resolution.recordings.len(), 3);
    assert_eq!(resolution.releases.len(), 1);
    assert_eq!(resolution.groups.len(), 1);
    assert_eq!(resolution.artists.len(), 1);
    assert_eq!(resolution.artists[0].name, "Moss Arcade");
    assert_eq!(resolution.credits.len(), 1);
    assert_eq!(resolution.releases[0].title.as_deref(), Some("Tin Weather"));
    for id in &ids {
        assert_eq!(decision(&resolution, *id).method, Method::New);
        assert!(!decision(&resolution, *id).needs_review);
    }
    let titles: Vec<_> = resolution
        .appearances
        .iter()
        .map(|out| (out.track, out.title.clone()))
        .collect();
    assert_eq!(titles[1], (Some(2), Some("Low Tide".to_owned())));
    world.assert_settled();

    // A second copy with the same recording IDs binds by identifier.
    let again = world.add(
        file("Elsewhere/01.flac", 99)
            .song("Paper Kites", "Moss Arcade", 203)
            .with(|facts| facts.recording_mbid = Some(format!("rec-{}", ids[0]))),
    );
    let resolution = world.settle();
    assert_eq!(decision(&resolution, again).method, Method::Identifier);
    assert_eq!(world.recording(again), world.recording(ids[0]));
    world.assert_settled();
}

#[test]
fn an_untagged_remaster_binds_by_tags_and_duration_and_joins_its_originals_group() {
    let mut world = World::default();
    let original = album(
        &mut world,
        "Moss Arcade/Tin Weather",
        "Moss Arcade",
        "Tin Weather",
        10,
    );
    let remaster = album(
        &mut world,
        "Moss Arcade/Tin Weather (2019)",
        "Moss Arcade",
        "Tin Weather",
        20,
    );
    let resolution = world.settle();
    for (first, second) in original.iter().zip(&remaster) {
        let decided = decision(&resolution, *second);
        assert_eq!(decided.method, Method::TagsDuration);
        assert_eq!((decided.score, decided.runner_up_gap), (0.0, None));
        assert_eq!(world.recording(*first), world.recording(*second));
    }
    // Its disc 1 track 1 collides with the original's, so it is a second
    // release, and sharing every recording it joins the original's group.
    assert_eq!(resolution.recordings.len(), 3);
    assert_eq!(resolution.releases.len(), 2);
    assert_ne!(world.release(original[0]), world.release(remaster[0]));
    assert_eq!(resolution.groups.len(), 1);
    assert_eq!(world.group(original[0]), world.group(remaster[0]));
    assert_eq!(resolution.appearances.len(), 6);
    world.assert_settled();
}

#[test]
fn two_self_titled_albums_stay_apart() {
    let mut world = World::under(Policy::v1());
    let add =
        |world: &mut World, folder: &'static str, songs: [&str; 2], audio| -> Vec<SourceItemKey> {
            songs
                .iter()
                .enumerate()
                .map(|(n, song)| {
                    let path: &'static str =
                        Box::leak(format!("{folder}/{n}.flac").into_boxed_str());
                    world.add(
                        file(path, audio + n as i64)
                            .song(song, "Ninefold", 180)
                            .on("Ninefold", None, n as i64 + 1)
                            .by("Ninefold"),
                    )
                })
                .collect()
        };
    let blue = add(
        &mut world,
        "Ninefold/Ninefold (1994)",
        ["Glass Pier", "Salt Road"],
        10,
    );
    let green = add(
        &mut world,
        "Ninefold/Ninefold (2001)",
        ["Coal Light", "Third Rail"],
        20,
    );
    let resolution = world.settle();
    assert_eq!(resolution.recordings.len(), 4);
    assert_eq!(resolution.releases.len(), 2);
    assert_eq!(resolution.groups.len(), 2);
    assert_ne!(world.group(blue[0]), world.group(green[0]));
    assert_eq!(world.release(blue[0]), world.release(blue[1]));
    world.assert_settled();

    // In sibling folders with no disc tag, colliding on track numbers and
    // sharing no title, they look to policy 2's folder rule like two discs
    // of one album; their folders name no disc, so it leaves them apart.
    assert_eq!(discs(&world, &Policy::v2()), (2, vec![None; 4]));

    // Nor are they joined when their folders do look like discs, if their
    // dates say they are two records.
    let mut world = World::default();
    two_folders(
        &mut world,
        ["Ninefold/Ninefold/CD1", "Ninefold/Ninefold/CD2"],
        ["Ninefold"; 2],
        false,
    );
    for (at, item) in world.library.items.iter_mut().enumerate() {
        item.facts.date = Some(if at < 2 { "1994" } else { "2001-05-01" }.to_owned());
    }
    world.settle();
    assert_eq!(discs(&world, &Policy::v2()), (2, vec![None; 4]));
    // The same folders dated alike are discs of one release.
    for item in &mut world.library.items {
        item.facts.date = Some("1994".to_owned());
    }
    assert_eq!(
        discs(&world, &Policy::v2()),
        (1, vec![Some(1), Some(1), Some(2), Some(2)])
    );
}

#[test]
fn under_policy_1_a_song_on_an_album_and_on_a_compilation_is_one_recording() {
    let mut world = World::under(Policy::v1());
    let on_album = world.add(
        file("Ada Wren/Field Notes/03.flac", 1)
            .song("Coal Light", "Ada Wren", 215)
            .on("Field Notes", None, 3)
            .by("Ada Wren"),
    );
    let on_compilation = world.add(
        file("Compilations/Night Drives/07.flac", 2)
            .song("Coal Light", "Ada Wren", 216)
            .on("Night Drives", None, 7)
            .by("Various Artists")
            .with(|facts| facts.compilation = true),
    );
    let resolution = world.settle();
    let decided = decision(&resolution, on_compilation);
    assert_eq!(decided.method, Method::TagsDuration);
    assert!(
        decided.score > 0.0 && decided.score <= 0.04,
        "{}",
        decided.score
    );
    assert_eq!(decided.penalties.unwrap().album, 1.0);
    assert_eq!(world.recording(on_album), world.recording(on_compilation));
    assert_eq!(resolution.appearances.len(), 2);
    assert_eq!(resolution.releases.len(), 2);
    assert_eq!(resolution.groups.len(), 2);
    world.assert_settled();
}

#[test]
fn an_album_of_many_artists_with_no_album_artist_is_one_release_by_various_artists() {
    let mut world = World::default();
    let ids: Vec<SourceItemKey> = [
        ("Glass Pier", "Ada Wren"),
        ("Salt Road", "Ninefold"),
        ("Third Rail", "Moss Arcade"),
    ]
    .iter()
    .enumerate()
    .map(|(n, (song, artist))| {
        let path: &'static str = Box::leak(format!("Night Drives/{n}.flac").into_boxed_str());
        world.add(file(path, n as i64).song(song, artist, 200).on(
            "Night Drives",
            None,
            n as i64 + 1,
        ))
    })
    .collect();
    let resolution = world.settle();
    assert_eq!(resolution.releases.len(), 1);
    assert_eq!(world.release(ids[0]), world.release(ids[2]));
    let credit = &resolution.credits[resolution.releases[0].credit.unwrap()];
    assert_eq!(credit.text, "Various Artists");
    assert_eq!(resolution.artists.len(), 4);
    world.assert_settled();

    // One artist throughout, and still no album artist tag: the album is
    // that artist's.
    let mut world = World::default();
    for n in 0..2 {
        let path: &'static str = Box::leak(format!("Field Notes/{n}.flac").into_boxed_str());
        world.add(
            file(path, n)
                .song(&format!("Song {n}"), "Ada Wren", 200)
                .on("Field Notes", None, n + 1),
        );
    }
    let resolution = world.settle();
    let credit = &resolution.credits[resolution.releases[0].credit.unwrap()];
    assert_eq!(credit.text, "Ada Wren");
    assert_eq!(resolution.artists.len(), 1);
}

/// The artists the releases show.
fn shown_artists(resolution: &Resolution) -> std::collections::BTreeSet<usize> {
    resolution
        .releases
        .iter()
        .filter_map(|release| release.credit)
        .flat_map(|credit| {
            resolution.credits[credit]
                .names
                .iter()
                .map(|(artist, ..)| *artist)
        })
        .collect()
}

#[test]
fn albums_whose_files_name_no_artist_are_one_unknown_artists() {
    let mut world = World::default();
    let nameless = |path: &'static str, audio: i64, album: &str| {
        file(path, audio)
            .with(|facts| {
                facts.title = Some(format!("Song {audio}"));
                facts.duration_ms = Some(200_000);
            })
            .on(album, None, audio)
    };
    world.add(nameless("Field Notes/1.flac", 1, "Field Notes"));
    world.add(nameless("Field Notes/2.flac", 2, "Field Notes"));
    world.add(nameless("Glass Pier/1.flac", 3, "Glass Pier"));
    // A file whose album artist is written as that name is the same artist.
    world.add(nameless("Salt Road/1.flac", 4, "Salt Road").by("Unknown Artist"));
    let resolution = world.settle();
    assert_eq!(resolution.releases.len(), 3);
    let credits: Vec<&str> = resolution
        .releases
        .iter()
        .map(|release| resolution.credits[release.credit.unwrap()].text.as_str())
        .collect();
    assert_eq!(credits, ["Unknown Artist"; 3]);
    assert_eq!(shown_artists(&resolution).len(), 1);
    world.assert_settled();

    // A library resolved when such an album was Various Artists' keeps the
    // album's rows when it becomes Unknown Artist's. Its old credit is
    // what an album artist tag of Various Artists gives.
    let mut world = World::default();
    let ids = [1, 2, 3].map(|id| {
        let path: &'static str = Box::leak(format!("Album {id}/1.flac").into_boxed_str());
        world.add(nameless(path, id, &format!("Album {id}")).by("Various Artists"))
    });
    world.settle();
    let before = ids.map(|id| (world.release(id), world.group(id)));
    for item in &mut world.library.items {
        item.facts.album_artist.clear();
    }
    let resolution = world.settle();
    assert_eq!(ids.map(|id| (world.release(id), world.group(id))), before);
    for release in &resolution.releases {
        assert_eq!(
            resolution.credits[release.credit.unwrap()].text,
            "Unknown Artist"
        );
    }
    world.assert_settled();
}

/// Unknown Artist is only what such an album shows: it is formed and
/// grouped as it was when it was shown as Various Artists'.
#[test]
fn an_album_shown_as_unknown_artists_is_formed_and_grouped_as_before() {
    let credit_of = |resolution: &Resolution, world: &World, id: SourceItemKey| {
        let row = world.release(id).unwrap();
        let release = resolution
            .releases
            .iter()
            .find(|release| release.r == Ref::Row(row))
            .unwrap();
        resolution.credits[release.credit.unwrap()].text.clone()
    };
    let nameless = |path: &'static str, audio: i64, track: i64| {
        file(path, audio)
            .with(|facts| {
                facts.title = Some(format!("Song {audio}"));
                facts.duration_ms = Some(200_000);
            })
            .on("Night Drives", None, track)
    };

    // A compilation with one file that names no artist stays whole.
    let mut world = World::default();
    let ada = world.add(
        file("Night Drives/1.flac", 1)
            .song("Glass Pier", "Ada Wren", 200)
            .on("Night Drives", None, 1)
            .by("Various Artists"),
    );
    world.add(
        file("Night Drives/2.flac", 2)
            .song("Salt Road", "Ninefold", 200)
            .on("Night Drives", None, 2)
            .by("Various Artists"),
    );
    let untagged = world.add(nameless("Night Drives/3.flac", 3, 3));
    // Settled twice, so that every release has its row.
    world.settle();
    let resolution = world.settle();
    assert_eq!(resolution.releases.len(), 1);
    assert_eq!(world.release(ada), world.release(untagged));
    assert_eq!(credit_of(&resolution, &world, ada), "Various Artists");
    world.assert_settled();

    // A record tagged as Unknown Artist's is not joined to one that names
    // no artist, though both show the one artist.
    let mut world = World::default();
    let bare = world.add(nameless("Here/1.flac", 1, 1));
    let tagged = world.add(nameless("There/2.flac", 2, 2).by("Unknown Artist"));
    // Settled twice, so that every release has its row.
    world.settle();
    let resolution = world.settle();
    assert_ne!(world.release(bare), world.release(tagged));
    assert_eq!(credit_of(&resolution, &world, bare), "Unknown Artist");
    assert_eq!(credit_of(&resolution, &world, tagged), "Unknown Artist");
    assert_eq!(shown_artists(&resolution).len(), 1);
    world.assert_settled();

    // Copies of one record, one with no artist named and two tagged as
    // Various Artists', are one group, and it shows one artist.
    let mut world = World::default();
    let copies = ["A", "B", "C"].map(|folder| {
        let path: &'static str = Box::leak(format!("{folder}/1.flac").into_boxed_str());
        let copy = nameless(path, 1, 1);
        world.add(if folder == "A" {
            copy
        } else {
            copy.by("Various Artists")
        })
    });
    // Settled twice, so that every release has its row.
    world.settle();
    let resolution = world.settle();
    assert_eq!(resolution.releases.len(), 3);
    assert_eq!(resolution.groups.len(), 1);
    assert_eq!(credit_of(&resolution, &world, copies[0]), "Various Artists");
    assert_eq!(credit_of(&resolution, &world, copies[1]), "Various Artists");
    world.assert_settled();

    // A record whose files name their artists only in a list of them
    // names those artists: the list is the credit.
    let mut world = World::default();
    let listed = world.add(nameless("Listed/1.flac", 1, 1).with(|facts| {
        facts.artists = vec!["Ada Wren".to_owned(), "Ninefold".to_owned()];
    }));
    world.settle();
    let resolution = world.settle();
    assert_eq!(credit_of(&resolution, &world, listed), "Ada Wren, Ninefold");
}

#[test]
fn a_multi_disc_album_in_disc_folders_is_one_release_when_the_discs_are_numbered() {
    let discs = |numbered: bool, policy: Policy| {
        let mut world = World::under(policy);
        let mut ids = Vec::new();
        for disc in 1..=2 {
            for track in 1..=2 {
                let path: &'static str = Box::leak(
                    format!("Ninefold/Long Field/CD{disc}/{track}.flac").into_boxed_str(),
                );
                ids.push(
                    world.add(
                        file(path, disc * 10 + track)
                            .song(&format!("Part {disc}-{track}"), "Ninefold", 240)
                            .on("Long Field", numbered.then_some(disc), track)
                            .by("Ninefold"),
                    ),
                );
            }
        }
        let resolution = world.settle();
        world.assert_settled();
        (
            resolution.releases.len(),
            resolution.groups.len(),
            resolution.appearances.len(),
        )
    };
    assert_eq!(discs(true, Policy::v1()), (1, 1, 4));
    assert_eq!(discs(true, Policy::v2()), (1, 1, 4));
    // With no disc numbers the two folders claim the same tracks, so under
    // policy 1 they are two releases. They share no recording, so two
    // groups as well. Policy 2 takes the folders for the discs they are.
    assert_eq!(discs(false, Policy::v1()), (2, 2, 4));
    assert_eq!(discs(false, Policy::v2()), (1, 1, 4));
}

#[test]
fn a_copy_elsewhere_parts_from_an_album_whose_disc_folders_stay_together() {
    let mut world = World::default();
    let mut add = |path: &'static str, audio, disc, track| {
        world.add(
            file(path, audio)
                .song(&format!("Part {disc}-{track}"), "Ninefold", 240)
                .on("Long Field", Some(disc), track)
                .by("Ninefold"),
        )
    };
    let one = add("Ninefold/Long Field/CD1/1.flac", 1, 1, 1);
    let two = add("Ninefold/Long Field/CD2/1.flac", 2, 2, 1);
    let copy = add("Backup/Long Field/1.flac", 3, 1, 1);
    world.settle();
    assert_eq!(world.release(one), world.release(two));
    assert_ne!(world.release(one), world.release(copy));
    assert_eq!(world.group(one), world.group(copy));
    world.assert_settled();
}

#[test]
fn a_file_with_no_album_has_an_appearance_and_no_release() {
    let mut world = World::default();
    let loose = world.add(file("Loose/harbour.flac", 1).song("Harbour Lights", "Ada Wren", 200));
    let untagged = world.add(file("Loose/07 - Glass Pier.flac", 2).with(|facts| {
        facts.title_inferred = Some("Glass Pier".to_owned());
        facts.track = Some(7);
        facts.duration_ms = Some(190_000);
    }));
    let resolution = world.settle();
    assert_eq!(resolution.releases.len(), 0);
    assert_eq!(world.release(loose), None);
    assert_eq!(world.release(untagged), None);
    assert_eq!(resolution.appearances.len(), 2);
    assert_eq!(
        resolution.appearances[1].title.as_deref(),
        Some("Glass Pier")
    );
    assert_eq!(resolution.recordings[1].credit, None);
    world.assert_settled();
}

#[test]
fn two_files_claiming_one_disc_and_track_in_one_folder_are_two_appearances_on_one_release() {
    let mut world = World::default();
    let a = world.add(
        file("X/a.flac", 1)
            .song("Glass Pier", "Ninefold", 200)
            .on("Long Field", Some(1), 1)
            .by("Ninefold"),
    );
    let b = world.add(
        file("X/b.flac", 2)
            .song("Salt Road", "Ninefold", 210)
            .on("Long Field", Some(1), 1)
            .by("Ninefold"),
    );
    let resolution = world.settle();
    assert_eq!(resolution.releases.len(), 1);
    assert_eq!(world.release(a), world.release(b));
    assert_eq!(resolution.appearances.len(), 2);
    assert_ne!(world.recording(a), world.recording(b));
    world.assert_settled();
}

#[test]
fn the_same_audio_at_two_paths_is_one_recording_and_shares_its_appearance() {
    let mut world = World::default();
    let song = |path| {
        file(path, 7)
            .song("Glass Pier", "Ninefold", 200)
            .on("Long Field", None, 1)
            .by("Ninefold")
    };
    let first = world.add(song("X/1.flac"));
    let copy = world.add(song("X/1 copy.flac"));
    let resolution = world.settle();
    assert_eq!(decision(&resolution, copy).method, Method::SameAudio);
    assert_eq!(decision(&resolution, copy).score, 0.0);
    assert_eq!(world.recording(first), world.recording(copy));
    assert_eq!(resolution.appearances.len(), 1);
    assert_eq!(
        world.item(first).current.unwrap().appearance,
        world.item(copy).current.unwrap().appearance
    );
    world.assert_settled();
}

#[test]
fn a_doubtful_match_becomes_a_new_recording_marked_for_review() {
    let mut world = World::default();
    let first = world.add(file("A/1.flac", 1).song("Glass Pier", "Ninefold", 200).on(
        "Long Field",
        None,
        1,
    ));
    // The same title and artist, six seconds longer.
    let longer = world.add(file("B/1.flac", 2).song("Glass Pier", "Ninefold", 206).on(
        "Long Field",
        None,
        1,
    ));
    // Twenty-five seconds longer is another recording, and nothing to
    // look at.
    let other = world.add(
        file("C/1.flac", 3)
            .song("Glass Pier", "Ninefold", 231)
            .on("Other", None, 1),
    );
    let resolution = world.settle();
    let decided = decision(&resolution, longer);
    assert_eq!(decided.method, Method::New);
    assert!(decided.needs_review);
    assert_eq!(decided.evidence.candidates.len(), 1);
    assert_eq!(decided.evidence.candidates[0].item, first);
    assert!((decided.evidence.candidates[0].distance - 0.2 * 3.0 / 9.3).abs() < 1e-9);
    assert_ne!(world.recording(first), world.recording(longer));
    assert!(!decision(&resolution, other).needs_review);
    assert_eq!(resolution.recordings.len(), 3);
    world.assert_settled();
}

#[test]
fn a_recording_id_carried_by_audio_far_longer_is_a_contradiction_and_binds_nothing() {
    let mut world = World::default();
    let tagged = |path, audio, seconds| {
        file(path, audio)
            .song("Glass Pier", "Ninefold", seconds)
            .with(|facts| facts.recording_mbid = Some("rec-1".to_owned()))
    };
    let first = world.add(tagged("A/1.flac", 1, 200));
    let far = world.add(tagged("B/1.flac", 2, 260));
    let resolution = world.settle();
    let decided = decision(&resolution, far);
    assert_eq!(decided.method, Method::New);
    assert!(decided.needs_review);
    assert_eq!(decided.evidence.contradictions.len(), 1);
    assert!(decided.evidence.contradictions[0].contains("60000 ms"));
    assert_ne!(world.recording(first), world.recording(far));
    world.assert_settled();
}

#[test]
fn a_version_marker_can_only_stop_a_match() {
    let mut world = World::default();
    let studio = world.add(file("A/1.flac", 1).song("Glass Pier", "Ninefold", 200).on(
        "Long Field",
        None,
        1,
    ));
    let live = world.add(
        file("A/9.flac", 2)
            .song("Glass Pier (Live)", "Ninefold", 200)
            .on("Long Field", None, 9),
    );
    let on_live_album = world.add(file("L/1.flac", 3).song("Glass Pier", "Ninefold", 200).on(
        "Live at the Harbour",
        None,
        1,
    ));
    let remastered = world.add(
        file("R/1.flac", 4)
            .song("Glass Pier (Remastered 2019)", "Ninefold", 200)
            .on("Long Field", None, 1),
    );
    let resolution = world.settle();
    for other in [live, on_live_album] {
        assert_eq!(decision(&resolution, other).method, Method::New);
        assert!(!decision(&resolution, other).needs_review);
        assert_ne!(world.recording(studio), world.recording(other));
    }
    // A remaster shares the recording.
    assert_eq!(
        decision(&resolution, remastered).method,
        Method::TagsDuration
    );
    assert_eq!(world.recording(studio), world.recording(remastered));
    world.assert_settled();
}

#[test]
fn a_version_marker_stuck_to_a_word_still_stops_a_match() {
    let mut world = World::default();
    let studio = world.add(file("A/1.flac", 1).song("Lantern", "Ninefold", 200).on(
        "Long Field",
        None,
        1,
    ));
    let live = world.add(
        file("B/1.flac", 2)
            .song("Lantern(Live)", "Ninefold", 200)
            .on("Long Field", None, 1),
    );
    let mixed = world.add(
        file("C/1.flac", 3)
            .song("Lantern-Remix", "Ninefold", 200)
            .on("Long Field", None, 1),
    );
    let live_album = world.add(file("D/1.flac", 4).song("Lantern", "Ninefold", 200).on(
        "Long Field(Live)",
        None,
        1,
    ));
    world.settle();
    for other in [live, mixed, live_album] {
        assert_ne!(world.recording(studio), world.recording(other), "{other}");
    }
    world.assert_settled();
}

#[test]
fn a_version_marker_on_one_side_stops_a_recording_id_from_binding() {
    let mut world = World::default();
    let tagged = |path, audio, title: &str| {
        file(path, audio)
            .song(title, "Ninefold", 200)
            .with(|facts| facts.recording_mbid = Some("rec-1".to_owned()))
    };
    let studio = world.add(tagged("A/1.flac", 1, "Lantern"));
    let live = world.add(tagged("B/1.flac", 2, "Lantern (Live)"));
    let resolution = world.settle();
    let decided = decision(&resolution, live);
    assert_eq!(decided.method, Method::New);
    assert!(decided.needs_review);
    assert_eq!(decided.evidence.contradictions.len(), 1);
    assert!(
        decided.evidence.contradictions[0].contains("version"),
        "{:?}",
        decided.evidence.contradictions
    );
    assert_ne!(world.recording(studio), world.recording(live));
    world.assert_settled();
}

#[test]
fn kind_and_first_year_come_from_tags_and_fall_back_to_unknown_and_the_earliest_date() {
    let mut world = World::default();
    world.add(
        file("E/1.flac", 1)
            .song("Glass Pier", "Ninefold", 200)
            .on("Short Field", None, 1)
            .with(|facts| {
                facts.primary_type = Some("ep".to_owned());
                facts.secondary_types = vec!["live".to_owned()];
                facts.date = Some("2011-05-02".to_owned());
            }),
    );
    world.add(
        file("R/1.flac", 2)
            .song("Salt Road", "Ninefold", 200)
            .on("Long Field", None, 1)
            .with(|facts| {
                facts.date = Some("2019".to_owned());
                facts.original_date = Some("1994-03-01".to_owned());
            }),
    );
    let neither_old = world.add(
        file("N1/1.flac", 3)
            .song("Third Rail", "Ninefold", 200)
            .on("Plain", None, 1)
            .with(|facts| {
                facts.date = Some("2003".to_owned());
            }),
    );
    let neither_new = world.add(
        file("N2/1.flac", 4)
            .song("Third Rail", "Ninefold", 200)
            .on("Plain", None, 1)
            .with(|facts| {
                facts.date = Some("2015-01-01".to_owned());
            }),
    );
    let resolution = world.settle();
    let by_title = |title: &str| {
        let release = resolution
            .releases
            .iter()
            .find(|release| release.title.as_deref() == Some(title))
            .unwrap();
        &resolution.groups[release.group]
    };
    let ep_group = by_title("Short Field");
    assert_eq!(ep_group.primary_type.as_deref(), Some("ep"));
    assert_eq!(ep_group.secondary_types, ["live"]);
    assert_eq!(
        (ep_group.first_date.as_deref(), ep_group.first_year),
        (Some("2011-05-02"), Some(2011))
    );
    let reissue_group = by_title("Long Field");
    assert_eq!(reissue_group.primary_type, None);
    assert_eq!(
        (
            reissue_group.first_date.as_deref(),
            reissue_group.first_year
        ),
        (Some("1994-03-01"), Some(1994))
    );
    // Neither tag: no kind, and the earliest date among its two releases.
    let plain = by_title("Plain");
    assert_eq!(world.group(neither_old), world.group(neither_new));
    assert_eq!(plain.primary_type, None);
    assert!(plain.secondary_types.is_empty());
    assert_eq!(
        (plain.first_date.as_deref(), plain.first_year),
        (Some("2003"), Some(2003))
    );
    world.assert_settled();
}

#[test]
fn artists_bind_by_id_then_by_exact_normalised_name_and_strings_are_not_parsed() {
    let mut world = World::default();
    world.add(
        file("A/1.flac", 1)
            .song("One", "Ada Wren", 200)
            .with(|facts| {
                facts.artist_mbids = vec!["art-ada".to_owned()];
            }),
    );
    world.add(file("A/2.flac", 2).song("Two", "ADA  WREN", 200));
    world.add(file("A/3.flac", 3).song("Three", "Ada Wren & Ninefold", 200));
    world.add(
        file("A/4.flac", 4)
            .song("Four", "Ada Wren feat. Ninefold", 200)
            .with(|facts| {
                facts.artists = vec!["Ada Wren".to_owned(), "Ninefold".to_owned()];
                facts.artist_mbids = vec!["art-ada".to_owned(), "art-nine".to_owned()];
            }),
    );
    world.add(file("A/5.flac", 5).song("Five", "x", 200).with(|facts| {
        facts.artist = vec!["Low Tide Choir".to_owned(), "Ninefold".to_owned()];
    }));
    let resolution = world.settle();
    let names: Vec<&str> = resolution
        .artists
        .iter()
        .map(|artist| artist.name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "Ada Wren",
            "Ada Wren & Ninefold",
            "Ninefold",
            "Low Tide Choir"
        ]
    );
    let credit = |at: usize| &resolution.credits[resolution.appearances[at].credit.unwrap()];
    // The untagged spelling is the same artist, credited as written.
    assert_eq!(
        credit(1).names,
        [(0, "ADA  WREN".to_owned(), String::new())]
    );
    assert_eq!(credit(2).names.len(), 1);
    assert_eq!(credit(3).text, "Ada Wren feat. Ninefold");
    assert_eq!(
        credit(3).names,
        [
            (0, "Ada Wren".to_owned(), " feat. ".to_owned()),
            (2, "Ninefold".to_owned(), String::new())
        ]
    );
    assert_eq!(credit(4).text, "Low Tide Choir, Ninefold");
    assert_eq!(credit(4).names.len(), 2);
    world.assert_settled();
}

fn name_key(artist: ArtistIdKey, value: &str, version: i64) -> ExistingArtistKey {
    ExistingArtistKey {
        kind: ArtistKeyKind::Name,
        value: value.to_owned(),
        artist,
        normalizer_version: Some(version),
    }
}

#[test]
fn after_a_change_of_normaliser_an_artist_takes_its_own_row_before_another_s() {
    let mut world = World::default();
    world.add(file("A/1.flac", 1).song("Lanterns", "Tin-Harbour", 200));
    world.add(file("B/1.flac", 2).song("Salt Road", "Tin & Harbour", 200));
    world.settle();
    let rows: Vec<ArtistIdKey> = world
        .library
        .artist_keys
        .iter()
        .map(|entry| entry.artist)
        .collect();
    // As normaliser 1 keyed them: "tinharbour" and "tin harbour". Today's
    // key of the first is the second's old one.
    world.library.artist_keys = vec![
        name_key(rows[0], "tinharbour", 1),
        name_key(rows[1], "tin harbour", 1),
    ];
    world.library.artist_keys_by = Some(1);
    let resolution = world.settle();
    let found: Vec<(Ref<ArtistIdKey>, &str)> = resolution
        .artists
        .iter()
        .map(|out| (out.r, out.name.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            (Ref::Row(rows[0]), "Tin-Harbour"),
            (Ref::Row(rows[1]), "Tin & Harbour")
        ]
    );
}

#[test]
fn after_a_change_of_normaliser_no_artist_takes_a_row_by_today_s_key() {
    let mut world = World::default();
    world.add(file("A/1.flac", 1).song("One", "Tin'Harbour", 200));
    world.add(file("A/2.flac", 2).song("Two", "Tin-Harbour", 200));
    world.add(file("A/3.flac", 3).song("Three", "Tin & Harbour", 200));
    // As normaliser 1 left them: the first two one artist, "tinharbour",
    // and the third another, "tin harbour".
    let (a1, a2) = (ArtistIdKey::from_raw(1), ArtistIdKey::from_raw(2));
    world.library.artist_keys = vec![
        name_key(a1, "tinharbour", 1),
        name_key(a2, "tin harbour", 1),
    ];
    world.next = 10;
    world.library.artist_keys_by = Some(1);
    let resolution = world.settle();
    let found: Vec<(Ref<ArtistIdKey>, &str)> = resolution
        .artists
        .iter()
        .map(|out| (out.r, out.name.as_str()))
        .collect();
    // Today the first two are two artists; the second takes a row of its
    // own, not the third's, whose today's key is the third's old one.
    assert_eq!(
        found,
        [
            (Ref::Row(a1), "Tin'Harbour"),
            (Ref::New(1), "Tin-Harbour"),
            (Ref::Row(a2), "Tin & Harbour")
        ]
    );
}

#[test]
fn after_a_change_of_normaliser_an_artist_first_takes_the_row_of_its_unchanged_spelling() {
    let mut world = World::default();
    world.add(file("A/1.flac", 1).song("One", "Here/There", 200));
    world.add(file("A/2.flac", 2).song("Two", "Here / There", 200));
    world.add(file("A/3.flac", 3).song("Three", "Here'There", 200));
    // Normaliser 1 made the first and third one artist, "herethere", and
    // the second another, "here there". Today the first two are one.
    let (a1, a2) = (ArtistIdKey::from_raw(1), ArtistIdKey::from_raw(2));
    world.library.artist_keys = vec![name_key(a1, "herethere", 1), name_key(a2, "here there", 1)];
    world.next = 10;
    world.library.artist_keys_by = Some(1);
    let resolution = world.settle();
    let found: Vec<(Ref<ArtistIdKey>, &str)> = resolution
        .artists
        .iter()
        .map(|out| (out.r, out.match_name.as_str()))
        .collect();
    assert_eq!(
        found,
        [(Ref::Row(a2), "here there"), (Ref::Row(a1), "herethere")]
    );
}

#[test]
fn an_artist_with_no_id_keeps_its_row_across_a_change_of_normaliser() {
    for edited in [false, true] {
        let mut world = World::default();
        world.add(file("A/1.flac", 1).song("Lanterns", "Tin-Harbour", 200));
        let first = world.settle();
        let row = match first.artists[0].r {
            Ref::Row(row) => row,
            Ref::New(_) => world.library.artist_keys[0].artist,
        };
        // As normaliser 1 left it: its key, which joined the letters
        // round the dash, and maybe the owner's name for it.
        world.library.artist_keys = vec![name_key(row, "tinharbour", 1)];
        world.library.artist_keys_by = Some(1);
        if edited {
            world.edit(Kind::Artist, row, "name", "Harbour of Tin");
        }
        let resolution = world.settle();
        assert_eq!(resolution.artists[0].r, Ref::Row(row), "edited: {edited}");
        assert_eq!(resolution.artists[0].match_name, "tin harbour");
        // Without the earlier version named, the row is not found.
        world.library.artist_keys = vec![name_key(row, "tinharbour", NORMALIZER_VERSION)];
        world.library.artist_keys_by = None;
        assert!(matches!(
            catalog::resolve(&world.library, &world.policy).artists[0].r,
            Ref::New(_)
        ));
    }
}

#[test]
fn a_name_written_as_an_artists_sort_name_is_that_artist() {
    for mbid in [Some("art-iris"), None] {
        let mut world = World::default();
        for (at, path) in ["A/1.flac", "A/2.flac"].into_iter().enumerate() {
            world.add(
                file(path, at as i64 + 1)
                    .song(&format!("Song {at}"), "Iris Vane", 200)
                    .on("Tin Weather", None, at as i64 + 1)
                    .with(|facts| {
                        facts.artist_sort = Some("Vane, Iris".to_owned());
                        facts.artist_mbids = mbid.into_iter().map(str::to_owned).collect();
                    }),
            );
        }
        // Another album whose artist tag holds the sort name.
        world.add(
            file("B/1.flac", 3)
                .song("Lanterns", "Vane, Iris", 200)
                .on("Low Field", None, 1),
        );
        let resolution = world.settle();
        let names: Vec<&str> = resolution.artists.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Iris Vane"], "{mbid:?}");
        // Credited as written.
        let credit = &resolution.credits[resolution.appearances[2].credit.unwrap()];
        assert_eq!(credit.names, [(0, "Vane, Iris".to_owned(), String::new())]);
        world.assert_settled();
    }
}

#[test]
fn a_sort_name_claimed_by_one_artist_under_and_without_its_id_names_it() {
    let mut world = World::default();
    for (at, mbid) in [Some("art-iris"), None].into_iter().enumerate() {
        world.add(
            file(["A/1.flac", "A/2.flac"][at], at as i64 + 1)
                .song(&format!("Song {at}"), "Iris Vane", 200)
                .with(|facts| {
                    facts.artist_sort = Some("Vane, Iris".to_owned());
                    facts.artist_mbids = mbid.into_iter().map(str::to_owned).collect();
                }),
        );
    }
    world.add(file("B/1.flac", 3).song("Lanterns", "Vane, Iris", 200));
    let resolution = world.settle();
    let names: Vec<&str> = resolution.artists.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["Iris Vane"]);
    world.assert_settled();
}

#[test]
fn a_name_whose_own_files_claim_a_sort_name_is_not_read_as_another_s() {
    let mut world = World::default();
    world.add(
        file("A/1.flac", 1)
            .song("One", "The Lanterns", 200)
            .with(|facts| {
                facts.artist_sort = Some("Lanterns, The".to_owned());
                facts.artist_mbids = vec!["art-lanterns".to_owned()];
            }),
    );
    // Another band, whose files say its name sorts as itself.
    world.add(
        file("B/1.flac", 2)
            .song("Two", "Lanterns The", 200)
            .with(|facts| {
                facts.artist_sort = Some("Lanterns The".to_owned());
            }),
    );
    let resolution = world.settle();
    assert_eq!(resolution.artists.len(), 2);
    world.assert_settled();
}

#[test]
fn an_album_credit_made_of_its_tracks_artists_is_not_read_as_a_sort_name() {
    let mut world = World::default();
    world.add(
        file("A/1.flac", 1)
            .song("One", "Iris Vane", 200)
            .with(|facts| {
                facts.artist_sort = Some("Vane, Iris".to_owned());
                facts.artist_mbids = vec!["art-iris".to_owned()];
            }),
    );
    // An album of two artists, tagged as two values and no album artist:
    // its credit is written "Vane, Iris", and is its tracks' two artists,
    // never the one whose sort name it reads as.
    for (at, path) in ["B/1.flac", "B/2.flac"].into_iter().enumerate() {
        world.add(
            file(path, at as i64 + 2)
                .song(&format!("Song {at}"), "x", 200)
                .on("Low Field", None, at as i64 + 1)
                .with(|facts| {
                    facts.artist = vec!["Vane".to_owned(), "Iris".to_owned()];
                }),
        );
    }
    let resolution = world.settle();
    let names: Vec<&str> = resolution.artists.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["Iris Vane", "Iris", "Vane"]);
    let album = &resolution.credits[resolution.releases[0].credit.unwrap()];
    assert_eq!(album.text, "Vane, Iris");
    assert_eq!(
        album.names,
        [
            (2, "Vane".to_owned(), ", ".to_owned()),
            (1, "Iris".to_owned(), String::new())
        ]
    );
    world.assert_settled();
}

#[test]
fn an_artist_read_through_its_sort_name_keeps_its_row_and_its_name() {
    let mut world = World::default();
    world.add(
        file("A/1.flac", 1)
            .song("One", "Iris Vane", 200)
            .with(|facts| {
                facts.artist_sort = Some("Vane, Iris".to_owned());
            }),
    );
    world.settle();
    let row = world.library.artist_keys[0].artist;
    // Two more files by the sort name outnumber the one by the name.
    world.add(file("B/1.flac", 2).song("Two", "Vane, Iris", 200));
    world.add(file("B/2.flac", 3).song("Three", "Vane, Iris", 200));
    let resolution = world.settle();
    let found: Vec<(Ref<ArtistIdKey>, &str)> = resolution
        .artists
        .iter()
        .map(|out| (out.r, out.name.as_str()))
        .collect();
    assert_eq!(found, [(Ref::Row(row), "Iris Vane")]);
    world.assert_settled();
}

#[test]
fn a_sort_name_that_is_not_the_name_reordered_names_no_one_else() {
    let mut world = World::default();
    // Sorted without its article, and sorted under its leader.
    world.add(
        file("A/1.flac", 1)
            .song("One", "The Dream", 200)
            .with(|facts| {
                facts.artist_sort = Some("Dream".to_owned());
            }),
    );
    world.add(
        file("A/2.flac", 2)
            .song("Two", "Ada Wren and the Pines", 200)
            .with(|facts| {
                facts.artist_sort = Some("Ada Wren".to_owned());
            }),
    );
    world.add(file("B/1.flac", 3).song("Three", "Dream", 200));
    world.add(file("B/2.flac", 4).song("Four", "Ada Wren", 200));
    let resolution = world.settle();
    assert_eq!(resolution.artists.len(), 4);
    world.assert_settled();
}

#[test]
fn a_sort_name_two_artists_claim_names_neither() {
    let mut world = World::default();
    for (at, (artist, mbid)) in [("Iris Vane", "art-iris"), ("Iris  Vane", "art-other")]
        .into_iter()
        .enumerate()
    {
        world.add(
            file(["A/1.flac", "C/1.flac"][at], at as i64 + 1)
                .song("Song", artist, 200)
                .with(|facts| {
                    facts.artist_sort = Some("Vane, Iris".to_owned());
                    facts.artist_mbids = vec![mbid.to_owned()];
                }),
        );
    }
    world.add(file("B/1.flac", 3).song("Lanterns", "Vane, Iris", 200));
    let resolution = world.settle();
    assert_eq!(resolution.artists.len(), 3);
    world.assert_settled();
}

#[test]
fn the_owners_assignment_is_kept_and_an_exclusion_removes_a_candidate() {
    let mut world = World::default();
    let first = world.add(file("A/1.flac", 1).song("Glass Pier", "Ninefold", 200));
    let second = world.add(file("B/1.flac", 2).song("Glass Pier", "Ninefold", 200));
    let third = world.add(file("C/1.flac", 3).song("Salt Road", "Ninefold", 200));
    world.settle();
    let (shared, other) = (world.recording(first), world.recording(third));
    assert_eq!(world.recording(second), shared);

    // The owner says the second file is the third's recording.
    world.library.items[1].current = Some(Current {
        recording: other,
        appearance: None,
        release: None,
        release_group: None,
        method: Method::User,
        by_user: true,
        needs_review: false,
        across_albums: false,
    });
    let resolution = world.settle();
    assert!(!resolution.items[1].changed);
    assert_eq!(resolution.items[1].decision, None);
    assert_eq!(world.recording(second), other);

    // Never-link: the second file is not the first's recording, so with the
    // pin gone it gets one of its own.
    world.library.items[1].current = None;
    world.library.exclusions.insert((second, shared));
    let resolution = world.settle();
    assert_eq!(decision(&resolution, second).method, Method::New);
    assert!(![shared, other].contains(&world.recording(second)));
    world.assert_settled();
}

#[test]
fn a_file_never_keeps_the_recording_made_for_it_once_it_is_never_linked_to_it() {
    let mut world = World::default();
    let first = world.add(file("A/1.flac", 1).song("Glass Pier", "Ninefold", 200));
    let other = world.add(file("B/1.flac", 2).song("Salt Road", "Ninefold", 200));
    world.settle();
    let made = world.recording(first);
    // The owner says the file is not the recording that was made for it.
    world.library.exclusions.insert((first, made));
    world.settle();
    assert_ne!(world.recording(first), made);

    // The same when that recording has since been merged into another.
    let merged = world.recording(first);
    let into = world.recording(other);
    world.library.recording_merges.insert(merged, into);
    world.library.exclusions.insert((first, into));
    world.settle();
    assert!(![merged, into].contains(&world.recording(first)));
    world.assert_settled();
}

#[test]
fn a_merge_leaves_assignments_alone_and_the_merged_recording_is_no_candidate() {
    let mut world = World::default();
    let first = world.add(file("A/1.flac", 1).song("Glass Pier", "Ninefold", 200));
    let second = world.add(file("B/1.flac", 2).song("Glass Pier", "Ninefold", 230));
    world.settle();
    let (kept, merged) = (world.recording(first), world.recording(second));
    assert_ne!(kept, merged);
    world.library.recording_merges.insert(merged, kept);
    let resolution = world.settle();
    assert!(resolution.items.iter().all(|item| !item.changed));
    assert_eq!(world.recording(second), merged);
    assert_eq!(resolution.recordings.len(), 1);

    let third = world.add(file("C/1.flac", 3).song("Glass Pier", "Ninefold", 230));
    world.settle();
    assert_eq!(world.recording(third), kept);
}

#[test]
fn names_that_the_same_audio_showed_to_be_one_widen_the_candidates() {
    let mut world = World::default();
    let first = world.add(file("A/1.flac", 1).song("Glass Pier", "Ne$ta", 200));
    let same_audio = world.add(file("B/1.flac", 1).song("Glass Pier", "Nesta", 200));
    let later = world.add(file("C/1.flac", 2).song("Salt Road", "Ne$ta", 200));
    let by_alias = world.add(file("D/1.flac", 3).song("Salt Road", "Nesta", 200));
    let resolution = world.settle();
    assert_eq!(
        decision(&resolution, same_audio).aliases,
        [crate::library::LearnedAlias {
            kind: Kind::Artist,
            name_a: "nesta".to_owned(),
            name_b: "neta".to_owned(),
            spelling_a: "Nesta".to_owned(),
            spelling_b: "Ne$ta".to_owned(),
        }]
    );
    let decided = decision(&resolution, by_alias);
    assert_eq!(decided.method, Method::TagsDuration);
    assert_eq!(decided.penalties.unwrap().artist, 0.0);
    assert_eq!(world.recording(later), world.recording(by_alias));
    assert_eq!(world.recording(first), world.recording(same_audio));
    world.assert_settled();
}

#[test]
fn replaced_audio_keeps_its_item_only_if_it_lands_on_the_same_recording() {
    let mut world = World::default();
    world.add(
        file("A/1.flac", 1)
            .song("Glass Pier", "Ninefold", 200)
            .on("Long Field", None, 1),
    );
    world.add(
        file("A/2.flac", 2)
            .song("Salt Road", "Ninefold", 210)
            .on("Long Field", None, 2),
    );
    world.settle();
    // The owner pinned the first file, which must not hold a new song.
    world.library.items[0].current.as_mut().unwrap().by_user = true;
    let facts = |title: &str, seconds: i64| {
        file("A/1.flac", 0)
            .song(title, "Ninefold", seconds)
            .on("Long Field", None, 1)
            .facts
    };
    let replacement = |facts, audio| Replacement {
        index: 0,
        audio,
        facts,
    };
    let judged = judge_replacements(
        &world.library,
        &[
            // The same song, encoded again.
            replacement(facts("Glass Pier", 201), None),
            // A different song saved over the old name.
            replacement(facts("Third Rail", 200), None),
            // The other file's audio, copied over this one.
            replacement(facts("Salt Road", 210), Some(AudioAssetKey::from_raw(2))),
            // Untagged audio.
            replacement(Facts::default(), None),
        ],
        &Policy::v1(),
    );
    assert_eq!(judged, [true, false, false, false]);
}

#[test]
fn a_rerip_can_gain_or_lose_a_disc_marker_in_its_album_title() {
    for (before, after) in [
        ("Long Field - Disc 2", "Long Field"),
        ("Long Field", "Long Field - Disc 2"),
    ] {
        let mut world = World::default();
        let song = |album, seconds| {
            file("A/1.flac", 1)
                .song("Glass Pier", "Ninefold", seconds)
                .on(album, None, 1)
        };
        world.add(song(before, 200));
        world.settle();
        let replacement = Replacement {
            index: 0,
            audio: None,
            facts: song(after, 201).facts,
        };
        assert_eq!(
            judge_replacements(&world.library, &[replacement], &world.policy),
            [true]
        );
    }
}

#[test]
fn a_contradictory_disc_on_one_rerip_does_not_decide_another() {
    let mut world = World::default();
    let file_at = |index, title, album, disc, seconds| Replacement {
        index,
        audio: None,
        facts: file("A/1.flac", 0)
            .song(title, "Ninefold", seconds)
            .on(album, disc, 1)
            .facts,
    };
    for (path, audio, title) in [("A/1.flac", 1, "Glass Pier"), ("B/1.flac", 2, "Tin Field")] {
        world.add(
            file(path, audio)
                .song(title, "Ninefold", 200)
                .on("Long Field", None, 1),
        );
    }
    world.settle();
    let probes = [
        file_at(0, "Glass Pier", "Long Field - Disc 2", None, 201),
        file_at(1, "Tin Field", "Long Field - Disc 2", Some(3), 201),
    ];
    assert_eq!(
        judge_replacements(&world.library, &probes, &world.policy),
        [true, false]
    );
}

#[test]
fn a_retag_moves_the_appearance_and_keeps_the_recording_made_for_the_file() {
    let mut world = World::default();
    let id = world.add(file("A/1.flac", 1).song("Glass Pier", "Ninefold", 200).on(
        "Long Feild",
        None,
        1,
    ));
    world.settle();
    let (recording, release) = (world.recording(id), world.release(id));
    world.library.items[0].facts.album = Some("Long Field".to_owned());
    world.library.items[0].facts.title = Some("Glass Pier!".to_owned());
    let resolution = world.settle();
    // The release is still the one its file is on, shown under its new
    // title, so nothing about the binding changed.
    assert!(!resolution.items[0].changed);
    assert_eq!(
        (world.recording(id), world.release(id)),
        (recording, release)
    );
    assert_eq!(resolution.releases[0].title.as_deref(), Some("Long Field"));
    assert_eq!(
        resolution.appearances[0].title.as_deref(),
        Some("Glass Pier!")
    );
    world.assert_settled();
}

#[test]
fn the_normalised_name_is_what_an_artist_row_is_found_by() {
    let mut world = World::default();
    world.add(file("A/1.flac", 1).song("One", "Ada Wren", 200));
    let resolution = world.settle();
    assert_eq!(
        resolution.artists[0].match_name,
        normalize::normalize("ADA WREN")
    );
    world.library.items[0].facts.artist = vec!["ADA WREN".to_owned()];
    let resolution = world.settle();
    assert!(matches!(resolution.artists[0].r, Ref::Row(_)));
    assert_eq!(resolution.artists[0].name, "ADA WREN");
}

#[test]
fn excluded_copy_settles_on_a_different_recording() {
    let mut world = World::default();
    let first = world.add(file("A/1.flac", 1).song("Glass Pier", "Ninefold", 200));
    let second = world.add(file("B/1.flac", 2).song("Glass Pier", "Ninefold", 200));
    world.settle();
    let shared = world.recording(first);
    assert_eq!(world.recording(second), shared);

    world.library.exclusions.insert((second, shared));
    world.settle();
    assert_ne!(world.recording(second), shared);

    world.assert_settled();
}

#[test]
fn an_artist_with_an_id_keeps_its_row_by_the_id_and_never_takes_a_namesakes() {
    let mut world = World::default();
    let by = |path, audio, title: &str, mbid: &str| {
        let mbid = mbid.to_owned();
        file(path, audio)
            .song(title, "Ada Wren", 200)
            .with(move |facts| facts.artist_mbids = vec![mbid])
    };
    world.add(by("A/1.flac", 1, "Glass Pier", "art-x"));
    world.add(by("B/1.flac", 2, "Salt Road", "art-y"));
    let resolution = world.settle();
    assert_eq!(resolution.artists.len(), 2);
    let row = |mbid: &str| {
        world
            .library
            .artist_keys
            .iter()
            .find(|entry| entry.kind == ArtistKeyKind::Mbid && entry.value == mbid)
            .unwrap()
            .artist
    };
    let (x, y) = (row("art-x"), row("art-y"));
    assert_ne!(x, y);

    // The elder's files go, and the younger keeps its own row.
    world.library.items[0].retired = true;
    let resolution = world.settle();
    assert_eq!(resolution.artists.len(), 1);
    assert_eq!(resolution.artists[0].r, Ref::Row(y));

    // Renamed in its tags with the same ID, it is the same row.
    world.library.items[1].facts.artist = vec!["Ada Wren-Holt".to_owned()];
    let resolution = world.settle();
    assert_eq!(resolution.artists[0].r, Ref::Row(y));
    assert_eq!(resolution.artists[0].name, "Ada Wren-Holt");
    world.assert_settled();
}

#[test]
fn a_merged_artist_keeps_its_row_across_rescan_and_projects_its_canonical_target() {
    let mut world = World::default();
    world.add(file("A/1.flac", 1).song("Paper Kites", "Moss Arcade", 200));
    world.add(file("B/1.flac", 2).song("Salt Road", "Moss", 200));
    world.settle();
    let row_a = world
        .library
        .artist_keys
        .iter()
        .find(|entry| entry.value == "moss arcade")
        .unwrap()
        .artist;
    let row_b = world
        .library
        .artist_keys
        .iter()
        .find(|entry| entry.value == "moss")
        .unwrap()
        .artist;

    // Merge B into A: B redirects to A, keeping its durable key in `artist_keys`.
    world.library.artist_merges.insert(row_b, row_a);
    let again = world.settle();
    assert_eq!(
        again.artists.iter().map(|out| out.r).collect::<Vec<_>>(),
        [Ref::Row(row_a), Ref::Row(row_b)]
    );
    world.assert_settled();

    // Even if A has no direct files of its own, A is still projected so a
    // display rebuild never leaves the canonical target blank.
    world.library.items[0].retired = true;
    let only_b = world.settle();
    assert!(only_b.artists.iter().any(|out| out.r == Ref::Row(row_b)));
    let canon_out = only_b
        .artists
        .iter()
        .find(|out| out.r == Ref::Row(row_a))
        .expect("canonical target row must still be projected");
    assert_eq!(canon_out.key, None);
    assert_eq!(canon_out.name, "Moss");

    // Undo the merge and bring A's file back: both rows come back intact.
    world.library.artist_merges.remove(&row_b);
    world.library.items[0].retired = false;
    let unmerged = world.settle();
    assert_eq!(
        unmerged
            .artists
            .iter()
            .map(|out| (out.r, out.name.as_str()))
            .collect::<Vec<_>>(),
        [(Ref::Row(row_a), "Moss Arcade"), (Ref::Row(row_b), "Moss")]
    );
    world.assert_settled();
}

#[test]
fn retagging_an_artists_name_and_mbid_never_steals_another_artists_row() {
    let mut world = World::default();
    world.add(
        file("A/1.flac", 1)
            .song("Paper Kites", "Alpha", 200)
            .with(|facts| facts.artist_mbids = vec!["art-x".to_owned()]),
    );
    world.add(file("B/1.flac", 2).song("Salt Road", "Beta", 200));
    world.settle();
    let row_alpha = world
        .library
        .artist_keys
        .iter()
        .find(|entry| entry.value == "art-x")
        .unwrap()
        .artist;
    let row_beta = world
        .library
        .artist_keys
        .iter()
        .find(|entry| entry.value == "beta")
        .unwrap()
        .artist;

    // Retagging Alpha/X to Beta/Y MUST create a brand-new row for Y, leaving
    // BOTH Alpha's row (with art-x) AND unrelated name-only Beta's row intact.
    world.library.items[0].facts.artist = vec!["Beta".to_owned()];
    world.library.items[0].facts.artist_mbids = vec!["art-y".to_owned()];
    let retagged = world.settle();
    assert_eq!(retagged.artists.len(), 2);
    let row_y = world
        .library
        .artist_keys
        .iter()
        .find(|entry| entry.value == "art-y")
        .unwrap()
        .artist;
    assert_ne!(row_y, row_alpha);
    assert_ne!(row_y, row_beta);
    assert!(
        retagged
            .artists
            .iter()
            .any(|out| out.r == Ref::Row(row_beta))
    );
    assert!(world.library.artist_keys.iter().any(|entry| {
        entry.kind == ArtistKeyKind::Mbid && entry.value == "art-x" && entry.artist == row_alpha
    }));
    world.assert_settled();

    // Dropping the MBID from Y's file also leaves Y's row intact on art-y
    // while using Beta's durable name row for MBID-less "Beta".
    world.library.items[0].facts.artist_mbids.clear();
    let dropped = world.settle();
    assert_eq!(dropped.artists.len(), 1);
    assert_eq!(dropped.artists[0].r, Ref::Row(row_beta));
    assert!(world.library.artist_keys.iter().any(|entry| {
        entry.kind == ArtistKeyKind::Mbid && entry.value == "art-y" && entry.artist == row_y
    }));
    world.assert_settled();
}

#[test]
fn undone_artist_merge_leaves_credits_to_what_the_files_say() {
    let mut world = World::default();
    world.add(
        file("A/1.flac", 1)
            .song("One", "Target", 200)
            .with(|facts| facts.artist_mbids = vec!["art-target".to_owned()]),
    );
    world.add(file("B/1.flac", 2).song("Two", "Source", 200));
    world.settle();
    let row_target = world
        .library
        .artist_keys
        .iter()
        .find(|entry| entry.value == "art-target")
        .unwrap()
        .artist;
    let row_source = world
        .library
        .artist_keys
        .iter()
        .find(|entry| entry.value == "source")
        .unwrap()
        .artist;

    // Merge Source into Target, and suppose Target also gets a file credited
    // as "Source" under art-target.
    world.library.artist_merges.insert(row_source, row_target);
    world.add(
        file("C/1.flac", 3)
            .song("Three", "Source", 200)
            .with(|facts| facts.artist_mbids = vec!["art-target".to_owned()]),
    );
    world.settle();

    let two_is_by = |resolution: &Resolution| {
        let mut songs = resolution.appearances.iter();
        let two = songs.find(|song| song.title.as_deref() == Some("Two"));
        let credit = &resolution.credits[two.unwrap().credit.unwrap()];
        assert_eq!(credit.names.len(), 1);
        resolution.artists[credit.names[0].0].r
    };

    // Undo the merge: a file with the ID says that "Source" is Target, so the
    // name's row still leads there and keeps its key.
    world.library.artist_merges.remove(&row_source);
    let after = world.settle();
    assert_eq!(two_is_by(&after), Ref::Row(row_target));
    assert_eq!(redirects(&after), [(row_source, Ref::Row(row_target))]);
    let key = name_key(row_source, "source", NORMALIZER_VERSION);
    assert!(world.library.artist_keys.contains(&key));
    world.assert_settled();

    // Without that file nothing does, and Source has its credits again.
    world.library.items[2].retired = true;
    let after = world.settle();
    assert_eq!(two_is_by(&after), Ref::Row(row_source));
    assert_eq!(redirects(&after), []);
    world.assert_settled();
}

#[test]
fn automatic_regrouping_keeps_edited_groups_and_never_collapses_two_edited_groups() {
    let mut world = World::default();
    // Group 1: 1 release (L1), carries an owner edit.
    world.add(
        file("A/1.flac", 1)
            .song("Salt Road", "Moss Arcade", 260)
            .on("Tin Weather", Some(1), 1)
            .by("Moss Arcade")
            .with(|facts| facts.release_mbid = Some("rel-1".to_owned())),
    );
    // Group 2: 2 releases (L2, L3) sharing rg-shared, unedited.
    world.add(
        file("B/1.flac", 2)
            .song("Salt Road", "Moss Arcade", 200)
            .on("Other Title", Some(1), 1)
            .by("Moss Arcade")
            .with(|facts| {
                facts.release_mbid = Some("rel-2".to_owned());
                facts.release_group_mbid = Some("rg-shared".to_owned());
            }),
    );
    world.add(
        file("C/1.flac", 3)
            .song("Salt Road", "Moss Arcade", 230)
            .on("Other Title Deluxe", Some(1), 1)
            .by("Moss Arcade")
            .with(|facts| {
                facts.release_mbid = Some("rel-3".to_owned());
                facts.release_group_mbid = Some("rg-shared".to_owned());
            }),
    );
    let first = world.settle();
    assert_eq!(first.groups.len(), 2);
    let rel_l1 = world
        .library
        .appearances
        .get(&world.library.items[0].current.unwrap().appearance.unwrap())
        .unwrap()
        .1
        .unwrap();
    let g1 = world.library.releases[&rel_l1].group;

    // Owner edits G1's original_date.
    world.edit(Kind::ReleaseGroup, g1, "original_date", "2018");

    // Now L1 gets tagged with `rg-shared` too: automatic regrouping combines
    // [L1, L2, L3]. Even though G2 has 2 releases to G1's 1, G1 MUST survive
    // because G1 carries owner input.
    world.library.items[0].facts.release_group_mbid = Some("rg-shared".to_owned());
    let joined = world.settle();
    assert_eq!(joined.groups.len(), 1);
    assert_eq!(joined.groups[0].r, Ref::Row(g1));
    assert_eq!(joined.groups[0].first_date.as_deref(), Some("2018"));
    world.assert_settled();

    // Two distinct groups that BOTH carry owner input must NOT be silently
    // collapsed by an automatic regrouping.
    let mut world2 = World::default();
    world2.add(
        file("A/1.flac", 1)
            .song("Salt Road", "Moss Arcade", 260)
            .on("Tin Weather", Some(1), 1)
            .by("Moss Arcade")
            .with(|facts| facts.release_mbid = Some("rel-a".to_owned())),
    );
    world2.add(
        file("B/1.flac", 2)
            .song("Salt Road", "Moss Arcade", 200)
            .on("Harbor Fog", Some(1), 1)
            .by("Moss Arcade")
            .with(|facts| facts.release_mbid = Some("rel-b".to_owned())),
    );
    world2.settle();
    let mut group_ids: Vec<ReleaseGroupKey> = world2.library.groups.keys().copied().collect();
    group_ids.sort_unstable();
    let (ga, gb) = (group_ids[0], group_ids[1]);
    world2.edit(Kind::ReleaseGroup, ga, "original_date", "2018");
    world2.library.groups.get_mut(&gb).unwrap().presentation = Some("expanded".to_owned());

    world2.library.items[0].facts.release_group_mbid = Some("rg-both".to_owned());
    world2.library.items[1].facts.release_group_mbid = Some("rg-both".to_owned());
    let kept = world2.settle();
    assert_eq!(kept.groups.len(), 2);
    let kept_ids: Vec<Ref<ReleaseGroupKey>> = kept.groups.iter().map(|g| g.r).collect();
    assert!(kept_ids.contains(&Ref::Row(ga)));
    assert!(kept_ids.contains(&Ref::Row(gb)));
    world2.assert_settled();
}

#[test]
fn a_release_edit_is_kept_when_an_unedited_release_joins_it() {
    let mut world = World::default();
    world.add(
        file("A/1.flac", 1)
            .song("One", "Moss Arcade", 200)
            .on("Tin Weather", Some(1), 1)
            .by("Moss Arcade")
            .with(|facts| facts.release_mbid = Some("rel-1".to_owned())),
    );
    world.add(
        file("B/2.flac", 2)
            .song("Two", "Moss Arcade", 200)
            .on("Tin Weather", Some(1), 2)
            .by("Moss Arcade")
            .with(|facts| facts.release_mbid = Some("rel-2".to_owned())),
    );
    world.add(
        file("B/3.flac", 3)
            .song("Three", "Moss Arcade", 200)
            .on("Tin Weather", Some(1), 3)
            .by("Moss Arcade")
            .with(|facts| facts.release_mbid = Some("rel-2".to_owned())),
    );
    world.settle();
    let rel1 = world
        .library
        .appearances
        .get(&world.library.items[0].current.unwrap().appearance.unwrap())
        .unwrap()
        .1
        .unwrap();
    world.edit(Kind::Release, rel1, "date", "1999");
    world.library.items[0].facts.release_mbid = Some("rel-2".to_owned());
    let combined = world.settle();
    assert_eq!(combined.releases.len(), 1);
    assert_eq!(combined.releases[0].r, Ref::Row(rel1));
    assert_eq!(combined.releases[0].date.as_deref(), Some("1999"));
    world.assert_settled();
}

#[test]
fn two_owner_edited_releases_and_two_same_group_releases_with_shared_mbid_stay_intact() {
    // 1. Two distinct owner-edited releases acquiring the same release MBID do
    //    NOT collapse and orphan either edit.
    let mut world = World::default();
    world.add(
        file("A/1.flac", 1)
            .song("One", "Moss Arcade", 200)
            .on("Tin Weather", Some(1), 1)
            .by("Moss Arcade")
            .with(|facts| facts.release_mbid = Some("rel-1".to_owned())),
    );
    world.add(
        file("B/2.flac", 2)
            .song("Two", "Moss Arcade", 200)
            .on("Tin Weather", Some(1), 2)
            .by("Moss Arcade")
            .with(|facts| facts.release_mbid = Some("rel-2".to_owned())),
    );
    world.settle();
    let rel1 = world
        .library
        .appearances
        .get(&world.library.items[0].current.unwrap().appearance.unwrap())
        .unwrap()
        .1
        .unwrap();
    let rel2 = world
        .library
        .appearances
        .get(&world.library.items[1].current.unwrap().appearance.unwrap())
        .unwrap()
        .1
        .unwrap();
    world.edit(Kind::Release, rel1, "date", "1999");
    world.edit(Kind::Release, rel2, "date", "2001");
    world.library.items[0].facts.release_mbid = Some("rel-2".to_owned());
    let both = world.settle();
    assert_eq!(both.releases.len(), 2);
    assert!(
        both.releases
            .iter()
            .any(|r| r.r == Ref::Row(rel1) && r.date.as_deref() == Some("1999"))
    );
    assert!(
        both.releases
            .iter()
            .any(|r| r.r == Ref::Row(rel2) && r.date.as_deref() == Some("2001"))
    );
    world.assert_settled();

    // 2. Shared MBID where edited group A comes first and edited group B has
    //    two releases with different title families: B1 and B2 stay together
    //    in group B rather than splitting.
    let mut world2 = World::default();
    world2.add(
        file("A/1.flac", 1)
            .song("One", "Moss Arcade", 200)
            .on("Alpha", Some(1), 1)
            .by("Moss Arcade")
            .with(|facts| facts.release_mbid = Some("rel-a".to_owned())),
    );
    world2.add(
        file("B1/1.flac", 2)
            .song("One", "Moss Arcade", 230)
            .on("Beta First", Some(1), 1)
            .by("Moss Arcade")
            .with(|facts| {
                facts.release_mbid = Some("rel-b1".to_owned());
                facts.release_group_mbid = Some("rg-b".to_owned());
            }),
    );
    world2.add(
        file("B2/1.flac", 3)
            .song("One", "Moss Arcade", 260)
            .on("Gamma Second", Some(1), 1)
            .by("Moss Arcade")
            .with(|facts| {
                facts.release_mbid = Some("rel-b2".to_owned());
                facts.release_group_mbid = Some("rg-b".to_owned());
            }),
    );
    world2.settle();
    let rel_a = world2
        .library
        .appearances
        .get(&world2.library.items[0].current.unwrap().appearance.unwrap())
        .unwrap()
        .1
        .unwrap();
    let rel_b1 = world2
        .library
        .appearances
        .get(&world2.library.items[1].current.unwrap().appearance.unwrap())
        .unwrap()
        .1
        .unwrap();
    let ga = world2.library.releases[&rel_a].group;
    let gb = world2.library.releases[&rel_b1].group;
    assert_ne!(ga, gb);
    world2.edit(Kind::ReleaseGroup, ga, "original_date", "2018");
    world2.edit(Kind::ReleaseGroup, gb, "original_date", "2020");
    // Now A also claims `rg-b`: A stays in ga, and B1+B2 remain together in gb.
    world2.library.items[0].facts.release_group_mbid = Some("rg-b".to_owned());
    let settled = world2.settle();
    assert_eq!(settled.groups.len(), 2);
    let grp_of = |rel: ReleaseKey| {
        settled.groups[settled
            .releases
            .iter()
            .find(|r| r.r == Ref::Row(rel))
            .unwrap()
            .group]
            .r
    };
    let rel_b2 = world2
        .library
        .appearances
        .get(&world2.library.items[2].current.unwrap().appearance.unwrap())
        .unwrap()
        .1
        .unwrap();
    assert_eq!(grp_of(rel_a), Ref::Row(ga));
    assert_eq!(grp_of(rel_b1), Ref::Row(gb));
    assert_eq!(grp_of(rel_b2), Ref::Row(gb));
    world2.assert_settled();
}

#[test]
fn preferred_release_breaks_ties_on_group_split_without_overriding_majority() {
    let mut world = World::default();
    for (idx, (dir, mbid)) in [("A/1.flac", "r1"), ("B/1.flac", "r2"), ("C/1.flac", "r3")]
        .into_iter()
        .enumerate()
    {
        world.add(
            file(dir, idx as i64 + 1)
                .song("Salt Road", "Moss Arcade", 200 + 30 * idx as i64)
                .on(&format!("Album {idx}"), Some(1), 1)
                .by("Moss Arcade")
                .with(move |facts| {
                    facts.release_mbid = Some(mbid.to_owned());
                    facts.release_group_mbid = Some("rg-all".to_owned());
                }),
        );
    }
    world.settle();
    let rel_of = |i: usize| {
        world
            .library
            .appearances
            .get(&world.library.items[i].current.unwrap().appearance.unwrap())
            .unwrap()
            .1
            .unwrap()
    };
    let (r1, r2, r3) = (rel_of(0), rel_of(1), rel_of(2));
    let g = world.library.releases[&r1].group;
    world.library.groups.get_mut(&g).unwrap().preferred_release = Some(r1);
    // Split r1 off from {r2, r3}: the 2-release majority keeps group `g`, not
    // the lone departing preferred release.
    world.library.items[0].facts.release_group_mbid = Some("rg-solo".to_owned());
    let split = world.settle();
    assert_eq!(split.groups.len(), 2);
    let grp_of = |rel: ReleaseKey| {
        split.groups[split
            .releases
            .iter()
            .find(|r| r.r == Ref::Row(rel))
            .unwrap()
            .group]
            .r
    };
    assert_eq!(grp_of(r2), Ref::Row(g));
    assert_eq!(grp_of(r3), Ref::Row(g));
    assert_ne!(grp_of(r1), Ref::Row(g));
}

#[test]
fn a_tied_mbid_vote_does_not_create_a_new_artist_on_repeated_resolution() {
    let mut world = World::default();
    // Two files of the same song on one album, tagged with different artist
    // MBIDs ("art-z" first-seen, "art-a" lexicographically smaller), and
    // the album artist by name alone, which the tie between them decides.
    world.add(
        file("A/1.flac", 1)
            .song("Paper Kites", "Moss Arcade", 200)
            .on("Tin Weather", Some(1), 1)
            .by("Moss Arcade")
            .with(|facts| facts.artist_mbids = vec!["art-z".to_owned()]),
    );
    world.add(
        file("A/1.mp3", 2)
            .song("Paper Kites", "Moss Arcade", 200)
            .on("Tin Weather", Some(1), 1)
            .by("Moss Arcade")
            .with(|facts| facts.artist_mbids = vec!["art-a".to_owned()]),
    );
    let first = world.settle();
    let count = world.library.artist_keys.len();
    assert_eq!(first.artists.len(), 2);
    // Repeated resolution creates no new artist row and is completely settled.
    world.assert_settled();
    assert_eq!(world.library.artist_keys.len(), count);
}

#[test]
fn a_merged_release_stays_one_release_whatever_the_tags_say() {
    let mut world = World::default();
    let album = world.add(
        file("X/1.flac", 1)
            .song("Glass Pier", "Ninefold", 200)
            .on("Long Field", None, 1)
            .by("Ninefold"),
    );
    let deluxe = world.add(
        file("Y/2.flac", 2)
            .song("Salt Road", "Ninefold", 210)
            .on("Long Field (Deluxe)", None, 2)
            .by("Ninefold"),
    );
    world.settle();
    let (kept, merged) = (
        world.release(album).unwrap(),
        world.release(deluxe).unwrap(),
    );
    assert_ne!(kept, merged);
    // The owner merges the deluxe edition into the album.
    world.library.release_merges.insert(merged, kept);
    let resolution = world.settle();
    assert!(
        resolution.items.iter().all(|item| !item.changed),
        "{:#?}",
        resolution.items
    );
    assert_eq!(resolution.releases.len(), 1);
    assert_eq!(resolution.releases[0].r, Ref::Row(kept));
    world.assert_settled();
}

#[test]
fn a_confirmed_file_stays_where_it_is_and_still_shows_what_its_tags_say() {
    let mut world = World::default();
    let id = world.add(
        file("A/1.flac", 1)
            .song("Glass Pier", "Ninefold", 200)
            .on("Long Field", None, 1)
            .by("Ninefold"),
    );
    world.settle();
    let current = world.item(id).current.unwrap();
    let (recording, appearance, release) = (
        current.recording,
        current.appearance.unwrap(),
        world.release(id),
    );
    // The owner confirms the binding, and later retags the file.
    world.library.items[0].current = Some(Current {
        method: Method::User,
        by_user: true,
        ..current
    });
    world.library.items[0].facts.title = Some("Glass Pier (Live at Home)".to_owned());
    world.library.items[0].facts.album = Some("Long Field (Expanded)".to_owned());
    let resolution = world.settle();
    let out = &resolution.items[0];
    assert!(!out.changed);
    assert_eq!(out.appearance, Some(Ref::Row(appearance)));
    assert_eq!(world.release(id), release);
    let shown = resolution
        .appearances
        .iter()
        .find(|out| out.r == Ref::Row(appearance))
        .expect("the confirmed file's appearance is projected");
    assert_eq!(shown.title.as_deref(), Some("Glass Pier (Live at Home)"));
    let projected = resolution
        .recordings
        .iter()
        .find(|out| out.r == Ref::Row(recording))
        .unwrap();
    assert!(projected.projected);
    assert_eq!(
        projected.title.as_deref(),
        Some("Glass Pier (Live at Home)")
    );
    let held = resolution
        .releases
        .iter()
        .find(|out| out.r == Ref::Row(release.unwrap()))
        .expect("the confirmed file's release is projected");
    assert_eq!(held.title.as_deref(), Some("Long Field (Expanded)"));
    world.assert_settled();
}

/// What a policy other than policy 1 would change about a settled world:
/// for each item, whether it changed and the method it was decided by.
fn under(world: &World, policy: &Policy) -> Vec<(bool, Option<Method>)> {
    catalog::resolve(&world.library, policy)
        .items
        .iter()
        .map(|out| (out.changed, out.decision.as_ref().map(|d| d.method)))
        .collect()
}

#[test]
fn folding_accents_binds_a_spelling_that_policy_1_leaves_for_review() {
    let mut world = World::under(Policy::v1());
    let first = world.add(file("A/1.flac", 1).song("Glass Pier", "Ada Wrén", 200));
    let plain = world.add(file("B/1.flac", 2).song("Glass Pier", "Ada Wren", 200));
    let resolution = world.settle();
    assert_eq!(decision(&resolution, plain).method, Method::New);
    assert!(decision(&resolution, plain).needs_review);
    assert_ne!(world.recording(first), world.recording(plain));
    assert!(
        under(&world, &Policy::v1())
            .iter()
            .all(|(changed, _)| !changed)
    );

    let folded = Policy {
        fold_accents: true,
        ..Policy::v1()
    };
    assert_eq!(
        under(&world, &folded),
        [
            (false, Some(Method::New)),
            (true, Some(Method::TagsDuration))
        ]
    );
    let resolution = catalog::resolve(&world.library, &folded);
    assert_eq!(
        resolution.items[1].recording,
        Some(Ref::Row(world.recording(first)))
    );
    let decided = decision(&resolution, plain);
    assert_eq!(decided.score, 0.0);
    assert!(!decided.needs_review);
}

#[test]
fn a_wider_free_duration_band_binds_lengths_policy_1_keeps_apart() {
    let mut world = World::under(Policy::v1());
    world.add(file("A/1.flac", 1).song("Glass Pier", "Ninefold", 200));
    // Seven seconds longer: five beyond the free two.
    let longer = world.add(file("B/1.flac", 2).song("Glass Pier", "Ninefold", 207));
    let resolution = world.settle();
    let decided = decision(&resolution, longer);
    assert_eq!(decided.method, Method::New);
    assert!(decided.needs_review);
    let penalties = decided.evidence.candidates[0].penalties.unwrap();
    assert!((penalties.duration - 0.25).abs() < 1e-9);
    assert_eq!((penalties.title, penalties.artist), (0.0, 0.0));

    let band = |seconds: i64| Policy {
        duration_grace_ms: seconds * 1000,
        ..Policy::v1()
    };
    assert!(under(&world, &band(3)).iter().all(|(changed, _)| !changed));
    assert_eq!(
        under(&world, &band(6))[1],
        (true, Some(Method::TagsDuration))
    );
    // The thresholds move the same line from the other side.
    let loose = Policy {
        bind_max: 0.1,
        ..Policy::v1()
    };
    assert_eq!(under(&world, &loose)[1], (true, Some(Method::TagsDuration)));
    let strict = Policy {
        review_below: 0.05,
        ..Policy::v1()
    };
    // A stricter review line keeps the binding and clears the mark, which
    // is a change: the decision in force would be written again.
    let resolution = catalog::resolve(&world.library, &strict);
    assert!(resolution.items[1].changed);
    assert_eq!(
        resolution.items[1].recording,
        Some(Ref::Row(world.recording(longer)))
    );
    assert!(!decision(&resolution, longer).needs_review);
}

/// An album in two folders, with two songs each and no disc number.
fn two_folders(
    world: &mut World,
    folders: [&str; 2],
    albums: [&str; 2],
    shared: bool,
) -> Vec<SourceItemKey> {
    let mut ids = Vec::new();
    for (at, (folder, album)) in folders.iter().zip(albums).enumerate() {
        for track in 1..=2_i64 {
            let path: &'static str = Box::leak(format!("{folder}/{track}.flac").into_boxed_str());
            let title = if shared {
                format!("Part {track}")
            } else {
                format!("Part {at}-{track}")
            };
            ids.push(
                world.add(
                    file(path, at as i64 * 10 + track)
                        .song(&title, "Ninefold", 240 + 10 * at as i64)
                        .on(album, None, track)
                        .by("Ninefold"),
                ),
            );
        }
    }
    ids
}

/// The releases and the discs a policy gives a settled world.
fn discs(world: &World, policy: &Policy) -> (usize, Vec<Option<i64>>) {
    let resolution = catalog::resolve(&world.library, policy);
    let discs = resolution
        .items
        .iter()
        .map(|out| {
            resolution
                .appearances
                .iter()
                .find(|appearance| Some(appearance.r) == out.appearance)
                .and_then(|appearance| appearance.disc)
        })
        .collect();
    (resolution.releases.len(), discs)
}

#[test]
fn a_disc_marker_in_the_album_title_can_be_taken_as_the_disc() {
    let mut world = World::default();
    two_folders(
        &mut world,
        ["Ninefold/Long Field 1", "Ninefold/Long Field 2"],
        ["Long Field (Disc 1)", "Long Field (Disc 2)"],
        false,
    );
    world.settle();
    let off = discs(&world, &Policy::v1());
    assert_eq!(off, (2, vec![None; 4]));
    let on = Policy {
        disc_from_album_title: true,
        ..Policy::v1()
    };
    assert_eq!(
        discs(&world, &on),
        (1, vec![Some(1), Some(1), Some(2), Some(2)])
    );
    let resolution = catalog::resolve(&world.library, &on);
    assert_eq!(resolution.releases[0].title.as_deref(), Some("Long Field"));
    // The recordings stay as they are; only where the files sit moves.
    assert!(
        resolution
            .items
            .iter()
            .all(|out| out.decision.as_ref().unwrap().method == Method::New)
    );

    // Settled under it, it asks for nothing more.
    world.policy = on;
    world.settle();
    world.assert_settled();
}

#[test]
fn an_album_title_one_files_disc_tag_contradicts_is_left_as_it_is_for_all() {
    let on = Policy {
        disc_from_album_title: true,
        ..Policy::v1()
    };
    // A set of three discs whose title holds a marker: the tags of the
    // third say the marker is the title's.
    let mut world = World::under(on.clone());
    for disc in 1..=3 {
        world.add(
            file(
                ["A/1.flac", "A/2.flac", "A/3.flac"][disc as usize - 1],
                disc,
            )
            .song(&format!("Song {disc}"), "Ninefold", 200)
            .on("The Gold Disc 2 [Remastered]", Some(disc), 1),
        );
    }
    let resolution = world.settle();
    assert_eq!(resolution.releases.len(), 1);
    assert_eq!(
        resolution.releases[0].title.as_deref(),
        Some("The Gold Disc 2 [Remastered]")
    );
    world.assert_settled();
}

#[test]
fn tied_release_fields_follow_first_seen_order_across_folders_and_pins() {
    let mut world = World::default();
    for (index, (folder, title, year)) in [
        ("Disc 1/01.flac", "Long Field", "2001"),
        ("Bonus/02.flac", "LONG FIELD", "2002"),
    ]
    .into_iter()
    .enumerate()
    {
        let track = index as i64 + 1;
        world.add(
            file(folder, track)
                .song(folder, "Ninefold", 200)
                .on(title, None, track)
                .with(|facts| facts.date = Some(year.into())),
        );
        world.library.items[index].cover = Some(ImageKey::from_raw(track));
    }
    for pinned in [false, true] {
        if pinned {
            let current = world.library.items[0].current.as_mut().unwrap();
            current.by_user = true;
            current.method = Method::User;
        }
        let resolution = world.settle();
        assert_eq!(resolution.releases.len(), 1);
        let release = &resolution.releases[0];
        assert_eq!(
            (release.title.as_deref(), release.year, release.picture),
            (Some("Long Field"), Some(2001), Some(ImageKey::from_raw(1))),
            "pinned={pinned}"
        );
    }
}

#[test]
fn a_retired_files_disc_tag_cannot_veto_title_or_folder_inference() {
    for from_title in [false, true] {
        let mut world = World::under(Policy::v2());
        let albums = if from_title {
            ["Field CD1", "Field CD2"]
        } else {
            ["Field"; 2]
        };
        two_folders(&mut world, ["Artist/CD1", "Artist/CD2"], albums, false);
        world.add(
            file("Artist/CD2/old.flac", 5)
                .song("Earlier", "Ninefold", 200)
                .on(albums[1], Some(3), 1),
        );
        world.library.items.last_mut().unwrap().retired = true;
        let result = world.settle();
        assert_eq!(result.releases.len(), 1);
        assert_eq!(result.releases[0].title.as_deref(), Some("Field"));
        assert_eq!(
            result
                .appearances
                .iter()
                .map(|a| a.disc)
                .collect::<Vec<_>>(),
            [Some(1), Some(1), Some(2), Some(2)]
        );
    }
}

#[test]
fn sibling_folders_that_collide_and_share_no_title_can_be_discs_of_one_release() {
    let on = Policy {
        discs_from_folders: true,
        ..Policy::v1()
    };
    // Named by a marker: the disc is the folder's.
    let mut world = World::default();
    two_folders(
        &mut world,
        ["Ninefold/Long Field/CD2", "Ninefold/Long Field/CD1"],
        ["Long Field"; 2],
        false,
    );
    world.settle();
    assert_eq!(discs(&world, &Policy::v1()).0, 2);
    assert_eq!(
        discs(&world, &on),
        (1, vec![Some(2), Some(2), Some(1), Some(1)])
    );

    // Folders whose names give no disc are never joined: two different
    // records of one title would look the same.
    let mut world = World::default();
    two_folders(
        &mut world,
        ["Ninefold/Long Field/Side B", "Ninefold/Long Field/Side A"],
        ["Long Field"; 2],
        false,
    );
    world.settle();
    assert_eq!(discs(&world, &on), (2, vec![None; 4]));
    // Nor are they when only one of them does.
    let mut world = World::default();
    two_folders(
        &mut world,
        ["Ninefold/Long Field/CD2", "Ninefold/Long Field/Bonus"],
        ["Long Field"; 2],
        false,
    );
    world.settle();
    assert_eq!(discs(&world, &on).0, 2);

    // Two copies of one album share their titles, and stay apart.
    let mut world = World::default();
    two_folders(
        &mut world,
        ["Ninefold/Long Field", "Ninefold/Long Field (FLAC)"],
        ["Long Field"; 2],
        true,
    );
    world.settle();
    assert_eq!(discs(&world, &on), (2, vec![None; 4]));

    // Folders that are not siblings stay apart too.
    let mut world = World::default();
    two_folders(
        &mut world,
        ["Ninefold/Long Field/CD1", "Elsewhere/Long Field/CD2"],
        ["Long Field"; 2],
        false,
    );
    world.settle();
    assert_eq!(discs(&world, &on).0, 2);
}

#[test]
fn the_named_policies_keep_their_versions_and_settings() {
    let (one, two) = (Policy::v1(), Policy::v2());
    assert_eq!((one.version, two.version), (1, 2));
    assert_eq!(
        Policy::current(),
        Policy {
            version: 3,
            ..two.clone()
        }
    );
    assert_eq!(Policy::default(), Policy::current());
    assert_eq!(crate::RESOLVER_VERSION, Policy::current().version);
    assert_eq!(Policy::of_version(1), Some(one.clone()));
    assert_eq!(Policy::of_version(2), Some(two.clone()));
    assert_eq!(Policy::of_version(3), Some(Policy::current()));
    assert_eq!(Policy::of_version(4), None);
    // The free band stays at two seconds, and every number is policy 1's.
    assert_eq!(two.duration_grace_ms, 2_000);
    assert_eq!(
        Policy {
            version: 1,
            fold_accents: false,
            discs_from_folders: false,
            disc_from_album_title: false,
            tags_bind_across_albums: true,
            across_albums_within_ms: 0,
            tracks_of_one_release_differ: false,
            marker_list: 1,
            ..two
        },
        one
    );
}

/// What `second` is decided as when `first` was there before it, under a
/// policy: the two settled in a world of their own.
fn after_first(
    first: File,
    second: File,
    policy: Policy,
) -> (World, SourceItemKey, SourceItemKey, Decision) {
    let mut world = World::under(policy);
    let first = world.add(first);
    let second = world.add(second);
    let resolution = world.settle();
    let decided = decision(&resolution, second).clone();
    world.assert_settled();
    (world, first, second, decided)
}

fn on_album() -> File {
    file("Ada Wren/Field Notes/03.flac", 1)
        .song("Coal Light", "Ada Wren", 215)
        .on("Field Notes", None, 3)
        .by("Ada Wren")
}

fn on_compilation() -> File {
    file("Compilations/Night Drives/07.flac", 2)
        .song("Coal Light", "Ada Wren", 216)
        .on("Night Drives", None, 7)
        .by("Various Artists")
        .with(|facts| facts.compilation = true)
}

#[test]
fn under_policy_2_a_match_on_tags_alone_never_binds_across_albums() {
    let (world, album, compilation, decided) =
        after_first(on_album(), on_compilation(), Policy::v2());
    assert_eq!(decided.method, Method::New);
    assert!(decided.needs_review);
    assert_ne!(world.recording(album), world.recording(compilation));
    // The near match is in the evidence: the candidate, what made up its
    // distance, and the cause and the recording it was held back from.
    let nearest = &decided.evidence.candidates[0];
    assert_eq!(nearest.item, album);
    assert!((nearest.distance - 0.3 / 9.3).abs() < 1e-9);
    assert_eq!(nearest.penalties.unwrap().album, 1.0);
    let withheld = decided.evidence.withheld.unwrap();
    assert_eq!(
        (withheld.cause, withheld.item),
        (WithheldCause::OtherAlbum, album)
    );
    // Resolved again, it names the recording as the row it now is.
    let again = catalog::resolve(&world.library, &Policy::v2());
    assert_eq!(
        decision(&again, compilation)
            .evidence
            .withheld
            .unwrap()
            .recording,
        Some(Ref::Row(world.recording(album)))
    );

    // The switch alone, on policy 1, does the same.
    let alone = Policy {
        tags_bind_across_albums: false,
        ..Policy::v1()
    };
    let (_, _, _, decided) = after_first(on_album(), on_compilation(), alone);
    assert_eq!((decided.method, decided.needs_review), (Method::New, true));
    assert!(decided.evidence.withheld.is_some());

    // Allowing tags to bind across albums restores the match.
    let across = Policy {
        tags_bind_across_albums: true,
        ..Policy::v2()
    };
    assert_eq!(
        under(&world, &across),
        [
            (false, Some(Method::New)),
            (true, Some(Method::TagsDuration))
        ]
    );
}

#[test]
fn a_song_on_three_albums_is_held_back_from_each_whatever_the_runner_up() {
    let mut world = World::default();
    let album = world.add(on_album());
    let compilation = world.add(on_compilation());
    let sampler = world.add(
        file("Compilations/Harbour Sampler/01.flac", 3)
            .song("Coal Light", "Ada Wren", 214)
            .on("Harbour Sampler", None, 1)
            .by("Various Artists"),
    );
    let resolution = world.settle();
    // The sampler's song is near both earlier recordings, each on another
    // album: one is no clear winner over the other, and still the cause is
    // that tags do not bind across albums.
    let decided = decision(&resolution, sampler);
    assert_eq!((decided.method, decided.needs_review), (Method::New, true));
    assert_eq!(decided.evidence.candidates.len(), 2);
    assert!(decided.runner_up_gap.unwrap() < 0.01);
    let withheld = decided.evidence.withheld.unwrap();
    assert_eq!(
        (withheld.cause, withheld.item),
        (WithheldCause::OtherAlbum, album)
    );
    let recordings = [album, compilation, sampler].map(|id| world.recording(id));
    assert!(recordings[0] != recordings[1] && recordings[1] != recordings[2]);
    world.assert_settled();
}

#[test]
fn under_policy_2_tags_bind_across_albums_when_the_lengths_all_but_agree() {
    let at = |ms: i64| on_compilation().with(move |facts| facts.duration_ms = Some(215_000 + ms));
    // Within 20 ms: bound, and the evidence says by which exception.
    for apart in [0, 13, 20] {
        let (world, album, compilation, decided) = after_first(on_album(), at(apart), Policy::v2());
        assert_eq!(decided.method, Method::TagsDuration, "{apart}");
        assert!(!decided.needs_review);
        assert_eq!(world.recording(album), world.recording(compilation));
        assert_eq!(
            decided.evidence.across_albums,
            Some(AcrossAlbums {
                length_difference_ms: apart
            })
        );
        assert_eq!(decided.evidence.withheld, None);
    }
    // Beyond it, held back for review as before.
    let (_, _, _, decided) = after_first(on_album(), at(21), Policy::v2());
    assert_eq!((decided.method, decided.needs_review), (Method::New, true));
    assert!(decided.evidence.withheld.is_some());
    assert_eq!(decided.evidence.across_albums, None);
    // 0 makes no exception, even for an equal length.
    let none = Policy {
        across_albums_within_ms: 0,
        ..Policy::v2()
    };
    let (_, _, _, decided) = after_first(on_album(), at(0), none);
    assert_eq!((decided.method, decided.needs_review), (Method::New, true));
    // A file on the same album needs no exception, and policy 1 binds
    // across albums without one: neither marks its evidence.
    let (_, _, _, decided) = after_first(on_album(), at(0), Policy::v1());
    assert_eq!(decided.method, Method::TagsDuration);
    assert_eq!(decided.evidence.across_albums, None);
    let copy = file("Backup/Field Notes/03.flac", 3)
        .song("Coal Light", "Ada Wren", 216)
        .on("Field Notes", None, 3)
        .by("Ada Wren");
    let (_, _, _, decided) = after_first(on_album(), copy, Policy::v2());
    assert_eq!(decided.method, Method::TagsDuration);
    assert_eq!(decided.evidence.across_albums, None);
}

#[test]
fn a_binding_policy_1_made_across_albums_at_an_equal_length_is_marked_by_policy_2() {
    let mut world = World::under(Policy::v1());
    let album = world.add(on_album());
    let equal = world.add(on_compilation().with(|facts| facts.duration_ms = Some(215_000)));
    world.settle();
    assert_eq!(world.recording(album), world.recording(equal));
    // Policy 2 keeps the binding, and writes it again so that its evidence
    // says it rests on the exception.
    assert_eq!(
        differences(&world, &Policy::v2()),
        [(equal, false, Method::TagsDuration, false)]
    );
    world.policy = Policy::v2();
    let resolution = world.settle();
    assert!(
        decision(&resolution, equal)
            .evidence
            .across_albums
            .is_some()
    );
    assert_eq!(world.recording(album), world.recording(equal));
    world.assert_settled();
}

/// A track of an album, by its folder, audio, title, position and length.
fn track(
    path: &'static str,
    audio: i64,
    title: &str,
    disc: i64,
    number: i64,
    seconds: i64,
) -> File {
    file(path, audio)
        .song(title, "Ninefold", seconds)
        .on("Long Field", Some(disc), number)
        .by("Ninefold")
}

#[test]
fn under_policy_2_two_tracks_of_one_release_are_never_one_recording_by_tags() {
    // An alternate take later on the same album, at the same length.
    let first = || track("Ninefold/Long Field/01.flac", 1, "Glass Pier", 1, 1, 200);
    let later = || track("Ninefold/Long Field/09.flac", 2, "Glass Pier", 1, 9, 200);
    let (world, one, nine, decided) = after_first(first(), later(), Policy::v2());
    assert_eq!((decided.method, decided.needs_review), (Method::New, true));
    assert_ne!(world.recording(one), world.recording(nine));
    let withheld = decided.evidence.withheld.unwrap();
    assert_eq!(
        (withheld.cause, withheld.item),
        (WithheldCause::SameRelease, one)
    );
    // Policy 1, or policy 2 with the switch off, binds it.
    for policy in [
        Policy::v1(),
        Policy {
            tracks_of_one_release_differ: false,
            ..Policy::v2()
        },
    ] {
        let (_, _, _, decided) = after_first(first(), later(), policy);
        assert_eq!(decided.method, Method::TagsDuration);
    }
    // The same on another disc of the release, in a folder of its own.
    let (_, _, _, decided) = after_first(
        track(
            "Ninefold/Long Field/Disc 1/08.flac",
            1,
            "Glass Pier",
            1,
            8,
            200,
        ),
        track(
            "Ninefold/Long Field/Disc 2/08.flac",
            2,
            "Glass Pier",
            2,
            8,
            201,
        ),
        Policy::v2(),
    );
    assert_eq!(
        decided.evidence.withheld.unwrap().cause,
        WithheldCause::SameRelease
    );
    // A copy of that disc that lost its disc tag, at the same track, is
    // not another position.
    let (_, _, _, decided) = after_first(
        track(
            "Ninefold/Long Field/Disc 2/08.flac",
            1,
            "Glass Pier",
            2,
            8,
            200,
        ),
        track(
            "Ninefold/Long Field/CD2/08.flac",
            2,
            "Glass Pier",
            2,
            8,
            200,
        )
        .with(|facts| facts.disc = None),
        Policy::v2(),
    );
    assert_eq!(decided.method, Method::TagsDuration);
    // A file with no track number has no position, and binds.
    let (_, _, _, decided) = after_first(
        first(),
        later().with(|facts| facts.track = None),
        Policy::v2(),
    );
    assert_eq!(decided.method, Method::TagsDuration);
    // The same audio twice on one release is one recording.
    let mut twice = later();
    twice.audio = 1;
    let (_, _, _, decided) = after_first(first(), twice, Policy::v2());
    assert_eq!(decided.method, Method::SameAudio);
}

#[test]
fn two_copies_of_one_album_are_two_releases_and_bind_track_to_track_in_any_order() {
    let mut world = World::default();
    let original = album(
        &mut world,
        "Moss Arcade/Tin Weather",
        "Moss Arcade",
        "Tin Weather",
        10,
    );
    // A reissue in another folder, its tracks in another order.
    let names = ["Paper Kites", "Low Tide", "Harbour Lights"];
    let reissue: Vec<SourceItemKey> = [3_i64, 1, 2]
        .iter()
        .enumerate()
        .map(|(at, number)| {
            let path: &'static str = Box::leak(
                format!("Moss Arcade/Tin Weather (2010)/{number:02}.flac").into_boxed_str(),
            );
            world.add(
                file(path, 20 + at as i64)
                    .song(names[at], "Moss Arcade", 200 + 10 * at as i64)
                    .on("Tin Weather", Some(1), *number)
                    .by("Moss Arcade"),
            )
        })
        .collect();
    let resolution = world.settle();
    for (one, other) in original.iter().zip(&reissue) {
        assert_eq!(decision(&resolution, *other).method, Method::TagsDuration);
        assert_eq!(world.recording(*one), world.recording(*other));
    }
    assert_eq!(resolution.releases.len(), 2);
    world.assert_settled();
}

#[test]
fn policy_2_reads_every_spelling_of_a_cappella_and_part_numbers_as_markers() {
    let two = |title: &str| markers_of(title, 2);
    for title in [
        "Lantern (A Capella)",
        "Lantern (a cappella)",
        "Lantern - Acapella",
        "Lantern [Acappella]",
    ] {
        assert_eq!(two(title), ["a cappella"], "{title}");
    }
    for title in [
        "Suite (Part II)",
        "Suite, Pt. 2",
        "Suite Part Two",
        "Suite - Part 2",
        "Suite pt 2",
    ] {
        assert_eq!(two(title), ["part 2"], "{title}");
    }
    assert_eq!(two("Suite (Part I)"), ["part 1"]);
    assert_eq!(two("Suite (Part IV)"), ["part 4"]);
    for title in [
        "Part of Me",
        "Party Line",
        "Departure",
        "Suite",
        "The Parting",
    ] {
        assert!(two(title).is_empty(), "{title}");
    }
    // A marker written across punctuation inside a word is still one.
    assert_eq!(two("Lantern (Re-recorded)"), ["rerecorded"]);
    assert_eq!(two("Lantern (Re-Recorded Version)"), ["rerecorded"]);
    // Policy 1's list is as it was: two spellings are two markers, and a
    // part is none.
    assert_eq!(markers_of("Lantern (Acapella)", 1), ["acapella"]);
    assert_eq!(markers_of("Lantern (A Cappella)", 1), ["cappella"]);
    assert!(markers_of("Lantern (A Capella)", 1).is_empty());
    assert!(markers_of("Suite (Part II)", 1).is_empty());

    let binds = |first: &str, second: &str, policy: Policy| {
        let (world, a, b, _) = after_first(
            file("A/1.flac", 1).song(first, "Ninefold", 200),
            file("B/1.flac", 2).song(second, "Ninefold", 200),
            policy,
        );
        world.recording(a) == world.recording(b)
    };
    // A different part, or a part against none, is another recording; the
    // same part on both sides is no difference.
    assert!(!binds(
        "The Don (Part II)",
        "The Don (Part I)",
        Policy::v2()
    ));
    assert!(binds("The Don (Part II)", "The Don (Part I)", Policy::v1()));
    assert!(!binds("The Don", "The Don (Part 2)", Policy::v2()));
    assert!(binds("The Don (Part 2)", "The Don (Part 2)", Policy::v2()));
    // An a cappella take is another recording, however it is spelled, and
    // two spellings of one are the same version.
    assert!(!binds(
        "Writing On A Wall",
        "Writing On A Wall (A Capella)",
        Policy::v2()
    ));
    assert!(binds(
        "Writing On A Wall",
        "Writing On A Wall (A Capella)",
        Policy::v1()
    ));
    assert!(binds(
        "Writing On A Wall (Acapella)",
        "Writing On A Wall (A Cappella)",
        Policy::v2()
    ));
    assert!(!binds(
        "Writing On A Wall (Acapella)",
        "Writing On A Wall (A Cappella)",
        Policy::v1()
    ));
}

#[test]
fn a_match_too_far_to_bind_on_another_album_is_reviewed_as_before() {
    // Six seconds apart on another album: no binding by either policy, so
    // nothing was held back, and the review is policy 1's.
    let longer = on_compilation().with(|facts| facts.duration_ms = Some(221_000));
    for policy in [Policy::v1(), Policy::v2()] {
        let (_, _, _, decided) = after_first(on_album(), longer.clone(), policy);
        assert_eq!((decided.method, decided.needs_review), (Method::New, true));
        assert_eq!(decided.evidence.withheld, None);
    }
}

#[test]
fn two_copies_of_one_album_still_bind_by_tags_whatever_else_is_near() {
    let mut world = World::default();
    let album = world.add(on_album());
    let compilation = world.add(on_compilation());
    // A second copy of the album in another folder, and a second copy of
    // the compilation tagged with no album artist.
    let copy = world.add(
        file("Backup/Field Notes/03.flac", 3)
            .song("Coal Light", "Ada Wren", 215)
            .on("Field Notes", None, 3)
            .by("Ada Wren"),
    );
    let compilation_copy = world.add(
        file("Backup/Night Drives/07.flac", 4)
            .song("Coal Light", "Ada Wren", 217)
            .on("Night Drives", None, 7),
    );
    let resolution = world.settle();
    assert_eq!(world.recording(copy), world.recording(album));
    assert_eq!(
        world.recording(compilation_copy),
        world.recording(compilation)
    );
    assert_ne!(world.recording(album), world.recording(compilation));
    // The other album's recording is near, and is no runner-up: tags never
    // bind to it.
    let decided = decision(&resolution, copy);
    assert_eq!(decided.method, Method::TagsDuration);
    assert_eq!((decided.score, decided.runner_up_gap), (0.0, None));
    assert_eq!(decided.evidence.candidates.len(), 2);
    assert!(!decided.needs_review);
    assert_eq!(
        decision(&resolution, compilation_copy).method,
        Method::TagsDuration
    );
    world.assert_settled();
}

#[test]
fn a_file_with_no_album_tag_is_on_no_other_album() {
    let mut world = World::default();
    let tagged = world.add(file("A/1.flac", 1).song("Glass Pier", "Ninefold", 200).on(
        "Long Field",
        None,
        1,
    ));
    let loose = world.add(file("Loose/1.flac", 2).song("Glass Pier", "Ninefold", 201));
    let also_loose = world.add(file("Loose/2.flac", 3).song("Glass Pier", "Ninefold", 200));
    let resolution = world.settle();
    for id in [loose, also_loose] {
        assert_eq!(decision(&resolution, id).method, Method::TagsDuration);
        assert_eq!(world.recording(id), world.recording(tagged));
    }
    assert_eq!(decision(&resolution, loose).penalties.unwrap().album, 0.5);
    world.assert_settled();
}

#[test]
fn which_albums_are_one_album_by_release_group_title_and_album_artist() {
    let song = |path: &'static str, audio, album: &str, by: &str| {
        file(path, audio)
            .song("Glass Pier", "Ninefold", 200)
            .on(album, None, 1)
            .by(by)
    };
    let group = |id: &str| {
        let id = id.to_owned();
        move |facts: &mut Facts| facts.release_group_mbid = Some(id)
    };
    // A second apart, so that no length is near enough for the exception.
    let binds = |first: File, second: File| {
        let second = second.with(|facts| facts.duration_ms = Some(201_000));
        let (world, first, second, decided) = after_first(first, second, Policy::v2());
        let bound = world.recording(first) == world.recording(second);
        assert_eq!(bound, decided.method == Method::TagsDuration, "{decided:?}");
        assert_eq!(!bound, decided.evidence.withheld.is_some(), "{decided:?}");
        bound
    };
    // A remaster titled otherwise, in the original's release group, is the
    // same album; with no group to say so, its title makes it another.
    let original = || song("A/1.flac", 1, "Long Field", "Ninefold");
    let remaster = || song("R/1.flac", 2, "Long Field 2019 Remaster", "Ninefold");
    assert!(binds(
        original().with(group("grp-1")),
        remaster().with(group("grp-1"))
    ));
    assert!(!binds(original(), remaster()));
    // Two self-titled albums in groups of their own are two albums, though
    // their titles and album artists are one.
    assert!(!binds(
        song("A/1.flac", 1, "Ninefold", "Ninefold").with(group("grp-a")),
        song("B/1.flac", 2, "Ninefold", "Ninefold").with(group("grp-b")),
    ));
    assert!(binds(
        song("A/1.flac", 1, "Ninefold", "Ninefold"),
        song("B/1.flac", 2, "Ninefold", "Ninefold"),
    ));
    // One release ID is one album.
    let release = |facts: &mut Facts| facts.release_mbid = Some("rel-1".to_owned());
    assert!(binds(
        original().with(release),
        song("R/1.flac", 2, "Long Field (2019)", "Ninefold").with(release),
    ));
    // An edition named in brackets is the same album.
    assert!(binds(
        original(),
        song("D/1.flac", 2, "Long Field (Deluxe Edition)", "Ninefold")
    ));
    // The same title by other album artists is another album; with the
    // album artist on one side only, the title decides.
    assert!(!binds(
        song("A/1.flac", 1, "Greatest Hits", "Ninefold"),
        song("B/1.flac", 2, "Greatest Hits", "Various Artists"),
    ));
    assert!(binds(
        song("A/1.flac", 1, "Greatest Hits", "Ninefold"),
        file("B/1.flac", 2)
            .song("Glass Pier", "Ninefold", 200)
            .on("Greatest Hits", None, 1),
    ));
    // A learned alias of the album artist counts as the same artist.
    let mut world = World::default();
    world.library.aliases.push((
        Kind::Artist,
        "ninefold".to_owned(),
        "the ninefold".to_owned(),
    ));
    let first = world.add(original());
    let second = world.add(song("B/1.flac", 2, "Long Field", "The Ninefold"));
    world.settle();
    assert_eq!(world.recording(first), world.recording(second));
}

#[test]
fn identifiers_still_bind_across_albums_under_policy_2() {
    // The same audio.
    let mut same = on_compilation();
    same.audio = 1;
    let (world, album, compilation, decided) = after_first(on_album(), same, Policy::v2());
    assert_eq!(decided.method, Method::SameAudio);
    assert_eq!(world.recording(album), world.recording(compilation));

    // A recording MBID both carry.
    let tagged = |file: File| file.with(|facts| facts.recording_mbid = Some("rec-1".to_owned()));
    let (world, album, compilation, decided) =
        after_first(tagged(on_album()), tagged(on_compilation()), Policy::v2());
    assert_eq!(decided.method, Method::Identifier);
    assert_eq!(world.recording(album), world.recording(compilation));

    // Unless the claims contradict it, as under policy 1.
    let far = tagged(on_compilation()).with(|facts| facts.duration_ms = Some(260_000));
    let (world, album, compilation, decided) = after_first(tagged(on_album()), far, Policy::v2());
    assert_eq!((decided.method, decided.needs_review), (Method::New, true));
    assert_eq!(decided.evidence.contradictions.len(), 1);
    assert_eq!(decided.evidence.withheld, None);
    assert_ne!(world.recording(album), world.recording(compilation));
}

/// For each item a policy would decide otherwise than its assignment: the
/// item, whether its recording would change, and the method and review
/// mark of the new decision.
fn differences(world: &World, policy: &Policy) -> Vec<(SourceItemKey, bool, Method, bool)> {
    catalog::resolve(&world.library, policy)
        .items
        .iter()
        .zip(&world.library.items)
        .filter(|(out, _)| out.changed)
        .map(|(out, item)| {
            let decided = out.decision.as_ref().unwrap();
            let now = item.current.map(|current| Ref::Row(current.recording));
            (
                out.item,
                out.recording != now,
                decided.method,
                decided.needs_review,
            )
        })
        .collect()
}

#[test]
fn from_policy_1_to_policy_2_exactly_the_four_choices_change_a_library() {
    let mut world = World::under(Policy::v1());
    // An artist spelled with an accent and without.
    world.add(file("A/1.flac", 1).song("Glass Pier", "Ada Wrén", 200));
    let unaccented = world.add(file("B/1.flac", 2).song("Glass Pier", "Ada Wren", 200));
    // A song on an album and on a compilation.
    let album = world.add(on_album());
    let compilation = world.add(on_compilation());
    // An album split by a disc marker in its title.
    let titled = two_folders(
        &mut world,
        ["Ninefold/Long Field 1", "Ninefold/Long Field 2"],
        ["Long Field (Disc 1)", "Long Field (Disc 2)"],
        false,
    );
    // An album split by disc folders.
    let foldered = two_folders(
        &mut world,
        ["Moss Arcade/Tin Weather/CD1", "Moss Arcade/Tin Weather/CD2"],
        ["Tin Weather"; 2],
        false,
    );
    // Audio of their own.
    for item in &mut world.library.items {
        item.audio = Some(AudioAssetKey::from_raw(100 + item.id.raw()));
    }
    // By another artist, so that no song of one album matches the other's.
    for item in &mut world.library.items[8..] {
        item.facts.artist = vec!["Moss Arcade".to_owned()];
        item.facts.album_artist = vec!["Moss Arcade".to_owned()];
    }
    // Two lengths three seconds apart on one album, left for review by
    // both policies.
    world.add(
        file("Ninefold/Low Tide/1.flac", 200)
            .song("Salt Road", "Ninefold", 200)
            .on("Low Tide", None, 1),
    );
    world.add(
        file("Backup/Low Tide/1.flac", 201)
            .song("Salt Road", "Ninefold", 203)
            .on("Low Tide", None, 1),
    );
    let resolution = world.settle();
    assert_eq!(
        decision(&resolution, compilation).method,
        Method::TagsDuration
    );
    assert_eq!(world.recording(album), world.recording(compilation));
    assert!(differences(&world, &Policy::v1()).is_empty());

    // The accented spelling binds, the compilation's song parts from the
    // album's for review, and the second disc of each split album moves
    // onto the first disc's release. Nothing else.
    let mut expected = vec![
        (unaccented, true, Method::TagsDuration, false),
        (compilation, true, Method::New, true),
    ];
    expected.extend(
        titled[2..]
            .iter()
            .map(|id| (*id, false, Method::New, false)),
    );
    expected.extend(
        foldered[2..]
            .iter()
            .map(|id| (*id, false, Method::New, false)),
    );
    assert_eq!(differences(&world, &Policy::v2()), expected);
    let before = catalog::resolve(&world.library, &Policy::v1())
        .releases
        .len();
    let after = catalog::resolve(&world.library, &Policy::v2())
        .releases
        .len();
    assert_eq!((before, after), (8, 6));

    // Settled by policy 2, it asks for nothing more.
    world.policy = Policy::v2();
    world.settle();
    world.assert_settled();
    assert!(differences(&world, &Policy::v2()).is_empty());
}

/// A library of a few files drawn from a small vocabulary, so that titles,
/// artists, albums, audio and identifiers collide often.
fn files() -> impl Strategy<Value = Vec<File>> {
    let one = (
        0..4_usize,
        0..4_usize,
        0..3_usize,
        0..4_usize,
        0..3_i64,
        0..12_i64,
        proptest::option::of(0..3_usize),
        (
            0..4_usize,
            0..3_usize,
            proptest::bool::ANY,
            proptest::option::of(1..3_i64),
            1..4_i64,
            proptest::option::of(0..2_usize),
        ),
    )
        .prop_map(
            |(
                folder,
                title,
                artist,
                album,
                length,
                audio,
                mbid,
                (note, aa, tagged, disc, track, group),
            )| {
                let folders = ["A/One", "A/Two", "B/One/CD1", "B/One/CD2"];
                let titles = ["Glass Pier", "Salt Road", "Third Rail", "Coal Light"];
                let notes = ["", " (Live)", " (Remastered)", " [Demo]"];
                let artists = ["Ninefold", "Ada Wren", "ADA WREN"];
                let albums = [
                    None,
                    Some("Long Field"),
                    Some("Long Field (Deluxe)"),
                    Some("Night Drives"),
                ];
                let mut made = file(folders[folder], audio);
                if tagged {
                    made = made.song(
                        &format!("{}{}", titles[title], notes[note]),
                        artists[artist],
                        200 + 3 * length,
                    );
                } else {
                    made.facts.title_inferred = Some(titles[title].to_owned());
                    made.facts.duration_ms = Some(200_000);
                }
                if let Some(album) = albums[album] {
                    made = made.on(album, disc, track);
                }
                if aa > 0 {
                    made.facts.album_artist = vec![artists[aa - 1].to_owned()];
                }
                made.facts.recording_mbid = mbid.map(|n| format!("rec-{n}"));
                made.facts.release_group_mbid = group.map(|n| format!("grp-{n}"));
                made
            },
        );
    proptest::collection::vec(one, 1..14)
}

/// When a name-keyed artist holds a durable `artist_key` from an earlier
/// normaliser version alongside an MBID artist credited under the same name,
/// upgrading to the current normaliser version redirects its row to that
/// artist, key and all, in one pass.
#[test]
fn stale_normalizer_name_key_redirects_in_one_pass() {
    let mut world = World::default();
    let plain = world.add(file("A/1.flac", 1).song("Salt Road", "Ninefold", 200));
    let mut tagged = file("B/1.flac", 2).song("Glass Pier", "Ninefold", 200);
    tagged.facts.artist_mbids = vec!["mbid-ninefold".to_owned()];
    let with_mbid = world.add(tagged);
    // Pre-populate durable keys as migration 0003 does on a v1-normalised
    // database: row 1 owns the v1 name key; row 2 owns the MBID key.
    let (a1, a2) = (ArtistIdKey::from_raw(1), ArtistIdKey::from_raw(2));
    world.library.artist_keys = vec![
        ExistingArtistKey {
            kind: ArtistKeyKind::Name,
            value: "ninefold".to_owned(),
            artist: a1,
            normalizer_version: Some(1),
        },
        ExistingArtistKey {
            kind: ArtistKeyKind::Mbid,
            value: "mbid-ninefold".to_owned(),
            artist: a2,
            normalizer_version: None,
        },
    ];
    let res = world.settle();
    let plain_artist = res
        .appearances
        .iter()
        .find(|a| a.title.as_deref() == Some("Salt Road"))
        .and_then(|a| a.credit)
        .and_then(|c| res.credits.get(c))
        .and_then(|c| c.names.first())
        .map(|(a, _, _)| res.artists[*a].r);
    let mbid_artist = res
        .appearances
        .iter()
        .find(|a| a.title.as_deref() == Some("Glass Pier"))
        .and_then(|a| a.credit)
        .and_then(|c| res.credits.get(c))
        .and_then(|c| c.names.first())
        .map(|(a, _, _)| res.artists[*a].r);
    let _ = (plain, with_mbid);
    assert_eq!(plain_artist, Some(Ref::Row(a2)));
    assert_eq!(redirects(&res), [(a1, Ref::Row(a2))]);
    let key = name_key(a1, "ninefold", NORMALIZER_VERSION);
    assert!(world.library.artist_keys.contains(&key));
    assert_eq!(mbid_artist, Some(Ref::Row(a2)));
    world.assert_settled();
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// Resolving twice gives the same result: a library that was resolved
    /// and written asks for nothing when it is resolved again, and adding
    /// files never changes that.
    #[test]
    fn resolving_twice_gives_the_same_result(first in files(), second in files()) {
        let mut world = World::default();
        for file in first {
            world.add(file);
        }
        for policy in [Policy::v1(), Policy::v2()] {
            prop_assert_eq!(
                catalog::resolve(&world.library, &policy),
                catalog::resolve(&world.library, &policy)
            );
        }
        world.settle();
        world.assert_settled();
        for file in second {
            world.add(file);
        }
        world.settle();
        world.assert_settled();
    }

    /// Resolving a settled library with the same policy preserves its assignments.
    #[test]
    fn resolving_twice_under_any_variant_gives_the_same_result(
        files in files(),
        switches in proptest::array::uniform4(proptest::bool::ANY),
        grace in 0..8_i64,
        within in proptest::sample::select(vec![0_i64, 20, 3_000]),
        more in proptest::array::uniform2(proptest::bool::ANY),
    ) {
        let mut world = World::under(Policy {
            fold_accents: switches[0],
            discs_from_folders: switches[1],
            disc_from_album_title: switches[2],
            tags_bind_across_albums: switches[3],
            across_albums_within_ms: within,
            tracks_of_one_release_differ: more[0],
            marker_list: if more[1] { 2 } else { 1 },
            duration_grace_ms: grace * 1000,
            ..Policy::v1()
        });
        for file in files {
            world.add(file);
        }
        world.settle();
        world.assert_settled();
    }

    /// A library settled by policy 1 and then resolved by policy 2, as the
    /// first scan after the version changes does, asks for nothing when it
    /// is resolved by policy 2 again, and adding files never changes that.
    #[test]
    fn a_library_settled_by_policy_1_settles_by_policy_2(first in files(), second in files()) {
        let mut world = World::under(Policy::v1());
        for file in first {
            world.add(file);
        }
        world.settle();
        world.policy = Policy::v2();
        world.settle();
        world.assert_settled();
        for file in second {
            world.add(file);
        }
        world.settle();
        world.assert_settled();
    }

    /// Scanning in two parts decides what scanning at once decides: the
    /// same files share a recording, a release and a group either way.
    #[test]
    fn a_library_scanned_in_two_parts_is_the_one_scanned_at_once(all in files(), cut in 0..14_usize) {
        let shape = |world: &World| -> Vec<(Vec<bool>, Vec<bool>)> {
            let items = &world.library.items;
            items
                .iter()
                .map(|item| {
                    let same = |of: &dyn Fn(SourceItemKey) -> Option<EntityKey>| -> Vec<bool> {
                        items.iter().map(|other| of(other.id) == of(item.id)).collect()
                    };
                    (
                        same(&|id| Some(world.recording(id).into())),
                        same(&|id| world.release(id).map(EntityKey::from)),
                    )
                })
                .collect()
        };
        let mut at_once = World::default();
        let mut in_parts = World::default();
        for (index, file) in all.into_iter().enumerate() {
            at_once.add(file.clone());
            if index == cut {
                in_parts.settle();
            }
            in_parts.add(file);
        }
        at_once.settle();
        in_parts.settle();
        prop_assert_eq!(shape(&at_once), shape(&in_parts));
    }
}

#[test]
fn an_artist_named_with_a_symbol_keeps_its_row_from_normaliser_2_or_1() {
    for (version, old) in [(2, "harbour lights"), (1, "harbour lights")] {
        let mut world = World::default();
        world.add(file("A/1.flac", 1).song("Lanterns", "Harbour Lights +", 200));
        // The row the earlier normaliser keyed the name to.
        let a7 = ArtistIdKey::from_raw(7);
        world.library.artist_keys = vec![ExistingArtistKey {
            kind: ArtistKeyKind::Name,
            value: old.to_owned(),
            artist: a7,
            normalizer_version: Some(version),
        }];
        world.next = 10;
        world.library.artist_keys_by = Some(version);
        let resolution = world.settle();
        assert_eq!(resolution.artists[0].r, Ref::Row(a7), "from {version}");
        assert_eq!(resolution.artists[0].match_name, "harbour lights +");
    }
    // Two names normaliser 2 made one artist part, and the row stays with
    // the spelling whose key did not change.
    let mut world = World::default();
    world.add(file("A/1.flac", 1).song("One", "Harbour Lights", 200));
    world.add(file("B/2.flac", 2).song("Two", "Harbour Lights +", 200));
    let a7 = ArtistIdKey::from_raw(7);
    world.library.artist_keys = vec![ExistingArtistKey {
        kind: ArtistKeyKind::Name,
        value: "harbour lights".to_owned(),
        artist: a7,
        normalizer_version: Some(2),
    }];
    world.next = 10;
    world.library.artist_keys_by = Some(2);
    let resolution = world.settle();
    let found: Vec<(Ref<ArtistIdKey>, &str)> = resolution
        .artists
        .iter()
        .map(|out| (out.r, out.match_name.as_str()))
        .collect();
    assert!(
        found.contains(&(Ref::Row(a7), "harbour lights")),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .any(|(r, key)| *key == "harbour lights +" && *r != Ref::Row(a7)),
        "{found:?}"
    );
}

#[test]
fn normalizer_3_artist_key_stays_current_when_library_fallback_is_1() {
    let mut world = World::default();
    world.add(file("A/1.flac", 1).song("Lanterns", "Harbour Lights +", 200));
    world.add(file("B/2.flac", 2).song("Flares", "Harbour Lights", 200));
    let a7 = ArtistIdKey::from_raw(7);
    world.library.artist_keys = vec![ExistingArtistKey {
        kind: ArtistKeyKind::Name,
        value: "harbour lights +".to_owned(),
        artist: a7,
        normalizer_version: Some(NORMALIZER_VERSION),
    }];
    world.next = 10;
    world.library.artist_keys_by = Some(1);
    let resolution = world.settle();
    let plus = resolution
        .artists
        .iter()
        .find(|out| out.match_name == "harbour lights +")
        .unwrap();
    assert_eq!(plus.r, Ref::Row(a7));
    let plain = resolution
        .artists
        .iter()
        .find(|out| out.match_name == "harbour lights")
        .unwrap();
    assert_ne!(plain.r, Ref::Row(a7));
    assert_eq!(
        world
            .library
            .artist_keys
            .iter()
            .filter(|k| k.kind == ArtistKeyKind::Name && k.value == "harbour lights +")
            .count(),
        1
    );
}

#[test]
fn an_ineligible_copy_cannot_hide_a_recordings_eligible_runner_up() {
    let song = |path, audio, album, seconds, mbid: Option<&str>| {
        file(path, audio)
            .song("Glass Pier", "Ninefold", seconds)
            .on(album, None, 1)
            .with(|f| f.recording_mbid = mbid.map(str::to_owned))
    };
    let mut world = World::default();
    world.add(song("A/1.flac", 1, "Long Field", 200, Some("rec-a")));
    let runner = world.add(song("B/1.flac", 2, "Long Field", 207, Some("rec-b")));
    world.add(song("C/1.flac", 3, "Other Shores", 201, Some("rec-b")));
    let probe = world.add(song("D/1.flac", 4, "Long Field", 200, None));
    let old = catalog::resolve(&world.library, &Policy::v2());
    assert_eq!(decision(&old, probe).method, Method::TagsDuration);
    // The same two eligible copies decide both outcomes; the required gap
    // determines whether the probe binds or goes to review.
    for (min_gap, method) in [(0.05, Method::TagsDuration), (0.25, Method::New)] {
        let policy = Policy {
            min_gap,
            ..Policy::current()
        };
        let result = catalog::resolve(&world.library, &policy);
        let judged = decision(&result, probe);
        assert_eq!(judged.method, method);
        assert_eq!(judged.needs_review, method == Method::New);
        let [best, next] = &judged.evidence.candidates[..] else {
            panic!("expected the two eligible copies");
        };
        assert_eq!(next.item, runner);
        assert_eq!(judged.runner_up_gap, Some(next.distance - best.distance));
    }
}

#[test]
fn an_album_part_number_does_not_make_its_songs_different_versions() {
    let (world, original, loose, decision) = after_first(
        file("A/1.flac", 1)
            .song("Glass Pier", "Ninefold", 200)
            .on("Long Field Part II", None, 1),
        file("B/1.flac", 2).song("Glass Pier", "Ninefold", 200),
        Policy::current(),
    );
    assert_eq!(decision.method, Method::TagsDuration);
    assert_eq!(world.recording(original), world.recording(loose));
}

#[test]
fn a_negative_duration_claim_supplies_no_length_evidence() {
    let first = file("A/1.flac", 1).song("Glass Pier", "Ninefold", 200);
    let unknown = file("B/1.flac", 2)
        .song("Glass Pier", "Ninefold", 200)
        .with(|facts| facts.duration_ms = Some(i64::MIN));
    let (_, _, _, decision) = after_first(first, unknown, Policy::current());
    assert_eq!(decision.method, Method::New);
    assert_eq!(
        decision.evidence.candidates[0].penalties.unwrap().duration,
        1.0
    );
}

#[test]
fn fullwidth_title_notes_use_the_selected_file_policy() {
    for (policy, expected) in [
        (Policy::v2(), Method::New),
        (Policy::current(), Method::TagsDuration),
    ] {
        let (_, _, _, result) = after_first(
            file("A/1.flac", 1).song("Lantern", "Ninefold", 200),
            file("B/1.flac", 2).song("Lantern（Remastered）", "Ninefold", 200),
            policy,
        );
        assert_eq!(result.method, expected);
    }
}

/// Two copies of one song with different titles come to share a track
/// appearance when the older is retagged onto the newer's album and track.
/// The newer copy holds the appearance and the older joins it, so the two
/// meet in another order than they will the next time, and the title the
/// appearance shows must not depend on that.
#[test]
fn a_shared_appearance_shows_the_same_title_whichever_copy_held_it() {
    let mut world = World::default();
    let older = world.add(file("A/1.flac", 1).song("Glass Pier", "Ninefold", 200).on(
        "Night Drives",
        None,
        3,
    ));
    let newer = world.add(
        file("A/2.flac", 1)
            .song("Glass Pier (Live)", "Ninefold", 200)
            .on("Long Field", None, 3),
    );
    world.settle();
    assert_eq!(world.recording(older), world.recording(newer));
    assert_ne!(world.release(older), world.release(newer));
    let held = world.item(newer).current.unwrap().appearance.unwrap();
    world.library.items[0].facts.album = Some("Long Field".to_owned());
    let resolution = world.settle();
    assert_eq!(world.item(newer).current.unwrap().appearance, Some(held));
    assert_eq!(world.item(older).current.unwrap().appearance, Some(held));
    let shown = resolution
        .appearances
        .iter()
        .find(|out| out.r == Ref::Row(held))
        .unwrap();
    assert_eq!(shown.title.as_deref(), Some("Glass Pier"));
    world.assert_settled();
}

/// A merged track appearance that no file holds directly shows what the
/// appearances redirected into it claim, in first-seen order, however the
/// passes placed their files.
#[test]
fn a_merged_appearance_shows_the_same_title_whichever_copy_held_its_parts() {
    let mut world = World::default();
    let older = world.add(file("A/1.flac", 1).song("Glass Pier", "Ninefold", 200).on(
        "Night Drives",
        None,
        3,
    ));
    let demo = world.add(
        file("A/2.flac", 1)
            .song("Glass Pier [Demo]", "Ninefold", 200)
            .on("Long Field", None, 1),
    );
    let newer = world.add(
        file("A/3.flac", 1)
            .song("Glass Pier (Live)", "Ninefold", 200)
            .on("Long Field", None, 3),
    );
    world.settle();
    // The two appearances on Long Field were merged into one no file
    // is on.
    let merged = TrackKey::from_raw(1_000);
    for id in [demo, newer] {
        let part = world.item(id).current.unwrap().appearance.unwrap();
        world.library.track_merges.insert(part, merged);
    }
    world.settle();
    // The older copy joins the newer one's part, which it holds the next
    // time.
    world.library.items[0].facts.album = Some("Long Field".to_owned());
    let resolution = world.settle();
    assert_eq!(
        world.item(older).current.unwrap().appearance,
        world.item(newer).current.unwrap().appearance
    );
    let shown = resolution
        .appearances
        .iter()
        .find(|out| out.r == Ref::Row(merged))
        .unwrap();
    assert_eq!(shown.title.as_deref(), Some("Glass Pier"));
    world.assert_settled();
}

#[test]
fn a_song_an_undo_parts_again_takes_back_the_recording_it_had() {
    let mut world = World::default();
    let group = |mbid: &'static str| {
        move |facts: &mut Facts| facts.release_group_mbid = Some(mbid.to_owned())
    };
    let first = world.add(
        file("Moss Arcade/Tin Weather/01.flac", 1)
            .song("Paper Kites", "Moss Arcade", 100)
            .on("Tin Weather", None, 1)
            .with(group("00000000-0000-4000-8000-0000000000b1")),
    );
    // The same song on another edition, a second longer.
    let second = world.add(
        file("Moss Arcade/Tin Weather Deluxe/01.flac", 2)
            .song("Paper Kites", "Moss Arcade", 101)
            .on("Tin Weather (Deluxe)", None, 1)
            .with(group("00000000-0000-4000-8000-0000000000b2")),
    );
    world.settle();
    let had = world.recording(second);
    assert_ne!(world.recording(first), had);

    // An answer puts the second edition in the first's group: one album,
    // so the song binds to the first's recording.
    let values = [crate::values::Value {
        item: second,
        field: "mb_release_group",
        ordinal: 0,
        value: Some("00000000-0000-4000-8000-0000000000b1".to_owned()),
        origin: crate::values::Origin::Catalog,
    }];
    let tagged = world.item(second).facts.clone();
    crate::values::apply(&mut world.library, &values);
    world.settle();
    assert_eq!(world.recording(second), world.recording(first));

    // Its undo: restoring the original tags re-identifies `had` from
    // member memory without any stored hint. Clearing member memory yields
    // a new recording instead.
    let undo = |world: &mut World, forget_memory: bool| {
        let item = world
            .library
            .items
            .iter_mut()
            .find(|item| item.id == second)
            .unwrap();
        item.facts = tagged.clone();
        item.held.clear();
        if forget_memory {
            world.library.origin_memory.clear();
            world.library.emptied_memory.clear();
        }
        world.settle();
        world.recording(second)
    };
    let mut without = world.clone();
    assert_ne!(
        undo(&mut without, true),
        had,
        "a new recording without memory"
    );
    assert_eq!(undo(&mut world, false), had);
}

#[test]
fn a_release_an_answer_gives_another_group_joins_it_though_both_carry_input() {
    let mut world = World::default();
    let main = album(
        &mut world,
        "Moss Arcade/Tin Weather",
        "Moss Arcade",
        "Tin Weather",
        10,
    );
    let bonus = [
        world.add(
            file("Moss Arcade/Bonus/01.flac", 30)
                .song("Glass Harbour", "Moss Arcade", 300)
                .on("Tin Weather Extras", Some(1), 1)
                .by("Moss Arcade"),
        ),
        world.add(
            file("Moss Arcade/Bonus/02.flac", 31)
                .song("Far Lights", "Moss Arcade", 310)
                .on("Tin Weather Extras", Some(1), 2)
                .by("Moss Arcade"),
        ),
    ];
    world.settle();
    assert_ne!(world.group(main[0]), world.group(bonus[0]));
    // Each group carries input of its own: a presentation set on it.
    for group in [world.group(main[0]), world.group(bonus[0])] {
        world.library.groups.get_mut(&group).unwrap().presentation = Some("expanded".to_owned());
    }
    let group = "00000000-0000-4000-8000-0000000000b1";
    // Both discs' own tags come to name the album's ID: still two albums,
    // as each group carries input of its own.
    for item in &mut world.library.items {
        item.facts.release_group_mbid = Some(group.to_owned());
    }
    world.settle();
    assert_ne!(world.group(main[0]), world.group(bonus[0]));
    // The yes to the bonus disc puts its files with the main disc's.
    let join = crate::values::join_of(&world.library, &bonus, &main, group);
    assert_eq!(
        join.groups,
        [world.group(main[0]), world.group(bonus[0])]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
    );
    world.library.answer_joins.push(join);
    for id in main.iter().chain(&bonus) {
        crate::values::apply(
            &mut world.library,
            &[crate::values::Value {
                item: *id,
                field: "mb_release_group",
                ordinal: 0,
                value: Some(group.to_owned()),
                origin: crate::values::Origin::Catalog,
            }],
        );
    }
    let tagged: Vec<Facts> = world
        .library
        .items
        .iter()
        .map(|item| item.facts.clone())
        .collect();
    let groups = (world.group(main[0]), world.group(bonus[0]));
    world.settle();
    assert_eq!(world.group(main[0]), world.group(bonus[0]));

    // A third album of the artist's, whose group carries input of its own,
    // retagged later with the same album ID, is not joined by that yes.
    let other = album(
        &mut world,
        "Moss Arcade/Lantern",
        "Moss Arcade",
        "Lantern",
        40,
    );
    world.settle();
    let lantern = world.group(other[0]);
    world.library.groups.get_mut(&lantern).unwrap().presentation = Some("expanded".to_owned());
    for item in &mut world.library.items {
        if other.contains(&item.id) {
            item.facts.release_group_mbid = Some(group.to_owned());
        }
    }
    world.settle();
    assert_eq!(world.group(other[0]), lantern);
    assert_ne!(world.group(other[0]), world.group(main[0]));
    world.library.items.retain(|item| !other.contains(&item.id));
    world.settle();

    // Its undo, with both discs tagged with the album's ID: member memory
    // restores each release to its original owner-input group without any
    // stored hint, and they stay apart.
    for (item, facts) in world.library.items.iter_mut().zip(tagged) {
        item.facts = facts;
        item.held.clear();
    }
    world.library.answer_joins.clear();
    world.settle();
    assert_eq!((world.group(main[0]), world.group(bonus[0])), groups);
}

#[test]
fn a_join_an_answer_gave_holds_two_edited_releases_and_a_later_retag_does_not() {
    let mut world = World::default();
    let main = album(
        &mut world,
        "Moss Arcade/Tin Weather",
        "Moss Arcade",
        "Tin Weather",
        10,
    );
    let bonus: Vec<SourceItemKey> = ["Glass Harbour", "Far Lights"]
        .into_iter()
        .zip(1..)
        .map(|(name, n)| {
            let path: &'static str =
                Box::leak(format!("Moss Arcade/Bonus/{n:02}.flac").into_boxed_str());
            world.add(
                file(path, 30 + n)
                    .song(name, "Moss Arcade", 300 + 10 * n)
                    .on("Tin Weather Extras", Some(1), n)
                    .by("Moss Arcade"),
            )
        })
        .collect();
    world.settle();
    // Each release carries an edit of its own.
    let edit = |world: &mut World, item: SourceItemKey| {
        let release = world.release(item).unwrap();
        world.edit(Kind::Release, release, "date", "2004");
        release
    };
    let (main_release, bonus_release) = (edit(&mut world, main[0]), edit(&mut world, bonus[0]));
    // A yes to each disc: the main disc's numbers it disc 1, the bonus
    // disc's joins it as disc 2.
    let joining = |world: &mut World| {
        for id in &main {
            crate::values::apply(
                &mut world.library,
                &[crate::values::Value {
                    item: *id,
                    field: "disc_number",
                    ordinal: 0,
                    value: Some("1".to_owned()),
                    origin: crate::values::Origin::Catalog,
                }],
            );
        }
        for id in &bonus {
            crate::values::apply(
                &mut world.library,
                &[
                    crate::values::Value {
                        item: *id,
                        field: "album",
                        ordinal: 0,
                        value: Some("Tin Weather".to_owned()),
                        origin: crate::values::Origin::Library,
                    },
                    crate::values::Value {
                        item: *id,
                        field: "disc_number",
                        ordinal: 0,
                        value: Some("2".to_owned()),
                        origin: crate::values::Origin::Catalog,
                    },
                ],
            );
        }
    };
    // The same values with no answer standing behind them, as a retag
    // would give them: the guard keeps both edited releases.
    let mut retagged = World {
        library: world.library.clone(),
        ..World::default()
    };
    joining(&mut retagged);
    retagged.settle();
    assert_ne!(retagged.release(main[0]), retagged.release(bonus[0]));

    // Said yes to, with what it puts together kept: one release of two
    // discs, an edit made after it notwithstanding.
    let group = "00000000-0000-4000-8000-0000000000b1";
    let join = crate::values::join_of(&world.library, &bonus, &main, group);
    let mut releases = vec![main_release, bonus_release];
    releases.sort_unstable();
    assert_eq!(join.releases, releases);
    world.library.answer_joins.push(join);
    joining(&mut world);
    world.settle();
    assert_eq!(world.release(main[0]), world.release(bonus[0]));
    edit(&mut world, main[0]);
    world.settle();
    assert_eq!(world.release(main[0]), world.release(bonus[0]));

    // A third edited release, retagged to the same title later, stays
    // apart: the yes did not join it.
    let third = world.add(
        file("Moss Arcade/Live/01.flac", 60)
            .song("Ember", "Moss Arcade", 400)
            .on("Tin Weather Live", Some(3), 1)
            .by("Moss Arcade"),
    );
    world.settle();
    let third_release = edit(&mut world, third);
    for item in &mut world.library.items {
        if item.id == third {
            item.facts.album = Some("Tin Weather".to_owned());
        }
    }
    world.settle();
    assert_eq!(world.release(third), Some(third_release));
    assert_ne!(world.release(third), world.release(main[0]));
}

#[test]
fn a_yes_joins_the_group_of_a_release_only_when_every_file_of_it_is_the_album() {
    let mut world = World::default();
    let main = album(
        &mut world,
        "Moss Arcade/Tin Weather",
        "Moss Arcade",
        "Tin Weather",
        10,
    );
    let other = album(
        &mut world,
        "Moss Arcade/Lantern",
        "Moss Arcade",
        "Lantern",
        40,
    );
    let group = "00000000-0000-4000-8000-0000000000b1";
    // One stray file of the other album says it is this one.
    for item in &mut world.library.items {
        if item.id == other[0] {
            item.facts.release_group_mbid = Some(group.to_owned());
        }
    }
    world.settle();
    let join = crate::values::join_of(&world.library, &main, &[], group);
    assert_eq!(join.groups, [world.group(main[0])]);
    // Every file of it saying so, it is that album, and its group joins.
    for item in &mut world.library.items {
        if other.contains(&item.id) {
            item.facts.release_group_mbid = Some(group.to_owned());
        }
    }
    world.settle();
    let join = crate::values::join_of(&world.library, &main, &[], group);
    let mut both = vec![world.group(main[0]), world.group(other[0])];
    both.sort_unstable();
    both.dedup();
    assert_eq!(join.groups, both);
}

#[test]
fn two_copies_of_one_edition_an_answer_gave_its_release_id_stay_two() {
    let mut world = World::default();
    let copies: Vec<SourceItemKey> = ["Moss Arcade/Tin Weather", "Moss Arcade/Tin Weather (FLAC)"]
        .into_iter()
        .zip([10, 20])
        .map(|(folder, audio)| {
            let path: &'static str = Box::leak(format!("{folder}/01.flac").into_boxed_str());
            world.add(
                file(path, audio)
                    .song("Paper Kites", "Moss Arcade", 200)
                    .on("Tin Weather", Some(1), 1)
                    .by("Moss Arcade")
                    .with(|facts| facts.release_mbid = Some("rel-1".to_owned())),
            )
        })
        .collect();
    world.settle();
    // Tagged so, they are one release, as before.
    assert_eq!(world.release(copies[0]), world.release(copies[1]));
    // Given by an answer, the release ID parts them by folder, as a title
    // does where two folders claim one position.
    for item in &mut world.library.items {
        item.held.push("mb_release");
    }
    world.settle();
    assert_ne!(world.release(copies[0]), world.release(copies[1]));
}

#[test]
fn files_kept_apart_are_on_no_one_release_and_in_no_one_group() {
    let mut world = World::default();
    let group = "00000000-0000-4000-8000-0000000000b1";
    let one = album(
        &mut world,
        "Moss Arcade/Tin Weather",
        "Moss Arcade",
        "Tin Weather",
        10,
    );
    let other = album(
        &mut world,
        "Moss Arcade/Tin Weather (Copy)",
        "Moss Arcade",
        "Tin Weather",
        40,
    );
    for item in &mut world.library.items {
        item.facts.release_group_mbid = Some(group.to_owned());
        item.facts.release_mbid = Some("rel-1".to_owned());
    }
    world.settle();
    // One release ID and one album ID: one release.
    assert_eq!(world.release(one[0]), world.release(other[0]));
    world.library.noes.apart = vec![(one.clone(), other.clone())];
    world.settle();
    assert_ne!(world.release(one[0]), world.release(other[0]));
    assert_ne!(world.group(one[0]), world.group(other[0]));
    // Within each side, the files stay together.
    assert_eq!(world.release(one[0]), world.release(one[2]));
    assert_eq!(world.release(other[0]), world.release(other[2]));
}

#[test]
fn a_release_kept_apart_from_one_whose_group_is_chosen_leaves_that_group() {
    let mut world = World::default();
    let group = "00000000-0000-4000-8000-0000000000b1";
    let one = album(
        &mut world,
        "Moss Arcade/Tin Weather",
        "Moss Arcade",
        "Tin Weather",
        10,
    );
    let other = album(
        &mut world,
        "Moss Arcade/Tin Weather (Reissue)",
        "Moss Arcade",
        "Tin Weather",
        40,
    );
    for item in &mut world.library.items {
        item.facts.release_group_mbid = Some(group.to_owned());
    }
    world.settle();
    assert_ne!(world.release(one[0]), world.release(other[0]));
    assert_eq!(world.group(one[0]), world.group(other[0]));
    // The first is put in the group by choice; the second is there only
    // by its tags.
    let chosen = world.group(one[0]);
    let row = world.release(one[0]).unwrap();
    world.library.releases.get_mut(&row).unwrap().chosen_group = Some(chosen);
    world.library.noes.apart = vec![(one.clone(), other.clone())];
    world.settle();
    assert_eq!(world.group(one[0]), chosen);
    assert_ne!(world.group(other[0]), chosen);
}

#[test]
fn songs_of_two_albums_kept_apart_are_bound_as_songs_of_different_albums() {
    let mut world = World::default();
    let one = album(
        &mut world,
        "Moss Arcade/Moss Arcade",
        "Moss Arcade",
        "Moss Arcade",
        10,
    );
    // Another self-titled album, its songs titled alike and a second longer.
    let other = album(
        &mut world,
        "Moss Arcade/Moss Arcade (2019)",
        "Moss Arcade",
        "Moss Arcade",
        40,
    );
    for item in &mut world.library.items {
        if other.contains(&item.id) {
            item.facts.duration_ms = item.facts.duration_ms.map(|ms| ms + 1000);
        }
    }
    world.settle();
    // Taken as two copies of one album, each song is one recording.
    assert_eq!(world.recording(one[0]), world.recording(other[0]));
    world.library.noes.apart = vec![(one.clone(), other.clone())];
    world.settle();
    for (one, other) in one.iter().zip(&other) {
        assert_ne!(world.recording(*one), world.recording(*other));
    }
}

#[test]
fn edit_before_emptying_survives_birth_member_churn_via_emptied_memory() {
    let mut world = World::default();
    let birth = world.add(
        file("Moss Arcade/Tin Weather/01.flac", 1)
            .song("Paper Kites", "Moss Arcade", 200)
            .on("Tin Weather", Some(1), 1)
            .by("Moss Arcade")
            .with(|f| f.release_mbid = Some("rel-orig".to_owned())),
    );
    world.settle();
    let rel = world.release(birth).unwrap();
    let group = world.group(birth);

    // A later track arrives on the same release, then the birth track retires,
    // so live membership is completely disjoint from `origin_memory`.
    let replacement = world.add(
        file("Moss Arcade/Tin Weather/02.flac", 2)
            .song("Low Tide", "Moss Arcade", 210)
            .on("Tin Weather", Some(1), 2)
            .by("Moss Arcade")
            .with(|f| f.release_mbid = Some("rel-orig".to_owned())),
    );
    world.settle();
    assert_eq!(world.release(replacement), Some(rel));
    world.library.items[0].retired = true;
    world.settle();
    assert_eq!(world.release(replacement), Some(rel));

    // Owner edits the release and its group, then the remaining track moves
    // away so both entities empty with `replacement` in `emptied_memory`.
    world.edit(Kind::Release, rel, "date", "1998");
    world.edit(Kind::ReleaseGroup, group, "original_date", "1997");
    world.library.items[1].retired = true;
    world.settle();
    assert!(
        world
            .library
            .emptied_memory
            .contains_key(&(Kind::Release, rel.into()))
    );
    assert!(
        world
            .library
            .emptied_memory
            .contains_key(&(Kind::ReleaseGroup, group.into()))
    );

    // When `replacement` returns (even though `birth` is still gone), both
    // the edited release and the edited group are reclaimed from `emptied_memory`.
    world.library.items[1].retired = false;
    let back = world.settle();
    assert_eq!(world.release(replacement), Some(rel));
    assert_eq!(world.group(replacement), group);
    let rel_out = back
        .releases
        .iter()
        .find(|out| out.r == Ref::Row(rel))
        .unwrap();
    assert_eq!(rel_out.date.as_deref(), Some("1998"));
    let grp_out = back
        .groups
        .iter()
        .find(|out| out.r == Ref::Row(group))
        .unwrap();
    assert_eq!(grp_out.first_date.as_deref(), Some("1997"));
    world.assert_settled();
}

#[test]
fn edited_winner_returns_to_its_native_members_on_undo_even_after_birth_churn() {
    let mut world = World::default();
    // Side A: 1 birth track later replaced by 1 churned track, then edited.
    let birth_a = world.add(
        file("Moss Arcade/SideA/01.flac", 1)
            .song("Paper Kites", "Moss Arcade", 200)
            .on("Alpha", Some(1), 1)
            .by("Moss Arcade")
            .with(|f| f.release_mbid = Some("rel-a".to_owned())),
    );
    // Side B: 3 unedited tracks.
    let side_b = album(&mut world, "Moss Arcade/SideB", "Moss Arcade", "Beta", 20);
    for item in &mut world.library.items {
        if side_b.contains(&item.id) {
            item.facts.release_mbid = Some("rel-b".to_owned());
        }
    }
    world.settle();
    let rel_a = world.release(birth_a).unwrap();
    let rel_b = world.release(side_b[0]).unwrap();
    assert_ne!(rel_a, rel_b);

    // Churn side A's birth track out after adding track 2 so `origin_memory`
    // of `rel_a` no longer overlaps live members of `rel_a`.
    let live_a = world.add(
        file("Moss Arcade/SideA/02.flac", 2)
            .song("Harbour Lights", "Moss Arcade", 205)
            .on("Alpha", Some(1), 2)
            .by("Moss Arcade")
            .with(|f| f.release_mbid = Some("rel-a".to_owned())),
    );
    world.settle();
    world.library.items[0].retired = true;
    world.settle();
    assert_eq!(world.release(live_a), Some(rel_a));

    // Owner edits `rel_a`, then side A joins side B (e.g. a temporary MBID
    // edit that puts all 4 tracks on one release). `rel_a` wins because it
    // carries owner input, so `rel_b` empties remembering `side_b`.
    world.edit(Kind::Release, rel_a, "date", "2001");
    for item in &mut world.library.items {
        if item.id == live_a {
            item.facts.release_mbid = Some("rel-b".to_owned());
            item.facts.track = Some(4);
        }
    }
    let joined = world.settle();
    assert_eq!(joined.releases.len(), 1);
    assert_eq!(world.release(live_a), Some(rel_a));
    assert_eq!(world.release(side_b[0]), Some(rel_a));
    assert!(joined.successors.iter().any(|s| {
        s.kind == Kind::Release
            && s.entity == Ref::Row(rel_b.into())
            && s.successor == Ref::Row(rel_a.into())
    }));

    // Undo: `live_a` reverts to `rel-a`. Even though `side_b` has 3 live tracks
    // on `rel_a` vs 1 live track on `live_a`, `side_b` are guests remembered in
    // `rel_b`'s `emptied_memory` while `live_a` is native to `rel_a`!
    // Therefore `live_a` keeps `rel_a` (with its edit) and `side_b` reclaims `rel_b`.
    for item in &mut world.library.items {
        if item.id == live_a {
            item.facts.release_mbid = Some("rel-a".to_owned());
            item.facts.track = Some(2);
        }
    }
    let undone = world.settle();
    assert_eq!(undone.releases.len(), 2);
    assert_eq!(world.release(live_a), Some(rel_a));
    assert_eq!(world.release(side_b[0]), Some(rel_b));
    assert!(
        !undone
            .successors
            .iter()
            .any(|s| s.kind == Kind::Release && s.entity == Ref::Row(rel_b.into()))
    );
    world.assert_settled();
}

#[test]
fn derived_successors_flatten_merge_chains_and_latest_edit_wins_across_predecessors() {
    let mut world = World::default();
    let a = world.add(file("A/1.flac", 1).song("One", "Ninefold", 200));
    let b = world.add(file("B/1.flac", 2).song("One", "Ninefold", 230));
    let c = world.add(file("C/1.flac", 3).song("One", "Ninefold", 260));
    world.settle();
    let (ra, rb, rc) = (world.recording(a), world.recording(b), world.recording(c));
    assert!(ra != rb && rb != rc && ra != rc);

    // Earlier edit on target `rc`, later edit on superseded `ra`.
    world.edit(Kind::Recording, rc, "title", "Older Target Title");
    world.edit(Kind::Recording, ra, "title", "Newer Predecessor Title");
    // Merge chain: ra -> rb -> rc.
    world.library.recording_merges.insert(ra, rb);
    world.library.recording_merges.insert(rb, rc);

    let res = world.settle();
    // Both `ra` and `rb` have 1-hop successors directly to `rc`.
    assert!(res.successors.iter().any(|s| {
        s.kind == Kind::Recording
            && s.entity == Ref::Row(ra.into())
            && s.successor == Ref::Row(rc.into())
    }));
    assert!(res.successors.iter().any(|s| {
        s.kind == Kind::Recording
            && s.entity == Ref::Row(rb.into())
            && s.successor == Ref::Row(rc.into())
    }));
    assert!(
        !res.successors
            .iter()
            .any(|s| s.kind == Kind::Recording && s.entity == Ref::Row(rc.into()))
    );
    // Chronological latest edit wins on the surviving entity `rc`.
    let rc_out = res
        .recordings
        .iter()
        .find(|out| out.r == Ref::Row(rc))
        .unwrap();
    assert_eq!(rc_out.title.as_deref(), Some("Newer Predecessor Title"));
}

#[test]
fn track_appearance_reidentifies_from_member_memory_after_temporary_move() {
    let mut world = World::default();
    let ids = album(
        &mut world,
        "Moss Arcade/Tin Weather",
        "Moss Arcade",
        "Tin Weather",
        10,
    );
    let item = ids[0];
    world.settle();
    let original_rel = world.release(item).unwrap();
    let original_app = world.item(item).current.unwrap().appearance.unwrap();

    // Temporarily move track 1 onto another album while tracks 2 and 3 keep
    // `original_rel`, creating a new appearance and emptying `original_app`.
    world.library.items[0].facts.album = Some("Other Album".to_owned());
    let moved = world.settle();
    assert_eq!(world.release(ids[1]), Some(original_rel));
    let temp_app = world.item(item).current.unwrap().appearance.unwrap();
    assert_ne!(temp_app, original_app);
    assert!(moved.successors.iter().any(|s| {
        s.kind == Kind::TrackAppearance
            && s.entity == Ref::Row(original_app.into())
            && matches!(s.successor, Ref::New(_))
    }));

    // Move back to Tin Weather: `original_app` is reclaimed from member memory.
    world.library.items[0].facts.album = Some("Tin Weather".to_owned());
    let back = world.settle();
    assert_eq!(world.release(item), Some(original_rel));
    assert_eq!(
        world.item(item).current.unwrap().appearance,
        Some(original_app)
    );
    assert!(
        !back
            .successors
            .iter()
            .any(|s| s.kind == Kind::TrackAppearance && s.entity == Ref::Row(original_app.into()))
    );
    world.assert_settled();
}

#[test]
fn live_replaced_founders_preserve_release_and_group_after_derived_wipe() {
    let mut world = World::default();
    let t1 = world.add(
        file("Moss Arcade/Tin Weather/01.flac", 1)
            .song("Harbor Fog", "Moss Arcade", 200)
            .on("Tin Weather", Some(1), 1)
            .by("Moss Arcade")
            .with(|f| f.release_mbid = Some("rel-orig".to_owned())),
    );
    world.settle();
    let rel = world.release(t1).unwrap();
    let group = world.group(t1);

    let t2 = world.add(
        file("Moss Arcade/Tin Weather/02.flac", 2)
            .song("Low Tide", "Moss Arcade", 210)
            .on("Tin Weather", Some(1), 2)
            .by("Moss Arcade")
            .with(|f| f.release_mbid = Some("rel-orig".to_owned())),
    );
    world.settle();
    assert_eq!(world.release(t2), Some(rel));
    assert_eq!(world.group(t2), group);

    world.edit(Kind::Release, rel, "date", "1998");
    world.edit(Kind::ReleaseGroup, group, "original_date", "1997");
    world.library.items[0].retired = true;
    world.settle();
    assert!(
        !world
            .library
            .emptied_memory
            .contains_key(&(Kind::Release, EntityKey::from(rel)))
            && !world
                .library
                .emptied_memory
                .contains_key(&(Kind::ReleaseGroup, EntityKey::from(group)))
    );

    // Simulate a full derived wipe: clear derived maps and re-seed from durable `current`.
    world.library.appearances.clear();
    world.library.releases.clear();
    world.library.groups.clear();
    for item in &world.library.items {
        if let Some(c) = item.current {
            if let Some(app) = c.appearance {
                world
                    .library
                    .appearances
                    .entry(app)
                    .or_insert((c.recording, c.release));
            }
            if let (Some(r), Some(g)) = (c.release, c.release_group) {
                world.library.releases.entry(r).or_insert(ExistingRelease {
                    chosen_group: None,
                    group: g,
                });
                world.library.groups.entry(g).or_default();
            }
        }
    }

    let rebuilt = world.settle();
    assert_eq!(world.release(t2), Some(rel));
    assert_eq!(world.group(t2), group);
    let rel_out = rebuilt
        .releases
        .iter()
        .find(|out| out.r == Ref::Row(rel))
        .unwrap();
    assert_eq!(rel_out.date.as_deref(), Some("1998"));
    let grp_out = rebuilt
        .groups
        .iter()
        .find(|out| out.r == Ref::Row(group))
        .unwrap();
    assert_eq!(grp_out.first_date.as_deref(), Some("1997"));
    world.assert_settled();
}

/// A release's credit: its text, and each artist's ID (or name, with none),
/// name as credited and join phrase.
fn release_credit(resolution: &Resolution, at: usize) -> (&str, Vec<(String, &str, &str)>) {
    let credit = &resolution.credits[resolution.releases[at].credit.unwrap()];
    let names = credit
        .names
        .iter()
        .map(|(artist, name, join)| {
            let artist = &resolution.artists[*artist];
            let key = artist.mbid.clone().unwrap_or_else(|| artist.name.clone());
            (key, name.as_str(), join.as_str())
        })
        .collect();
    (credit.text.as_str(), names)
}

/// An album of two tracks in `folder` with this album credit: the
/// `ALBUMARTIST` as written, the `ALBUMARTISTS` list and their IDs.
fn credited(world: &mut World, folder: &str, written: &str, listed: &[&str], ids: &[&str]) {
    for n in 1..=2 {
        let path: &'static str = Box::leak(format!("{folder}/{n}.flac").into_boxed_str());
        world.add(
            file(path, world.next + 100)
                .song(&format!("{folder} {n}"), listed[0], 200)
                .on(folder, None, n)
                .by(written)
                .with(|facts| {
                    facts.album_artists = listed.iter().map(|&name| name.to_owned()).collect();
                    facts.album_artist_mbids = ids.iter().map(|&id| id.to_owned()).collect();
                }),
        );
    }
}

/// Whether some artist is named `name`.
fn has_artist(resolution: &Resolution, name: &str) -> bool {
    resolution.artists.iter().any(|artist| artist.name == name)
}

mod joint_credits {
    use super::*;

    #[test]
    fn duo_is_one_artist_and_two_individuals_are_two() {
        let mut world = World::default();
        credited(
            &mut world,
            "Duo",
            "Ada & Wren",
            &["Ada & Wren"],
            &["art-duo"],
        );
        let both = ["Ada Wren", "Ninefold"];
        credited(
            &mut world,
            "Both",
            "Ada Wren & Ninefold",
            &both,
            &["art-ada", "art-nine"],
        );
        let resolution = world.settle();
        let shown = |title: &str| {
            let at = resolution
                .releases
                .iter()
                .position(|release| release.title.as_deref() == Some(title))
                .unwrap();
            release_credit(&resolution, at).1
        };
        assert_eq!(shown("Duo"), [("art-duo".to_owned(), "Ada & Wren", "")]);
        assert_eq!(
            shown("Both"),
            [
                ("art-ada".to_owned(), "Ada Wren", " & "),
                ("art-nine".to_owned(), "Ninefold", "")
            ]
        );
        assert!(!has_artist(&resolution, "Ada Wren & Ninefold"));
        world.assert_settled();
    }

    #[test]
    fn album_without_album_artist_keeps_its_tracks_shared_featured_credit() {
        let mut world = World::default();
        let written = "Artist One feat. Artist Two";
        for n in 1..=3 {
            let path: &'static str = Box::leak(format!("Guest/{n}.flac").into_boxed_str());
            world.add(
                file(path, n)
                    .song(&format!("Guest {n}"), written, 200)
                    .on("Guest", None, n)
                    .with(|facts| {
                        // The third is tagged with the same credit, without
                        // its list and IDs: it is written alike, and the
                        // album takes the most usual of the two.
                        if n < 3 {
                            facts.artists = vec!["Artist One".to_owned(), "Artist Two".to_owned()];
                            facts.artist_mbids = vec!["art-one".to_owned(), "art-two".to_owned()];
                        }
                    }),
            );
        }
        let resolution = world.settle();
        let names = vec![
            ("art-one".to_owned(), "Artist One", " feat. "),
            ("art-two".to_owned(), "Artist Two", ""),
        ];
        assert_eq!(release_credit(&resolution, 0), (written, names));
        let album = resolution.releases[0].credit;
        let track = resolution.appearances[0].credit;
        assert_eq!(album, track, "the album's credit is its tracks'");
        world.assert_settled();
    }

    #[test]
    fn album_without_album_artist_keeps_a_multi_valued_track_artist() {
        let mut world = World::default();
        for n in 1..=2 {
            let path: &'static str = Box::leak(format!("Pair/{n}.flac").into_boxed_str());
            world.add(
                file(path, n)
                    .song(&format!("Pair {n}"), "x", 200)
                    .on("Pair", None, n)
                    .with(|facts| {
                        facts.artist = vec!["Collab X".to_owned(), "Collab Y".to_owned()]
                    }),
            );
        }
        let resolution = world.settle();
        let names = vec![
            ("Collab X".to_owned(), "Collab X", ", "),
            ("Collab Y".to_owned(), "Collab Y", ""),
        ];
        assert_eq!(
            release_credit(&resolution, 0),
            ("Collab X, Collab Y", names)
        );
        assert!(!has_artist(&resolution, "Collab X, Collab Y"));
        assert!(!has_artist(&resolution, "Collab X; Collab Y"));
        world.assert_settled();
    }

    #[test]
    fn slash_joined_list_splits_when_its_pieces_make_the_credit() {
        let mut world = World::default();
        let written = "Band Alpha & Band Beta";
        credited(
            &mut world,
            "Joined",
            written,
            &["Band Alpha/Band Beta"],
            &["art-a", "art-b"],
        );
        let resolution = world.settle();
        let names = vec![
            ("art-a".to_owned(), "Band Alpha", " & "),
            ("art-b".to_owned(), "Band Beta", ""),
        ];
        assert_eq!(release_credit(&resolution, 0), (written, names));
        world.assert_settled();
    }

    #[test]
    fn two_artists_of_one_name_are_two_by_id() {
        let mut world = World::default();
        let written = "Echo meets Echo";
        credited(
            &mut world,
            "Echoes",
            written,
            &["Echo", "Echo"],
            &["art-1", "art-2"],
        );
        let resolution = world.settle();
        let names = vec![
            ("art-1".to_owned(), "Echo", " meets "),
            ("art-2".to_owned(), "Echo", ""),
        ];
        assert_eq!(release_credit(&resolution, 0), (written, names));
        assert!(!has_artist(&resolution, written));
        world.assert_settled();
    }

    #[test]
    fn album_artists_list_without_album_artist_is_the_credit() {
        let mut world = World::default();
        credited(
            &mut world,
            "Pair",
            "x",
            &["Ada Wren", "Ninefold"],
            &["art-ada", "art-nine"],
        );
        for item in &mut world.library.items {
            item.facts.album_artist.clear();
        }
        let resolution = world.settle();
        let names = vec![
            ("art-ada".to_owned(), "Ada Wren", ", "),
            ("art-nine".to_owned(), "Ninefold", ""),
        ];
        assert_eq!(
            release_credit(&resolution, 0),
            ("Ada Wren, Ninefold", names)
        );
        world.assert_settled();
    }

    #[test]
    fn list_of_several_names_without_ids_names_each() {
        let mut world = World::default();
        credited(&mut world, "Duet", "Ada & Wren", &["Ada", "Wren"], &[]);
        // A list whose names do not make up the credit as written still
        // names each, joined by commas.
        credited(
            &mut world,
            "Loose",
            "Ada with Wrenna",
            &["Ada", "Wren"],
            &[],
        );
        // One value of an ID3v2.3 list with no IDs is never split.
        credited(&mut world, "Whole", "Ada & Wren", &["Ada/Wren"], &[]);
        let resolution = world.settle();
        let shown = |title: &str| {
            let at = resolution
                .releases
                .iter()
                .position(|release| release.title.as_deref() == Some(title))
                .unwrap();
            release_credit(&resolution, at)
        };
        let both = |join| {
            vec![
                ("Ada".to_owned(), "Ada", join),
                ("Wren".to_owned(), "Wren", ""),
            ]
        };
        assert_eq!(shown("Duet"), ("Ada & Wren", both(" & ")));
        assert_eq!(shown("Loose"), ("Ada with Wrenna", both(", ")));
        let whole = vec![("Ada & Wren".to_owned(), "Ada & Wren", "")];
        assert_eq!(shown("Whole"), ("Ada & Wren", whole));
        world.assert_settled();
    }

    #[test]
    fn last_name_inside_a_join_phrase_still_splits() {
        for (written, list, names) in [
            ("Ada with it", "Ada/it", ["Ada", "it"]),
            ("Orla Finch feat. t", "Orla Finch/t", ["Orla Finch", "t"]),
        ] {
            let mut world = World::default();
            credited(&mut world, "Joined", written, &[list], &["art-a", "art-b"]);
            let resolution = world.settle();
            let (text, credited) = release_credit(&resolution, 0);
            assert_eq!(text, written);
            let got: Vec<(&str, &str)> = credited.iter().map(|(_, n, j)| (*n, *j)).collect();
            let join = written
                .strip_prefix(names[0])
                .unwrap()
                .strip_suffix(names[1])
                .unwrap();
            assert_eq!(got, [(names[0], join), (names[1], "")], "{written}");
        }
    }

    #[test]
    fn interior_name_is_found_where_it_splits_no_word() {
        let mut world = World::default();
        let written = "Ada with it & Bob";
        let ids = ["art-ada", "art-it", "art-bob"];
        credited(&mut world, "Three", written, &["Ada", "it", "Bob"], &ids);
        let resolution = world.settle();
        let joins: Vec<&str> = release_credit(&resolution, 0)
            .1
            .iter()
            .map(|n| n.2)
            .collect();
        assert_eq!(joins, [" with ", " & ", ""]);
        world.assert_settled();
    }

    #[test]
    fn slash_joined_list_whose_name_is_inside_a_word_stays_whole() {
        let mut world = World::default();
        let ids = ["art-ada", "art-it", "art-bob"];
        credited(&mut world, "Three", "Ada with Bob", &["Ada/it/Bob"], &ids);
        let resolution = world.settle();
        let names = vec![("Ada with Bob".to_owned(), "Ada with Bob", "")];
        assert_eq!(release_credit(&resolution, 0), ("Ada with Bob", names));
        world.assert_settled();
    }

    #[test]
    fn cjk_join_phrase_may_touch_a_name() {
        let mut world = World::default();
        let ids = ["art-1", "art-2", "art-3"];
        credited(&mut world, "Trio", "春と夏と秋", &["春/夏/秋"], &ids);
        let resolution = world.settle();
        let joins: Vec<&str> = release_credit(&resolution, 0)
            .1
            .iter()
            .map(|n| n.2)
            .collect();
        assert_eq!(joins, ["と", "と", ""]);
    }

    /// Two tracks of one album with no album artist, each with this track
    /// credit as written, list and IDs.
    fn two_tracks(credits: [(&str, &[&str], &[&str]); 2]) -> Resolution {
        let mut world = World::default();
        for (n, (written, listed, ids)) in (1..).zip(credits) {
            let path: &'static str = Box::leak(format!("Shared/{n}.flac").into_boxed_str());
            world.add(
                file(path, n)
                    .song(&format!("Song {n}"), written, 200)
                    .on("Shared", None, n)
                    .with(|facts| {
                        facts.artists = listed.iter().map(|&name| name.to_owned()).collect();
                        facts.artist_mbids = ids.iter().map(|&id| id.to_owned()).collect();
                    }),
            );
        }
        let resolution = world.settle();
        world.assert_settled();
        resolution
    }

    #[test]
    fn tracks_naming_different_ids_share_no_album_credit() {
        let resolution = two_tracks([("Echo", &[], &["art-1"]), ("Echo", &[], &["art-2"])]);
        assert_eq!(release_credit(&resolution, 0).0, "Various Artists");
    }

    #[test]
    fn track_with_ids_names_the_album_over_one_without() {
        let pair: &[&str] = &["Ada", "Wren"];
        let resolution = two_tracks([
            ("Ada & Wren", &[], &[]),
            ("Ada & Wren", pair, &["art-ada", "art-wren"]),
        ]);
        let names = vec![
            ("art-ada".to_owned(), "Ada", " & "),
            ("art-wren".to_owned(), "Wren", ""),
        ];
        assert_eq!(release_credit(&resolution, 0), ("Ada & Wren", names));
    }

    #[test]
    fn slash_in_a_name_stays_whole() {
        // One ID: a band with a slash in its name.
        let mut world = World::default();
        credited(&mut world, "One", "Hi/Lo", &["Hi/Lo"], &["art-hilo"]);
        let resolution = world.settle();
        let names = vec![("art-hilo".to_owned(), "Hi/Lo", "")];
        assert_eq!(release_credit(&resolution, 0), ("Hi/Lo", names));

        // Two IDs, but three pieces, or two that do not make up the credit:
        // nothing is split, and with no name for each ID the credit is one
        // artist, as written.
        for listed in ["Hi/Lo/Ada Wren", "Hi/Lo"] {
            let mut world = World::default();
            let written = "Hi/Lo & Ada Wren";
            credited(
                &mut world,
                "Two",
                written,
                &[listed],
                &["art-hilo", "art-ada"],
            );
            let resolution = world.settle();
            let names = vec![(written.to_owned(), written, "")];
            assert_eq!(release_credit(&resolution, 0), (written, names), "{listed}");
            assert!(!has_artist(&resolution, "Hi") && !has_artist(&resolution, "Lo"));
        }
    }
}

/// Files without the album artist of the rest of their album.
mod adopted_album_artist {
    use super::*;

    const PATHS: [&str; 5] = ["a/1.flac", "a/2.flac", "a/3.flac", "a/4.flac", "a/5.flac"];
    const ARTISTS: [&str; 5] = ["Ada Wren", "Ninefold", "Fern Depot", "Low Harbour", "Ives"];

    /// Track `number` of "Salt Road", by an artist of its own.
    fn track(number: usize) -> File {
        file(PATHS[number - 1], number as i64)
            .song(&format!("Song {number}"), ARTISTS[number - 1], 200)
            .on("Salt Road", None, number as i64)
    }

    /// How many releases these files make, and the credits of these.
    fn credits(files: impl IntoIterator<Item = File>) -> Vec<String> {
        let mut world = World::default();
        for file in files {
            world.add(file);
        }
        let resolution = world.settle();
        world.assert_settled();
        let releases = resolution.releases.iter();
        let text = |at: usize| resolution.credits[at].text.clone();
        let mut credits: Vec<_> = releases.map(|of| text(of.credit.unwrap())).collect();
        credits.sort();
        credits
    }

    #[test]
    fn track_of_a_whole_disc_takes_that_of_the_others() {
        for artist in ["Various", "Various Artists", "Moss Arcade"] {
            let others = (2..=5).map(|number| track(number).by(artist));
            assert_eq!(credits([track(1)].into_iter().chain(others)), [artist]);
        }
    }

    #[test]
    fn track_that_says_it_is_on_a_compilation_needs_no_whole_disc() {
        let by = |artist| [2, 3, 5].map(|number| track(number).by(artist));
        for artist in ["Various", "Various_Artists"] {
            let flagged = track(1).with(|facts| facts.compilation = true);
            assert_eq!(credits([flagged].into_iter().chain(by(artist))), [artist]);
        }
        let bare = [track(1)].into_iter().chain(by("Various"));
        assert_eq!(credits(bare), ["Ada Wren", "Various"]);
    }

    /// Nothing says of these files that they are of one album.
    #[test]
    fn unrelated_files_stay_apart() {
        let by = |number: usize, artist| track(number).by(artist);
        let as_track =
            |number: usize, as_number| track(number).with(|facts| facts.track = Some(as_number));
        let elsewhere = |number: usize, album: &str| {
            track(number).with(|facts| facts.album = Some(album.to_owned()))
        };
        for (what, files, releases) in [
            (
                "a number twice",
                vec![as_track(1, 2), by(2, "Ives"), by(3, "Ives"), by(4, "Ives")],
                2,
            ),
            (
                "no number",
                vec![
                    track(1).with(|facts| facts.track = None),
                    by(2, "Ives"),
                    by(3, "Ives"),
                ],
                2,
            ),
            (
                "album artists that differ",
                vec![track(1), by(2, "Ives"), by(3, "Ives"), by(4, "Ninefold")],
                3,
            ),
            (
                "no more with one than without",
                vec![track(1), by(2, "Ives")],
                2,
            ),
            (
                "another album",
                vec![elsewhere(1, "Glass Pier"), by(2, "Ives"), by(3, "Ives")],
                2,
            ),
        ] {
            assert_eq!(credits(files).len(), releases, "{what}");
        }
    }

    /// The file before track 1, tagged with this number and album artist.
    fn before(number: i64, named: i64, album_artist: &str) -> File {
        file("a/00 Overture.flac", 9)
            .song("Overture", "Moss Arcade", 60)
            .on("Salt Road", None, number)
            .by(album_artist)
            .with(|facts| facts.track_inferred = Some(named))
    }

    #[test]
    fn hidden_track_by_an_unknown_artist_is_on_the_album() {
        let with = |file: File| {
            let album = [1, 2, 3].map(|number| track(number).by("Moss Arcade"));
            credits([file].into_iter().chain(album))
        };
        for (number, named) in [(0, 0), (1, 0)] {
            let found = with(before(number, named, "Unknown Artist"));
            assert_eq!(found, ["Moss Arcade"], "{number} {named}");
        }
        // One that is numbered as a track, or that names another artist.
        for file in [before(4, 4, "Unknown Artist"), before(0, 0, "Ninefold")] {
            assert_eq!(with(file).len(), 2);
        }
    }

    /// Nothing but its name says that it is not track 1 itself.
    #[test]
    fn only_first_track_is_no_hidden_one() {
        let rest = [2, 3].map(|number| track(number).by("Moss Arcade"));
        let files = [before(1, 0, "Unknown Artist")].into_iter().chain(rest);
        assert_eq!(credits(files), ["Moss Arcade", "Unknown Artist"]);
    }

    #[test]
    fn file_with_the_id_of_another_artist_stays_apart() {
        let by_id = |file: File, id: &str| {
            file.with(|facts| {
                facts.album = Some("Greatest Hits".to_owned());
                facts.album_artist_mbids = vec![id.to_owned()];
            })
        };
        let blue_gull = |number| by_id(track(number).by("Blue Gull"), "art-b");
        let hidden = || before(1, 0, "Unknown Artist");
        // Track 1 of the album, the same named as if before it, and one that is.
        for (what, file, numbers) in [
            ("no name", track(1), &[2, 3][..]),
            ("unknown", hidden(), &[2, 3]),
            ("unknown before track 1", hidden(), &[1, 2, 3]),
        ] {
            let others = numbers.iter().map(|number| blue_gull(*number));
            let found = credits([by_id(file, "art-a")].into_iter().chain(others));
            assert_eq!(found.len(), 2, "{what}: {found:?}");
        }
        for (file, numbers) in [(track(1), &[2, 3][..]), (hidden(), &[1, 2, 3])] {
            let others = numbers.iter().map(|number| blue_gull(*number));
            let found = credits([by_id(file, "art-b")].into_iter().chain(others));
            assert_eq!(found, ["Blue Gull"]);
        }
    }

    #[test]
    fn number_that_a_correction_gave_makes_no_hidden_track() {
        let mut world = World::default();
        world.add(before(1, 0, "Unknown Artist"));
        for number in 1..=3 {
            world.add(track(number).by("Moss Arcade"));
        }
        assert_eq!(world.clone().settle().releases.len(), 1);
        world.library.items[0].held = vec!["track_number"];
        assert_eq!(world.settle().releases.len(), 2);
    }

    #[test]
    fn what_a_correction_gave_a_file_stays() {
        let mut world = World::default();
        world.add(before(0, 0, "Unknown Artist"));
        for number in 1..=3 {
            world.add(track(number).by("Moss Arcade"));
        }
        world.library.items[0].held = vec!["album_artist"];
        assert_eq!(world.settle().releases.len(), 2);
    }
}

/// The artists' redirects, in row order.
pub(crate) fn redirects(resolution: &Resolution) -> Vec<(ArtistIdKey, Ref<ArtistIdKey>)> {
    let row = |key: EntityKey| ArtistIdKey::from_raw(key.raw());
    resolution
        .successors
        .iter()
        .filter(|successor| successor.kind == Kind::Artist)
        .map(|successor| {
            let to = match successor.successor {
                Ref::Row(key) => Ref::Row(row(key)),
                Ref::New(at) => Ref::New(at),
            };
            (row(successor.entity.row().unwrap()), to)
        })
        .collect()
}

mod artist_redirects {
    use super::*;

    const IRIS: &str = "art-iris";

    /// A song on an album of its own, by an artist as the tags have them.
    fn by(number: i64, artist: &str, id: Option<&str>, sort: Option<&str>) -> File {
        let path = ["A/1.flac", "B/1.flac", "C/1.flac", "D/1.flac", "E/1.flac"];
        file(path[number as usize % path.len()], number)
            .song(&format!("Song {number}"), artist, 200)
            .on(&format!("Album {number}"), None, 1)
            .with(|facts| {
                facts.artist_mbids = id.into_iter().map(str::to_owned).collect();
                facts.artist_sort = sort.map(str::to_owned);
            })
    }

    /// Who the lists show: each artist that is no redirect, by name and sort
    /// name, with the songs credited to them or to a row that leads to them.
    fn listed(world: &World) -> Vec<(String, String, Vec<String>)> {
        let resolution = catalog::resolve(&world.library, &world.policy);
        let redirects: HashMap<_, _> = redirects(&resolution).into_iter().collect();
        let mut listed: HashMap<Ref<ArtistIdKey>, (String, String, Vec<String>)> = resolution
            .artists
            .iter()
            .filter(|artist| {
                artist
                    .r
                    .row()
                    .is_none_or(|row| !redirects.contains_key(&row))
            })
            .map(|artist| {
                let shown = (artist.name.clone(), artist.sort_name.clone(), Vec::new());
                (artist.r, shown)
            })
            .collect();
        for song in &resolution.appearances {
            for (at, ..) in &resolution.credits[song.credit.unwrap()].names {
                let r = resolution.artists[*at].r;
                let to = r.row().and_then(|row| redirects.get(&row)).copied();
                let (.., songs) = listed.get_mut(&to.unwrap_or(r)).unwrap();
                songs.push(song.title.clone().unwrap());
            }
        }
        let mut listed: Vec<_> = listed.into_values().collect();
        for (.., songs) in &mut listed {
            songs.sort();
        }
        listed.sort();
        listed
    }

    fn names(world: &World) -> Vec<String> {
        listed(world).into_iter().map(|(name, ..)| name).collect()
    }

    fn row(world: &World, key: &str) -> ArtistIdKey {
        let mut keys = world.library.artist_keys.iter();
        keys.find(|entry| entry.value == key).unwrap().artist
    }

    #[test]
    fn id_on_one_of_two_files_keeps_one_artist() {
        let mut world = World::default();
        world.add(by(1, "Iris Vane", None, None));
        world.add(by(2, "Iris Vane", None, None));
        world.settle();
        let first = row(&world, "iris vane");

        world.library.items[0].facts.artist_mbids = vec![IRIS.to_owned()];
        world.settle();
        let resolution = world.settle();
        assert_eq!(names(&world), ["Iris Vane"]);
        assert_eq!(
            redirects(&resolution),
            [(first, Ref::Row(row(&world, IRIS)))]
        );
        world.assert_settled();

        // Without the ID, the first row is theirs again.
        world.library.items[0].facts.artist_mbids.clear();
        let resolution = world.settle();
        assert_eq!(redirects(&resolution), []);
        assert_eq!(resolution.artists.len(), 1);
        assert_eq!(resolution.artists[0].r, Ref::Row(first));
        world.assert_settled();
    }

    #[test]
    fn order_of_files_decides_nothing() {
        let files = [
            by(1, "Iris Vane", Some(IRIS), Some("Vane, Iris")),
            by(2, "Iris Vane", None, None),
            by(3, "Vane, Iris", None, None),
        ];
        let songs = ["Song 1", "Song 2", "Song 3"].map(str::to_owned).to_vec();
        let iris = ("Iris Vane".to_owned(), "Vane, Iris".to_owned(), songs);
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let mut world = World::default();
            for at in order {
                world.add(files[at].clone());
                world.settle();
                world.assert_settled();
            }
            assert_eq!(listed(&world), std::slice::from_ref(&iris), "{order:?}");
        }
    }

    #[test]
    fn sort_name_redirects_a_name_with_a_row() {
        let mut world = World::default();
        world.add(by(1, "Moss Trio, The", None, None));
        world.add(by(2, "Moss Trio", None, None));
        world.settle();
        assert_eq!(names(&world), ["Moss Trio", "Moss Trio, The"]);

        world.add(by(3, "The Moss Trio", None, Some("Moss Trio, The")));
        world.settle();
        // A name without its article is no other order of the same words.
        assert_eq!(names(&world), ["Moss Trio", "The Moss Trio"]);
        let (from, to) = (row(&world, "moss trio the"), row(&world, "the moss trio"));
        assert_eq!(redirects(&world.settle()), [(from, Ref::Row(to))]);
        world.assert_settled();
    }

    #[test]
    fn two_ids_of_one_name_stay_two() {
        let mut world = World::default();
        world.add(by(1, "Iris Vane", None, None));
        world.settle();
        for (number, id) in [(2, "art-other"), (3, IRIS), (4, IRIS)] {
            world.add(by(number, "Iris Vane", Some(id), None));
        }
        world.settle();
        assert_eq!(names(&world), ["Iris Vane", "Iris Vane"]);
        // The name alone is whom most files say, as when all are new.
        let to = Ref::Row(row(&world, IRIS));
        assert_eq!(redirects(&world.settle()), [(row(&world, "iris vane"), to)]);
        world.assert_settled();
    }

    #[test]
    fn files_by_other_names_give_an_id_no_votes() {
        let mut world = World::default();
        world.add(by(1, "Iris Vane", None, None));
        world.settle();
        // One file by this name, and nine by another.
        world.add(by(2, "Iris Vane", Some(IRIS), None));
        for number in 3..12 {
            world.add(by(number, "Iris Vale", Some(IRIS), None));
        }
        for number in 12..15 {
            world.add(by(number, "Iris Vane", Some("art-other"), None));
        }
        world.settle();
        let to = Ref::Row(row(&world, "art-other"));
        assert_eq!(redirects(&world.settle()), [(row(&world, "iris vane"), to)]);
        world.assert_settled();
    }

    #[test]
    fn file_votes_once_for_the_id_of_its_name() {
        let mut world = World::default();
        // Two files whose track artist alone has the ID, and one that has another as
        // its album artist too.
        for number in [1, 2] {
            world.add(by(number, "Iris Vane", Some("art-other"), None).by("Moss Trio"));
        }
        let twice = by(3, "Iris Vane", Some(IRIS), None).by("Iris Vane");
        world.add(twice.with(|facts| facts.album_artist_mbids = vec![IRIS.to_owned()]));
        world.add(by(4, "Iris Vane", None, None));
        let resolution = world.settle();
        let song = resolution
            .appearances
            .iter()
            .find(|song| song.title.as_deref() == Some("Song 4"));
        let credit = &resolution.credits[song.unwrap().credit.unwrap()];
        let artist = &resolution.artists[credit.names[0].0];
        assert_eq!(artist.mbid.as_deref(), Some("art-other"));
    }

    #[test]
    fn credit_of_its_album_gives_a_file_no_vote() {
        let mut world = World::default();
        world.add(by(11, "Iris Vane", None, None));
        world.settle();
        // An album of ten with no album artist, one file of it with an ID: the album is
        // by that ID, and nine of its files say nothing of one.
        for number in 1..=10 {
            let id = (number == 1).then_some(IRIS);
            let song = by(number, "Iris Vane", id, None).on("Low Field", None, number);
            world.add(File {
                path: "A/1.flac",
                ..song
            });
        }
        for number in [12, 13] {
            world.add(by(number, "Iris Vane", Some("art-other"), None));
        }
        let resolution = world.settle();
        let album = resolution
            .releases
            .iter()
            .find(|of| of.title.as_deref() == Some("Low Field"));
        let credit = &resolution.credits[album.unwrap().credit.unwrap()];
        assert_eq!(
            resolution.artists[credit.names[0].0].mbid.as_deref(),
            Some(IRIS)
        );
        let to = Ref::Row(row(&world, "art-other"));
        assert_eq!(redirects(&world.settle()), [(row(&world, "iris vane"), to)]);
        world.assert_settled();
    }

    #[test]
    fn id_that_no_credit_has_names_nobody() {
        let mut world = World::default();
        // Not on an album, so its album artist is nobody's credit.
        world.add(
            file("A/1.flac", 1)
                .song("Song 1", "Iris Vane", 200)
                .by("Iris Vane")
                .with(|facts| facts.album_artist_mbids = vec![IRIS.to_owned()]),
        );
        let resolution = world.settle();
        assert_eq!(resolution.artists.len(), 1);
        assert_eq!(resolution.artists[0].mbid, None);
        world.assert_settled();
    }

    #[test]
    fn row_with_an_id_is_not_moved_by_its_name() {
        let mut world = World::default();
        world.add(by(1, "Iris Vane", None, None));
        world.settle();
        let first = row(&world, "iris vane");
        // An earlier ID of theirs, which no file has now.
        world.library.artist_keys.push(ExistingArtistKey {
            kind: ArtistKeyKind::Mbid,
            value: "art-other".to_owned(),
            artist: first,
            normalizer_version: None,
        });
        world.add(by(2, "Iris Vane", Some(IRIS), None));
        let resolution = world.settle();
        assert_eq!(redirects(&resolution), []);
        assert_eq!(names(&world), ["Iris Vane", "Iris Vane"]);
        world.assert_settled();
    }

    #[test]
    fn merge_a_person_made_outranks_an_id() {
        let mut world = World::default();
        world.add(by(1, "Iris Vane", None, None));
        world.add(by(2, "The Moss Trio", None, None));
        world.settle();
        let (iris, trio) = (row(&world, "iris vane"), row(&world, "the moss trio"));
        world.library.artist_merges.insert(iris, trio);
        world.add(by(3, "Iris Vane", Some(IRIS), None));
        assert_eq!(redirects(&world.settle()), [(iris, Ref::Row(trio))]);
        assert_eq!(names(&world), ["Iris Vane", "The Moss Trio"]);
        world.assert_settled();
    }

    #[test]
    fn merge_of_the_id_into_the_name_stands() {
        let mut world = World::default();
        world.add(by(1, "Iris Vane", None, None));
        world.settle();
        world.add(by(2, "Iris Vane", Some(IRIS), None));
        world.settle();
        let (name, id) = (row(&world, "iris vane"), row(&world, IRIS));
        world.library.artist_merges.insert(id, name);
        assert_eq!(redirects(&world.settle()), [(id, Ref::Row(name))]);
        assert_eq!(names(&world), ["Iris Vane"]);
        world.assert_settled();
    }

    #[test]
    fn chain_of_redirects_is_one_hop() {
        let mut world = World::default();
        world.add(by(1, "Moss Trio", None, None));
        world.add(by(2, "Iris Vane", None, None));
        world.settle();
        let (trio, name) = (row(&world, "moss trio"), row(&world, "iris vane"));
        // A person merged the trio into the name, and an ID says who that is.
        world.library.artist_merges.insert(trio, name);
        world.add(by(3, "Iris Vane", Some(IRIS), None));
        world.settle();
        let iris = Ref::Row(row(&world, IRIS));
        assert_eq!(redirects(&world.settle()), [(trio, iris), (name, iris)]);
        assert_eq!(names(&world), ["Iris Vane"]);
        world.assert_settled();
    }

    #[test]
    fn cycle_of_merges_redirects_nobody_on_it() {
        let mut world = World::default();
        for (number, name) in [(1, "Moss Trio"), (2, "The Moss Trio"), (3, "Iris Vane")] {
            world.add(by(number, name, None, None));
        }
        world.settle();
        let rows = ["moss trio", "the moss trio", "iris vane"].map(|key| row(&world, key));
        let merges = [(rows[0], rows[1]), (rows[1], rows[0]), (rows[2], rows[0])];
        world.library.artist_merges.extend(merges);
        assert_eq!(redirects(&world.settle()), [(rows[2], Ref::Row(rows[0]))]);
        assert_eq!(names(&world), ["Moss Trio", "The Moss Trio"]);
        world.assert_settled();
    }

    #[test]
    fn name_on_a_cycle_of_merges_is_not_redirected() {
        let mut world = World::default();
        world.add(by(1, "Iris Vane", None, None));
        world.add(by(2, "Moss Trio", Some("art-trio"), None));
        world.settle();
        let (iris, trio) = (row(&world, "iris vane"), row(&world, "art-trio"));
        world
            .library
            .artist_merges
            .extend([(iris, trio), (trio, iris)]);
        // An ID says who the first is. Following it would take the trio there too.
        world.add(by(3, "Iris Vane", Some(IRIS), None));
        assert_eq!(redirects(&world.settle()), []);
        assert_eq!(names(&world), ["Iris Vane", "Iris Vane", "Moss Trio"]);
        world.assert_settled();
    }

    #[test]
    fn redirect_goes_once_every_file_has_the_id() {
        let mut world = World::default();
        world.add(by(1, "Iris Vane", None, None));
        world.add(by(2, "Iris Vane", None, None));
        world.settle();
        let first = row(&world, "iris vane");
        for (at, left) in [(0, 1), (1, 0)] {
            world.library.items[at].facts.artist_mbids = vec![IRIS.to_owned()];
            world.settle();
            assert_eq!(redirects(&world.settle()).len(), left);
            assert_eq!(names(&world), ["Iris Vane"]);
            world.assert_settled();
        }
        // The row keeps its key, for a file that gives the name alone again.
        assert_eq!(row(&world, "iris vane"), first);
        world.add(by(3, "Iris Vane", None, None));
        let to = Ref::Row(row(&world, IRIS));
        assert_eq!(redirects(&world.settle()), [(first, to)]);
    }

    #[test]
    fn rename_follows_a_redirect() {
        let mut world = World::default();
        world.add(by(1, "Iris Vane", None, None));
        world.add(by(2, "Iris Vane", None, None));
        world.settle();
        let first = row(&world, "iris vane");
        world.edit(Kind::Artist, first, "name", "Iris V.");
        world.library.items[0].facts.artist_mbids = vec![IRIS.to_owned()];
        // Already as the artist's row is made.
        assert_eq!(names(&world), ["Iris V."]);
        world.settle();
        assert_eq!(names(&world), ["Iris V."]);
        world.assert_settled();
    }

    proptest! {
        /// The files say who the artists are, whether they came in one scan
        /// or one at a time.
        #[test]
        fn scans_in_between_decide_nothing(
            files in proptest::collection::vec(
                (
                    proptest::sample::select(vec![
                        "Iris Vane", "Vane, Iris", "The Moss Trio", "Moss Trio, The",
                    ]),
                    proptest::sample::select(vec![None, Some(IRIS), Some("art-other")]),
                    proptest::sample::select(vec![
                        None, Some("Vane, Iris"), Some("Moss Trio, The"),
                    ]),
                ),
                1..8,
            ),
        ) {
            let (mut at_once, mut in_turn) = (World::default(), World::default());
            for (number, (artist, id, sort)) in (1..).zip(files) {
                at_once.add(by(number, artist, id, sort));
                in_turn.add(by(number, artist, id, sort));
                in_turn.settle();
            }
            at_once.settle();
            prop_assert_eq!(listed(&in_turn), listed(&at_once));
            in_turn.assert_settled();
            at_once.assert_settled();
        }
    }
}

/// The files are what takes long, so a stop is asked about before each.
#[test]
fn check_that_fails_ends_a_resolution() {
    let mut world = World::default();
    for audio in 1..=5 {
        world.add(file("a/b", audio).song("Low Sun", "Moss Arcade", 100 * audio));
    }
    let asked = std::cell::Cell::new(0);
    let check = || {
        asked.set(asked.get() + 1);
        if asked.get() < 3 {
            Ok(())
        } else {
            Err("stopped")
        }
    };
    let ended = catalog::resolve_unless(&world.library, &world.policy, &check);
    assert_eq!((ended.err(), asked.get()), (Some("stopped"), 3));
}
