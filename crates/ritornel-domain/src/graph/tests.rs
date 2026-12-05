use super::*;
use crate::extract::Facts;
use crate::key::{CreditKey, DecisionKey, RecordingKey, ReleaseGroupKey, ReleaseKey};
use crate::library::{
    Current, ExistingArtistKey, ExistingCredit, ExistingRelease, MetadataEdit, Method, Ref,
};

fn item(
    id: i64,
    folder: &str,
    title: &str,
    artist: &str,
    album: &str,
    album_artist: Option<&str>,
    track: i64,
) -> Item {
    Item {
        id: SourceItemKey::from_raw(id),
        folder: folder.to_owned(),
        audio: Some(AudioAssetKey::from_raw(id)),
        lossless: true,
        retired: false,
        first_seen_ms: id * 1_000,
        cover: None,
        facts: Facts {
            title: Some(title.to_owned()),
            artist: vec![artist.to_owned()],
            album: Some(album.to_owned()),
            album_artist: album_artist.into_iter().map(str::to_owned).collect(),
            track: Some(track),
            duration_ms: Some(180_000 + id * 1_000),
            ..Facts::default()
        },
        held: Vec::new(),
        current: None,
    }
}

/// Simulates applying a `Resolution` onto `Library` (allocating new IDs) so
/// subsequent incremental passes run against realistic committed state.
#[derive(Clone)]
struct SimDb {
    next_id: i64,
    library: Library,
}

impl SimDb {
    fn new(items: Vec<Item>) -> Self {
        Self {
            next_id: 100,
            library: Library {
                items,
                ..Library::default()
            },
        }
    }

