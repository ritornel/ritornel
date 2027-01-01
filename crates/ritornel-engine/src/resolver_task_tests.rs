use ritornel_contract::ProposalId;
use ritornel_domain::library::Kind;
use ritornel_store::{InvalidationSet, WriteScope};

use crate::scan_tests::Rig;
use crate::testing::scan_on_disk;
use crate::{Error, Id, JobState, ScanSettings, WriteRequest};

fn req(method: &'static str) -> WriteRequest {
    WriteRequest {
        method,
        command: None,
        client: None,
    }
}

fn decision_request(method: &'static str) -> ritornel_store::ScopedWriteRequest {
    req(method).scoped(WriteScope::CurationOnly, InvalidationSet::NONE)
}

fn two_album_rig() -> (Rig, Id, Id) {
    let mut rig = Rig::new();
    rig.put("AlbumA/01.flac", "a.flac");
    rig.put("AlbumB/01.flac", "b.no-artist.flac");
    rig.scan();
    let ids: Vec<(String, Id)> = rig
        .library
        .read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT coalesce(display_title, ''), public_uuid
                 FROM release ORDER BY id ASC",
            )?;
            Ok(stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, Id::from_bytes(r.get(1)?)))
                })?
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(ids.len(), 2);
    (rig, ids[0].1, ids[1].1)
}

#[test]
fn metadata_edit_projects_via_resident_resolver_and_matches_fresh_resolve() {
    let (rig, rel_a, _) = two_album_rig();
    let edit = rig
        .library
        .set_metadata_edit(
            req("edit.set"),
            Kind::Release,
            rel_a,
            "album",
            "Edited Album A",
        )
        .unwrap();
    assert!(edit.projected);
    let wm = rig.library.read(crate::resolver_task::watermarks).unwrap();
    assert_eq!(wm.projected_catalog_rev, wm.catalog_rev);
    assert_eq!(edit.projected_catalog_revision, wm.catalog_rev);
    assert_eq!(
        rig.one("SELECT display_title FROM release ORDER BY id ASC LIMIT 1"),
        "Edited Album A"
    );
    assert!(
        rig.library.plan().unwrap().is_none(),
        "resident projection diverged from fresh full resolve"
    );
}

#[test]
fn failed_projection_returns_projected_false_and_catch_up_completes_it() {
    let (rig, rel_a, _) = two_album_rig();
    let wm_before = rig.library.read(crate::resolver_task::watermarks).unwrap();
    rig.library.fail_next_catalog_projections(1);
    let edit = rig
        .library
        .set_metadata_edit(
            req("edit.set"),
            Kind::Release,
            rel_a,
            "album",
            "Deferred Album A",
        )
        .unwrap();
    assert!(!edit.projected);
    let wm_after = rig.library.read(crate::resolver_task::watermarks).unwrap();
    assert!(wm_after.catalog_rev > wm_before.catalog_rev);
    assert!(wm_after.projected_catalog_rev < wm_after.catalog_rev);

    let caught = rig.library.catch_up_catalog().unwrap();
    assert!(caught.projected);
    let wm_caught = rig.library.read(crate::resolver_task::watermarks).unwrap();
    assert_eq!(wm_caught.projected_catalog_rev, wm_caught.catalog_rev);
    assert_eq!(
        rig.one("SELECT display_title FROM release ORDER BY id ASC LIMIT 1"),
        "Deferred Album A"
    );
}

#[test]
fn shutdown_mid_wait_returns_projected_false_with_durable_decision_intact() {
    let (rig, rel_a, _) = two_album_rig();
    let (entered, release) = rig.library.install_catalog_pause_gate();
    let outcome = std::thread::scope(|s| {
        let worker = s.spawn(|| {
            rig.library.set_metadata_edit(
                req("edit.set"),
                Kind::Release,
                rel_a,
                "album",
                "Paused Album A",
            )
        });
        entered.recv().expect("resolver entered pause gate");
        let stopper = s.spawn(|| rig.library.stop_resolver());
        let out = worker.join().unwrap().unwrap();
        let _ = release.send(());
        stopper.join().unwrap();
        out
    });
    assert!(!outcome.projected);
    let wm = rig.library.read(crate::resolver_task::watermarks).unwrap();
    assert!(wm.catalog_rev > wm.projected_catalog_rev);
}

#[test]
fn listen_only_write_does_not_stale_plan_while_catalog_write_does() {
    let mut rig = Rig::new();
    rig.put("AlbumA/01.flac", "a.flac");
    let source = rig.main.clone();
    let cut = rig.try_scan(
        &source,
        ScanSettings {
            fail_after_step: Some(1),
            ..ScanSettings::default()
        },
    );
    assert!(matches!(cut, Err(Error::FailPoint)));
    let plan = rig.library.plan().unwrap().unwrap();

    // Advance `rev` without advancing `catalog_revision` (like a listen write).
    let scoped = req("test.listenOnly").scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    rig.library.write(scoped, |_| Ok(String::new())).unwrap();
    let wm_after_listen = rig.library.read(crate::resolver_task::watermarks).unwrap();
    assert!(wm_after_listen.rev > wm_after_listen.catalog_rev);
    assert!(rig.library.apply_plan(req("test.apply"), plan).is_ok());

    let job = rig.server.jobs(1).unwrap().remove(0);
    rig.server
        .finish_job(job.id, JobState::Canceled, None)
        .unwrap();

    // Now bump `catalog_revision` after computing a plan -> `PlanStale`.
    rig.put("AlbumB/01.flac", "b.compilation.flac");
    let cut = rig.try_scan(
        &source,
        ScanSettings {
            fail_after_step: Some(1),
            ..ScanSettings::default()
        },
    );
    assert!(matches!(cut, Err(Error::FailPoint)));
    let plan = rig.library.plan().unwrap().unwrap();
    let scoped = req("test.catalogBump").scoped(WriteScope::Arbitrary, InvalidationSet::NONE);
    rig.library
        .write(scoped, |write| {
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    let stale = rig.library.apply_plan(req("test.applyStale"), plan);
    assert!(matches!(stale, Err(Error::PlanStale)), "{stale:?}");
}

#[test]
fn listen_only_write_preserves_evidence_cache_and_bumps_revision() {
    let (rig, rel_a, _) = two_album_rig();
    let (rev_before, cache_before) = rig.library.evidence_snapshot().unwrap();
    let scoped = req("test.listenOnly").scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    rig.library.write(scoped, |_| Ok(String::new())).unwrap();
    let (rev_after, cache_after) = rig.library.evidence_snapshot().unwrap();
    assert!(rev_after > rev_before);
    assert!(
        std::sync::Arc::ptr_eq(&cache_before, &cache_after),
        "listen-only write must not invalidate evidence cache"
    );
    rig.library
        .set_metadata_edit(req("edit.set"), Kind::Release, rel_a, "album", "Edited")
        .unwrap();
    let (rev_edit, cache_edit) = rig.library.evidence_snapshot().unwrap();
    assert!(rev_edit > rev_after);
    assert!(
        !std::sync::Arc::ptr_eq(&cache_after, &cache_edit),
        "catalog edit must refresh evidence cache"
    );
}

pub(crate) fn projected_catalog_dump(store: &crate::LibraryStore) -> Vec<(String, Vec<String>)> {
    let queries: &[(&str, &str)] = &[
        (
            "artist",
            "SELECT id, coalesce(display_name,''), coalesce(display_sort_name,''),
                    coalesce(match_name,''), listed, coalesce(filed_name,'')
             FROM artist ORDER BY id",
        ),
        (
            "artist_key",
            "SELECT key_kind, key_value, artist_id, coalesce(normalizer_version, -1)
             FROM artist_key ORDER BY key_kind, key_value, artist_id",
        ),
        (
            "recording",
            "SELECT id, coalesce(display_title,''), coalesce(display_artist_credit_id, -1)
             FROM recording ORDER BY id",
        ),
        (
            "release_group",
            "SELECT id, coalesce(display_primary_type,''), display_secondary_types_json,
                    coalesce(display_first_date,''), coalesce(display_first_year, -1),
                    coalesce(display_release_id, -1), coalesce(presentation,'')
             FROM release_group ORDER BY id",
        ),
        (
            "release",
            "SELECT id, release_group_id, coalesce(display_title,''),
                    coalesce(display_artist_credit_id, -1), coalesce(display_date,''),
                    coalesce(display_year, -1), coalesce(display_image_id, -1),
                    coalesce(tile_key, -1), listed, coalesce(filed_artist,''),
                    coalesce(filed_title,''), coalesce(plain_title,''),
                    coalesce(sort_year, -1), coalesce(added_at_ms, -1), coalesce(plays, -1)
             FROM release ORDER BY id",
        ),
        (
            "track",
            "SELECT id, recording_id, coalesce(release_id, -1), coalesce(display_title,''),
                    coalesce(display_artist_credit_id, -1), coalesce(display_disc_number, -1),
                    coalesce(display_track_number, -1), coalesce(display_duration_ms, -1),
                    coalesce(display_added_at_ms, -1), listed, coalesce(filed_title,''),
                    coalesce(filed_album_artist,''), coalesce(album_year, -1),
                    coalesce(album_title,''), coalesce(plays, -1)
             FROM track ORDER BY id",
        ),
        (
            "placement",
            "SELECT a.source_item_id, a.recording_id, coalesce(a.track_id, -1),
                    a.method, a.needs_review
             FROM placement a
             ORDER BY a.source_item_id",
        ),
        (
            "entity_successor",
            "SELECT entity_id, successor_id FROM entity_successor ORDER BY entity_id",
        ),
        (
            "artist_tile_shelf",
            "SELECT artist_id, shelf, coalesce(year, -1), filed_title, tile_key
             FROM artist_tile_shelf ORDER BY artist_id, tile_key",
        ),
        (
            "search_text",
            "SELECT rowid, coalesce(title,''), coalesce(artist,''), coalesce(album,'')
             FROM search_text ORDER BY rowid",
        ),
    ];
    store
        .read(|conn| {
            let mut out = Vec::with_capacity(queries.len());
            for &(name, sql) in queries {
                let mut stmt = conn.prepare(sql)?;
                let cols = stmt.column_count();
                let rows = stmt
                    .query_map([], |r| {
                        let mut parts = Vec::with_capacity(cols);
                        for c in 0..cols {
                            let v = match r.get_ref(c)? {
                                rusqlite::types::ValueRef::Null => String::new(),
                                rusqlite::types::ValueRef::Integer(i) => i.to_string(),
                                rusqlite::types::ValueRef::Real(f) => f.to_string(),
                                rusqlite::types::ValueRef::Text(t) => {
                                    String::from_utf8_lossy(t).into_owned()
                                }
                                rusqlite::types::ValueRef::Blob(b) => format!("{b:?}"),
                            };
                            parts.push(v);
                        }
                        Ok(parts.join("|"))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                out.push((name.to_owned(), rows));
            }
            Ok(out)
        })
        .unwrap()
}

fn seed_disc_replies_for_invented(store: &crate::LibraryStore, pairs: usize) {
    use std::collections::BTreeMap;

    use ritornel_contract::DiscsParams;

    type FolderKey = (i64, String);
    type SnappedTrack = (i64, u32, u64);
    type FolderRow = (i64, String, Vec<SnappedTrack>);
    type FolderAccum = (bool, Vec<(i64, u64)>);

    // Attach synthetic EAC rip logs to lossless 44.1 kHz single-disc folders
    // (snapping their audio_asset durations to exact 40 ms = 3-sector CD frames)
    // so `discs()` lays them out cleanly and `keep_replies()` generates real
    // album/edition proposals.
    let folder_tracks: Vec<FolderRow> = store
        .read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT si.source_id, si.provider_key, aa.id,
                        aa.lossless, aa.sample_rate_hz, aa.channel_layout, aa.duration_ms
                 FROM source_item si
                 JOIN source_item_revision sr ON sr.id = si.current_revision_id
                 JOIN audio_asset aa ON aa.id = sr.audio_asset_id
                 WHERE si.item_kind = 'file' AND si.retired_at_ms IS NULL
                 ORDER BY si.source_id, si.provider_key",
            )?;
            let mut by_folder: BTreeMap<FolderKey, FolderAccum> = BTreeMap::new();
            for row in stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, bool>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                ))
            })? {
                let (src, path, asset_id, lossless, rate, ch, dur_ms) = row?;
                let folder = crate::walk::folder_of(&path).to_owned();
                if folder.is_empty() {
                    continue;
                }
                let entry = by_folder.entry((src, folder)).or_insert((true, Vec::new()));
                let ok = lossless
                    && rate == Some(44_100)
                    && ch.as_deref() == Some("stereo")
                    && dur_ms.is_some_and(|d| d >= 4_000);
                if !ok {
                    entry.0 = false;
                    continue;
                }
                let snapped_ms = (dur_ms.unwrap() / 40) * 40;
                entry.1.push((asset_id, snapped_ms as u64));
            }
            Ok(by_folder
                .into_iter()
                .filter(|(_, (ok, tracks))| *ok && (3..=16).contains(&tracks.len()))
                .take(pairs * 2)
                .map(|((src, folder), (_, tracks))| {
                    let rows = tracks
                        .into_iter()
                        .enumerate()
                        .map(|(i, (aid, ms))| (aid, (i + 1) as u32, ms))
                        .collect();
                    (src, folder, rows)
                })
                .collect())
        })
        .unwrap();
    assert!(
        folder_tracks.len() >= 4,
        "expected lossless 44.1 kHz folders in invented library"
    );
    let scoped = req("test.seedSidecars").scoped(WriteScope::Arbitrary, InvalidationSet::NONE);
    store
        .write(scoped, move |write| {
            let conn = write.connection();
            let rev = write.rev();
            for (src, folder, tracks) in folder_tracks {
                let mut text = String::from(
                    "Exact Audio Copy V1.6\n\n     Track |   Start  |  Length  \
                     | Start sector | End sector\n",
                );
                let mut start = 0u64;
                for (asset_id, n, ms) in tracks {
                    conn.execute(
                        "UPDATE audio_asset SET duration_ms = ?1 WHERE id = ?2",
                        rusqlite::params![ms as i64, asset_id],
                    )?;
                    let len = ritornel_domain::layout::sectors(ms, 44_100, 2, true).unwrap();
                    text.push_str(&format!(
                        "        {n}  |  0:00.00 |  0:01.00 |    {start}    |   {}   \n",
                        start + len - 1
                    ));
                    start += len;
                }
                let bytes = text.as_bytes();
                let hash = blake3::hash(bytes);
                let rel_path = format!("{folder}/rip.log");
                conn.execute(
                    "INSERT INTO sidecar
                       (source_id, rel_path, size_bytes, mtime_ms, first_seen_at_ms, rev,
                        current, content_hash, content_zstd, observed_at_ms,
                        content_rev)
                     VALUES (?1, ?2, ?3, 1000, 1000, ?4,
                             1, ?5, zstd_compress(?6), 1000, ?4)",
                    (
                        src,
                        rel_path,
                        bytes.len() as i64,
                        rev,
                        hash.as_bytes(),
                        bytes,
                    ),
                )?;
            }
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    let _ = store.catch_up_catalog().unwrap();

    let discs = store.discs(&DiscsParams::default()).unwrap().discs;
    let single_discs: Vec<_> = discs
        .into_iter()
        .filter(|d| d.matched && !d.provisional && d.tracks >= 2 && !d.folder.is_empty())
        .collect();
    let mut replies = Vec::new();
    for (pair_idx, chunk) in single_discs
        .as_chunks::<2>()
        .0
        .iter()
        .take(pairs)
        .enumerate()
    {
        let rg_id = format!("00000000-0000-4000-8000-{:012x}", 0x1000 + pair_idx);
        let rel_id = format!("00000000-0000-4000-8000-{:012x}", 0x2000 + pair_idx);
        let art_id = format!("00000000-0000-4000-8000-{:012x}", 0x3000 + pair_idx);
        let media_json = |pos: usize, disc: &ritornel_contract::Disc| {
            let tracks: Vec<_> = (1..=disc.tracks)
                .map(|n| {
                    serde_json::json!({
                        "position": n,
                        "number": n.to_string(),
                        "title": format!("Paired Track {n}"),
                        "length": 180_000,
                        "recording": {
                            "id": format!(
                                "00000000-0000-4000-8000-{:012x}",
                                0x4000 + pair_idx * 100 + pos * 40 + n as usize
                            ),
                            "title": format!("Paired Track {n}"),
                            "length": 180_000
                        }
                    })
                })
                .collect();
            serde_json::json!({
                "position": pos,
                "format": "CD",
                "track-count": disc.tracks,
                "discs": [{
                    "id": disc.disc_id,
                    "sectors": 1000,
                    "offsets": [150]
                }],
                "tracks": tracks
            })
        };
        let media = vec![media_json(1, &chunk[0]), media_json(2, &chunk[1])];
        let title = format!("Paired Deluxe {pair_idx}");
        let artist = format!("Paired Artist {pair_idx}");
        for disc in chunk {
            let body = serde_json::json!({
                "id": disc.disc_id,
                "sectors": 1000,
                "offset-count": disc.tracks,
                "offsets": [150],
                "releases": [{
                    "id": rel_id,
                    "title": title,
                    "status": "Official",
                    "date": "2018-05-01",
                    "country": "XE",
                    "artist-credit": [{
                        "name": artist,
                        "joinphrase": "",
                        "artist": {
                            "id": art_id,
                            "name": artist,
                            "sort-name": artist
                        }
                    }],
                    "release-group": {
                        "id": rg_id,
                        "title": title,
                        "primary-type": "Album",
                        "secondary-types": [],
                        "first-release-date": "2018-05-01",
                        "artist-credit": [{
                            "name": artist,
                            "joinphrase": "",
                            "artist": {
                                "id": art_id,
                                "name": artist,
                                "sort-name": artist
                            }
                        }]
                    },
                    "media": media
                }]
            });
            replies.push(crate::KeptReply {
                key: disc.disc_id.clone(),
                status: 200,
                body: body.to_string(),
            });
        }
    }
    assert!(!replies.is_empty(), "expected invented discs for proposals");
    store
        .keep_replies(
            req("lookup.keep"),
            crate::Asked {
                catalog: "musicbrainz",
                kind: "disc",
                includes: "artist-credits+release-groups+recordings",
            },
            replies,
            vec![],
            |_, _| String::new(),
        )
        .unwrap();
}

fn invented_test_store(albums: usize) -> (crate::testing::Scratch, crate::LibraryStore) {
    use std::sync::Arc;

    let scratch = crate::testing::Scratch::new();
    let clock: Arc<dyn crate::Clock> = Arc::new(crate::SystemClock);
    let entropy: Arc<dyn crate::Entropy> = Arc::new(crate::OsEntropy);
    let servers = crate::ServerStore::open(
        &scratch.path().join("server.db"),
        Arc::clone(&clock),
        Arc::clone(&entropy),
    )
    .unwrap();
    let (identity, _) = servers.ensure_identity("slice1-hub").unwrap();
    let (store, _) = crate::LibraryStore::create(
        &scratch.path().join("library.db"),
        &identity,
        req("library.create"),
        |_| String::new(),
        Arc::clone(&clock),
        Arc::clone(&entropy),
    )
    .unwrap();
    let invented = crate::invent::seed(
        &store,
        &servers,
        &crate::invent::Plan {
            albums,
            seed: 11,
            root: scratch.path().join("root"),
            now_ms: clock.now_ms(),
            cover_sides: (8, 8),
        },
        |_, _| {},
    )
    .unwrap();
    assert!(invented.tracks > 0);
    store.resolve(req("test.hydrate")).unwrap();
    (scratch, store)
}

#[test]
fn invented_library_rebuilds_facts_from_payload_and_projects_edits() {
    let (_scratch, store) = invented_test_store(24);
    let before_drop = projected_catalog_dump(&store);
    let orig_facts: i64 = store
        .read(|c| Ok(c.query_row("SELECT count(*) FROM source_item_facts", [], |r| r.get(0))?))
        .unwrap();
    assert!(orig_facts > 100);

    // Rebuild the facts from the durable scan payloads.
    let scoped = req("test.dropFacts").scoped(WriteScope::Arbitrary, InvalidationSet::NONE);
    store
        .write(scoped, |write| {
            write
                .connection()
                .execute("DELETE FROM source_item_facts", [])?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.needs_resolving().unwrap());
    let caught = store.catch_up_catalog().unwrap();
    assert!(caught.projected);
    assert!(!store.needs_resolving().unwrap());
    let rebuilt_facts: i64 = store
        .read(|c| Ok(c.query_row("SELECT count(*) FROM source_item_facts", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(rebuilt_facts, orig_facts);
    assert_eq!(before_drop, projected_catalog_dump(&store));

    // Edit via resident ResolverTask and verify full parity + rebuild_display identity.
    let rel_id: Id = store
        .read(|c| {
            Ok(Id::from_bytes(c.query_row(
                "SELECT public_uuid FROM release ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )?))
        })
        .unwrap();
    let edit = store
        .set_metadata_edit(req("edit.set"), Kind::Release, rel_id, "album", "Rebuilt")
        .unwrap();
    assert!(edit.projected);
    assert!(store.plan().unwrap().is_none());
    let before_rebuild = projected_catalog_dump(&store);
    store.rebuild_display(req("test.rebuild")).unwrap();
    assert_eq!(before_rebuild, projected_catalog_dump(&store));
}

#[test]
fn worker_panic_recovers_without_hanging_explicit_resolve() {
    let (rig, rel_a, _) = two_album_rig();
    rig.library
        .on_next_catalog_projection(|| panic!("injected resolver worker panic"));
    let err = rig.library.resolve(req("test.panic"));
    assert!(
        matches!(err, Err(Error::WriterPanicked)),
        "expected WriterPanicked, got {err:?}"
    );
    // Worker stayed alive and reset resident state cleanly: subsequent writes & resolves work.
    let edit = rig
        .library
        .set_metadata_edit(
            req("edit.afterPanic"),
            Kind::Release,
            rel_a,
            "album",
            "After Panic",
        )
        .unwrap();
    assert!(edit.projected);
    assert_eq!(
        rig.one("SELECT display_title FROM release ORDER BY id ASC LIMIT 1"),
        "After Panic"
    );
    assert!(rig.library.resolve(req("test.resolveAfterPanic")).is_ok());
}

#[test]
fn concurrent_decline_during_projection_is_not_skipped() {
    let (_scratch, store) = invented_test_store(24);
    seed_disc_replies_for_invented(&store, 4);
    let props = store.curation_list(true).unwrap();
    assert!(!props.proposals.is_empty());
    let prop = props.proposals[0].clone();
    let cand = prop.candidates[0].clone();
    let (_, detail) = store.proposal(prop.proposal_id.into()).unwrap();
    let mut items: Vec<i64> = store
        .read(|conn| {
            let mut rows = conn.prepare(
                "SELECT si.id FROM source_item si
             JOIN source src ON src.id = si.source_id
             WHERE src.name = ?1 AND si.provider_key = ?2 AND si.retired_at_ms IS NULL",
            )?;
            Ok(detail
                .files
                .iter()
                .map(|path| rows.query_row((&detail.root, path), |row| row.get(0)))
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    items.sort_unstable();

    let rel_id: Id = store
        .read(|c| {
            Ok(Id::from_bytes(c.query_row(
                "SELECT public_uuid FROM release ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )?))
        })
        .unwrap();

    let (entered, release) = store.install_post_sync_gate();
    std::thread::scope(|s| {
        let edit_thread = s.spawn(|| {
            store
                .set_metadata_edit(
                    req("edit.set"),
                    Kind::Release,
                    rel_id,
                    "album",
                    "Concurrent",
                )
                .unwrap()
        });
        entered.recv().expect("worker entered post-sync gate");
        // Commit a `decline` at r1 > synced_rev (curation-only, no catalog_revision bump)
        // while projection is in flight so commit_catalog_projection lands at r2 > r1.
        let candidate_id = cand
            .mb_release_id
            .clone()
            .unwrap_or_else(|| cand.mb_release_group_id.clone());
        let record = serde_json::json!({
            "proposalKind": prop.kind,
            "proposalId": ProposalId::from(prop.proposal_id),
            "proposalFingerprint": prop.fingerprint,
            "candidate": candidate_id,
            "items": items,
        })
        .to_string();
        store
            .write(decision_request("corrections.decline"), move |write| {
                let id = write.new_id()?;
                write.connection().execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record,
                        decided_at_ms, rev)
                     VALUES (?1, 'decline', 'actor', 'person', ?2, ?3, ?4)",
                    (id.as_bytes(), record, write.now_ms(), write.rev()),
                )?;
                Ok(String::new())
            })
            .unwrap();
        let _ = release.send(());
        let edit = edit_thread.join().unwrap();
        assert!(edit.projected);
    });

    let after = store.curation_list(true).unwrap();
    let still_offered = after.proposals.iter().any(|p| {
        p.proposal_id == prop.proposal_id
            && p.candidates.iter().any(|c| {
                c.mb_release_group_id == cand.mb_release_group_id
                    && c.mb_release_id == cand.mb_release_id
            })
    });
    assert!(
        !still_offered,
        "declined candidate must not reappear after concurrent projection commit"
    );
}

#[test]
fn confirm_rejects_stale_evidence_after_replacement_lookup_or_stop_asking() {
    use ritornel_contract::{Confirmation, DeclineParams};

    let (_scratch, store) = invented_test_store(24);
    seed_disc_replies_for_invented(&store, 4);
    let props = store.curation_list(true).unwrap();
    let prop = props
        .proposals
        .iter()
        .find(|p| p.kind == "album")
        .unwrap()
        .clone();
    let cand = prop.candidates[0].clone();

    // Issue `stop_asking` on that proposal's files: catalog_revision does NOT change,
    // yet confirming with the stale fingerprint / evidence must fail.
    store
        .decline(
            req("corrections.stopAsking"),
            DeclineParams {
                command_id: (Id::new_v7(20_000, [2; 10])).into(),
                proposal_id: prop.proposal_id,
                fingerprint: prop.fingerprint.clone(),
                mb_release_group_id: None,
                mb_release_id: None,
                stop_asking: true,
            },
            |_, _, _| String::new(),
        )
        .unwrap();
    let res = store.confirm(
        req("corrections.confirm"),
        vec![Confirmation {
            proposal_id: prop.proposal_id,
            mb_release_group_id: cand.mb_release_group_id,
            mb_release_id: cand.mb_release_id,
            fingerprint: prop.fingerprint,
        }],
        |_, _, _| String::new(),
    );
    assert!(
        matches!(res, Err(Error::NotFound(_) | Error::PlanStale)),
        "expected stale confirm rejection after stop_asking, got {res:?}"
    );
}

#[test]
fn decline_command_replay_returns_original_receipt_after_proposal_vanishes() {
    use ritornel_contract::DeclineParams;

    let (_scratch, store) = invented_test_store(24);
    seed_disc_replies_for_invented(&store, 4);
    let props = store.curation_list(true).unwrap();
    let prop = props.proposals[0].clone();
    let cand = prop.candidates[0].clone();
    let cmd_id = Id::new_v7(30_000, [3; 10]);
    let cmd_req = || WriteRequest {
        method: "corrections.decline",
        command: Some(crate::Command {
            id: cmd_id,
            fingerprint: crate::Fingerprint::of("corrections.decline", b"sole-decline"),
        }),
        client: None,
    };
    let params = DeclineParams {
        command_id: cmd_id.into(),
        proposal_id: prop.proposal_id,
        fingerprint: prop.fingerprint.clone(),
        mb_release_group_id: Some(cand.mb_release_group_id.clone()),
        mb_release_id: cand.mb_release_id.clone(),
        stop_asking: false,
    };
    let first = store
        .decline(cmd_req(), params.clone(), |rev, _, _| {
            format!("{{\"rev\":{rev}}}")
        })
        .unwrap();
    assert!(!first.replayed);
    // Proposal is now gone (sole candidate declined).
    assert!(
        !store
            .curation_list(true)
            .unwrap()
            .proposals
            .iter()
            .any(|p| p.proposal_id == prop.proposal_id)
    );
    let second = store
        .decline(cmd_req(), params, |_, _, _| String::new())
        .unwrap();
    assert!(second.replayed);
    assert_eq!(second.revision, first.revision);
    assert_eq!(second.result_json, first.result_json);
}

#[test]
fn replayed_confirm_preserves_original_catalog_revision() {
    use ritornel_contract::Confirmation;

    let (_scratch, store) = invented_test_store(24);
    seed_disc_replies_for_invented(&store, 4);
    let props = store.curation_list(true).unwrap();
    let prop = props
        .proposals
        .iter()
        .find(|p| p.kind == "album")
        .unwrap()
        .clone();
    let cand = prop.candidates[0].clone();
    let cmd_id = Id::new_v7(40_000, [4; 10]);
    let cmd_req = || WriteRequest {
        method: "corrections.confirm",
        command: Some(crate::Command {
            id: cmd_id,
            fingerprint: crate::Fingerprint::of("corrections.confirm", b"confirm-replay"),
        }),
        client: None,
    };
    let conf = vec![Confirmation {
        proposal_id: prop.proposal_id,
        mb_release_group_id: cand.mb_release_group_id,
        mb_release_id: cand.mb_release_id,
        fingerprint: prop.fingerprint,
    }];
    let first = store
        .confirm(cmd_req(), conf.clone(), |rev, _, _| {
            format!("{{\"rev\":{rev}}}")
        })
        .unwrap();
    assert!(first.projected);
    let orig_cat_rev = first.written.catalog_revision;

    // Advance catalog_revision with a later edit.
    let rel_id: Id = store
        .read(|c| {
            Ok(Id::from_bytes(c.query_row(
                "SELECT public_uuid FROM release ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )?))
        })
        .unwrap();
    let later = store
        .set_metadata_edit(req("edit.later"), Kind::Release, rel_id, "album", "Later")
        .unwrap();
    assert!(later.written.catalog_revision > orig_cat_rev);

    let replayed = store
        .confirm(cmd_req(), conf, |_, _, _| String::new())
        .unwrap();
    assert!(replayed.written.replayed);
    assert_eq!(replayed.written.catalog_revision, orig_cat_rev);
}

#[test]
fn catch_up_with_equal_watermarks_runs_when_versions_are_stale() {
    let (rig, _, _) = two_album_rig();
    // Force stale `identity.versions` while keeping watermarks equal.
    let scoped = req("test.staleVersions").scoped(WriteScope::Arbitrary, InvalidationSet::NONE);
    rig.library
        .write(scoped, |write| {
            write.connection().execute(
                "INSERT INTO library_setting (key, value_json, rev) VALUES (?1, ?2, ?3)
                 ON CONFLICT (key) DO UPDATE
                 SET value_json = excluded.value_json, rev = excluded.rev",
                (
                    crate::scan_store::VERSIONS_SETTING,
                    r#"{"extractor":1,"resolver":1,"catalog":1}"#,
                    write.rev(),
                ),
            )?;
            Ok(String::new())
        })
        .unwrap();
    let wm = rig.library.read(crate::resolver_task::watermarks).unwrap();
    assert_eq!(wm.projected_catalog_rev, wm.catalog_rev);
    assert!(rig.library.needs_resolving().unwrap());

    let wait = rig.library.catch_up_catalog().unwrap();
    assert!(wait.projected);
    assert!(
        !rig.library.needs_resolving().unwrap(),
        "catch_up_catalog must wake worker when versions are stale even with equal watermarks"
    );
}

#[test]
fn catalog_is_current_only_as_this_build_left_it_projected() {
    let current_after = |change: String| {
        let (rig, _, _) = two_album_rig();
        let scoped = req("test.stale").scoped(WriteScope::Arbitrary, InvalidationSet::NONE);
        rig.library
            .write(scoped, move |write| {
                write.connection().execute_batch(&change)?;
                Ok(String::new())
            })
            .unwrap();
        rig.library.catalog_is_current().unwrap()
    };
    assert!(current_after(String::new()));
    // Another build's, whether older or newer.
    for by in ["- 1", "+ 1"] {
        for version in ["extractor", "resolver", "catalog"] {
            let change = format!(
                "UPDATE library_setting SET value_json = json_set(
                   value_json, '$.{version}', value_json ->> '$.{version}' {by})
                 WHERE key = 'identity.versions'"
            );
            assert!(!current_after(change), "{version} {by}");
        }
        let change =
            format!("UPDATE library_meta SET normalizer_version = normalizer_version {by}");
        assert!(!current_after(change), "normalizer {by}");
    }
    for change in [
        "UPDATE library_meta SET derived_schema_version = derived_schema_version + 1",
        "UPDATE library_meta SET catalog_revision = catalog_revision + 1",
        "DELETE FROM library_setting WHERE key = 'identity.versions'",
    ] {
        assert!(!current_after(change.to_owned()), "{change}");
    }
}

#[test]
fn catch_up_restores_replay_gain_from_scan_payloads() {
    use lofty::prelude::{ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};
    use ritornel_audio::gain::{GainTag, GainTags};

    let mut rig = Rig::new();
    rig.put("tagged.flac", "rg.flac");
    rig.put("tagged.opus", "gain.opus");
    let mut tags = Tag::new(TagType::VorbisComments);
    tags.insert_text(ItemKey::R128TrackGain, "-2688".into());
    tags.insert_text(ItemKey::R128AlbumGain, "-2304".into());
    tags.save_to_path(rig.root().join("tagged.opus"), Default::default())
        .unwrap();
    rig.scan();
    let scoped = req("test.dropFacts").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    rig.library
        .write(scoped, |write| {
            write
                .connection()
                .execute("DELETE FROM source_item_facts", [])?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert_eq!(rig.library.replay_gain_unread().unwrap(), 2);
    assert!(rig.library.catch_up_catalog().unwrap().projected);
    assert_eq!(rig.library.replay_gain_unread().unwrap(), 0);
    for (file, track, album, peak, header) in [
        ("tagged.flac", -6.02, 20.0, Some(0.125), None),
        ("tagged.opus", -5.5, -4.0, None, Some(-1536)),
    ] {
        let (tags, output_gain) = rig
            .library
            .read(|db| {
                Ok(db.query_row(
                    "SELECT f.track_gain_db, f.track_peak, f.album_gain_db, f.album_peak,
                        sr.opus_output_gain_q8 FROM source_item si
                 JOIN source_item_revision sr ON sr.id = si.current_revision_id
                 JOIN source_item_facts f ON f.revision_id = sr.id WHERE si.provider_key = ?1",
                    [file],
                    |row| {
                        Ok((
                            ritornel_catalog::replay_gain::columns(row, 0)?,
                            row.get::<_, Option<i16>>(4)?,
                        ))
                    },
                )?)
            })
            .unwrap();
        assert_eq!(
            tags,
            GainTags {
                track: GainTag {
                    gain_db: Some(track),
                    peak
                },
                album: GainTag {
                    gain_db: Some(album),
                    peak
                },
            }
        );
        assert_eq!(output_gain, header);
    }
}

#[test]
fn non_catalog_writes_do_not_rehydrate_resident() {
    let (rig, rel_a, _) = two_album_rig();
    // Warm resident via a metadata edit.
    assert!(
        rig.library
            .set_metadata_edit(req("edit.warm"), Kind::Release, rel_a, "album", "Warm")
            .unwrap()
            .projected
    );
    let rehydrates_before = rig.library.resident_rehydrate_count();

    // Listen writes leave the resident catalog current.
    for _ in 0..3 {
        let scoped = req("history.ingest").scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        rig.library.write(scoped, |_| Ok(String::new())).unwrap();
    }
    assert!(
        rig.library
            .set_metadata_edit(req("edit.next"), Kind::Release, rel_a, "album", "Next")
            .unwrap()
            .projected
    );
    assert_eq!(
        rig.library.resident_rehydrate_count(),
        rehydrates_before,
        "non-catalog writes must not trigger resident rehydration"
    );
}

#[test]
fn scan_restart_after_startup_catch_up_still_matches_imported_plays() {
    let mut rig = Rig::new();
    let account = rig
        .library
        .history()
        .ensure_service_account("lastfm", "listener", None)
        .unwrap();
    let batch = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: b"kites-restart".to_vec(),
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
    rig.library
        .history()
        .ingest(crate::Observations::Imports {
            account,
            batch: &batch,
            full: false,
        })
        .unwrap();
    assert_eq!(rig.library.history().match_library().unwrap(), 0);
    let subject_rec_before: Option<i64> = rig
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT current_recording_id FROM source_item
                 WHERE item_kind = 'scrobble_subject'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(subject_rec_before.is_none());

    // Place the matching file, commit its scan batch, and stop before resolve.
    rig.put("Album/01.flac", "a.flac");
    let source = rig.main.clone();
    let err = rig
        .try_scan(
            &source,
            ScanSettings {
                fail_after_step: Some(1),
                ..ScanSettings::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::FailPoint));

    // Simulate server restart #1: startup catch-up projects the new recording
    // before the interrupted scan resumes.
    assert!(rig.library.catch_up_catalog_unbounded().unwrap().projected);

    // Step the resumed scan through `Phase::Resolve` (which sees `None` after
    // startup catch-up) into `Phase::Match`, save its checkpoint, and drop it
    // to simulate a SECOND crash before `Phase::Match` runs.
    let first_run = Id::new_v7(42_000, [0x42; 10]);
    rig.server.requeue_jobs_of_other_runs(first_run).unwrap();
    let job = rig.server.claim_job(first_run).unwrap().unwrap();
    let mut scan =
        crate::ScanRun::open(job, &rig.server, &rig.library, ScanSettings::default()).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut steps = 0usize;
    while !scan.in_match_phase() {
        assert!(scan.prepare(&stop, &mut |_| {}).unwrap());
        let finished = scan.commit(&rig.library).unwrap();
        assert!(
            finished.is_none(),
            "scan finished before entering Phase::Match"
        );
        rig.server
            .save_progress(scan.job().id, scan.progress())
            .unwrap();
        steps += 1;
        assert!(steps < 20, "scan did not reach Phase::Match");
    }
    let saved_cp = scan.progress().checkpoint_json.unwrap();
    assert!(
        saved_cp.contains("\"dirty\":true") && saved_cp.contains("\"matching\":true"),
        "checkpoint must keep dirty and matching set until Phase::Match completes: {saved_cp}"
    );
    drop(scan);

    // Move the root offline before restart #2: `Phase::Match` only needs SQLite
    // and must finish without walking the root again.
    let root_path: std::path::PathBuf = rig
        .server
        .roots()
        .unwrap()
        .into_iter()
        .find(|(name, _)| name == "main")
        .map(|(_, path)| std::path::PathBuf::from(path))
        .unwrap();
    std::fs::rename(&root_path, root_path.with_extension("offline")).unwrap();

    // Simulate server restart #2: reopen from the saved checkpoint and finish.
    // Even after a second restart with the root offline, the scan must resume
    // directly in `Phase::Match` and bind the imported play.
    rig.resume(ScanSettings::default()).unwrap();

    let (subject_rec, play_rec): (Option<i64>, Option<i64>) = rig
        .library
        .read(|c| {
            let sr: Option<i64> = c.query_row(
                "SELECT current_recording_id FROM source_item
                 WHERE item_kind = 'scrobble_subject'",
                [],
                |r| r.get(0),
            )?;
            let pr: Option<i64> =
                c.query_row("SELECT recording_id FROM play_event LIMIT 1", [], |r| {
                    r.get(0)
                })?;
            Ok((sr, pr))
        })
        .unwrap();
    assert!(
        subject_rec.is_some(),
        "resumed scan must run matcher and bind imported source item"
    );
    assert_eq!(play_rec, subject_rec);
}

#[test]
fn keep_apart_rejects_stale_projection_without_writing_decision() {
    let (rig, rel_a, rel_b) = two_album_rig();

    // Leave a pending catalog edit unprojected so projected < catalog.
    rig.library.fail_next_catalog_projections(1);
    let pending = rig
        .library
        .set_metadata_edit(
            req("edit.pending"),
            Kind::Release,
            rel_a,
            "album",
            "Pending",
        )
        .unwrap();
    assert!(!pending.projected);

    // Next projection fails too so `keep_apart`'s catch-up cannot settle.
    rig.library.fail_next_catalog_projections(1);
    let err = rig
        .library
        .keep_apart(
            req("corrections.keepApart"),
            vec![rel_a, rel_b],
            |_, _, _| String::new(),
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::PlanStale),
        "keep_apart must reject stale projection with PlanStale, got: {err:?}"
    );

    let apart_rows: i64 = rig
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM curation_decision WHERE kind = 'keep_apart'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(apart_rows, 0);
}

#[test]
fn replayed_confirm_recovers_from_paused_transient_projection_failure() {
    use ritornel_contract::Confirmation;

    let (_scratch, store) = invented_test_store(24);
    seed_disc_replies_for_invented(&store, 4);
    let prop = store
        .curation_list(true)
        .unwrap()
        .proposals
        .into_iter()
        .find(|p| p.kind == "album")
        .unwrap();
    let cand = prop.candidates[0].clone();
    let cmd_id = Id::new_v7(50_000, [5; 10]);
    let cmd_req = || WriteRequest {
        method: "corrections.confirm",
        command: Some(crate::Command {
            id: cmd_id,
            fingerprint: crate::Fingerprint::of("corrections.confirm", b"confirm-retry-recover"),
        }),
        client: None,
    };
    let conf = vec![Confirmation {
        proposal_id: prop.proposal_id,
        mb_release_group_id: cand.mb_release_group_id,
        mb_release_id: cand.mb_release_id,
        fingerprint: prop.fingerprint,
    }];

    store.fail_next_catalog_projections(1);
    let first = store
        .confirm(cmd_req(), conf.clone(), |rev, _, _| {
            format!("{{\"rev\":{rev}}}")
        })
        .unwrap();
    assert!(!first.projected);

    // Replaying the same command ID (without calling catch_up_catalog) must
    // wake the paused worker and finish projecting the durable decision.
    let retry = store
        .confirm(cmd_req(), conf, |_, _, _| String::new())
        .unwrap();
    assert!(retry.written.replayed);
    assert!(
        retry.projected,
        "replaying an accepted command must recover transient projection failure"
    );
    assert!(retry.projected_catalog_revision >= retry.written.catalog_revision);
}

#[test]
fn projection_rebinding_plays_emits_stats_invalidation() {
    use std::sync::{Arc, Mutex};

    let mut rig = Rig::new();
    rig.put("Album/a.flac", "a.flac");
    rig.put("Other/track.ogg", "a.retagged.ogg");
    rig.scan();
    let rec_a: i64 = rig
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM recording WHERE display_title = 'Paper Kites'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let rec_b: i64 = rig
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM recording WHERE id <> ?1 LIMIT 1",
                [rec_a],
                |r| r.get(0),
            )?)
        })
        .unwrap();

    let account = rig
        .library
        .history()
        .ensure_service_account("lastfm", "listener", None)
        .unwrap();
    let batch = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: b"stats-inv-1".to_vec(),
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
    rig.library
        .history()
        .ingest(crate::Observations::Imports {
            account,
            batch: &batch,
            full: false,
        })
        .unwrap();
    rig.library.history().match_library_for(account).unwrap();
    let play_rec_before: Option<i64> = rig
        .library
        .read(|c| {
            Ok(
                c.query_row("SELECT recording_id FROM play_event LIMIT 1", [], |r| {
                    r.get(0)
                })?,
            )
        })
        .unwrap();
    assert_eq!(play_rec_before, Some(rec_a));

    let events: Arc<Mutex<Vec<(String, crate::InvalidationSet)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    rig.library.on_commit(Arc::new(move |committed| {
        seen.lock()
            .unwrap()
            .push((committed.method.to_owned(), committed.touched));
    }));

    // Merge rec_a -> rec_b so catalog projection triggers `history_store::rebind`
    // on the bound play and emits `InvalidationSet::STATS`.
    let merge_id = Id::new_v7(65_000, [8; 10]);
    rig.library
        .write(decision_request("test.mergeRec"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (?1, 'entity_merge', 'actor', 'person', ?2, ?3, ?4)",
                (
                    merge_id.as_bytes(),
                    format!(
                        "{{\"entityKind\":\"recording\",\"fromEntityId\":{rec_a},\
                         \"toEntityId\":{rec_b}}}"
                    ),
                    write.now_ms(),
                    write.rev(),
                ),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(rig.library.catch_up_catalog().unwrap().projected);

    let play_rec: i64 = rig
        .library
        .read(|c| {
            Ok(
                c.query_row("SELECT recording_id FROM play_event LIMIT 1", [], |r| {
                    r.get(0)
                })?,
            )
        })
        .unwrap();
    assert_eq!(play_rec, rec_b);

    let log = events.lock().unwrap();
    assert!(
        log.iter()
            .any(|(m, t)| m == crate::resolver_task::CATALOG_PROJECT_METHOD
                && t.contains(crate::InvalidationSet::STATS)),
        "expected catalog projection rebinding plays to emit STATS invalidation, saw: {log:?}"
    );
}

#[test]
fn post_migration_catch_up_leaves_existing_bindings_unchanged_and_replays_mixed_commands() {
    let (rig, rel_a, _) = two_album_rig();
    let cat_cmd = Id::new_v7(60_000, [6; 10]);
    let non_cat_cmd = Id::new_v7(60_001, [7; 10]);
    let cat_req = WriteRequest {
        method: "edit.mixedCat",
        command: Some(crate::Command {
            id: cat_cmd,
            fingerprint: crate::Fingerprint::of("edit.mixedCat", b"mixed-cat"),
        }),
        client: None,
    };
    let edited = rig
        .library
        .set_metadata_edit(cat_req, Kind::Release, rel_a, "album", "Mixed")
        .unwrap();
    assert!(edited.projected);

    let non_cat_req = WriteRequest {
        method: "ratings.mixed",
        command: Some(crate::Command {
            id: non_cat_cmd,
            fingerprint: crate::Fingerprint::of("ratings.mixed", b"mixed-non-cat"),
        }),
        client: None,
    };
    // Reproduce the catalog fence migration 0016 gave every existing receipt.
    let scoped = non_cat_req.scoped(WriteScope::Arbitrary, InvalidationSet::NONE);
    let non_cat_written = rig
        .library
        .write(scoped, |w| {
            w.advance_catalog_revision();
            Ok("{\"ok\":true}".to_owned())
        })
        .unwrap();

    // Simulate post-0016 migration state: projected_catalog_revision = 0 and
    // legacy commands backfilled with `catalog_revision = rev <= library_meta.catalog_revision`.
    let placements = || {
        rig.library
            .read(|db| {
                let mut stmt = db.prepare(
                    "SELECT source_item_id, recording_id, coalesce(track_id, -1), method, by_user,
                    needs_review, across_albums, rev FROM placement ORDER BY source_item_id",
                )?;
                type Placement = (i64, i64, i64, String, bool, bool, bool, i64);
                Ok(stmt
                    .query_map([], |row| Placement::try_from(row))?
                    .collect::<Result<Vec<_>, _>>()?)
            })
            .unwrap()
    };
    let before = placements();
    assert!(!before.is_empty());
    let history_rev = || rig.one("SELECT history_input_revision FROM library_meta");
    let before_history = history_rev();
    let scoped = req("test.sim0016").scoped(WriteScope::Arbitrary, InvalidationSet::NONE);
    rig.library
        .write(scoped, |w| {
            w.connection().execute(
                "UPDATE library_meta SET catalog_revision = rev, projected_catalog_revision = 0
                 WHERE id = 1",
                [],
            )?;
            Ok(String::new())
        })
        .unwrap();

    let wait = rig.library.catch_up_catalog_unbounded().unwrap();
    assert!(wait.projected);

    assert_eq!(wait.resolved.assignments, 0);
    assert_eq!(placements(), before);
    assert_eq!(history_rev(), before_history);

    // Both legacy catalog and non-catalog receipts replay cleanly after catch-up.
    let replayed_cat = rig
        .library
        .set_metadata_edit(cat_req, Kind::Release, rel_a, "album", "Mixed")
        .unwrap();
    assert!(replayed_cat.written.replayed);
    assert!(replayed_cat.projected);

    let replayed_non_cat = rig
        .library
        .replay(non_cat_req.command.as_ref().unwrap())
        .unwrap()
        .unwrap();
    assert!(replayed_non_cat.replayed);
    assert_eq!(replayed_non_cat.catalog_revision, non_cat_written.revision);
    assert!(wait.projected_catalog_revision >= replayed_non_cat.catalog_revision);
}

#[test]
fn confirm_rejects_stale_projection_without_writing_decision() {
    use ritornel_contract::Confirmation;

    let (_scratch, store) = invented_test_store(24);
    seed_disc_replies_for_invented(&store, 4);
    let prop = store
        .curation_list(true)
        .unwrap()
        .proposals
        .into_iter()
        .find(|p| p.kind == "album")
        .unwrap();
    let cand = prop.candidates[0].clone();
    let rel_id: Id = store
        .read(|c| {
            Ok(Id::from_bytes(c.query_row(
                "SELECT public_uuid FROM release ORDER BY id ASC LIMIT 1",
                [],
                |r| r.get(0),
            )?))
        })
        .unwrap();

    // Leave a pending catalog edit unprojected so projected < catalog.
    store.fail_next_catalog_projections(1);
    let pending = store
        .set_metadata_edit(req("edit.pending"), Kind::Release, rel_id, "album", "Stale")
        .unwrap();
    assert!(!pending.projected);

    // Next projection fails too so `confirm`'s catch-up cannot settle.
    store.fail_next_catalog_projections(1);
    let err = store
        .confirm(
            req("corrections.confirm"),
            vec![Confirmation {
                proposal_id: prop.proposal_id,
                mb_release_group_id: cand.mb_release_group_id,
                mb_release_id: cand.mb_release_id,
                fingerprint: prop.fingerprint,
            }],
            |_, _, _| String::new(),
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::PlanStale),
        "confirm must reject stale projection with PlanStale, got: {err:?}"
    );

    let confirm_rows: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM curation_decision WHERE kind = 'confirm'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(confirm_rows, 0);
}

#[test]
fn retire_updating_heard_names_emits_stats_invalidation() {
    use std::sync::{Arc, Mutex};

    let mut rig = Rig::new();
    rig.put("Album/a.flac", "a.flac");
    rig.scan();

    let account = rig
        .library
        .history()
        .ensure_service_account("lastfm", "listener", None)
        .unwrap();
    let batch = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: b"heard-retire-1".to_vec(),
            played_at_ms: 1_000,
            track: ritornel_source::TrackText {
                artist: "Moss Arcade".to_owned(),
                album: Some("Tin Weather".to_owned()),
                title: "Different Track".to_owned(),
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
    rig.library
        .history()
        .ingest(crate::Observations::Imports {
            account,
            batch: &batch,
            full: false,
        })
        .unwrap();

    let linked_before: i64 = rig
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM heard_artist WHERE library_artist_id IS NOT NULL",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(linked_before, 1);

    let item_id: i64 = rig
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM source_item WHERE item_kind = 'file' LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();

    let events: Arc<Mutex<Vec<(String, crate::InvalidationSet)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    rig.library.on_commit(Arc::new(move |committed| {
        seen.lock()
            .unwrap()
            .push((committed.method.to_owned(), committed.touched));
    }));

    rig.library
        .record(
            req("scan.step"),
            rig.main.row,
            vec![crate::scan_store::RecordOp::Displace(item_id)],
            String::new(),
        )
        .unwrap();

    let linked_after: i64 = rig
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM heard_artist WHERE library_artist_id IS NOT NULL",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(linked_after, 0);

    let log = events.lock().unwrap();
    assert!(
        log.iter()
            .any(|(m, t)| m == "scan.step" && t.contains(crate::InvalidationSet::STATS)),
        "expected retiring a file that updates heard names to emit STATS, saw: {log:?}"
    );
}

#[test]
fn cold_restart_after_retirement_clears_departed_rows() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x41; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(&root_dir).unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();
    let src = crate::media_fixtures::fixtures().join("a.flac");
    std::fs::copy(src, root_dir.join("a.flac")).unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    let source_row = source.row;
    server
        .start_job(
            crate::Command {
                id: Id::from_bytes([0x42; 16]),
                fingerprint: crate::Fingerprint::of("test", &[1]),
            },
            "library.scan",
            crate::NewJob {
                kind: "scan",
                dedupe_key: "main".to_owned(),
                target_kind: "source",
                target: source.public_id,
                params_json: "{}".to_owned(),
                session: None,
            },
        )
        .unwrap();
    let job = server
        .claim_job(Id::from_bytes([0x43; 16]))
        .unwrap()
        .unwrap();
    crate::run_scan(job, &server, &store, ScanSettings::default()).unwrap();

    let item_id: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM source_item WHERE item_kind = 'file' LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    store.fail_next_catalog_projections(1);
    store
        .record(
            req("scan.step"),
            source_row,
            vec![crate::scan_store::RecordOp::Displace(item_id)],
            String::new(),
        )
        .unwrap();
    store.close().unwrap();

    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    let caught = reopened.catch_up_catalog().unwrap();
    assert!(caught.projected);

    let counts: (i64, i64, i64) = reopened
        .read(|c| {
            Ok((
                c.query_row(
                    "SELECT count(*) FROM track WHERE filed_title IS NOT NULL OR listed <> 0",
                    [],
                    |r| r.get(0),
                )?,
                c.query_row(
                    "SELECT count(*) FROM release WHERE tile_key IS NOT NULL OR listed <> 0",
                    [],
                    |r| r.get(0),
                )?,
                c.query_row("SELECT count(*) FROM artist_tile_shelf", [], |r| r.get(0))?,
            ))
        })
        .unwrap();
    assert_eq!(counts, (0, 0, 0));
    reopened.close().unwrap();
}

/// A library with no files whose derived tables are of another version than
/// this program's is derived again from scratch when it catches up, ratings
/// included.
#[test]
fn stale_derived_schema_catches_up_rating_without_files() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("library.db");
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(2_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let hub = crate::ServerIdentity {
        server_id: crate::testing::HUB,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store.close().unwrap();
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute_batch(
            "INSERT INTO listener (id, public_uuid, name, rev)
             SELECT 41, x'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1', 'Invented Listener', max(rev)
             FROM library_revision;
             INSERT INTO entity (id, kind, public_uuid, rev)
             SELECT 9, 'recording', x'41414141414141414141414141414141', max(rev)
             FROM library_revision;
             INSERT INTO recording (id, public_uuid, display_title, rev)
             SELECT 9, x'41414141414141414141414141414141', 'Rated Only', max(rev)
             FROM library_revision;
             INSERT INTO listener_rating
               (listener_id, recording_id, kind, value, actor_kind, rated_at_ms, rev)
             SELECT 41, 9, 'rating', 80, 'person', 1000, max(rev) FROM library_revision;",
        )
        .unwrap();

    let store = crate::LibraryStore::open(&db_path, crate::testing::HUB, clock, entropy).unwrap();
    // Derived tables of another version than this program's: set once open,
    // since a newer one is refused at open.
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute(
            "UPDATE library_meta SET derived_schema_version = ?1 WHERE id = 1",
            [ritornel_store::DERIVED_SCHEMA_VERSION + 1],
        )
        .unwrap();
    let before: (i64, i64, i64, i64) = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT derived_schema_version, catalog_revision, projected_catalog_revision,
                    (SELECT count(*) FROM source_item)
                 FROM library_meta WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        })
        .unwrap();
    assert_eq!(before.0, ritornel_store::DERIVED_SCHEMA_VERSION + 1);
    assert_eq!(before.1, before.2, "the catalog is already projected");
    assert_eq!(before.3, 0, "the library has no files");
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    let after: (i64, Vec<(i64, i64, Option<i64>)>) = store
        .read(|c| {
            Ok((
                c.query_row(
                    "SELECT derived_schema_version FROM library_meta WHERE id = 1",
                    [],
                    |r| r.get(0),
                )?,
                c.prepare(
                    "SELECT listener_id, recording_id, rating FROM listener_recording_state
                     ORDER BY listener_id, recording_id",
                )?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?,
            ))
        })
        .unwrap();
    assert_eq!(
        after,
        (
            ritornel_store::DERIVED_SCHEMA_VERSION,
            vec![(41, 9, Some(80))]
        )
    );
    store.close().unwrap();
}

pub(crate) fn wipe_all_derived_tables(db_path: &std::path::Path) {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF;
         DELETE FROM album_play_totals;
         DELETE FROM listener_recording_state;
         DELETE FROM play_event_artist;
         DELETE FROM play_event_observation;
         DELETE FROM play_event;
         DELETE FROM heard_album;
         DELETE FROM heard_artist;
         DELETE FROM search_text;
         DELETE FROM artist_tile_shelf;
         DELETE FROM entity_successor;
         DELETE FROM track;
         DELETE FROM release;
         DELETE FROM release_group;
         DELETE FROM recording;
         DELETE FROM artist_credit_name;
         DELETE FROM artist_credit;
         DELETE FROM artist;
         DELETE FROM source_item_facts;
         UPDATE library_meta SET projected_catalog_revision = 0 WHERE id = 1;
         PRAGMA foreign_keys = ON;",
    )
    .unwrap();
}

#[test]
fn live_replaced_founders_survive_full_derived_wipe() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x51; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(&root_dir).unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("01.flac"),
    )
    .unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();

    // T1 founds release R and group G.
    scan_on_disk(&server, &store, &source, 0x10, 0x11);
    let t1_id: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM source_item WHERE item_kind = 'file' AND provider_key = '01.flac'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let (rel_id, grp_id, rel_uuid, grp_uuid): (i64, i64, Id, Id) = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT r.id, g.id, r.public_uuid, g.public_uuid
                 FROM placement p
                 JOIN release r ON r.id = p.release_id
                 JOIN release_group g ON g.id = p.release_group_id
                 WHERE p.source_item_id = ?1",
                [t1_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        Id::from_bytes(r.get(2)?),
                        Id::from_bytes(r.get(3)?),
                    ))
                },
            )?)
        })
        .unwrap();

    // T2 joins R (same release MBID, distinct audio hash), then owner edits R and G.
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.mp3"),
        root_dir.join("02.mp3"),
    )
    .unwrap();
    scan_on_disk(&server, &store, &source, 0x12, 0x13);
    let t2_id: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM source_item WHERE item_kind = 'file' AND provider_key = '02.mp3'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(
        store
            .read(|c| Ok(c.query_row(
                "SELECT release_id, release_group_id FROM placement WHERE source_item_id = ?1",
                [t2_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )?))
            .unwrap(),
        (rel_id, grp_id)
    );
    assert!(
        store
            .set_metadata_edit(
                req("edit.rel"),
                Kind::Release,
                rel_uuid,
                "album",
                "Edited Tin Weather",
            )
            .unwrap()
            .projected
    );
    assert!(
        store
            .set_metadata_edit(
                req("edit.grp"),
                Kind::ReleaseGroup,
                grp_uuid,
                "original_date",
                "1997",
            )
            .unwrap()
            .projected
    );

    // Retire T1 while T2 stays live: album never empties, so entity_emptied_memory stays empty.
    store
        .record(
            req("scan.retire"),
            source.row,
            vec![crate::scan_store::RecordOp::Displace(t1_id)],
            String::new(),
        )
        .unwrap();
    let caught = store.catch_up_catalog_unbounded().unwrap();
    assert!(caught.projected);
    let emptied: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM entity_emptied_memory WHERE entity_id IN (?1, ?2)",
                (rel_id, grp_id),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(emptied, 0);
    store.close().unwrap();

    // Wipe all derived tables cleanly and rebuild from scratch on reopen.
    wipe_all_derived_tables(&db_path);
    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    let rebuilt = reopened.catch_up_catalog_unbounded().unwrap();
    assert!(rebuilt.projected);

    let (got_rel, got_grp, got_rel_uuid, got_grp_uuid, got_title, got_date): (
        i64,
        i64,
        Id,
        Id,
        Option<String>,
        Option<String>,
    ) = reopened
        .read(|c| {
            Ok(c.query_row(
                "SELECT r.id, g.id, r.public_uuid, g.public_uuid,
                        r.display_title, g.display_first_date
                 FROM placement p
                 JOIN track t ON t.id = p.track_id
                 JOIN release r ON r.id = t.release_id
                 JOIN release_group g ON g.id = r.release_group_id
                 WHERE p.source_item_id = ?1",
                [t2_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        Id::from_bytes(r.get(2)?),
                        Id::from_bytes(r.get(3)?),
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )?)
        })
        .unwrap();
    assert_eq!((got_rel, got_grp), (rel_id, grp_id));
    assert_eq!((got_rel_uuid, got_grp_uuid), (rel_uuid, grp_uuid));
    assert_eq!(got_title.as_deref(), Some("Edited Tin Weather"));
    assert_eq!(got_date.as_deref(), Some("1997"));
    reopened.close().unwrap();
}

#[test]
fn retired_placements_retain_release_and_group_across_derived_wipe() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x52; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(&root_dir).unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.no-artist.flac"),
        root_dir.join("02.flac"),
    )
    .unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();

    scan_on_disk(&server, &store, &source, 0x20, 0x21);
    let t1_id: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM source_item WHERE item_kind = 'file' AND provider_key = '01.flac'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let before: (i64, i64, i64, i64) = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT recording_id, track_id, release_id, release_group_id
                 FROM placement WHERE source_item_id = ?1",
                [t1_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        })
        .unwrap();

    store
        .record(
            req("scan.retire"),
            source.row,
            vec![crate::scan_store::RecordOp::Displace(t1_id)],
            String::new(),
        )
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    store.close().unwrap();

    wipe_all_derived_tables(&db_path);
    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);

    let after: (i64, i64, i64, i64) = reopened
        .read(|c| {
            Ok(c.query_row(
                "SELECT recording_id, track_id, release_id, release_group_id
                 FROM placement WHERE source_item_id = ?1",
                [t1_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        })
        .unwrap();
    assert_eq!(after, before);
    reopened.close().unwrap();
}

#[test]
fn release_group_move_bulk_updates_live_retired_and_scrobble_placements() {
    let mut rig = Rig::new();
    rig.put("Moss Arcade/Tin Weather/01.flac", "a.flac");
    rig.put("Moss Arcade/Tin Weather/02.flac", "a.flac");
    rig.put("Other/01.flac", "b.no-artist.flac");
    rig.scan();

    let (t1_id, t2_id, rel_1, grp_1, grp_2): (i64, i64, i64, i64, i64) = rig
        .library
        .read(|c| {
            let (t1, r1, g1): (i64, i64, i64) = c.query_row(
                "SELECT p.source_item_id, p.release_id, p.release_group_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Moss Arcade/Tin Weather/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let t2: i64 = c.query_row(
                "SELECT id FROM source_item WHERE provider_key = 'Moss Arcade/Tin Weather/02.flac'",
                [],
                |r| r.get(0),
            )?;
            let g2: i64 = c.query_row(
                "SELECT p.release_group_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Other/01.flac'",
                [],
                |r| r.get(0),
            )?;
            Ok((t1, t2, r1, g1, g2))
        })
        .unwrap();
    assert_ne!(grp_1, grp_2);

    // Bind a scrobble_subject to R1 via import_store::settle.
    let account = rig
        .library
        .history()
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();
    let batch = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: b"tin-weather-kites".to_vec(),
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
    rig.library
        .history()
        .ingest(crate::Observations::Imports {
            account,
            batch: &batch,
            full: false,
        })
        .unwrap();
    rig.library.history().match_library_for(account).unwrap();

    let scrobble_id: i64 = rig
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT si.id FROM source_item si
                 JOIN placement p ON p.source_item_id = si.id
                 WHERE si.item_kind = 'scrobble_subject' AND p.release_id = ?1",
                [rel_1],
                |r| r.get(0),
            )?)
        })
        .unwrap();

    // Retire T1 while T2 and scrobble_subject stay bound to R1.
    rig.library
        .record(
            req("scan.retire"),
            rig.main.row,
            vec![crate::scan_store::RecordOp::Displace(t1_id)],
            String::new(),
        )
        .unwrap();
    assert!(rig.library.catch_up_catalog_unbounded().unwrap().projected);

    // Move R1 from grp_1 to grp_2 via release_group_choice.
    rig.library
        .write(decision_request("curation.groupChoice"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'release_group_choice', 'actor', 'person',
                         json_object('releaseId', ?1, 'releaseGroupId', ?2), ?3, ?4)",
                (rel_1, grp_2, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(rig.library.catch_up_catalog_unbounded().unwrap().projected);

    // Live, retired, and scrobble_subject placements on R1 all moved to grp_2.
    for item in [t1_id, t2_id, scrobble_id] {
        let got: (i64, i64) = rig
            .library
            .read(|c| {
                Ok(c.query_row(
                    "SELECT release_id, release_group_id FROM placement WHERE source_item_id = ?1",
                    [item],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(got, (rel_1, grp_2), "item {item} must follow group move");
    }

    // Disagreement tie-break: live file wins and heals retired row on rebuild_display.
    let scoped =
        req("test.corruptRetiredGroup").scoped(WriteScope::Arbitrary, InvalidationSet::NONE);
    rig.library
        .write(scoped, move |write| {
            let rev = write.rev();
            write.connection().execute(
                "UPDATE placement SET release_group_id = ?1, rev = ?2 WHERE source_item_id = ?3",
                (grp_1, rev, t1_id),
            )?;
            Ok(String::new())
        })
        .unwrap();
    rig.library.rebuild_display(req("test.heal")).unwrap();
    let healed: i64 = rig
        .library
        .read(|c| {
            Ok(c.query_row(
                "SELECT release_group_id FROM placement WHERE source_item_id = ?1",
                [t1_id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(healed, grp_2);
}

#[test]
fn recording_merge_survives_full_derived_wipe() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x53; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(&root_dir).unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.retagged.ogg"),
        root_dir.join("02.ogg"),
    )
    .unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0x30, 0x31);

    let (rec_a, rec_b): (i64, i64) = store
        .read(|c| {
            let a = c.query_row(
                "SELECT p.recording_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = '01.flac'",
                [],
                |r| r.get(0),
            )?;
            let b = c.query_row(
                "SELECT p.recording_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = '02.ogg'",
                [],
                |r| r.get(0),
            )?;
            Ok((a, b))
        })
        .unwrap();
    assert_ne!(rec_a, rec_b);

    store
        .write(decision_request("curation.mergeRec"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                         json_object('entityKind', 'recording',
                                     'fromEntityId', ?1, 'toEntityId', ?2),
                         ?3, ?4)",
                (rec_a, rec_b, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    store.close().unwrap();

    wipe_all_derived_tables(&db_path);
    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);
    let fk_count: i64 = reopened
        .read(|c| {
            let mut stmt = c.prepare("PRAGMA foreign_key_check")?;
            Ok(stmt.query_map([], |_| Ok(()))?.count() as i64)
        })
        .unwrap();
    assert_eq!(fk_count, 0);
    let succ: i64 = reopened
        .read(|c| {
            Ok(c.query_row(
                "SELECT successor_id FROM entity_successor WHERE entity_id = ?1",
                [rec_a],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(succ, rec_b);
    reopened.close().unwrap();
}

#[test]
fn release_merge_keeps_track_and_placements_consistent_across_second_copy() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x54; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(root_dir.join("X")).unwrap();
    std::fs::create_dir_all(root_dir.join("Y")).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("X/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.compilation.flac"),
        root_dir.join("Y/01.flac"),
    )
    .unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0x40, 0x41);

    let (t1, rel_a, grp_a, rel_b): (i64, i64, i64, i64) = store
        .read(|c| {
            let (t, ra, ga): (i64, i64, i64) = c.query_row(
                "SELECT p.track_id, p.release_id, p.release_group_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'X/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let rb: i64 = c.query_row(
                "SELECT p.release_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Y/01.flac'",
                [],
                |r| r.get(0),
            )?;
            Ok((t, ra, ga, rb))
        })
        .unwrap();
    assert_ne!(rel_a, rel_b);

    let merge_id = store
        .write(decision_request("curation.mergeRel"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                         json_object('entityKind', 'release',
                                     'fromEntityId', ?1, 'toEntityId', ?2),
                         ?3, ?4)",
                (rel_a, rel_b, write.now_ms(), write.rev()),
            )?;
            let id = write.connection().last_insert_rowid();
            write.advance_catalog_revision();
            Ok(id.to_string())
        })
        .unwrap()
        .result_json
        .parse::<i64>()
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);

    // Add a second copy of X/01.flac; track and both placements must retain pre-merge
    // (rel_a, grp_a) while entity_successor redirects rel_a -> rel_b.
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("X/01-copy.flac"),
    )
    .unwrap();
    scan_on_disk(&server, &store, &source, 0x42, 0x43);

    let links: Vec<(i64, i64, i64, i64)> = store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT p.track_id, p.release_id, p.release_group_id, t.release_id
                 FROM placement p
                 JOIN track t ON t.id = p.track_id
                 WHERE p.track_id = ?1",
            )?;
            Ok(stmt
                .query_map([t1], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(
        links,
        vec![(t1, rel_a, grp_a, rel_a), (t1, rel_a, grp_a, rel_a)]
    );
    store.close().unwrap();

    wipe_all_derived_tables(&db_path);
    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);
    let (track_rel, fk_rows, succ): (i64, Vec<(String, i64)>, i64) = reopened
        .read(|c| {
            let tr: i64 = c.query_row("SELECT release_id FROM track WHERE id = ?1", [t1], |r| {
                r.get(0)
            })?;
            let fk = c
                .prepare("PRAGMA foreign_key_check")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            let s: i64 = c.query_row(
                "SELECT successor_id FROM entity_successor WHERE entity_id = ?1",
                [rel_a],
                |r| r.get(0),
            )?;
            Ok((tr, fk, s))
        })
        .unwrap();
    assert_eq!((track_rel, fk_rows, succ), (rel_a, vec![], rel_b));

    // Withdraw rel_a -> rel_b: X recovers rel_a and Y keeps rel_b.
    reopened
        .write(
            decision_request("curation.withdrawMergeRel"),
            move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record,
                    withdraws_id, decided_at_ms, rev)
                 VALUES (randomblob(16), 'withdraw', 'actor', 'person', '{}', ?1, ?2, ?3)",
                    (merge_id, write.now_ms(), write.rev()),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);
    let listed_rels: Vec<i64> = reopened
        .read(|c| {
            let mut stmt = c.prepare("SELECT id FROM release WHERE listed = 1 ORDER BY id")?;
            Ok(stmt
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    let mut want = [rel_a, rel_b];
    want.sort_unstable();
    assert_eq!(listed_rels, want);
    reopened.close().unwrap();
}

#[test]
fn chained_release_merge_withdraw_preserves_unmerged_link() {
    let mut rig = Rig::new();
    rig.put("A/01.flac", "a.flac");
    rig.put("B/01.flac", "b.no-artist.flac");
    rig.put("C/01.flac", "b.compilation.flac");
    rig.scan();

    let rel = |key: &str| -> i64 {
        rig.library
            .read(|c| {
                Ok(c.query_row(
                    "SELECT p.release_id FROM placement p
                     JOIN source_item si ON si.id = p.source_item_id
                     WHERE si.provider_key = ?1",
                    [key],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
    };
    let (rel_a, rel_b, rel_c) = (rel("A/01.flac"), rel("B/01.flac"), rel("C/01.flac"));
    let merge_ab = rig
        .library
        .write(decision_request("curation.mergeAB"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                         json_object('entityKind', 'release',
                                     'fromEntityId', ?1, 'toEntityId', ?2),
                         ?3, ?4)",
                (rel_a, rel_b, write.now_ms(), write.rev()),
            )?;
            let id = write.connection().last_insert_rowid();
            write.advance_catalog_revision();
            Ok(id.to_string())
        })
        .unwrap()
        .result_json
        .parse::<i64>()
        .unwrap();
    rig.library
        .write(decision_request("curation.mergeBC"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                         json_object('entityKind', 'release',
                                     'fromEntityId', ?1, 'toEntityId', ?2),
                         ?3, ?4)",
                (rel_b, rel_c, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(rig.library.catch_up_catalog_unbounded().unwrap().projected);

    rig.library
        .write(decision_request("curation.withdrawAB"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record,
                    withdraws_id, decided_at_ms, rev)
                 VALUES (randomblob(16), 'withdraw', 'actor', 'person', '{}', ?1, ?2, ?3)",
                (merge_ab, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(rig.library.catch_up_catalog_unbounded().unwrap().projected);

    let (a_succ, b_succ, c_listed): (Option<i64>, Option<i64>, i64) = rig
        .library
        .read(|c| {
            use rusqlite::OptionalExtension;
            let s = |id: i64| -> rusqlite::Result<Option<i64>> {
                c.query_row(
                    "SELECT successor_id FROM entity_successor WHERE entity_id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .optional()
            };
            let listed: i64 =
                c.query_row("SELECT listed FROM release WHERE id = ?1", [rel_a], |r| {
                    r.get(0)
                })?;
            Ok((s(rel_a)?, s(rel_b)?, listed))
        })
        .unwrap();
    assert_eq!((a_succ, b_succ, c_listed), (None, Some(rel_c), 1));
}

#[test]
fn all_retired_release_disagreement_heals_deterministically() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x55; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(&root_dir).unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();
    for name in ["01.flac", "02.flac"] {
        std::fs::copy(
            crate::media_fixtures::fixtures().join("a.flac"),
            root_dir.join(name),
        )
        .unwrap();
    }
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.no-artist.flac"),
        root_dir.join("other.flac"),
    )
    .unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0x50, 0x51);

    let (t1_id, t2_id, rel_1, grp_1, grp_2): (i64, i64, i64, i64, i64) = store
        .read(|c| {
            let (t1, r1, g1): (i64, i64, i64) = c.query_row(
                "SELECT p.source_item_id, p.release_id, p.release_group_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = '01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let t2: i64 = c.query_row(
                "SELECT id FROM source_item WHERE provider_key = '02.flac'",
                [],
                |r| r.get(0),
            )?;
            let g2: i64 = c.query_row(
                "SELECT p.release_group_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'other.flac'",
                [],
                |r| r.get(0),
            )?;
            Ok((t1, t2, r1, g1, g2))
        })
        .unwrap();
    // Move rel_1 -> grp_2, retire both files, then set 01.flac to older rev with grp_1 and
    // 02.flac to newer rev with grp_2 so 02.flac (latest rev) must win even on warm DB.
    store
        .write(decision_request("curation.groupChoice"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'release_group_choice', 'actor', 'person',
                         json_object('releaseId', ?1, 'releaseGroupId', ?2), ?3, ?4)",
                (rel_1, grp_2, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    store
        .record(
            req("scan.retireAll"),
            source.row,
            vec![
                crate::scan_store::RecordOp::Displace(t1_id),
                crate::scan_store::RecordOp::Displace(t2_id),
            ],
            String::new(),
        )
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    let scoped =
        req("test.splitRetired").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    store
        .write(scoped, move |write| {
            let rev = write.rev();
            write.connection().execute(
                "UPDATE placement SET release_group_id = ?1, rev = ?2 WHERE source_item_id = ?3",
                (grp_1, rev - 1, t1_id),
            )?;
            write.connection().execute(
                "UPDATE placement SET release_group_id = ?1, rev = ?2 WHERE source_item_id = ?3",
                (grp_2, rev, t2_id),
            )?;
            Ok(String::new())
        })
        .unwrap();
    store.close().unwrap();

    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    reopened.rebuild_display(req("test.healRetired")).unwrap();
    let groups: Vec<i64> = reopened
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT release_group_id FROM placement
                 WHERE release_id = ?1 ORDER BY source_item_id",
            )?;
            Ok(stmt
                .query_map([rel_1], |r| r.get(0))?
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(groups, vec![grp_2, grp_2]);
    let rel_row_grp: i64 = reopened
        .read(|c| {
            Ok(c.query_row(
                "SELECT release_group_id FROM release WHERE id = ?1",
                [rel_1],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(rel_row_grp, grp_2);
    // Reopening again must see no residual warm-DB disagreement.
    reopened.close().unwrap();
    let reopened2 = crate::LibraryStore::open(&db_path, server_id, clock, entropy).unwrap();
    assert!(reopened2.resolve(req("test.noop")).unwrap().is_none());
    reopened2.close().unwrap();
}

#[test]
fn pending_release_group_choice_to_emptied_group_preserves_curation_across_wipe() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x56; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(&root_dir).unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.no-artist.flac"),
        root_dir.join("02.flac"),
    )
    .unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0x60, 0x61);

    let (t2_id, rel_1, grp_2): (i64, i64, i64) = store
        .read(|c| {
            let r1: i64 = c.query_row(
                "SELECT p.release_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = '01.flac'",
                [],
                |r| r.get(0),
            )?;
            let (t2, g2): (i64, i64) = c.query_row(
                "SELECT p.source_item_id, p.release_group_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = '02.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((t2, r1, g2))
        })
        .unwrap();

    // Save group_presentation on grp_2, then empty grp_2 by retiring 02.flac.
    store
        .write(decision_request("curation.pres"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'group_presentation', 'actor', 'person',
                         json_object('releaseGroupId', ?1, 'presentation', 'expanded'),
                         ?2, ?3)",
                (grp_2, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    store
        .record(
            req("scan.retireTwo"),
            source.row,
            vec![crate::scan_store::RecordOp::Displace(t2_id)],
            String::new(),
        )
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);

    // Commit release_group_choice -> grp_2 without projecting, then wipe derived tables.
    store
        .write(decision_request("curation.movePending"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'release_group_choice', 'actor', 'person',
                         json_object('releaseId', ?1, 'releaseGroupId', ?2), ?3, ?4)",
                (rel_1, grp_2, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    store.close().unwrap();

    wipe_all_derived_tables(&db_path);
    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);
    let (got_grp, got_pres): (i64, Option<String>) = reopened
        .read(|c| {
            Ok(c.query_row(
                "SELECT r.release_group_id, g.presentation
                 FROM release r JOIN release_group g ON g.id = r.release_group_id
                 WHERE r.id = ?1",
                [rel_1],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!((got_grp, got_pres.as_deref()), (grp_2, Some("expanded")));
    reopened.close().unwrap();
}

#[test]
fn reclaimed_release_preserves_standing_release_group_choice_across_wipe() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x57; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(&root_dir).unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.no-artist.flac"),
        root_dir.join("02.flac"),
    )
    .unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0x70, 0x71);

    let (rel_a, grp_b): (i64, i64) = store
        .read(|c| {
            let ra: i64 = c.query_row(
                "SELECT p.release_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = '01.flac'",
                [],
                |r| r.get(0),
            )?;
            let gb: i64 = c.query_row(
                "SELECT p.release_group_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = '02.flac'",
                [],
                |r| r.get(0),
            )?;
            Ok((ra, gb))
        })
        .unwrap();

    // Choose grp_b for rel_a, then retag 01.flac (same audio, no album) so rel_a empties
    // completely (no placement names rel_a) while entity_emptied_memory keeps 01.flac -> rel_a.
    store
        .write(decision_request("curation.chooseB"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'release_group_choice', 'actor', 'person',
                         json_object('releaseId', ?1, 'releaseGroupId', ?2), ?3, ?4)",
                (rel_a, grp_b, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);

    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.retagged.flac"),
        root_dir.join("01.flac"),
    )
    .unwrap();
    scan_on_disk(&server, &store, &source, 0x72, 0x73);
    store.close().unwrap();

    // Wipe derived tables while zero placements name rel_a, then restore 01.flac tags:
    // rel_a is reclaimed via entity_emptied_memory and must preserve its standing grp_b choice.
    wipe_all_derived_tables(&db_path);
    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("01.flac"),
    )
    .unwrap();
    scan_on_disk(&server, &reopened, &source, 0x74, 0x75);
    let got_grp: i64 = reopened
        .read(|c| {
            Ok(c.query_row(
                "SELECT release_group_id FROM release WHERE id = ?1",
                [rel_a],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(got_grp, grp_b);
    reopened.close().unwrap();
}

#[test]
fn standing_release_merge_on_reopen_keeps_track_and_placement_aligned() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x58; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(root_dir.join("A")).unwrap();
    std::fs::create_dir_all(root_dir.join("B")).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("A/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.no-artist.flac"),
        root_dir.join("B/01.flac"),
    )
    .unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0x80, 0x81);

    let (t1, rel_a, rel_b): (i64, i64, i64) = store
        .read(|c| {
            let (t, ra): (i64, i64) = c.query_row(
                "SELECT p.track_id, p.release_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'A/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let rb: i64 = c.query_row(
                "SELECT p.release_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'B/01.flac'",
                [],
                |r| r.get(0),
            )?;
            Ok((t, ra, rb))
        })
        .unwrap();

    // Seed an already-projected standing release merge (simulating migrated state):
    // entity_successor has rel_a -> rel_b while track and placement keep rel_a.
    let scoped = req("test.seedMerge").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    store
        .write(scoped, move |write| {
            let rev = write.rev();
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                         json_object('entityKind', 'release',
                                     'fromEntityId', ?1, 'toEntityId', ?2),
                         ?3, ?4)",
                (rel_a, rel_b, write.now_ms(), rev),
            )?;
            write.connection().execute(
                "INSERT OR REPLACE INTO entity_successor (entity_id, kind, successor_id, rev)
                 VALUES (?1, 'release', ?2, ?3)",
                (rel_a, rel_b, rev),
            )?;
            Ok(String::new())
        })
        .unwrap();
    store.close().unwrap();

    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    reopened.rebuild_display(req("test.rebuild")).unwrap();
    let (track_rel, place_rel): (i64, i64) = reopened
        .read(|c| {
            Ok(c.query_row(
                "SELECT t.release_id, p.release_id FROM placement p
                 JOIN track t ON t.id = p.track_id WHERE t.id = ?1",
                [t1],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!((track_rel, place_rel), (rel_a, rel_a));
    reopened.close().unwrap();
}

#[test]
fn merged_release_reopen_leaves_entity_emptied_memory_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x59; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(root_dir.join("X")).unwrap();
    std::fs::create_dir_all(root_dir.join("Y")).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("X/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.compilation.flac"),
        root_dir.join("Y/01.flac"),
    )
    .unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0x90, 0x91);

    let (rel_a, grp_a, rel_b): (i64, i64, i64) = store
        .read(|c| {
            let (ra, ga): (i64, i64) = c.query_row(
                "SELECT p.release_id, p.release_group_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'X/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let rb: i64 = c.query_row(
                "SELECT p.release_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Y/01.flac'",
                [],
                |r| r.get(0),
            )?;
            Ok((ra, ga, rb))
        })
        .unwrap();

    store
        .write(decision_request("curation.mergeRel"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                         json_object('entityKind', 'release',
                                     'fromEntityId', ?1, 'toEntityId', ?2),
                         ?3, ?4)",
                (rel_a, rel_b, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);

    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("X/01-copy.flac"),
    )
    .unwrap();
    scan_on_disk(&server, &store, &source, 0x92, 0x93);
    let emptied_before: Vec<(i64, i64, i64)> = store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT entity_id, source_item_id, rev FROM entity_emptied_memory
                 WHERE entity_id IN (?1, ?2) ORDER BY entity_id, source_item_id",
            )?;
            Ok(stmt
                .query_map((rel_a, grp_a), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    store.close().unwrap();

    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    reopened.rebuild_display(req("test.rebuild")).unwrap();
    let emptied_after: Vec<(i64, i64, i64)> = reopened
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT entity_id, source_item_id, rev FROM entity_emptied_memory
                 WHERE entity_id IN (?1, ?2) ORDER BY entity_id, source_item_id",
            )?;
            Ok(stmt
                .query_map((rel_a, grp_a), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(emptied_after, emptied_before);
    reopened.close().unwrap();
}

#[test]
fn disagreement_healing_updates_shown_releases_for_subsequent_move() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x5a; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(&root_dir).unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();
    for name in ["01.flac", "02.flac"] {
        std::fs::copy(
            crate::media_fixtures::fixtures().join("a.flac"),
            root_dir.join(name),
        )
        .unwrap();
    }
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.no-artist.flac"),
        root_dir.join("other.flac"),
    )
    .unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0xa0, 0xa1);

    let (t1_id, t2_id, rel_1, grp_1, grp_2): (i64, i64, i64, i64, i64) = store
        .read(|c| {
            let (t1, r1, g1): (i64, i64, i64) = c.query_row(
                "SELECT p.source_item_id, p.release_id, p.release_group_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = '01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let t2: i64 = c.query_row(
                "SELECT id FROM source_item WHERE provider_key = '02.flac'",
                [],
                |r| r.get(0),
            )?;
            let g2: i64 = c.query_row(
                "SELECT p.release_group_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'other.flac'",
                [],
                |r| r.get(0),
            )?;
            Ok((t1, t2, r1, g1, g2))
        })
        .unwrap();

    // Move rel_1 -> grp_2, retire 02.flac and retag 01.flac to albumless so rel_1 is
    // all-retired (only retired 02.flac keeps rel_1 in placement), then corrupt release to grp_1.
    store
        .write(decision_request("curation.groupChoice"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'release_group_choice', 'actor', 'person',
                         json_object('releaseId', ?1, 'releaseGroupId', ?2), ?3, ?4)",
                (rel_1, grp_2, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    std::fs::remove_file(root_dir.join("02.flac")).unwrap();
    store
        .record(
            req("scan.retireTwo"),
            source.row,
            vec![crate::scan_store::RecordOp::Displace(t2_id)],
            String::new(),
        )
        .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.retagged.flac"),
        root_dir.join("01.flac"),
    )
    .unwrap();
    scan_on_disk(&server, &store, &source, 0xa2, 0xa3);
    let _ = t1_id;
    let scoped =
        req("test.corruptWarm").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    store
        .write(scoped, move |write| {
            let rev = write.rev();
            write.connection().execute(
                "UPDATE release SET release_group_id = ?1, rev = ?2 WHERE id = ?3",
                (grp_1, rev, rel_1),
            )?;
            Ok(String::new())
        })
        .unwrap();
    store.close().unwrap();

    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    reopened.rebuild_display(req("test.heal")).unwrap();

    // Without reopening: move rel_1 back to grp_1 and restore 01.flac tags so 01.flac reclaims
    // rel_1 back into grp_1. Because shown.releases was updated to grp_2, release updates too.
    reopened
        .write(decision_request("curation.chooseBack"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'release_group_choice', 'actor', 'person',
                         json_object('releaseId', ?1, 'releaseGroupId', ?2), ?3, ?4)",
                (rel_1, grp_1, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("01.flac"),
    )
    .unwrap();
    scan_on_disk(&server, &reopened, &source, 0xa4, 0xa5);
    let rel_grp: i64 = reopened
        .read(|c| {
            Ok(c.query_row(
                "SELECT release_group_id FROM release WHERE id = ?1",
                [rel_1],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(rel_grp, grp_1);
    reopened.close().unwrap();
}

#[test]
fn reclaimed_group_preserves_presentation_across_wipe() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x5b; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(&root_dir).unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("01.flac"),
    )
    .unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0xb0, 0xb1);

    let grp_a: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT p.release_group_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = '01.flac'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    store
        .write(decision_request("curation.pres"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'group_presentation', 'actor', 'person',
                         json_object('releaseGroupId', ?1, 'presentation', 'expanded'),
                         ?2, ?3)",
                (grp_a, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);

    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.retagged.flac"),
        root_dir.join("01.flac"),
    )
    .unwrap();
    scan_on_disk(&server, &store, &source, 0xb2, 0xb3);
    store.close().unwrap();

    wipe_all_derived_tables(&db_path);
    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);
    // Unrelated empty group must NOT be materialized before reclamation.
    let empty_groups: i64 = reopened
        .read(|c| Ok(c.query_row("SELECT count(*) FROM release_group", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(empty_groups, 0);

    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("01.flac"),
    )
    .unwrap();
    scan_on_disk(&server, &reopened, &source, 0xb4, 0xb5);
    let pres: Option<String> = reopened
        .read(|c| {
            Ok(c.query_row(
                "SELECT presentation FROM release_group WHERE id = ?1",
                [grp_a],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(pres.as_deref(), Some("expanded"));
    reopened.close().unwrap();
}

#[test]
fn merged_release_full_wipe_with_second_copy_leaves_entity_emptied_memory_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x5c; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(root_dir.join("X")).unwrap();
    std::fs::create_dir_all(root_dir.join("Y")).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("X/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.compilation.flac"),
        root_dir.join("Y/01.flac"),
    )
    .unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0xc0, 0xc1);

    let (item_a, rel_a, grp_a, rel_b): (i64, i64, i64, i64) = store
        .read(|c| {
            let (ia, ra, ga): (i64, i64, i64) = c.query_row(
                "SELECT p.source_item_id, p.release_id, p.release_group_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'X/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let rb: i64 = c.query_row(
                "SELECT p.release_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Y/01.flac'",
                [],
                |r| r.get(0),
            )?;
            Ok((ia, ra, ga, rb))
        })
        .unwrap();

    let scoped = req("curation.mergeRel").scoped(WriteScope::CurationOnly, InvalidationSet::NONE);
    let merge_id: i64 = store
        .write(scoped, move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                         json_object('entityKind', 'release',
                                     'fromEntityId', ?1, 'toEntityId', ?2),
                         ?3, ?4)",
                (rel_a, rel_b, write.now_ms(), write.rev()),
            )?;
            let id = write.connection().last_insert_rowid();
            write.advance_catalog_revision();
            Ok(id.to_string())
        })
        .unwrap()
        .result_json
        .parse()
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);

    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("X/01-copy.flac"),
    )
    .unwrap();
    scan_on_disk(&server, &store, &source, 0xc2, 0xc3);

    let emptied_before: Vec<(i64, i64, i64)> = store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT entity_id, source_item_id, rev FROM entity_emptied_memory
                 WHERE entity_id IN (?1, ?2) ORDER BY entity_id, source_item_id",
            )?;
            Ok(stmt
                .query_map((rel_a, grp_a), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(emptied_before.len(), 2);
    assert!(emptied_before.iter().all(|&(_, si, _)| si == item_a));
    store.close().unwrap();

    wipe_all_derived_tables(&db_path);
    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);
    let emptied_after: Vec<(i64, i64, i64)> = reopened
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT entity_id, source_item_id, rev FROM entity_emptied_memory
                 WHERE entity_id IN (?1, ?2) ORDER BY entity_id, source_item_id",
            )?;
            Ok(stmt
                .query_map((rel_a, grp_a), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(emptied_after, emptied_before);

    // Withdrawing the merge after full wipe restores rel_a/grp_a and clears emptied memory.
    reopened
        .write(
            decision_request("curation.withdrawMergeRel"),
            move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record,
                    withdraws_id, decided_at_ms, rev)
                 VALUES (randomblob(16), 'withdraw', 'actor', 'person', '{}', ?1, ?2, ?3)",
                    (merge_id, write.now_ms(), write.rev()),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);
    let (remaining_empty, rel_a_listed, grp_a_listed): (i64, i64, i64) = reopened
        .read(|c| {
            Ok((
                c.query_row(
                    "SELECT count(*) FROM entity_emptied_memory WHERE entity_id IN (?1, ?2)",
                    (rel_a, grp_a),
                    |r| r.get(0),
                )?,
                c.query_row("SELECT listed FROM release WHERE id = ?1", [rel_a], |r| {
                    r.get(0)
                })?,
                c.query_row(
                    "SELECT count(*) FROM release_group
                     WHERE id = ?1 AND display_release_id IS NOT NULL",
                    [grp_a],
                    |r| r.get(0),
                )?,
            ))
        })
        .unwrap();
    assert_eq!((remaining_empty, rel_a_listed, grp_a_listed), (0, 1, 1));
    reopened.close().unwrap();
}

#[test]
fn merged_recording_reopen_leaves_target_emptied_memory_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x5d; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(root_dir.join("X")).unwrap();
    std::fs::create_dir_all(root_dir.join("Y")).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("X/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.no-artist.flac"),
        root_dir.join("Y/01.flac"),
    )
    .unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0xd0, 0xd1);

    let (rec_a, item_b, rec_b): (i64, i64, i64) = store
        .read(|c| {
            let ra: i64 = c.query_row(
                "SELECT p.recording_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'X/01.flac'",
                [],
                |r| r.get(0),
            )?;
            let (ib, rb): (i64, i64) = c.query_row(
                "SELECT p.source_item_id, p.recording_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Y/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((ra, ib, rb))
        })
        .unwrap();

    let scoped = req("curation.mergeRec").scoped(WriteScope::CurationOnly, InvalidationSet::NONE);
    let merge_id: i64 = store
        .write(scoped, move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                         json_object('entityKind', 'recording',
                                     'fromEntityId', ?1, 'toEntityId', ?2),
                         ?3, ?4)",
                (rec_a, rec_b, write.now_ms(), write.rev()),
            )?;
            let id = write.connection().last_insert_rowid();
            write.advance_catalog_revision();
            Ok(id.to_string())
        })
        .unwrap()
        .result_json
        .parse()
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);

    std::fs::remove_file(root_dir.join("Y/01.flac")).unwrap();
    store
        .record(
            req("scan.retireB"),
            source.row,
            vec![crate::scan_store::RecordOp::Displace(item_b)],
            String::new(),
        )
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);

    let emptied_before: Vec<(i64, i64)> = store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT source_item_id, rev FROM entity_emptied_memory
                 WHERE entity_id = ?1 ORDER BY source_item_id",
            )?;
            Ok(stmt
                .query_map([rec_b], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(emptied_before.len(), 1);
    assert_eq!(emptied_before[0].0, item_b);
    store.close().unwrap();

    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    reopened.rebuild_display(req("test.rebuild")).unwrap();
    let emptied_after: Vec<(i64, i64)> = reopened
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT source_item_id, rev FROM entity_emptied_memory
                 WHERE entity_id = ?1 ORDER BY source_item_id",
            )?;
            Ok(stmt
                .query_map([rec_b], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(emptied_after, emptied_before);

    // Withdrawing rec_a -> rec_b clears entity_successor while keeping rec_b's emptied memory.
    reopened
        .write(
            decision_request("curation.withdrawMergeRec"),
            move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record,
                    withdraws_id, decided_at_ms, rev)
                 VALUES (randomblob(16), 'withdraw', 'actor', 'person', '{}', ?1, ?2, ?3)",
                    (merge_id, write.now_ms(), write.rev()),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);
    let (succ_count, emptied_after_withdraw): (i64, Vec<(i64, i64)>) = reopened
        .read(|c| {
            let sc: i64 = c.query_row(
                "SELECT count(*) FROM entity_successor WHERE entity_id = ?1",
                [rec_a],
                |r| r.get(0),
            )?;
            let mut stmt = c.prepare(
                "SELECT source_item_id, rev FROM entity_emptied_memory
                 WHERE entity_id = ?1 ORDER BY source_item_id",
            )?;
            let ew = stmt
                .query_map([rec_b], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            Ok((sc, ew))
        })
        .unwrap();
    assert_eq!(succ_count, 0);
    assert_eq!(emptied_after_withdraw, emptied_before);
    reopened.close().unwrap();
}

#[test]
fn merged_recording_reopen_before_retire_leaves_target_emptied_memory_clean() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x5e; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(root_dir.join("X")).unwrap();
    std::fs::create_dir_all(root_dir.join("Y")).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("X/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.no-artist.flac"),
        root_dir.join("Y/01.flac"),
    )
    .unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0xd4, 0xd5);

    let (rec_a, item_b, rec_b): (i64, i64, i64) = store
        .read(|c| {
            let ra: i64 = c.query_row(
                "SELECT p.recording_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'X/01.flac'",
                [],
                |r| r.get(0),
            )?;
            let (ib, rb): (i64, i64) = c.query_row(
                "SELECT p.source_item_id, p.recording_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Y/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((ra, ib, rb))
        })
        .unwrap();

    store
        .write(decision_request("curation.mergeRec"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                         json_object('entityKind', 'recording',
                                     'fromEntityId', ?1, 'toEntityId', ?2),
                         ?3, ?4)",
                (rec_a, rec_b, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    store.close().unwrap();

    // Reopen warm BEFORE retiring item_b so load_snapshot hydrates rec_a vs rec_b directly.
    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    std::fs::remove_file(root_dir.join("Y/01.flac")).unwrap();
    reopened
        .record(
            req("scan.retireB"),
            source.row,
            vec![crate::scan_store::RecordOp::Displace(item_b)],
            String::new(),
        )
        .unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);

    let emptied: Vec<i64> = reopened
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT source_item_id FROM entity_emptied_memory
                 WHERE entity_id = ?1 ORDER BY source_item_id",
            )?;
            Ok(stmt
                .query_map([rec_b], |r| r.get(0))?
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(emptied, vec![item_b]);
    reopened.close().unwrap();
}

#[test]
fn merged_release_move_sibling_in_shared_group_keeps_emptied_memory_clean() {
    for full_wipe in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
        let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
        let server_id = Id::from_bytes([0x5f; 16]);
        let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
        let root_dir = dir.path().join("music");
        for sub in ["X", "Y", "Z"] {
            std::fs::create_dir_all(root_dir.join(sub)).unwrap();
        }
        std::fs::copy(
            crate::media_fixtures::fixtures().join("a.flac"),
            root_dir.join("X/01.flac"),
        )
        .unwrap();
        std::fs::copy(
            crate::media_fixtures::fixtures().join("b.compilation.flac"),
            root_dir.join("Y/01.flac"),
        )
        .unwrap();
        std::fs::copy(
            crate::media_fixtures::fixtures().join("b.no-artist.flac"),
            root_dir.join("Z/01.flac"),
        )
        .unwrap();
        server.add_root("main", root_dir.to_str().unwrap()).unwrap();

        let db_path = dir.path().join("library.db");
        let hub = crate::ServerIdentity {
            server_id,
            public_key: [0; 32],
            name: "hub".to_owned(),
            role: crate::Role::Unassigned,
            library_id: None,
            created_at_ms: 1_000,
        };
        let (store, _) = crate::LibraryStore::create(
            &db_path,
            &hub,
            req("library.create"),
            |_| String::new(),
            clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        store
            .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
            .unwrap();
        let source = store
            .sources()
            .unwrap()
            .into_iter()
            .find(|s| s.name == "main")
            .unwrap();
        scan_on_disk(&server, &store, &source, 0xe0, 0xe1);

        let (rel_a, grp_g, rel_b, item_c, rel_c, grp_c): (i64, i64, i64, i64, i64, i64) = store
            .read(|c| {
                let (ra, gg): (i64, i64) = c.query_row(
                    "SELECT p.release_id, p.release_group_id FROM placement p
                     JOIN source_item si ON si.id = p.source_item_id
                     WHERE si.provider_key = 'X/01.flac'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let rb: i64 = c.query_row(
                    "SELECT p.release_id FROM placement p
                     JOIN source_item si ON si.id = p.source_item_id
                     WHERE si.provider_key = 'Y/01.flac'",
                    [],
                    |r| r.get(0),
                )?;
                let (ic, rc, gc): (i64, i64, i64) = c.query_row(
                    "SELECT p.source_item_id, p.release_id, p.release_group_id
                     FROM placement p JOIN source_item si ON si.id = p.source_item_id
                     WHERE si.provider_key = 'Z/01.flac'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
                Ok((ra, gg, rb, ic, rc, gc))
            })
            .unwrap();

        // Put C into G alongside A, then merge A -> B (B lives in grp_b, G stays live via C).
        store
            .write(decision_request("curation.joinG"), move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (randomblob(16), 'release_group_choice', 'actor', 'person',
                             json_object('releaseId', ?1, 'releaseGroupId', ?2), ?3, ?4)",
                    (rel_c, grp_g, write.now_ms(), write.rev()),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            })
            .unwrap();
        assert!(store.catch_up_catalog_unbounded().unwrap().projected);
        store
            .write(decision_request("curation.mergeRel"), move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                             json_object('entityKind', 'release',
                                         'fromEntityId', ?1, 'toEntityId', ?2),
                             ?3, ?4)",
                    (rel_a, rel_b, write.now_ms(), write.rev()),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            })
            .unwrap();
        assert!(store.catch_up_catalog_unbounded().unwrap().projected);
        store.close().unwrap();

        if full_wipe {
            wipe_all_derived_tables(&db_path);
        }
        let reopened =
            crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
        reopened
            .write(decision_request("curation.moveCOut"), move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (randomblob(16), 'release_group_choice', 'actor', 'person',
                             json_object('releaseId', ?1, 'releaseGroupId', ?2), ?3, ?4)",
                    (rel_c, grp_c, write.now_ms(), write.rev()),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            })
            .unwrap();
        assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);

        let emptied: Vec<i64> = reopened
            .read(|c| {
                let mut stmt = c.prepare(
                    "SELECT source_item_id FROM entity_emptied_memory
                     WHERE entity_id = ?1 ORDER BY source_item_id",
                )?;
                Ok(stmt
                    .query_map([grp_g], |r| r.get(0))?
                    .collect::<Result<_, _>>()?)
            })
            .unwrap();
        assert_eq!(emptied, vec![item_c]);
        reopened.close().unwrap();
    }
}

#[test]
fn pending_release_merge_withdraw_across_full_wipe_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x60; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(root_dir.join("X")).unwrap();
    std::fs::create_dir_all(root_dir.join("Y")).unwrap();
    std::fs::create_dir_all(root_dir.join("Z")).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.no-artist.flac"),
        root_dir.join("X/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.flac"),
        root_dir.join("Y/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.compilation.flac"),
        root_dir.join("Z/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.compilation.flac"),
        root_dir.join("Z/02.flac"),
    )
    .unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0xf0, 0xf1);

    let (rel_a, grp_a, item_b, rel_b): (i64, i64, i64, i64) = store
        .read(|c| {
            let (ra, ga): (i64, i64) = c.query_row(
                "SELECT p.release_id, p.release_group_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'X/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let (ib, rb): (i64, i64) = c.query_row(
                "SELECT p.source_item_id, p.release_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Y/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((ra, ga, ib, rb))
        })
        .unwrap();

    let scoped = req("curation.mergeRel").scoped(WriteScope::CurationOnly, InvalidationSet::NONE);
    let merge_id: i64 = store
        .write(scoped, move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                         json_object('entityKind', 'release',
                                     'fromEntityId', ?1, 'toEntityId', ?2),
                         ?3, ?4)",
                (rel_a, rel_b, write.now_ms(), write.rev()),
            )?;
            let id = write.connection().last_insert_rowid();
            write.advance_catalog_revision();
            Ok(id.to_string())
        })
        .unwrap()
        .result_json
        .parse()
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);

    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.no-artist.flac"),
        root_dir.join("X/01-copy.flac"),
    )
    .unwrap();
    scan_on_disk(&server, &store, &source, 0xf2, 0xf3);

    // Move Y/01.flac off rel_b onto Z/01.flac's release rel_d while rel_a keeps rel_b live.
    let x_items: Vec<i64> = store
        .read(|c| {
            let mut s = c.prepare(
                "SELECT p.source_item_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key LIKE 'X/%' ORDER BY si.provider_key",
            )?;
            let ids: Vec<i64> = s.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
            Ok(ids)
        })
        .unwrap();
    let scoped = req("curation.keepApart").scoped(WriteScope::CurationOnly, InvalidationSet::NONE);
    store
        .write(scoped, move |write| {
            let rec = serde_json::json!({
                "about": "album",
                "left": x_items,
                "right": [item_b],
            })
            .to_string();
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'keep_apart', 'actor', 'person', ?1, ?2, ?3)",
                (rec, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.compilation.flac"),
        root_dir.join("Y/01.flac"),
    )
    .unwrap();
    scan_on_disk(&server, &store, &source, 0xf4, 0xf5);
    let rel_d: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT release_id FROM placement WHERE source_item_id = ?1",
                [item_b],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_ne!(rel_d, rel_b);

    // Commit withdraw without projecting, wipe derived tables, then catch up on reopen.
    store
        .write(
            decision_request("curation.withdrawMergeRel"),
            move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record,
                    withdraws_id, decided_at_ms, rev)
                 VALUES (randomblob(16), 'withdraw', 'actor', 'person', '{}', ?1, ?2, ?3)",
                    (merge_id, write.now_ms(), write.rev()),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    store.close().unwrap();

    wipe_all_derived_tables(&db_path);
    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);

    let (cleared_a, rel_a_listed, grp_a_ok, x_rels, succ_b): (
        i64,
        i64,
        i64,
        Vec<(i64, i64)>,
        Option<i64>,
    ) = reopened
        .read(|c| {
            let ca: i64 = c.query_row(
                "SELECT count(*) FROM entity_emptied_memory WHERE entity_id IN (?1, ?2)",
                (rel_a, grp_a),
                |r| r.get(0),
            )?;
            let ral: i64 =
                c.query_row("SELECT listed FROM release WHERE id = ?1", [rel_a], |r| {
                    r.get(0)
                })?;
            let gao: i64 = c.query_row(
                "SELECT count(*) FROM release_group
                 WHERE id = ?1 AND display_release_id IS NOT NULL",
                [grp_a],
                |r| r.get(0),
            )?;
            let mut sx = c.prepare(
                "SELECT p.release_id, t.release_id
                 FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 JOIN track t ON t.id = p.track_id
                 WHERE si.provider_key LIKE 'X/%' ORDER BY si.provider_key",
            )?;
            let xr = sx
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            let sb: Option<i64> = rusqlite::OptionalExtension::optional(c.query_row(
                "SELECT successor_id FROM entity_successor WHERE entity_id = ?1",
                [rel_b],
                |r| r.get(0),
            ))?;
            Ok((ca, ral, gao, xr, sb))
        })
        .unwrap();
    assert_eq!((cleared_a, rel_a_listed, grp_a_ok), (0, 1, 1));
    assert_eq!(x_rels, vec![(rel_a, rel_a), (rel_a, rel_a)]);
    // Choice A cold-wipe caveat: emptied tombstone rel_b redirects via origin_memory to rel_d.
    assert_eq!(succ_b, Some(rel_d));
    reopened.close().unwrap();
}