    fn alloc(&mut self) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn apply(&mut self, res: &Resolution) -> Resolution {
        let mut art_ids = Vec::new();
        for a in &res.artists {
            let id = match a.r {
                Ref::Row(r) => r,
                Ref::New(_) => ArtistIdKey::from_raw(self.alloc()),
            };
            if let Some((kind, val)) = &a.key {
                let exists = self
                    .library
                    .artist_keys
                    .iter()
                    .any(|k| k.kind == *kind && k.value == *val && k.artist == id);
                if !exists {
                    self.library.artist_keys.push(ExistingArtistKey {
                        kind: *kind,
                        value: val.clone(),
                        artist: id,
                        normalizer_version: (*kind == ArtistKeyKind::Name)
                            .then_some(NORMALIZER_VERSION),
                    });
                }
            }
            art_ids.push(id);
        }
        let mut credit_ids = Vec::new();
        for c in &res.credits {
            if let Ref::Row(id) = c.r {
                credit_ids.push(id);
            } else {
                let id = CreditKey::from_raw(self.alloc());
                credit_ids.push(id);
                let names = c
                    .names
                    .iter()
                    .map(|(idx, name, join)| (art_ids[*idx], name.clone(), join.clone()))
                    .collect();
                self.library.credits.push(ExistingCredit {
                    id,
                    text: c.text.clone(),
                    names,
                });
            }
        }
        let rec_ids: Vec<RecordingKey> = res
            .recordings
            .iter()
            .map(|r| match r.r {
                Ref::Row(row) => row,
                Ref::New(_) => RecordingKey::from_raw(self.alloc()),
            })
            .collect();
        let grp_ids: Vec<ReleaseGroupKey> = res
            .groups
            .iter()
            .map(|g| match g.r {
                Ref::Row(row) => row,
                Ref::New(_) => ReleaseGroupKey::from_raw(self.alloc()),
            })
            .collect();
        for &g in &grp_ids {
            self.library.groups.entry(g).or_default();
        }
        let rel_ids: Vec<ReleaseKey> = res
            .releases
            .iter()
            .map(|r| match r.r {
                Ref::Row(row) => row,
                Ref::New(_) => ReleaseKey::from_raw(self.alloc()),
            })
            .collect();
        for (r, &id) in res.releases.iter().zip(&rel_ids) {
            let g = grp_ids[r.group];
            let entry = self.library.releases.entry(id).or_insert(ExistingRelease {
                chosen_group: None,
                group: g,
            });
            entry.group = g;
        }
        let app_ids: Vec<TrackKey> = res
            .appearances
            .iter()
            .map(|a| match a.r {
                Ref::Row(row) => row,
                Ref::New(_) => TrackKey::from_raw(self.alloc()),
            })
            .collect();
        for (a, &id) in res.appearances.iter().zip(&app_ids) {
            let rec = match a.recording {
                Ref::Row(r) => r,
                Ref::New(idx) => rec_ids[idx],
            };
            let rel = a.release.map(|idx| rel_ids[idx]);
            self.library.appearances.insert(id, (rec, rel));
        }
        let by_item: HashMap<SourceItemKey, &crate::library::ItemOut> =
            res.items.iter().map(|i| (i.item, i)).collect();
        for it in &mut self.library.items {
            let Some(out) = by_item.get(&it.id) else {
                continue;
            };
            if !out.changed {
                continue;
            }
            let rec = match out.recording.unwrap() {
                Ref::Row(r) => r,
                Ref::New(idx) => rec_ids[idx],
            };
            let app = out.appearance.map(|a| match a {
                Ref::Row(r) => r,
                Ref::New(idx) => app_ids[idx],
            });
            let dec = out.decision.as_ref().unwrap();
            it.current = Some(Current {
                recording: rec,
                appearance: app,
                method: dec.method,
                by_user: dec.method == Method::User,
                needs_review: dec.needs_review,
                across_albums: dec.evidence.across_albums.is_some(),
            });
        }
        // Replace resolution-local indices with allocated row identities for comparisons.
        let mut rows = res.clone();
        let credit = |at: usize| usize::try_from(credit_ids[at].raw()).unwrap();
        for entry in &mut rows.items {
            entry.recording = entry.recording.map(|r| row(r, &rec_ids));
            entry.appearance = entry.appearance.map(|r| row(r, &app_ids));
            if let Some(held) = entry
                .decision
                .as_mut()
                .and_then(|d| d.evidence.withheld.as_mut())
            {
                held.recording = held.recording.map(|r| row(r, &rec_ids));
            }
        }
        for a in &mut rows.artists {
            a.r = row(a.r, &art_ids);
        }
        for c in &mut rows.credits {
            c.r = row(c.r, &credit_ids);
            for (at, _, _) in &mut c.names {
                *at = usize::try_from(art_ids[*at].raw()).unwrap();
            }
        }
        for rec in &mut rows.recordings {
            rec.r = row(rec.r, &rec_ids);
            rec.credit = rec.credit.map(credit);
        }
        for app in &mut rows.appearances {
            app.r = row(app.r, &app_ids);
            app.recording = row(app.recording, &rec_ids);
            app.release = app
                .release
                .map(|at| usize::try_from(rel_ids[at].raw()).unwrap());
            app.credit = app.credit.map(credit);
        }
        for rel in &mut rows.releases {
            rel.r = row(rel.r, &rel_ids);
            rel.group = usize::try_from(grp_ids[rel.group].raw()).unwrap();
            rel.credit = rel.credit.map(credit);
        }
        for group in &mut rows.groups {
            group.r = row(group.r, &grp_ids);
            group.display_release = group
                .display_release
                .map(|at| usize::try_from(rel_ids[at].raw()).unwrap());
        }
        for edge in &mut rows.successors {
            if let Ref::New(at) = edge.successor {
                edge.successor = Ref::Row(match edge.kind {
                    Kind::Artist => art_ids[at].into(),
                    Kind::Recording => rec_ids[at].into(),
                    Kind::TrackAppearance => app_ids[at].into(),
                    Kind::Release => rel_ids[at].into(),
                    Kind::ReleaseGroup => grp_ids[at].into(),
                });
            }
        }
        rows
    }
}

fn row<T: Copy>(reference: Ref<T>, ids: &[T]) -> Ref<T> {
    match reference {
        Ref::Row(_) => reference,
        Ref::New(at) => Ref::Row(ids[at]),
    }
}

// Every scoped row must match the reference exactly, including scores and evidence.
// A full result may omit a row that was retired; its source must be in the dirty scope.
// Every live row omitted from a scoped pass must already have its full value.
fn assert_parity(base: &Resolution, full: &Resolution, scoped: &Resolution, scope: &DirtyScope) {
    fn rows<T: PartialEq + std::fmt::Debug>(base: &[T], full: &[T], scoped: &[T]) {
        for row in scoped {
            assert!(
                full.contains(row),
                "scoped row differs from full: {row:?}\nfull: {full:?}"
            );
        }
        for row in full {
            assert!(
                scoped.contains(row) || base.contains(row),
                "missing updated row: {row:?}"
            );
        }
    }
    assert_eq!(
        scope.items,
        scoped.items.iter().map(|it| it.item).collect::<Vec<_>>()
    );
    rows(&base.items, &full.items, &scoped.items);
    rows(&base.artists, &full.artists, &scoped.artists);
    rows(&base.credits, &full.credits, &scoped.credits);
    rows(&base.recordings, &full.recordings, &scoped.recordings);
    rows(&base.groups, &full.groups, &scoped.groups);
    rows(&base.releases, &full.releases, &scoped.releases);
    rows(&base.appearances, &full.appearances, &scoped.appearances);
    let expected: BTreeSet<_> = full
        .successors
        .iter()
        .filter(|s| scope.full || scope.entities.contains(&(s.kind, s.entity)))
        .collect();
    assert_eq!(expected, scoped.successors.iter().collect());
    for edge in base
        .successors
        .iter()
        .filter(|e| !full.successors.contains(e))
    {
        assert!(scope.full || scope.entities.contains(&(edge.kind, edge.entity)));
    }
}

#[test]
fn dirty_cluster_isolates_compilations_and_matches_full_resolve_on_artists() {
    let mut db = SimDb::new(vec![
        item(1, "r/a1", "Alpha", "Solen", "First", Some("Solen"), 1),
        item(2, "r/a1", "Beta", "Solen", "First", Some("Solen"), 2),
        item(3, "r/a2", "Gamma", "SOLEN", "Second", Some("SOLEN"), 1),
        item(4, "r/a2", "Delta", "Solen", "Second", Some("Solen"), 2),
        item(5, "r/va1", "One", "Artist X", "Comp One", None, 1),
        item(6, "r/va1", "Two", "Artist Y", "Comp One", None, 2),
        item(7, "r/va2", "Three", "Artist Z", "Comp Two", None, 1),
        item(8, "r/va2", "Four", "Artist W", "Comp Two", None, 2),
    ]);
    let policy = Policy::current();
    let (mut index, init_res) = ClusterIndex::build(&db.library, &policy);
    db.apply(&init_res);
    index.rebuild_coupling(&db.library, &policy);

    db.library.items[0].facts.artist = vec!["SOLEN".to_owned()];
    db.library.items[0].facts.album_artist = vec!["SOLEN".to_owned()];
    db.library.items[1].facts.artist = vec!["SOLEN".to_owned()];
    db.library.items[1].facts.album_artist = vec!["SOLEN".to_owned()];
    let seeds = vec![SourceItemKey::from_raw(1), SourceItemKey::from_raw(2)];
    let extra = index.reindex_items(&db.library, &policy, &seeds);
    let mut all_seeds = seeds;
    all_seeds.extend(extra);

    let cluster = index.resolve_dirty(&db.library, &policy, &all_seeds, &[], false);
    assert!(
        !cluster.scope.full,
        "must stay incremental, not full rebuild"
    );
    assert_eq!(
        cluster.scope.items,
        vec![SourceItemKey::from_raw(1), SourceItemKey::from_raw(2)],
        "only album 1 should be in the dirty cluster"
    );

    let full = crate::catalog::resolve(&db.library, &policy);
    let inc_solen = cluster
        .resolution
        .artists
        .iter()
        .find(|a| a.match_name == "solen")
        .unwrap();
    let full_solen = full
        .artists
        .iter()
        .find(|a| a.match_name == "solen")
        .unwrap();
    assert_eq!(
        inc_solen, full_solen,
        "external artist spelling counts must match full rebuild"
    );
    assert_eq!(inc_solen.name, "SOLEN");

    db.apply(&cluster.resolution);
    index.apply_committed(
        &db.library,
        &policy,
        &cluster.scope,
        cluster.commit_state,
        &[],
    );

    let comp1_rel = db
        .library
        .appearances
        .get(&db.library.items[4].current.unwrap().appearance.unwrap())
        .unwrap()
        .1
        .unwrap();
    db.library.edits.push(MetadataEdit {
        decision_id: DecisionKey::from_raw(1),
        kind: Kind::Release,
        entity: comp1_rel.into(),
        field: "album".to_owned(),
        value: "Comp One (Edited)".to_owned(),
    });
    let va_cluster = index.resolve_dirty(
        &db.library,
        &policy,
        &[],
        &[(Kind::Release, comp1_rel.into())],
        false,
    );
    assert!(!va_cluster.scope.full);
    assert_eq!(
        va_cluster.scope.items,
        vec![SourceItemKey::from_raw(5), SourceItemKey::from_raw(6)],
        "second VA compilation must stay isolated"
    );
    let full2 = crate::catalog::resolve(&db.library, &policy);
    let inc_rel = va_cluster
        .resolution
        .releases
        .iter()
        .find(|r| r.r == Ref::Row(comp1_rel))
        .unwrap();
    let full_rel = full2
        .releases
        .iter()
        .find(|r| r.r == Ref::Row(comp1_rel))
        .unwrap();
    assert_eq!(inc_rel.title, full_rel.title);
    assert_eq!(inc_rel.title.as_deref(), Some("Comp One (Edited)"));
}