#[test]
fn merged_release_warm_reopen_disagreed_placement_respects_chosen_group() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x61; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    for sub in ["X", "Y", "Z"] {
        std::fs::create_dir_all(root_dir.join(sub)).unwrap();
    }
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("X/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.compilation.flac"),
        root_dir.join("Y/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.no-artist.flac"),
        root_dir.join("Z/01.flac"),
    )
    .unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0x11, 0x12);

    let (item_a, rel_a, item_b, rel_b, item_c, rel_c, grp_h, grp_g): (
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
    ) = store
        .read(|c| {
            let (ia, ra): (i64, i64) = c.query_row(
                "SELECT p.source_item_id, p.release_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'X/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let (ib, rb, gh): (i64, i64, i64) = c.query_row(
                "SELECT p.source_item_id, p.release_id, p.release_group_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Y/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let (ic, rc, gg): (i64, i64, i64) = c.query_row(
                "SELECT p.source_item_id, p.release_id, p.release_group_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Z/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            Ok((ia, ra, ib, rb, ic, rc, gh, gg))
        })
        .unwrap();

    // Put B in grp_g, merge A -> B, then corrupt B's placement row to grp_h (disagreed).
    store
        .write(decision_request("curation.chooseG"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'release_group_choice', 'actor', 'person',
                         json_object('releaseId', ?1, 'releaseGroupId', ?2), ?3, ?4)",
                (rel_b, grp_g, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    store
        .write(decision_request("curation.mergeAB"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                         json_object('entityKind', 'release',
                                     'fromEntityId', ?1, 'toEntityId', ?2),
                         ?3, ?4)",
                (rel_a, rel_b, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    let scoped =
        req("test.disagreePlacementB").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    store
        .write(scoped, move |write| {
            let rev = write.rev();
            write.connection().execute(
                "UPDATE placement SET release_group_id = ?1, rev = ?2 WHERE source_item_id = ?3",
                (grp_h, rev, item_b),
            )?;
            Ok(String::new())
        })
        .unwrap();
    store.close().unwrap();

    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    // Move B and C away from grp_g into grp_h; grp_g must record A+B+C (not miss A+B!).
    let grp_a: i64 = reopened
        .read(|c| {
            Ok(c.query_row(
                "SELECT release_group_id FROM placement WHERE source_item_id = ?1",
                [item_a],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    reopened
        .write(decision_request("curation.moveBC"), move |write| {
            let conn = write.connection();
            for (rel, grp) in [(rel_b, grp_h), (rel_c, grp_a)] {
                conn.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (randomblob(16), 'release_group_choice', 'actor', 'person',
                             json_object('releaseId', ?1, 'releaseGroupId', ?2), ?3, ?4)",
                    (rel, grp, write.now_ms(), write.rev()),
                )?;
            }
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);

    let (emptied_g, emptied_h): (Vec<i64>, i64) = reopened
        .read(|c| {
            let mut s = c.prepare(
                "SELECT source_item_id FROM entity_emptied_memory
                 WHERE entity_id = ?1 ORDER BY source_item_id",
            )?;
            let eg = s
                .query_map([grp_g], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            let eh: i64 = c.query_row(
                "SELECT count(*) FROM entity_emptied_memory WHERE entity_id = ?1",
                [grp_h],
                |r| r.get(0),
            )?;
            Ok((eg, eh))
        })
        .unwrap();
    let mut want = vec![item_a, item_b, item_c];
    want.sort_unstable();
    assert_eq!(emptied_g, want);
    assert_eq!(emptied_h, 0);
    reopened.close().unwrap();
}

#[test]
fn merged_release_cold_wipe_albumless_target_respects_chosen_group() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x62; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(root_dir.join("X")).unwrap();
    std::fs::create_dir_all(root_dir.join("Y")).unwrap();
    std::fs::create_dir_all(root_dir.join("Z")).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("X/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.compilation.flac"),
        root_dir.join("Y/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.no-artist.flac"),
        root_dir.join("Z/01.flac"),
    )
    .unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0x21, 0x22);

    let (item_a, rel_a, rel_b, grp_g): (i64, i64, i64, i64) = store
        .read(|c| {
            let (ia, ra): (i64, i64) = c.query_row(
                "SELECT p.source_item_id, p.release_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'X/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let rb: i64 = c.query_row(
                "SELECT p.release_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Y/01.flac'",
                [],
                |r| r.get(0),
            )?;
            let gg: i64 = c.query_row(
                "SELECT p.release_group_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Z/01.flac'",
                [],
                |r| r.get(0),
            )?;
            Ok((ia, ra, rb, gg))
        })
        .unwrap();

    // Put B in grp_g, merge A -> B, make B's native file albumless so placement has no B row.
    store
        .write(decision_request("curation.chooseG"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'release_group_choice', 'actor', 'person',
                         json_object('releaseId', ?1, 'releaseGroupId', ?2), ?3, ?4)",
                (rel_b, grp_g, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    store
        .write(decision_request("curation.mergeAB"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                         json_object('entityKind', 'release',
                                     'fromEntityId', ?1, 'toEntityId', ?2),
                         ?3, ?4)",
                (rel_a, rel_b, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.retagged.flac"),
        root_dir.join("Y/01.flac"),
    )
    .unwrap();
    scan_on_disk(&server, &store, &source, 0x23, 0x24);

    // Retire Z/01.flac so grp_g has only B (kept live by A), exclude A unprojected, then wipe.
    let item_z: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM source_item WHERE provider_key = 'Z/01.flac'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    std::fs::remove_file(root_dir.join("Z/01.flac")).unwrap();
    store
        .record(
            req("scan.retireZ"),
            source.row,
            vec![crate::scan_store::RecordOp::Displace(item_z)],
            String::new(),
        )
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    store.close().unwrap();

    // Wipe derived tables, then retag X/01.flac albumless on reopen so grp_g empties.
    wipe_all_derived_tables(&db_path);
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.retagged.flac"),
        root_dir.join("X/01.flac"),
    )
    .unwrap();
    let reopened =
        crate::LibraryStore::open(&db_path, server_id, clock.clone(), entropy.clone()).unwrap();
    scan_on_disk(&server, &reopened, &source, 0x25, 0x26);

    let emptied_g: Vec<i64> = reopened
        .read(|c| {
            let mut s = c.prepare(
                "SELECT source_item_id FROM entity_emptied_memory
                 WHERE entity_id = ?1 ORDER BY source_item_id",
            )?;
            Ok(s.query_map([grp_g], |r| r.get(0))?
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(emptied_g, vec![item_a]);
    reopened.close().unwrap();
}

#[test]
fn cold_rebuild_preserves_albumless_retired_track_target_across_track_merge() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x63; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(root_dir.join("X")).unwrap();
    std::fs::create_dir_all(root_dir.join("Y")).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.flac"),
        root_dir.join("X/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.retagged.flac"),
        root_dir.join("Y/01.flac"),
    )
    .unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0x10, 0x11);

    let (track_x, rec_x, rel_r, item_y, track_y, rec_y): (i64, i64, i64, i64, i64, i64) = store
        .read(|c| {
            let (tx, rcx, rr): (i64, i64, i64) = c.query_row(
                "SELECT p.track_id, p.recording_id, p.release_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'X/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let (iy, ty, rcy, ry): (i64, i64, i64, Option<i64>) = c.query_row(
                "SELECT p.source_item_id, p.track_id, p.recording_id, p.release_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Y/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            assert_eq!(ry, None);
            Ok((tx, rcx, rr, iy, ty, rcy))
        })
        .unwrap();
    assert_ne!(rec_x, rec_y);

    store
        .write(decision_request("curation.mergeTrack"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                         json_object('entityKind', 'track',
                                     'fromEntityId', ?1, 'toEntityId', ?2),
                         ?3, ?4)",
                (track_x, track_y, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);

    std::fs::remove_file(root_dir.join("Y/01.flac")).unwrap();
    store
        .record(
            req("scan.retireY"),
            source.row,
            vec![crate::scan_store::RecordOp::Displace(item_y)],
            String::new(),
        )
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    store.close().unwrap();

    wipe_all_derived_tables(&db_path);
    let reopened = crate::LibraryStore::open(&db_path, server_id, clock, entropy).unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);

    let (rebuilt_y, rebuilt_x): ((i64, Option<i64>), (i64, Option<i64>)) = reopened
        .read(|c| {
            let y = c.query_row(
                "SELECT recording_id, release_id FROM track WHERE id = ?1",
                [track_y],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let x = c.query_row(
                "SELECT recording_id, release_id FROM track WHERE id = ?1",
                [track_x],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let mut fks: Vec<(String, i64, String, i64)> = Vec::new();
            for tbl in ["placement", "track", "release", "recording"] {
                let mut fk = c.prepare(&format!("PRAGMA foreign_key_check({tbl})"))?;
                for row in fk.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))? {
                    fks.push(row?);
                }
            }
            assert!(fks.is_empty(), "unexpected FK violations: {fks:?}");
            Ok((y, x))
        })
        .unwrap();
    assert_eq!(rebuilt_y, (rec_y, None));
    assert_eq!(rebuilt_x, (rec_x, Some(rel_r)));
    reopened.close().unwrap();
}

#[test]
fn cold_rebuild_with_scrobble_subject_preserves_albumless_track_target() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(1_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x65; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(root_dir.join("X")).unwrap();
    std::fs::create_dir_all(root_dir.join("Y")).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.flac"),
        root_dir.join("X/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.retagged.flac"),
        root_dir.join("Y/01.flac"),
    )
    .unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0x10, 0x11);

    let (track_x, rec_x, rel_r, track_y, rec_y): (i64, i64, i64, i64, i64) = store
        .read(|c| {
            let (tx, rcx, rr): (i64, i64, i64) = c.query_row(
                "SELECT p.track_id, p.recording_id, p.release_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'X/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let (ty, rcy, ry): (i64, i64, Option<i64>) = c.query_row(
                "SELECT p.track_id, p.recording_id, p.release_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Y/01.flac'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(ry, None);
            Ok((tx, rcx, rr, ty, rcy))
        })
        .unwrap();
    assert_ne!(rec_x, rec_y);

    // Bind a pinned scrobble_subject to albumless track_y, then move Y/01.flac onto an album.
    let account = store
        .history()
        .ensure_service_account("lastfm", "listener", None)
        .unwrap();
    let batch = ritornel_source::Batch {
        records: vec![ritornel_source::ImportRecord {
            source_key: b"retagged-solo".to_vec(),
            played_at_ms: 1_000,
            track: ritornel_source::TrackText {
                artist: "Somebody Else".to_owned(),
                album: None,
                title: "Another Name Entirely".to_owned(),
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
    store
        .history()
        .ingest(crate::Observations::Imports {
            account,
            batch: &batch,
            full: false,
        })
        .unwrap();
    let matched = store.history().match_library_for(account).unwrap();
    let subj_item: i64 = store
        .read(|c| {
            let (id, r, t, rel, grp): (i64, i64, Option<i64>, Option<i64>, Option<i64>) = c
                .query_row(
                    "SELECT p.source_item_id, p.recording_id, p.track_id,
                            p.release_id, p.release_group_id
                     FROM placement p JOIN source_item si ON si.id = p.source_item_id
                     WHERE si.item_kind = 'scrobble_subject'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )?;
            assert_eq!(
                (r, t, rel, grp),
                (rec_y, Some(track_y), None, None),
                "m={matched}"
            );
            Ok(id)
        })
        .unwrap();
    let scoped =
        req("test.pinScrobble").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    store
        .write(scoped, move |write| {
            write.connection().execute(
                "UPDATE placement SET by_user = 1 WHERE source_item_id = ?1",
                [subj_item],
            )?;
            Ok(String::new())
        })
        .unwrap();

    // Retag Y/01.flac onto an album so only scrobble_subject holds track_y, then merge X -> Y.
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("Y/01.flac"),
    )
    .unwrap();
    scan_on_disk(&server, &store, &source, 0x20, 0x21);
    store
        .write(decision_request("curation.mergeTrack"), move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 VALUES (randomblob(16), 'entity_merge', 'actor', 'person',
                         json_object('entityKind', 'track',
                                     'fromEntityId', ?1, 'toEntityId', ?2),
                         ?3, ?4)",
                (track_x, track_y, write.now_ms(), write.rev()),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    store.close().unwrap();

    wipe_all_derived_tables(&db_path);
    let reopened = crate::LibraryStore::open(&db_path, server_id, clock, entropy).unwrap();
    assert!(reopened.catch_up_catalog_unbounded().unwrap().projected);

    let (rebuilt_y, rebuilt_x): ((i64, Option<i64>), (i64, Option<i64>)) = reopened
        .read(|c| {
            let y = c.query_row(
                "SELECT recording_id, release_id FROM track WHERE id = ?1",
                [track_y],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let x = c.query_row(
                "SELECT recording_id, release_id FROM track WHERE id = ?1",
                [track_x],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let mut fks: Vec<(String, i64, String, i64)> = Vec::new();
            for tbl in ["placement", "track", "release", "recording"] {
                let mut fk = c.prepare(&format!("PRAGMA foreign_key_check({tbl})"))?;
                for row in fk.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))? {
                    fks.push(row?);
                }
            }
            assert!(fks.is_empty(), "unexpected FK violations: {fks:?}");
            Ok((y, x))
        })
        .unwrap();
    assert_eq!(rebuilt_y, (rec_y, None));
    assert_eq!(rebuilt_x, (rec_x, Some(rel_r)));
    reopened.close().unwrap();
}

#[test]
fn disagreed_retired_release_repair_updates_heard_album_id() {
    let dir = tempfile::tempdir().unwrap();
    let clock = std::sync::Arc::new(crate::testing::FixedClock::at(2_000_000));
    let entropy = std::sync::Arc::new(crate::testing::CountingEntropy::default());
    let server_id = Id::from_bytes([0x64; 16]);
    let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let root_dir = dir.path().join("music");
    std::fs::create_dir_all(root_dir.join("X")).unwrap();
    std::fs::create_dir_all(root_dir.join("Y")).unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("a.flac"),
        root_dir.join("X/01.flac"),
    )
    .unwrap();
    std::fs::copy(
        crate::media_fixtures::fixtures().join("b.no-artist.flac"),
        root_dir.join("Y/01.flac"),
    )
    .unwrap();
    server.add_root("main", root_dir.to_str().unwrap()).unwrap();

    let db_path = dir.path().join("library.db");
    let hub = crate::ServerIdentity {
        server_id,
        public_key: [0; 32],
        name: "hub".to_owned(),
        role: crate::Role::Unassigned,
        library_id: None,
        created_at_ms: 1_000,
    };
    let (store, _) = crate::LibraryStore::create(
        &db_path,
        &hub,
        req("library.create"),
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store
        .add_source(req("sources.add"), "main", |s, _| s.public_id.to_string())
        .unwrap();
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|s| s.name == "main")
        .unwrap();
    scan_on_disk(&server, &store, &source, 0x10, 0x11);

    let (item_x, rel_x, grp_x, grp_y, item_uuid, track_uuid, audio_asset_uuid, listener_uuid): (
        i64,
        i64,
        i64,
        i64,
        Id,
        Id,
        Id,
        Id,
    ) = store
        .read(|c| {
            let (ix, rx, gx, iu, tu, au): (i64, i64, i64, Vec<u8>, Vec<u8>, Vec<u8>) = c
                .query_row(
                    "SELECT si.id, p.release_id, p.release_group_id,
                            si.public_uuid, t.public_uuid, aa.public_uuid
                     FROM placement p
                     JOIN source_item si ON si.id = p.source_item_id
                     JOIN source_item_revision sr ON sr.id = si.current_revision_id
                     JOIN audio_asset aa ON aa.id = sr.audio_asset_id
                     JOIN track t ON t.id = p.track_id
                     WHERE si.provider_key = 'X/01.flac'",
                    [],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    },
                )?;
            let gy: i64 = c.query_row(
                "SELECT p.release_group_id
                 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key = 'Y/01.flac'",
                [],
                |r| r.get(0),
            )?;
            let lu: Vec<u8> = c.query_row(
                "SELECT public_uuid FROM listener ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )?;
            Ok((
                ix,
                rx,
                gx,
                gy,
                Id::from_bytes(iu.try_into().unwrap()),
                Id::from_bytes(tu.try_into().unwrap()),
                Id::from_bytes(au.try_into().unwrap()),
                Id::from_bytes(lu.try_into().unwrap()),
            ))
        })
        .unwrap();
    assert_ne!(grp_x, grp_y);

    let listen = ritornel_store::history_record::ListenRecord {
        record_version: ritornel_store::history_record::LISTEN_RECORD_VERSION,
        observation_id: Id::from_bytes([0xaa; 16]).into(),
        played_on_server_id: server_id.into(),
        actor_session_id: None,
        listener_id: listener_uuid.into(),
        source_item_id: item_uuid.into(),
        source_revision_number: 1,
        track_id: track_uuid.into(),
        audio_asset_id: audio_asset_uuid.into(),
        copy_kind: "master".to_owned(),
        started_at_ms: 1_500_000,
        zone_name: None,
        ended_at_ms: 1_500_500,
        started_mono_ms: 100_000,
        ended_mono_ms: Some(100_500),
        handoff_mono_ms: None,
        boot_id: Id::from_bytes([0xb1; 16]).into(),
        start_reason: "user_pick".to_owned(),
        continues_observation_id: None,
        start_position_ms: 0,
        end_position_ms: 500,
        max_position_ms: 500,
        track_duration_ms: 500,
        played_ms: 500,
        heard_ranges: vec![[0, 500]],
        heard_ranges_approximate: false,
        seek_count: 0,
        pause_count: 0,
        end_reason: "finished".to_owned(),
        context_kind: "album".to_owned(),
        context_id: None,
        shuffle: false,
        player_id: None,
        hardware_kind: None,
        via: None,
        output_name: None,
        platform: None,
    };
    store
        .history()
        .ingest(crate::Observations::Listen {
            record: &listen,
            stamps: crate::SendStamps {
                sent_at_ms: 1_501_000,
                sent_mono_ms: 101_000,
                sent_boot: Id::from_bytes([0xb1; 16]),
            },
        })
        .unwrap();

    let heard_before: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT h.release_group_id
                 FROM play_event pe JOIN heard_album h ON h.id = pe.heard_album_id",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(heard_before, grp_x);

    // Retire X/01.flac so rel_x is all-retired, then introduce a release_group disagreement.
    std::fs::remove_file(root_dir.join("X/01.flac")).unwrap();
    store
        .record(
            req("scan.retireX"),
            source.row,
            vec![crate::scan_store::RecordOp::Displace(item_x)],
            String::new(),
        )
        .unwrap();
    assert!(store.catch_up_catalog_unbounded().unwrap().projected);
    store.close().unwrap();

    let raw = rusqlite::Connection::open(&db_path).unwrap();
    raw.execute(
        "UPDATE placement SET release_group_id = ?2 WHERE source_item_id = ?1",
        (item_x, grp_y),
    )
    .unwrap();
    drop(raw);

    let reopened = crate::LibraryStore::open(&db_path, server_id, clock, entropy).unwrap();
    assert!(reopened.resolve(req("catalog.resolve")).unwrap().is_some());

    let (repaired_rel_grp, heard_after): (i64, i64) = reopened
        .read(|c| {
            Ok((
                c.query_row(
                    "SELECT release_group_id FROM release WHERE id = ?1",
                    [rel_x],
                    |r| r.get(0),
                )?,
                c.query_row(
                    "SELECT h.release_group_id
                     FROM play_event pe JOIN heard_album h ON h.id = pe.heard_album_id",
                    [],
                    |r| r.get(0),
                )?,
            ))
        })
        .unwrap();
    assert_eq!(repaired_rel_grp, grp_y);
    assert_eq!(heard_after, grp_y);
    reopened.close().unwrap();
}

/// Titles of songs and tracks, which are shown before the library is resolved. The resolver
/// is stopped in these, so what a correction shows by itself is all there is.
mod corrected_titles {
    use super::*;
    use crate::{LibraryStore, ProjectedWrite};

    /// Two albums, the first with a second copy of its song, and the resolver stopped.
    fn stopped() -> Rig {
        let mut rig = Rig::on_disk();
        rig.put("AlbumA/01.flac", "a.flac");
        rig.put("AlbumB/01.flac", "b.no-artist.flac");
        rig.put("Copy/01.flac", "a.flac");
        rig.scan();
        rig.library.stop_resolver();
        rig
    }

    /// The entry of this kind that the album's file is on.
    fn of_album(rig: &Rig, album: &str, column: &str) -> Id {
        let sql = format!(
            "SELECT e.public_uuid FROM placement p JOIN entity e ON e.id = p.{column}
             JOIN source_item i ON i.id = p.source_item_id WHERE i.provider_key LIKE '{album}/%'"
        );
        let id = |c: &rusqlite::Connection| Ok(c.query_row(&sql, [], |r| r.get(0))?);
        Id::from_bytes(rig.library.read(id).unwrap())
    }

    fn correct(rig: &Rig, kind: Kind, of: Id, title: Option<&str>) -> ProjectedWrite {
        let (library, field) = (&rig.library, "title");
        // The IDs of a rig repeat, but for the time in them.
        rig.clock
            .set(ritornel_store::Clock::now_ms(&*rig.clock) + 1);
        match title {
            Some(title) => library.set_metadata_edit(req("edit"), kind, of, field, title),
            None => {
                let withdrawn = library.withdraw_metadata_edit(req("edit"), kind, of, field);
                withdrawn.map(Option::unwrap)
            }
        }
        .unwrap()
    }

    const DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

    fn reached(gate: &std::sync::mpsc::Receiver<()>) {
        gate.recv_timeout(DEADLINE)
            .expect("no pass came to the gate");
    }

    fn until(what_never_happened: &str, is_so: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + DEADLINE;
        while !is_so() {
            assert!(
                std::time::Instant::now() < deadline,
                "{what_never_happened}"
            );
            // sleep: neither the file nor a lock tells of it.
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn revisions(library: &LibraryStore) -> (i64, i64) {
        let of = library.read(crate::resolver_task::watermarks).unwrap();
        (of.projected_catalog_rev, of.catalog_rev)
    }

    #[test]
    fn shows_what_a_whole_pass_does() {
        let rig = stopped();
        let kinds = [
            (Kind::Recording, "recording_id"),
            (Kind::TrackAppearance, "track_id"),
        ];
        let titles = [Some("Quiet Harbour"), Some("The Quiet Harbour"), None];
        for album in ["AlbumA", "AlbumB"] {
            for (kind, column) in kinds {
                for title in titles {
                    let of = of_album(&rig, album, column);
                    let edited = correct(&rig, kind, of, title);
                    assert!(edited.projected, "{album} {kind:?} {title:?}");
                    let (projected, catalog) = revisions(&rig.library);
                    assert_eq!(projected, edited.written.catalog_revision);
                    assert!(catalog > projected, "it is still to be resolved");
                    let left = rig.library.plan().unwrap();
                    assert!(left.is_none(), "{album} {kind:?} {title:?}: {left:?}");
                }
            }
        }
    }

    #[test]
    fn file_and_search_order_follow() {
        let rig = stopped();
        let track = of_album(&rig, "AlbumA", "track_id");
        correct(
            &rig,
            Kind::TrackAppearance,
            track,
            Some("The Quiet Harbour"),
        );
        let of = "FROM track JOIN search_text s ON s.rowid = track.id
                  WHERE display_title = 'The Quiet Harbour'";
        assert_eq!(
            rig.one(&format!("SELECT filed_title {of}")),
            "quiet harbour"
        );
        assert_eq!(
            rig.one(&format!("SELECT s.title {of}")),
            "the quiet harbour"
        );
    }

    #[test]
    fn next_start_resolves_and_that_alone_decides() {
        let mut rig = stopped();
        let track = of_album(&rig, "AlbumA", "track_id");
        correct(&rig, Kind::TrackAppearance, track, Some("Quiet Harbour"));
        // As though what was shown had been wrong.
        let scoped = req("test.wrong").scoped(WriteScope::Arbitrary, InvalidationSet::NONE);
        let wrong = "UPDATE track SET display_title = 'Wrong', filed_title = 'wrong'
                     WHERE display_title = 'Quiet Harbour'";
        let write = rig.library.write(scoped, move |write| {
            assert_eq!(write.connection().execute(wrong, [])?, 1);
            Ok(String::new())
        });
        write.unwrap();
        rig.restart();
        let again = &rig.library;
        assert!(again.catalog_is_current().unwrap(), "a start need not wait");
        let (projected, catalog) = revisions(again);
        assert!(projected < catalog);
        assert!(again.catch_up_catalog().unwrap().projected);
        let (projected, catalog) = revisions(again);
        assert_eq!(projected, catalog);
        assert!(again.plan().unwrap().is_none());
        let titles = "SELECT count(*) FROM track
                      WHERE display_title = 'Quiet Harbour' AND filed_title = 'quiet harbour'";
        let count: i64 = again
            .read(|c| Ok(c.query_row(titles, [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn what_is_in_doubt_waits_for_the_resolver() {
        // Something else is to be resolved first.
        let rig = stopped();
        let (release, song) = ("release_id", "recording_id");
        let album = of_album(&rig, "AlbumB", release);
        let library = &rig.library;
        let edited = library.set_metadata_edit(req("edit"), Kind::Release, album, "album", "B");
        assert!(!edited.unwrap().projected);
        let of = of_album(&rig, "AlbumA", song);
        assert!(!correct(&rig, Kind::Recording, of, Some("Quiet Harbour")).projected);

        for doubt in [
            // It leads to another, and another leads to it.
            "INSERT INTO entity_successor SELECT a.recording_id, 'recording', b.recording_id, 1
             FROM placement a, placement b WHERE a.recording_id < b.recording_id LIMIT 1",
            // No file of it can be played, or is there.
            "UPDATE source_item SET retired_at_ms = 1",
        ] {
            for album in ["AlbumA", "AlbumB"] {
                let rig = stopped();
                let of = of_album(&rig, album, song);
                let scoped = req("test.doubt").scoped(WriteScope::Arbitrary, InvalidationSet::NONE);
                let write = rig.library.write(scoped, move |write| {
                    assert!(write.connection().execute(doubt, [])? > 0);
                    Ok(String::new())
                });
                write.unwrap();
                let edited = correct(&rig, Kind::Recording, of, Some("Quiet Harbour"));
                assert!(!edited.projected, "{album}: {doubt}");
            }
        }
    }

    /// A pass that only follows a title leaves the files of a scan to that, which may have
    /// read half of them.
    #[test]
    fn scan_resolves_its_own_files() {
        let mut rig = Rig::on_disk();
        rig.put("AlbumA/01.flac", "a.flac");
        rig.scan();
        let song = of_album(&rig, "AlbumA", "recording_id");
        let (entered, go_on) = rig.library.install_post_sync_gate();
        assert!(correct(&rig, Kind::Recording, song, Some("Quiet Harbour")).projected);
        reached(&entered);
        let (_, titled) = revisions(&rig.library);
        rig.put("AlbumB/01.flac", "b.no-artist.flac");
        // A comparison asked for now has all that it reads: it waits for no pass, nor asks for one.
        let release = of_album(&rig, "AlbumA", "release_id");
        rig.library.held_matches(release).unwrap();
        let path = rig.scratch.path().join("library.db");
        let scanned = std::thread::scope(|s| {
            s.spawn(move || {
                let reader = rusqlite::Connection::open(path).unwrap();
                let sql = "SELECT catalog_revision FROM library_meta";
                until("the scan never recorded its file", || {
                    reader.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap() != titled
                });
                go_on.send(()).unwrap();
            });
            rig.scan()
        });
        assert_eq!((scanned.new, scanned.recordings), (1, 1));
        let (projected, catalog) = revisions(&rig.library);
        assert_eq!(projected, catalog);
        assert!(rig.library.plan().unwrap().is_none());
    }

    /// The scan is cut off between two of its steps, with a file recorded that it has yet
    /// to resolve.
    #[test]
    fn pass_after_a_title_leaves_half_a_scan() {
        let mut rig = Rig::new();
        rig.put("AlbumA/01.flac", "a.flac");
        rig.scan();
        let song = of_album(&rig, "AlbumA", "recording_id");
        let (entered, release) = rig.library.install_post_sync_gate();
        assert!(correct(&rig, Kind::Recording, song, Some("Quiet Harbour")).projected);
        reached(&entered);
        rig.put("AlbumB/01.flac", "b.no-artist.flac");
        let settings = ScanSettings {
            fail_after_step: Some(1),
            ..ScanSettings::default()
        };
        let main = rig.main.clone();
        assert!(matches!(
            rig.try_scan(&main, settings),
            Err(Error::FailPoint)
        ));
        release.send(()).unwrap();
        // Which waits for the pass to end.
        rig.library.stop_resolver();
        let (projected, catalog) = revisions(&rig.library);
        assert!(projected < catalog);
        let unplaced = "SELECT count(*) FROM source_item i
                        LEFT JOIN placement p ON p.source_item_id = i.id
                        WHERE p.source_item_id IS NULL";
        assert_eq!(rig.one(unplaced), "1");
    }

    /// What is offered is worked out from the resident catalog, which the pass holds. The
    /// second gate is where it begins again, so it has ended for the one who declines.
    #[test]
    fn decline_waits_for_no_pass_after_a_title() {
        let (_scratch, store) = invented_test_store(24);
        seed_disc_replies_for_invented(&store, 4);
        let proposal = store.curation_list(true).unwrap().proposals[0].clone();
        let song = "SELECT e.public_uuid FROM placement p JOIN entity e ON e.id = p.recording_id
                    ORDER BY e.id LIMIT 1";
        let song = store.read(|c| Ok(c.query_row(song, [], |r| r.get(0))?));
        let (kind, song) = (Kind::Recording, Id::from_bytes(song.unwrap()));
        let (entered, release) = store.install_post_sync_gate();
        let titled = store.set_metadata_edit(req("edit"), kind, song, "title", "Quiet Harbour");
        assert!(titled.unwrap().projected);
        reached(&entered);
        let (again, go_on) = store.install_post_sync_gate();
        let store = &store;
        // The gates open where this fails, or it would wait for its own threads for ever.
        std::thread::scope(move |s| {
            let (answer, answered) = std::sync::mpsc::channel();
            s.spawn(move || {
                let asked = ritornel_contract::DeclineParams {
                    command_id: (Id::new_v7(20_000, [2; 10])).into(),
                    proposal_id: proposal.proposal_id,
                    fingerprint: proposal.fingerprint.clone(),
                    mb_release_group_id: None,
                    mb_release_id: None,
                    stop_asking: true,
                };
                let declined = store.decline(req("decline"), asked, |_, _, _| String::new());
                answer.send(declined).unwrap();
            });
            until("the decline never read the catalog", || {
                store.resident_readers().0 > 0
            });
            release.send(()).unwrap();
            let declined = answered.recv_timeout(DEADLINE);
            declined.expect("the decline waits for the pass").unwrap();
            let (projected, catalog) = revisions(store);
            assert!(projected < catalog, "the decline waited for the pass");
            assert!(store.resident_readers().1 > 0, "it was not counted");
            reached(&again);
            go_on.send(()).unwrap();
        });
        assert!(store.catch_up_catalog().unwrap().projected);
        assert_eq!(store.resident_readers(), (0, 0), "the next one begins anew");
        assert!(store.plan().unwrap().is_none());
    }

    /// The resolver is stopped, so that a pass of the scan's own would fail it.
    #[test]
    fn scan_without_news_leaves_titles_to_their_pass() {
        let mut rig = stopped();
        let song = of_album(&rig, "AlbumA", "recording_id");
        assert!(correct(&rig, Kind::Recording, song, Some("Quiet Harbour")).projected);
        assert_eq!(rig.scan().new, 0);
    }

    #[test]
    fn pass_that_somebody_waits_for_survives_titles_in_each_of_its_tries() {
        let mut rig = Rig::new();
        rig.put("AlbumA/01.flac", "a.flac");
        rig.scan();
        let song = of_album(&rig, "AlbumA", "recording_id");
        std::thread::scope(|s| {
            let mut gate = rig.library.install_post_sync_gate();
            let asked = s.spawn(|| rig.library.resolve(req("test.resolve")));
            for at in 0..8 {
                reached(&gate.0);
                assert!(correct(&rig, Kind::Recording, song, Some(&format!("{at}"))).projected);
                let next = rig.library.install_post_sync_gate();
                std::mem::replace(&mut gate, next).1.send(()).unwrap();
            }
            reached(&gate.0);
            gate.1.send(()).unwrap();
            assert!(asked.join().unwrap().unwrap().is_some());
        });
    }

    #[test]
    fn backup_right_after_a_title_is_whole() {
        use crate::backup::{OnlineLibraryBackup, copy_online_library};
        let rig = stopped();
        let track = of_album(&rig, "AlbumA", "track_id");
        correct(&rig, Kind::TrackAppearance, track, Some("Quiet Harbour"));
        let folder = rig.scratch.path();
        let copy = folder.join("copy.db");
        let copied = copy_online_library(&folder.join("library.db"), &copy, 0).unwrap();
        assert!(matches!(copied, OnlineLibraryBackup::Copied(..)));
        let (clock, entropy) = (rig.clock.clone(), std::sync::Arc::new(crate::OsEntropy));
        let hub = Id::from_bytes([0x11; 16]);
        let restored = LibraryStore::open(&copy, hub, clock, entropy).unwrap();
        let titled = || {
            let sql = "SELECT count(*) FROM track WHERE display_title = 'Quiet Harbour'";
            restored
                .read(|c| Ok(c.query_row(sql, [], |r| r.get::<_, i64>(0))?))
                .unwrap()
        };
        assert_eq!(titled(), 1);
        assert!(restored.catch_up_catalog().unwrap().projected);
        assert!(restored.plan().unwrap().is_none());
        assert_eq!(titled(), 1);
    }

    #[test]
    fn hundred_in_a_row_wait_for_the_resolver() {
        let rig = stopped();
        let of = of_album(&rig, "AlbumA", "recording_id");
        for at in 0..100 {
            let edited = correct(&rig, Kind::Recording, of, Some(&format!("Harbour {at}")));
            assert!(edited.projected, "{at}");
        }
        assert!(!correct(&rig, Kind::Recording, of, Some("Quiet Harbour")).projected);
    }

    /// While a pass is under way, and without reading the library anew for the next.
    #[test]
    fn resolver_takes_in_what_was_shown() {
        let mut rig = Rig::new();
        rig.put("AlbumA/01.flac", "a.flac");
        rig.put("AlbumB/01.flac", "b.no-artist.flac");
        rig.scan();
        let songs = ["AlbumA", "AlbumB"].map(|album| of_album(&rig, album, "recording_id"));
        let read = rig.library.resident_rehydrate_count();
        let (entered, release) = rig.library.install_post_sync_gate();
        assert!(correct(&rig, Kind::Recording, songs[0], Some("Quiet Harbour")).projected);
        reached(&entered);
        assert!(correct(&rig, Kind::Recording, songs[1], Some("Low Lantern")).projected);
        assert!(correct(&rig, Kind::Recording, songs[0], None).projected);
        // As though that had shown a wrong one: the pass puts it right, or in a debug build
        // fails, and the next one does. Whether the first wait sees that is up to chance.
        let scoped = req("test.wrong").scoped(WriteScope::Arbitrary, InvalidationSet::NONE);
        let write = rig.library.write(scoped, move |write| {
            let wrong = "UPDATE recording SET display_title = 'Wrong', rev = ?2
                         WHERE public_uuid = ?1";
            let of = (songs[0].as_bytes(), write.rev());
            assert_eq!(write.connection().execute(wrong, of)?, 1);
            Ok(String::new())
        });
        write.unwrap();
        release.send(()).unwrap();
        rig.library.catch_up_catalog().unwrap();
        assert!(rig.library.catch_up_catalog().unwrap().projected);
        let (projected, catalog) = revisions(&rig.library);
        assert_eq!(projected, catalog);
        assert!(rig.library.plan().unwrap().is_none());
        assert_eq!(rig.library.resident_rehydrate_count(), read);
        let sql = "SELECT count(*) FROM recording
                   WHERE display_title IN ('Quiet Harbour', 'Low Lantern')";
        assert_eq!(rig.one(sql), "1");
    }
}