#[test]
fn dirty_cluster_handles_album_move_without_dropping_old_neighbors() {
    let mut db = SimDb::new(vec![
        item(1, "r/a1", "Alpha", "Band", "Alb1", Some("Band"), 1),
        item(2, "r/a1", "Beta", "Band", "Alb1", Some("Band"), 2),
        item(3, "r/a2", "Gamma", "Band", "Alb2", Some("Band"), 1),
        item(4, "r/a3", "Delta", "Other", "Alb3", Some("Other"), 1),
        item(5, "r/a4", "Eps", "Third", "Alb4", Some("Third"), 1),
        item(6, "r/a5", "Zeta", "Fourth", "Alb5", Some("Fourth"), 1),
    ]);
    let policy = Policy::current();
    let (mut index, init_res) = ClusterIndex::build(&db.library, &policy);
    db.apply(&init_res);
    index.rebuild_coupling(&db.library, &policy);

    db.library.items[1].facts.album = Some("Alb2".to_owned());
    db.library.items[1].folder = "r/a2".to_owned();
    let mut seeds = vec![SourceItemKey::from_raw(2)];
    seeds.extend(index.reindex_items(&db.library, &policy, &seeds));

    let cluster = index.resolve_dirty(&db.library, &policy, &seeds, &[], false);
    assert!(!cluster.scope.full);
    assert_eq!(
        cluster.scope.items,
        vec![
            SourceItemKey::from_raw(1),
            SourceItemKey::from_raw(2),
            SourceItemKey::from_raw(3),
        ],
        "both old album (1) and new album (3) must be in cluster, untouched albums out"
    );
    let full = crate::catalog::resolve(&db.library, &policy);
    for id in [1, 2, 3] {
        let k = SourceItemKey::from_raw(id);
        let inc_out = cluster
            .resolution
            .items
            .iter()
            .find(|i| i.item == k)
            .unwrap();
        let full_out = full.items.iter().find(|i| i.item == k).unwrap();
        assert_eq!(inc_out.recording, full_out.recording);
        assert_eq!(inc_out.changed, full_out.changed);
    }
}

#[test]
fn dirty_cluster_preserves_external_learned_aliases() {
    let mut a1 = item(1, "r/early1", "Intro", "Amber", "EarlyA", Some("Amber"), 1);
    let mut a2 = item(
        2,
        "r/early2",
        "Intro",
        "Violet",
        "EarlyB",
        Some("Violet"),
        1,
    );
    a2.audio = a1.audio; // Same audio teaches Amber <-> Violet before items 3 & 4.
    a1.facts.duration_ms = Some(200_000);
    a2.facts.duration_ms = Some(200_000);

    let mut b1 = item(
        3,
        "r/late1",
        "Shared Song",
        "Amber",
        "LateA",
        Some("Amber"),
        1,
    );
    let mut b2 = item(
        4,
        "r/late2",
        "Shared Song",
        "Violet",
        "LateB",
        Some("Violet"),
        1,
    );
    b1.facts.duration_ms = Some(210_000);
    b2.facts.duration_ms = Some(210_000);

    let mut db = padded(vec![a1, a2, b1, b2]);
    let policy = Policy::current();
    let index = seeded(&mut db, &policy);
    // Dirty only item 3; item 4 must still see the externally learned Amber <-> Violet alias.
    let cluster = index.resolve_dirty(
        &db.library,
        &policy,
        &[SourceItemKey::from_raw(3)],
        &[],
        false,
    );
    assert!(!cluster.scope.full);
    let ids = [3, 4].map(SourceItemKey::from_raw);
    assert_eq!(cluster.scope.items, ids);
    let full = crate::resolve(&db.library, &policy);
    assert_eq!(cluster.resolution.items, full.items[2..4]);
    let binding = full.items[3].decision.as_ref().unwrap();
    assert_eq!(binding.method, Method::TagsDuration);
    assert_eq!(
        binding.penalties.unwrap().artist.to_bits(),
        0.0f64.to_bits()
    );
    let sim = index.slice_for_simulation(&db.library, &policy, &ids[..1], &[], &[], |_| {});
    assert_eq!(sim.scope.items, ids);
    assert_eq!(sim.after.items, full.items[2..4]);
}

#[test]
fn title_candidates_score_the_album_after_disc_inference() {
    // 1. Policy 3 strips "Disc 1" / "Disc 2" before scoring album penalty.
    let mut d1 = item(
        1,
        "r/f1",
        "Pulse",
        "Moss",
        "Field Disc 1",
        Some("AA One"),
        1,
    );
    let mut d2 = item(
        2,
        "r/f2",
        "Pulse",
        "Moss",
        "Field Disc 2",
        Some("AA Two"),
        1,
    );
    d1.facts.duration_ms = Some(200_000);
    d2.facts.duration_ms = Some(216_000); // 16s apart -> needs_review only with stripped album
    let mut db = padded(vec![d1, d2]);
    let policy = Policy::current();
    let index = seeded(&mut db, &policy);
    let cluster = index.resolve_dirty(
        &db.library,
        &policy,
        &[SourceItemKey::from_raw(2)],
        &[],
        false,
    );
    assert!(!cluster.scope.full);
    assert!(
        cluster.scope.items.contains(&SourceItemKey::from_raw(1)),
        "disc-stripped same-album title peer must be coupled"
    );
    let full = crate::catalog::resolve(&db.library, &policy);
    assert_eq!(cluster.resolution.items, full.items[..2]);
    let decision = full.items[1].decision.as_ref().unwrap();
    assert!(decision.needs_review);
    let penalties = decision.evidence.candidates[0].penalties.unwrap();
    assert_eq!(penalties.album.to_bits(), 0.0f64.to_bits());
}

#[test]
fn reindex_retains_alias_and_core_neighbors_after_retag() {
    let mut db = padded(vec![
        item(1, "r/x", "Old Name", "Solo", "Solo A", Some("Solo"), 1),
        item(2, "r/y", "Alias Name", "Other", "Solo B", Some("Other"), 1),
        item(
            3,
            "r/z",
            "Old Name (Blue)",
            "Third",
            "Solo C",
            Some("Third"),
            1,
        ),
    ]);
    db.library
        .aliases
        .push((Kind::Recording, "old name".into(), "alias name".into()));
    let policy = Policy::current();
    let mut index = seeded(&mut db, &policy);
    let ids = [1, 2, 3].map(SourceItemKey::from_raw);
    let recs: HashSet<_> = db.library.items[..3]
        .iter()
        .map(|i| i.current.unwrap().recording)
        .collect();
    assert_eq!(recs.len(), 3);
    db.library.items[0].facts.title = Some("Unrelated".to_owned());
    assert_eq!(
        index.reindex_items(&db.library, &policy, &ids[..1]),
        ids[1..]
    );
}

fn padded(items: Vec<Item>) -> SimDb {
    let mut db = SimDb::new(items);
    for id in 50..64 {
        let name = format!("Spare {id}");
        db.library
            .items
            .push(item(id, &name, &name, &name, &name, Some(&name), 1));
    }
    db
}

fn seeded(db: &mut SimDb, policy: &Policy) -> ClusterIndex {
    let mut index = ClusterIndex::from_coupling(&db.library, policy);
    let first = index.resolve_dirty(&db.library, policy, &[], &[], false);
    assert!(first.scope.full);
    db.apply(&first.resolution);
    index.apply_committed(&db.library, policy, &first.scope, first.commit_state, &[]);
    index
}

fn check_edit(
    db: &mut SimDb,
    index: &mut ClusterIndex,
    seeds: &[SourceItemKey],
    edit: impl Fn(&mut Library),
) -> DirtyScope {
    let policy = Policy::current();
    let before = crate::resolve(&db.library, &policy);
    let before_rows = db.clone().apply(&before);
    let mut after_db = db.clone();
    edit(&mut after_db.library);
    let probes: Vec<_> = after_db
        .library
        .items
        .iter()
        .filter(|i| seeds.contains(&i.id))
        .cloned()
        .collect();
    let sim = index.slice_for_simulation(&db.library, &policy, seeds, &probes, &[], &edit);
    let after = crate::resolve(&after_db.library, &policy);
    let after_rows = after_db.clone().apply(&after);
    assert_parity(
        &before_rows,
        &before_rows,
        &db.clone().apply(&sim.before),
        &sim.scope,
    );
    assert_parity(
        &before_rows,
        &after_rows,
        &after_db.clone().apply(&sim.after),
        &sim.scope,
    );
    let touched = seeds.iter().copied().collect();
    assert_eq!(
        crate::values::preview_resolutions(&sim.before, &sim.after, &touched),
        crate::values::preview_between(&db.library, &after_db.library, &touched, &policy)
    );
    db.library = after_db.library;
    let mut dirty = seeds.to_vec();
    dirty.extend(index.reindex_items(&db.library, &policy, seeds));
    let result = index.resolve_dirty(&db.library, &policy, &dirty, &[], false);
    assert_eq!(result.scope.full, sim.scope.full);
    let scoped_rows = db.apply(&result.resolution);
    assert_parity(&before_rows, &after_rows, &scoped_rows, &result.scope);
    index.apply_committed(
        &db.library,
        &policy,
        &result.scope,
        result.commit_state,
        &[],
    );
    result.scope
}

#[test]
fn successive_curation_edits_match_every_projected_row_and_decision() {
    let mut db = padded(vec![
        item(1, "a", "Chime", "Teal", "Field Disc 1", Some("Teal"), 1),
        item(2, "b", "Chime", "Teal", "Field Disc 2", Some("Teal"), 1),
        item(3, "c", "Echo", "Silt", "Cloud", None, 1),
        item(4, "c", "Glow", "Ochre", "Cloud", None, 2),
    ]);
    db.library.items[1].facts.duration_ms = Some(210_000);
    let mut index = seeded(&mut db, &Policy::current());
    let ids = [1, 2, 3, 4].map(SourceItemKey::from_raw);
    let release = |db: &SimDb, i: usize| {
        db.library.appearances[&db.library.items[i].current.unwrap().appearance.unwrap()]
            .1
            .unwrap()
    };
    let one = release(&db, 0);
    let two = release(&db, 2);
    let join = crate::library::Join {
        album: "invented-group".into(),
        releases: vec![one, two],
        groups: vec![
            db.library.releases[&one].group,
            db.library.releases[&two].group,
        ],
    };
    let rec = db.library.items[0].current.unwrap().recording;
    let steps = [
        check_edit(&mut db, &mut index, &ids, |l| {
            l.answer_joins.push(join.clone())
        }),
        check_edit(&mut db, &mut index, &ids, |l| l.answer_joins.clear()),
        check_edit(&mut db, &mut index, &ids[..2], |l| {
            l.noes.apart.push((vec![ids[0]], vec![ids[1]]));
        }),
        check_edit(&mut db, &mut index, &ids[..2], |l| {
            l.exclusions.insert((ids[1], rec));
        }),
        check_edit(&mut db, &mut index, &ids[..2], |l| {
            l.exclusions.clear();
            l.noes.apart.clear();
            l.items
                .iter_mut()
                .find(|i| i.id == ids[1])
                .unwrap()
                .facts
                .album = Some("Cloud".into());
        }),
    ];
    assert!(steps.iter().all(|scope| !scope.full));
}

#[test]
fn diagnostic_only_title_peers_survive_a_single_file_retag() {
    let mut db = padded(vec![
        item(1, "a", "Loop", "One", "Day", Some("One"), 1),
        item(2, "b", "Loop", "Unrelated", "Night", Some("Unrelated"), 1),
        item(3, "c", "Loop", "Another", "Orbit", Some("Another"), 1),
    ]);
    db.library.items[1].facts.duration_ms = Some(400_000);
    db.library.items[2].facts.duration_ms = Some(600_000);
    let mut index = seeded(&mut db, &Policy::current());
    let full = crate::resolve(&db.library, &Policy::current());
    let decision = full.items[2].decision.as_ref().unwrap();
    assert_eq!(decision.method, Method::New);
    assert!(!decision.needs_review);
    assert_eq!(decision.evidence.candidates.len(), 2);
    assert!(decision.runner_up_gap.is_some());
    let ids = [1, 2, 3].map(SourceItemKey::from_raw);
    let scope = check_edit(&mut db, &mut index, &ids[..1], |l| {
        l.items
            .iter_mut()
            .find(|i| i.id == ids[0])
            .unwrap()
            .facts
            .title = Some("Spiral".into());
    });
    assert_eq!(scope.items, ids);
}

#[test]
fn artist_credit_sort_and_merge_share_display_without_joining_album_scopes() {
    let mut db = padded(vec![
        item(1, "a", "Silver", "Fern Vale", "A", Some("Fern Vale"), 1),
        item(2, "b", "Green", "Vale Fern", "B", Some("Vale Fern"), 1),
        item(3, "c", "Blue", "FERN VALE", "C", Some("FERN VALE"), 1),
        item(4, "d", "Dawn", "Pool", "D", Some("Pool"), 1),
    ]);
    let facts = &mut db.library.items[0].facts;
    facts.artist_mbids.push("fern-id".into());
    facts.album_artist_mbids.push("fern-id".into());
    facts.artist_sort = Some("Vale Fern".into());
    // One track credits two artists; the album still credits the first artist.
    db.library.items[3].facts.artist = vec!["Pool".into(), "Fern Vale".into()];
    let mut index = seeded(&mut db, &Policy::current());
    let ids = [1, 2, 3, 4].map(SourceItemKey::from_raw);
    let first = crate::resolve(&db.library, &Policy::current());
    let fern = first
        .artists
        .iter()
        .find(|a| a.mbid.as_deref() == Some("fern-id"))
        .unwrap();
    assert_eq!(fern.sort_name, "Vale Fern");
    for i in [1, 2] {
        let app = first
            .appearances
            .iter()
            .find(|a| Some(a.r) == first.items[i].appearance)
            .unwrap();
        let artist = first.credits[app.credit.unwrap()].names[0].0;
        assert_eq!(&first.artists[artist], fern);
    }
    let scope = check_edit(&mut db, &mut index, &ids[2..3], |l| {
        let f = &mut l.items.iter_mut().find(|i| i.id == ids[2]).unwrap().facts;
        f.artist = vec!["Fern VALE".into()];
    });
    assert_eq!(scope.items, &ids[2..3]);
    let artist_row = |key: &str| {
        db.library
            .artist_keys
            .iter()
            .find(|e| e.value == key)
            .unwrap()
            .artist
    };
    let (pool, fern) = (artist_row("pool"), artist_row("fern-id"));
    let scope = check_edit(&mut db, &mut index, &[ids[0], ids[3]], |l| {
        l.artist_merges.insert(pool, fern);
    });
    assert_eq!(scope.items, [ids[0], ids[3]]);
}

#[test]
fn interleaved_alias_teacher_is_visible_only_to_later_items() {
    let mut db = padded(vec![
        item(1, "a", "Wake", "Amber", "Sun", Some("Amber"), 1),
        item(2, "b", "Wake", "Violet", "Dune", Some("Violet"), 1),
        item(3, "c", "Teach", "Amber", "Reed", Some("Amber"), 1),
        item(4, "d", "Teach", "Violet", "Bank", Some("Violet"), 1),
        item(5, "e", "Drift", "Amber", "Arc", Some("Amber"), 1),
        item(6, "f", "Drift", "Violet", "Rim", Some("Violet"), 1),
    ]);
    db.library.items[3].audio = db.library.items[2].audio;
    for i in [0, 1, 4, 5] {
        db.library.items[i].facts.release_group_mbid = Some("collection-id".into());
        db.library.items[i].facts.duration_ms = Some(200_000);
    }
    let policy = Policy::current();
    let mut index = seeded(&mut db, &policy);
    let ids = [1, 2, 5, 6].map(SourceItemKey::from_raw);
    let cluster = index.resolve_dirty(&db.library, &policy, &ids[..1], &[], false);
    assert_eq!(cluster.scope.items, ids);
    let out = &cluster.resolution.items;
    assert_eq!(out[1].decision.as_ref().unwrap().method, Method::New);
    assert_eq!(
        out[3].decision.as_ref().unwrap().method,
        Method::TagsDuration
    );
    let full = crate::resolve(&db.library, &policy);
    for row in out {
        assert!(full.items.contains(row));
    }
    let scope = check_edit(&mut db, &mut index, &ids[..1], |l| {
        l.items
            .iter_mut()
            .find(|i| i.id == ids[0])
            .unwrap()
            .facts
            .track = Some(2);
    });
    assert_eq!(scope.items, ids);
    let teacher = SourceItemKey::from_raw(4);
    let scope = check_edit(&mut db, &mut index, &[teacher], |l| {
        l.items.iter_mut().find(|i| i.id == teacher).unwrap().audio =
            Some(AudioAssetKey::from_raw(4));
    });
    assert!(scope.full);
    let full = crate::resolve(&db.library, &policy);
    assert_eq!(full.items[5].decision.as_ref().unwrap().method, Method::New);
}

#[test]
fn inserted_scan_fact_preserves_external_artist_order() {
    let mut db = padded(vec![
        item(1, "a", "Linen", "Slate", "Sill", Some("Slate"), 1),
        item(2, "b", "Twill", "SLATE", "Loft", Some("SLATE"), 1),
    ]);
    let policy = Policy::current();
    let mut index = seeded(&mut db, &policy);
    let before = db.clone().apply(&crate::resolve(&db.library, &policy));
    let mut new = item(3, "c", "Hem", "slate", "Weft", Some("slate"), 1);
    new.first_seen_ms = 0;
    let id = new.id;
    db.library.items.insert(0, new);
    index.refresh_positions(&db.library);
    let mut seeds = vec![id];
    seeds.extend(index.reindex_items(&db.library, &policy, &[id]));
    let scoped = index.resolve_dirty(&db.library, &policy, &seeds, &[], false);
    assert_eq!(scoped.scope.items, [id]);
    let full = crate::resolve(&db.library, &policy);
    let slate = scoped
        .resolution
        .artists
        .iter()
        .find(|a| a.match_name == "slate")
        .unwrap();
    assert_eq!(slate.name, "slate");
    assert_parity(
        &before,
        &db.clone().apply(&full),
        &db.clone().apply(&scoped.resolution),
        &scoped.scope,
    );
}

#[test]
fn renamed_mbid_credit_that_reassigns_an_external_artist_requires_a_full_pass() {
    let mut db = padded(vec![
        item(1, "a", "Silver", "Fern", "Sill", Some("Fern"), 1),
        item(2, "b", "Green", "Fern", "Loft", Some("Fern"), 1),
    ]);
    db.library.items[0]
        .facts
        .artist_mbids
        .push("fern-id".into());
    db.library.items[0]
        .facts
        .album_artist_mbids
        .push("fern-id".into());
    let mut index = seeded(&mut db, &Policy::current());
    let id = db.library.items[0].id;
    let scope = check_edit(&mut db, &mut index, &[id], |l| {
        let facts = &mut l.items.iter_mut().find(|i| i.id == id).unwrap().facts;
        facts.artist = vec!["Rush".into()];
        facts.album_artist = facts.artist.clone();
    });
    assert!(scope.full);
    assert!(
        db.library
            .artist_keys
            .iter()
            .any(|k| k.kind == ArtistKeyKind::Name && k.value == "fern")
    );
}
