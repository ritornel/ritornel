//! Narrow invalidation, exhaustive `WriteRequest` classification audit,
//! backup-restore/external-writer stamp checks, and `local_date_ymd`/`local_hour`
//! ingest-side pairing tests for History search and span reads.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ritornel_contract::{
    HistorySearchParams, HistorySearchResults, HistorySpanParams, Id, SpanGranularity,
    SpotifyStream,
};
use ritornel_history::test_helpers::exclude;
use ritornel_source::{Batch, Identifiers, ImportRecord, Love, Span, TrackText};
use ritornel_store::{InvalidationSet, SearchIndexStamp, WriteScope};

use super::import_store_tests::{batch, record, rig};
use crate::testing::{CountingEntropy, FixedClock};
use crate::{
    CorrectionTargets, LibraryStore, ListenRecord, Observations, SendStamps, ServerStore, Settled,
    Today, WriteRequest, ZonePeriodRow,
};

const T0: i64 = 1_794_776_400_000;
const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
const TODAY: Today = Today {
    now_ms: T0 + 10 * DAY,
    year: 2026,
    month: 11,
    date: 20261125,
};

/// Classification of every production `WriteRequest.method` in the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Always invalidates the in-memory History search index (fail-safe default).
    Invalidates,
    /// Invalidates iff counted plays or heard-entity names/links changed in-tx.
    Conditional,
    /// Proven never to alter inputs of `history.search` (winners hydrate art/colour
    /// at query time; ratings/curation/sync/lookups/settings are not in the index).
    Clean,
}

/// Exhaustive registry of every production `WriteRequest.method` across `crates/`
/// and `apps/`. Adding any new production `WriteRequest` method anywhere in the
/// workspace fails `every_production_write_request_method_is_classified_and_verified`
/// until classified here and exercised below.
const CLASSIFIED_WRITE_METHODS: &[(&str, Class)] = &[
    // Always invalidates
    ("catalog.project", Class::Invalidates),
    ("history.rebuild", Class::Invalidates),
    ("history.setTimeZones", Class::Invalidates),
    ("identity.matchScrobbles", Class::Invalidates),
    ("invent.churn", Class::Invalidates),
    ("invent.create", Class::Invalidates),
    ("invent.seed", Class::Invalidates),
    ("invent.showcase", Class::Invalidates),
    ("invent.zones", Class::Invalidates),
    ("library.create", Class::Invalidates),
    // Conditional (invalidates iff counted plays / heard rows / links changed)
    ("devices.set", Class::Conditional),
    ("history.deliver", Class::Conditional),
    ("history.deviceCounters", Class::Conditional),
    ("history.ingest", Class::Conditional),
    ("imports.apply", Class::Conditional),
    ("imports.undo", Class::Conditional),
    ("scan.step", Class::Conditional),
    // Always clean (never changes inputs held in HistorySearchIndex)
    ("curation.apply", Class::Clean),
    ("curation.lookup", Class::Clean),
    ("devices.addFolder", Class::Clean),
    ("devices.attach", Class::Clean),
    ("devices.eject", Class::Clean),
    ("devices.forget", Class::Clean),
    ("devices.record", Class::Clean),
    ("devices.resolve", Class::Clean),
    ("history.addAccount", Class::Clean),
    ("history.endpoint", Class::Clean),
    ("history.loves", Class::Clean),
    ("image.color", Class::Clean),
    ("images.import", Class::Clean),
    ("images.refresh", Class::Clean),
    ("invent.source", Class::Clean),
    ("library.editMetadata", Class::Clean),
    ("library.setRating", Class::Clean),
    ("library.setSettings", Class::Clean),
    ("link.register", Class::Clean),
    ("scan.replayGain", Class::Clean),
    ("scan.sidecars", Class::Clean),
    ("sources.add", Class::Clean),
];

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(name, "target" | "tests" | "history_tests") {
                continue;
            }
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "tests.rs"
                || name == "testing.rs"
                || name == "history_size.rs"
                || name.ends_with("_tests.rs")
            {
                continue;
            }
            out.push(path);
        }
    }
}

fn strip_cfg_test(src: &str) -> &str {
    // Cut off trailing `#[cfg(test)] mod ...` blocks in production files.
    let mut offset = 0;
    while let Some(pos) = src[offset..].find("#[cfg(test)]") {
        let abs = offset + pos;
        let rest = src[abs + "#[cfg(test)]".len()..].trim_start();
        if rest.starts_with("mod ") {
            return &src[..abs];
        }
        offset = abs + "#[cfg(test)]".len();
    }
    src
}

fn discover_production_write_methods(workspace: &Path) -> BTreeSet<String> {
    let mut files = Vec::new();
    collect_rs_files(&workspace.join("crates"), &mut files);
    collect_rs_files(&workspace.join("apps"), &mut files);
    files.sort();

    // 1. Collect `const FOO: &str = "bar";` definitions across production files.
    let mut file_consts: BTreeMap<(PathBuf, String), String> = BTreeMap::new();
    let mut global_consts: BTreeMap<String, String> = BTreeMap::new();
    for path in &files {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let prod = strip_cfg_test(&text);
        for line in prod.lines() {
            let trimmed = line.trim();
            if let Some(after_const) = trimmed.strip_prefix("pub const ").or_else(|| {
                trimmed
                    .strip_prefix("pub(crate) const ")
                    .or_else(|| trimmed.strip_prefix("const "))
            }) && let Some((name_part, val_part)) = after_const.split_once(": &str = \"")
                && let Some(val) = val_part.split('"').next()
            {
                let name = name_part.trim().to_owned();
                file_consts.insert((path.clone(), name.clone()), val.to_owned());
                global_consts.insert(name, val.to_owned());
            }
        }
    }

    // 2. Collect contract `TypeName: "wire.name"` mappings from `methods.rs`.
    let mut contract_names: BTreeMap<String, String> = BTreeMap::new();
    let methods_src =
        std::fs::read_to_string(workspace.join("crates/ritornel-contract/src/methods.rs")).unwrap();
    for line in methods_src.lines() {
        let trimmed = line.trim();
        if let Some((ty, rest)) = trimmed.split_once(": \"")
            && !ty.contains(' ')
            && !ty.starts_with("//")
            && let Some(wire) = rest.split('"').next()
            && wire.contains('.')
        {
            contract_names.insert(ty.to_owned(), wire.to_owned());
        }
    }

    let resolve_token = |path: &Path, token: &str| -> Option<String> {
        let tok = token.trim();
        if let Some(lit) = tok.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            return Some(lit.to_owned());
        }
        if let Some(ty) = tok.strip_suffix("::NAME") {
            let bare = ty.rsplit("::").next().unwrap_or(ty);
            if bare == "M" {
                return None; // generic helper `command_write::<M>`
            }
            return contract_names.get(bare).cloned();
        }
        let bare = tok.rsplit("::").next().unwrap_or(tok);
        if bare == "method" {
            return None; // forwarded parameter in helper
        }
        file_consts
            .get(&(path.to_path_buf(), bare.to_owned()))
            .or_else(|| global_consts.get(bare))
            .cloned()
    };

    // 3. Extract every `WriteRequest { method: ... }`, `command_write::<M>`,
    //    `next_step_as(...)`, `internal_sync_write("...", ...)`, `request("invent.*")`,
    //    and `APPLY_METHOD`/`UNDO_METHOD` in `apps/server/src/imports.rs`.
    let mut discovered = BTreeSet::new();
    for path in &files {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let prod = strip_cfg_test(&text);
        let mut cursor = prod;
        while let Some(idx) = cursor.find("WriteRequest") {
            let after = &cursor[idx + "WriteRequest".len()..];
            let trimmed = after.trim_start();
            if let Some(body) = trimmed.strip_prefix('{')
                && let Some(end) = body.find('}')
            {
                let inner = &body[..end];
                if let Some(m_idx) = inner.find("method:") {
                    let rest = inner[m_idx + "method:".len()..].trim_start();
                    let tok = rest.split([',', '\n', '}']).next().unwrap_or("").trim();
                    if let Some(resolved) = resolve_token(path, tok) {
                        discovered.insert(resolved);
                    }
                }
            }
            cursor = &cursor[idx + "WriteRequest".len()..];
        }
        for needle in ["command_write::<", "next_step_as(", "internal_sync_write("] {
            let mut c = prod;
            while let Some(idx) = c.find(needle) {
                let rest = &c[idx + needle.len()..];
                let end_ch = if needle.ends_with('<') { '>' } else { ',' };
                let tok = rest.split([end_ch, ')']).next().unwrap_or("").trim();
                if needle == "command_write::<" {
                    let bare = tok.rsplit("::").next().unwrap_or(tok);
                    if let Some(name) = contract_names.get(bare) {
                        discovered.insert(name.clone());
                    }
                } else if let Some(resolved) = resolve_token(path, tok) {
                    discovered.insert(resolved);
                }
                c = &c[idx + needle.len()..];
            }
        }
        if path.ends_with("invent/mod.rs") || path.ends_with("invent/showcase.rs") {
            let mut c = prod;
            while let Some(idx) = c.find("request(\"") {
                let rest = &c[idx + "request(\"".len()..];
                if let Some(val) = rest.split('"').next() {
                    discovered.insert(val.to_owned());
                }
                c = &c[idx + "request(\"".len()..];
            }
        }
        if path.ends_with("apps/server/src/imports.rs") {
            for k in ["APPLY_METHOD", "UNDO_METHOD"] {
                if prod.contains(k)
                    && let Some(val) = global_consts.get(k)
                {
                    discovered.insert(val.clone());
                }
            }
        }
    }
    discovered
}

fn search(library: &LibraryStore, listener: Id, query: &str) -> HistorySearchResults {
    library
        .history()
        .history_search(
            listener,
            HistorySearchParams {
                query: query.to_owned(),
                scope: None,
                limit: Some(10),
            },
            TODAY,
        )
        .unwrap()
}

fn set_zone(library: &LibraryStore, listener: Id, zone: &str) {
    library
        .history()
        .set_zone_periods(
            WriteRequest {
                method: "history.setTimeZones",
                command: None,
                client: None,
            },
            listener,
            None,
            vec![ZonePeriodRow {
                zone_name: zone.to_owned(),
                from_ms: None,
                to_ms: None,
            }],
            |n| n.to_string(),
        )
        .unwrap();
}

fn listen_record(
    library: &LibraryStore,
    obs_id: u8,
    listener: Id,
    appearance: Id,
    started_at_ms: i64,
    played_ms: i64,
    zone: Option<&str>,
) -> (ListenRecord, SendStamps) {
    let server = library.hub();
    let (item_id, rev_num, asset_id): (Id, i64, Id) = library
        .read(|c| {
            Ok(c.query_row(
                "SELECT si.public_uuid, sir.revision_number, aa.public_uuid
                 FROM track t
                 JOIN source_item si ON si.current_recording_id = t.recording_id
                 JOIN source_item_revision sir ON sir.id = si.current_revision_id
                 JOIN audio_asset aa ON aa.id = sir.audio_asset_id
                 WHERE t.public_uuid = ?1
                 LIMIT 1",
                [appearance.as_bytes()],
                |r| {
                    Ok((
                        Id::from_bytes(r.get(0)?),
                        r.get(1)?,
                        Id::from_bytes(r.get(2)?),
                    ))
                },
            )?)
        })
        .unwrap();
    let boot = Id::from_bytes([0xb1; 16]);
    let rec = ListenRecord {
        record_version: crate::LISTEN_RECORD_VERSION,
        observation_id: Id::from_bytes([obs_id; 16]).into(),
        listener_id: listener.into(),
        actor_session_id: None,
        played_on_server_id: server.into(),
        player_id: None,
        track_id: appearance.into(),
        audio_asset_id: asset_id.into(),
        copy_kind: "master".to_owned(),
        hardware_kind: None,
        via: None,
        source_item_id: item_id.into(),
        source_revision_number: rev_num,
        started_at_ms,
        zone_name: zone.map(str::to_owned),
        started_mono_ms: 10_000,
        boot_id: boot.into(),
        start_reason: "user_pick".to_owned(),
        continues_observation_id: None,
        start_position_ms: 0,
        track_duration_ms: 180_000,
        played_ms,
        heard_ranges: vec![[0, played_ms]],
        heard_ranges_approximate: false,
        max_position_ms: played_ms,
        seek_count: 0,
        pause_count: 0,
        end_position_ms: played_ms,
        end_reason: if played_ms >= 90_000 {
            "finished".to_owned()
        } else {
            "next".to_owned()
        },
        ended_at_ms: started_at_ms + played_ms,
        handoff_mono_ms: None,
        ended_mono_ms: Some(10_000 + played_ms),
        context_kind: "manual".to_owned(),
        context_id: None,
        shuffle: false,
        output_name: None,
        platform: None,
    };
    let stamps = SendStamps {
        sent_at_ms: started_at_ms + played_ms + 1_000,
        sent_mono_ms: 10_000 + played_ms + 1_000,
        sent_boot: boot,
    };
    (rec, stamps)
}

#[test]
fn every_production_write_request_method_is_classified_and_verified() {
    // ---- Part 1: static workspace audit of every production WriteRequest method ----
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let discovered = discover_production_write_methods(workspace);
    let classified: BTreeSet<String> = CLASSIFIED_WRITE_METHODS
        .iter()
        .map(|(m, _)| (*m).to_owned())
        .collect();
    let unclassified: Vec<&String> = discovered.difference(&classified).collect();
    let stale: Vec<&String> = classified.difference(&discovered).collect();
    assert!(
        unclassified.is_empty(),
        "new production WriteRequest method(s) must be classified in CLASSIFIED_WRITE_METHODS \
         and verified: {unclassified:?}"
    );
    assert!(
        stale.is_empty(),
        "stale entries in CLASSIFIED_WRITE_METHODS no longer present in production code: {stale:?}"
    );

    // ---- Part 2: runtime verification of clean, conditional, invalidating & default paths ----
    let rig = rig();
    let library = &rig.library;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    let server = library.hub();
    set_zone(library, listener, "UTC");

    // Seed one counted scrobble and one counted listen so search has bound + unbound rows.
    rig.ingest(&batch(
        vec![record(T0 - 2 * DAY, "Amber Window", "Plain Sight", 0)],
        T0 - 3 * DAY,
        T0 - DAY,
    ));
    let (counted_listen, counted_stamps) = listen_record(
        library,
        0x11,
        listener,
        rig.appearances[0],
        T0 - DAY,
        150_000,
        Some("UTC"),
    );
    history
        .ingest_listen(&counted_listen, counted_stamps, None)
        .unwrap();

    // Warm the index once and snapshot both baseline search output and build count.
    let baseline_a = search(library, listener, "a");
    let baseline_p = search(library, listener, "p");
    assert!(!baseline_a.artists.is_empty());
    assert!(!baseline_p.songs.is_empty());

    let assert_clean = |label: &str, op: &mut dyn FnMut()| {
        let before_builds = library.search_cache().build_count();
        let before_a = search(library, listener, "a");
        let before_p = search(library, listener, "p");
        assert_eq!(library.search_cache().build_count(), before_builds);
        op();
        let after_a = search(library, listener, "a");
        let after_p = search(library, listener, "p");
        assert_eq!(
            library.search_cache().build_count(),
            before_builds,
            "{label} must NOT invalidate or rebuild HistorySearchIndex"
        );
        // Strip libraryRevision (which advances on every commit) before comparing results.
        let strip = |mut r: HistorySearchResults| {
            r.library_revision = 0;
            r
        };
        assert_eq!(
            strip(after_a),
            strip(before_a),
            "{label} altered search results for 'a' without invalidating"
        );
        assert_eq!(
            strip(after_p),
            strip(before_p),
            "{label} altered search results for 'p' without invalidating"
        );
    };

    let assert_invalidates = |label: &str, op: &mut dyn FnMut()| {
        // Ensure warm first.
        let _ = search(library, listener, "a");
        let before_builds = library.search_cache().build_count();
        op();
        let _ = search(library, listener, "a");
        assert_eq!(
            library.search_cache().build_count(),
            before_builds + 1,
            "{label} MUST invalidate HistorySearchIndex"
        );
    };

    // --- Clean writes ---

    // 1. Delivery bookkeeping (`history.deliver`: plan, take_due, normal settle, abandon, recheck).
    let mut delivery_ids = Vec::new();
    assert_clean("history.deliver plan_deliveries", &mut || {
        history.plan_deliveries(rig.account, T0 - 2 * DAY).unwrap();
    });
    assert_clean("history.deliver take_due_deliveries", &mut || {
        let due = history
            .take_due_deliveries(rig.account, T0 - 2 * DAY, 10)
            .unwrap();
        assert!(!due.is_empty(), "expected at least one planned delivery");
        delivery_ids = due.iter().map(|d| d.delivery).collect();
    });
    assert_clean("history.deliver settle_deliveries (no echo)", &mut || {
        let settled: Vec<_> = delivery_ids
            .iter()
            .map(|&id| {
                (
                    id,
                    Settled::Accepted {
                        artist: "The Test Band".to_owned(),
                        title: "First".to_owned(),
                    },
                )
            })
            .collect();
        history.settle_deliveries(settled).unwrap();
    });
    assert_clean("history.deliver abandon_sending", &mut || {
        history.abandon_sending().unwrap();
    });
    assert_clean("history.deliver recheck_unknown_deliveries", &mut || {
        let _ = history
            .recheck_unknown_deliveries(rig.account, None, None, None)
            .unwrap();
    });

    // 2. Ratings & loves (`library.setRating`, `history.loves`).
    let rec_id: Id = library
        .read(|c| {
            Ok(Id::from_bytes(c.query_row(
                "SELECT public_uuid FROM recording LIMIT 1",
                [],
                |r| r.get(0),
            )?))
        })
        .unwrap();
    assert_clean("library.setRating", &mut || {
        history
            .set_rating(
                WriteRequest {
                    method: "library.setRating",
                    command: None,
                    client: None,
                },
                rec_id,
                Some(80),
                |rev, _| rev.to_string(),
            )
            .unwrap();
    });
    assert_clean("history.loves", &mut || {
        history
            .replace_loves(
                rig.account,
                &[Love {
                    artist: "Loved Only Artist".to_owned(),
                    title: "Never Played Song".to_owned(),
                    loved_at_ms: T0,
                }],
            )
            .unwrap();
    });

    // 3. Uncounted skip (`history.ingest`, conditional clean branch).
    assert_clean("history.ingest uncounted skip", &mut || {
        let (skip, skip_stamps) = listen_record(
            library,
            0x22,
            listener,
            rig.appearances[0],
            T0 - 12 * HOUR,
            4_000,
            Some("UTC"),
        );
        history.ingest_listen(&skip, skip_stamps, None).unwrap();
    });

    // 4. `sources.add`, `history.endpoint`, `history.addAccount`, `link.register`.
    assert_clean("sources.add", &mut || {
        library
            .add_source(
                WriteRequest {
                    method: "sources.add",
                    command: None,
                    client: None,
                },
                "extra-root",
                |_, _| String::new(),
            )
            .unwrap();
    });
    assert_clean("history.endpoint", &mut || {
        history
            .ensure_external_player(server, Id::from_bytes([0xee; 16]), "Kitchen Speaker")
            .unwrap();
    });
    assert_clean("history.addAccount", &mut || {
        history
            .ensure_service_account("lastfm", "second-account", None)
            .unwrap();
    });
    assert_clean("link.register", &mut || {
        library
            .register_server(Id::from_bytes([0xdd; 16]), "satellite-1", None)
            .unwrap();
    });

    // 5. Lookups & settings (`library.setSettings`, `curation.lookup`).
    assert_clean("library.setSettings", &mut || {
        library
            .set_lookups(
                WriteRequest {
                    method: "library.setSettings",
                    command: None,
                    client: None,
                },
                true,
                |rev| rev.to_string(),
            )
            .unwrap();
    });

    // 6. Curation decision before projection (`library.editMetadata` write itself
    //    is `.search_clean()` because it only writes `curation_decision` and
    //    advances `catalog_revision`; `set_metadata_edit` then synchronously runs
    //    `catalog.project`, which invalidates and updates search below).
    assert_clean("curation_decision write before projection", &mut || {
        library
            .write(
                WriteRequest {
                    method: "curation.apply",
                    command: None,
                    client: None,
                }
                .scoped(WriteScope::CurationOnly, InvalidationSet::NONE)
                .search_clean(),
                |write| {
                    write.advance_catalog_revision();
                    Ok(String::new())
                },
            )
            .unwrap();
    });

    // 7. Sync / device bookkeeping (`devices.addFolder`, `devices.set` non-log_clock,
    //    `devices.eject`, `devices.attach`, `devices.forget`) when portable-sync is enabled.
    //    (`images.import` and `image.color` are verified end-to-end below on a scanned rig.)
    #[cfg(feature = "portable-sync")]
    {
        use ritornel_contract::{DeviceFormat, DeviceHiRes, DeviceKind};
        let mut target_id = Id::from_bytes([0; 16]);
        assert_clean("devices.addFolder", &mut || {
            let written = library
                .add_sync_target(
                    WriteRequest {
                        method: "devices.addFolder",
                        command: None,
                        client: None,
                    },
                    crate::sync::NewTarget {
                        kind: DeviceKind::Folder,
                        family: "folder".to_owned(),
                        removable: false,
                        name: "Thumb".to_owned(),
                        format: DeviceFormat::Lossless {
                            hi_res: DeviceHiRes::AsIs,
                        },
                        purpose: None,
                        cover_px: None,
                        layout: "artist_album".to_owned(),
                        music_root: "Music".to_owned(),
                        identity: crate::sync::NewIdentity {
                            volume: ritornel_device::VolumeIdentity::default(),
                            mtp: None,
                            host: Some(server),
                            root: Some(ritornel_device::Token([0xe1; 16])),
                            relative_path: None,
                        },
                    },
                )
                .unwrap();
            target_id = written.result_json.parse().unwrap();
        });
        assert_clean("devices.set (name only)", &mut || {
            library
                .change_sync_target(
                    WriteRequest {
                        method: "devices.set",
                        command: None,
                        client: None,
                    },
                    target_id,
                    crate::sync::TargetChanges {
                        name: Some("Thumb Renamed".to_owned()),
                        ..Default::default()
                    },
                )
                .unwrap();
        });
        assert_clean("devices.eject", &mut || {
            library.set_sync_ejected_at(&[target_id], T0).unwrap();
        });
        assert_clean("devices.attach", &mut || {
            library.clear_sync_ejected_at(target_id).unwrap();
        });
        assert_clean("devices.forget", &mut || {
            library
                .forget_sync_target(
                    WriteRequest {
                        method: "devices.forget",
                        command: None,
                        client: None,
                    },
                    target_id,
                )
                .unwrap();
        });
    }

    // --- Invalidating writes & fail-safe unclassified default ---

    // 9. Fail-safe default: any unclassified write MUST invalidate.
    assert_invalidates("unclassified default write", &mut || {
        library
            .write(
                WriteRequest {
                    method: "test.unclassified",
                    command: None,
                    client: None,
                }
                .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
                |_| Ok(String::new()),
            )
            .unwrap();
    });

    // 9b. `library.editMetadata` (`set_metadata_edit`) writes curation and
    //     immediately runs `catalog.project`, invalidating search.
    assert_invalidates("library.editMetadata + catalog.project", &mut || {
        library
            .set_metadata_edit(
                WriteRequest {
                    method: "library.editMetadata",
                    command: None,
                    client: None,
                },
                crate::EntityKind::Recording,
                rec_id,
                "title",
                "Renamed By Edit",
            )
            .unwrap();
    });

    // 10. Counted play of a known song (`history.ingest`).
    assert_invalidates("history.ingest counted play of known song", &mut || {
        let (listen, listen_stamps) = listen_record(
            library,
            0x33,
            listener,
            rig.appearances[0],
            T0 - 6 * HOUR,
            150_000,
            Some("UTC"),
        );
        history.ingest_listen(&listen, listen_stamps, None).unwrap();
    });

    // 11. Counted play of a new song (`history.ingest` scrobble).
    assert_invalidates("history.ingest counted play of new song", &mut || {
        rig.ingest(&batch(
            vec![record(T0 - 5 * HOUR, "Zephyr Quartet", "North Star", 1)],
            T0 - 6 * HOUR,
            T0 - 4 * HOUR,
        ));
    });
    assert_eq!(search(library, listener, "zephyr").artists.len(), 1);

    // 12. Exclusion & revocation.
    let zeph_obs: i64 = library
        .read(|c| {
            Ok(c.query_row(
                "SELECT o.id FROM history_observation o
                 JOIN play_event_observation peo ON peo.observation_id = o.id
                 JOIN play_event pe ON pe.id = peo.play_event_id
                 JOIN play_event_artist pa ON pa.play_event_id = pe.id
                 JOIN heard_artist ha ON ha.id = pa.heard_artist_id
                 WHERE ha.name = 'Zephyr Quartet' LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_invalidates("exclude observation", &mut || {
        library
            .write(
                WriteRequest {
                    method: "test.exclude",
                    command: None,
                    client: None,
                }
                .scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
                .search_conditional(),
                move |write| {
                    exclude(
                        write,
                        &[zeph_obs],
                        "test exclude",
                        None,
                        ritornel_domain::history::PlayRule::CURRENT,
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();
    });
    assert!(
        search(library, listener, "zephyr").artists.is_empty(),
        "excluded artist must vanish from search"
    );
    let excl_corr: Id = library
        .read(|c| {
            Ok(Id::from_bytes(c.query_row(
                "SELECT o.external_key FROM history_observation o
                 JOIN history_adjustment a ON a.observation_id = o.id
                 WHERE a.verb = 'exclude' ORDER BY o.id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )?))
        })
        .unwrap();
    assert_invalidates("revoke exclusion", &mut || {
        history
            .revoke_correction(
                WriteRequest {
                    method: "history.revokeCorrection",
                    command: None,
                    client: None,
                },
                excl_corr,
                None,
            )
            .unwrap();
    });
    assert_eq!(
        search(library, listener, "zephyr").artists.len(),
        1,
        "revoking exclusion must restore artist in search"
    );

    // 13. `setObservationRecording` (rebind unbound scrobble to library recording).
    let (zeph_ep, zeph_key): (Id, Vec<u8>) = library
        .read(|c| {
            Ok(c.query_row(
                "SELECT e.public_uuid, o.external_key FROM history_observation o
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 WHERE o.id = ?1",
                [zeph_obs],
                |r| Ok((Id::from_bytes(r.get(0)?), r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_invalidates("setObservationRecording", &mut || {
        history
            .set_observation_recording(
                WriteRequest {
                    method: "history.setObservationRecording",
                    command: None,
                    client: None,
                },
                CorrectionTargets::Observations(vec![(zeph_ep, zeph_key.clone())]),
                Some(rec_id),
                None,
                None,
            )
            .unwrap();
    });

    // 14. `history.setTimeZones`.
    assert_invalidates("history.setTimeZones", &mut || {
        set_zone(library, listener, "America/New_York");
    });

    // 15. `history.rebuild`.
    assert_invalidates("history.rebuild", &mut || {
        history
            .rebuild_history(
                WriteRequest {
                    method: "history.rebuild",
                    command: None,
                    client: None,
                },
                false,
                |r| r.after.to_string(),
            )
            .unwrap();
    });

    // 16. `imports.apply` (new stream invalidates; no-op re-apply stays clean; undo invalidates).
    let stream_run = Id::from_bytes([0x71; 16]);
    let streams = vec![SpotifyStream {
        ended_at_ms: T0 - 3 * HOUR,
        played_ms: 180_000,
        track_uri: "spotify:track:searchinv1".to_owned(),
        title: "Driftwood".to_owned(),
        artist: "Harbor Lamps".to_owned(),
        album: Some("Low Fog".to_owned()),
        reason_start: Some("trackdone".to_owned()),
        reason_end: Some("trackdone".to_owned()),
        shuffle: Some(false),
        skipped: Some(false),
        offline: Some(false),
        offline_timestamp: None,
        incognito: Some(false),
        platform: None,
        hardware_kind: None,
        via: None,
    }];
    assert_invalidates("imports.apply (new stream)", &mut || {
        history
            .apply_streams(
                WriteRequest {
                    method: crate::APPLY_METHOD,
                    command: None,
                    client: None,
                },
                stream_run,
                streams.clone(),
                "test-reader".to_owned(),
            )
            .unwrap();
    });
    assert_eq!(search(library, listener, "harbor").artists.len(), 1);
    assert_clean("imports.apply (duplicate already in force)", &mut || {
        history
            .apply_streams(
                WriteRequest {
                    method: crate::APPLY_METHOD,
                    command: None,
                    client: None,
                },
                Id::from_bytes([0x72; 16]),
                streams.clone(),
                "test-reader".to_owned(),
            )
            .unwrap();
    });
    assert_clean("imports.undo (still held by second run)", &mut || {
        history
            .undo_streams(
                WriteRequest {
                    method: crate::UNDO_METHOD,
                    command: None,
                    client: None,
                },
                Id::from_bytes([0x72; 16]),
            )
            .unwrap();
    });
    assert_invalidates("imports.undo (last run removed)", &mut || {
        history
            .undo_streams(
                WriteRequest {
                    method: crate::UNDO_METHOD,
                    command: None,
                    client: None,
                },
                stream_run,
            )
            .unwrap();
    });
    assert!(search(library, listener, "harbor").artists.is_empty());
}

#[test]
fn merge_rename_restore_and_external_writer_move_stamp_and_update_search() {
    let scratch = tempfile::tempdir().unwrap();
    let lib_path = scratch.path().join("library.db");
    let backup_path = scratch.path().join("backup-library.db");
    let clock = Arc::new(FixedClock::at(T0));
    let entropy = Arc::new(CountingEntropy::default());
    let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = LibraryStore::create(
        &lib_path,
        &server,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    let (appearances, _) = ritornel_playback::test_helpers::try_catalog(
        &library,
        server.server_id,
        &ritornel_playback::test_helpers::ALBUM,
    )
    .unwrap();
    let listener = library.history().default_listener().unwrap().unwrap();
    set_zone(&library, listener, "UTC");
    let (rec0, stamps0) = listen_record(
        &library,
        0x41,
        listener,
        appearances[0],
        T0 - DAY,
        150_000,
        Some("UTC"),
    );
    library
        .history()
        .ingest_listen(&rec0, stamps0, None)
        .unwrap();

    // Warm search and capture stamp before backup copy.
    let res0 = search(&library, listener, "paper");
    assert_eq!(res0.songs.len(), 1);
    let (stamp0, cacheable0) = library.history().search_index_stamp().unwrap();
    assert!(cacheable0);
    assert!(matches!(stamp0, SearchIndexStamp::Tracked { .. }));

    // Take an on-disk backup copy before mutating.
    let _ = crate::backup::copy_online_library(&lib_path, &backup_path, T0).unwrap();

    // 1. Rename + merge through `commit_catalog_projection` must invalidate and update search.
    let before_proj_builds = library.search_cache().build_count();
    let cat_rev: i64 = library
        .read(|c| {
            Ok(c.query_row(
                "SELECT catalog_revision FROM library_meta WHERE id = 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let (rec_a, rec_b): (i64, i64) = library
        .read(|c| {
            let mut stmt = c.prepare("SELECT id FROM recording ORDER BY id LIMIT 2")?;
            let ids: Vec<i64> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            Ok((ids[0], ids[1]))
        })
        .unwrap();
    library
        .commit_catalog_projection(
            WriteRequest {
                method: crate::CATALOG_PROJECT_METHOD,
                command: None,
                client: None,
            },
            cat_rev,
            Vec::new(),
            None,
            move |proj, _| {
                proj.execute(
                    "UPDATE recording SET display_title = 'Renamed Storm' WHERE id = ?1",
                    [rec_a],
                )?;
                // Merge rec_a into rec_b via entity_successor.
                proj.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'recording', ?2, ?3)",
                    (rec_a, rec_b, proj.rev()),
                )?;
                let mut delta = ritornel_store::CatalogDurableDelta::default();
                delta.history.everything = true;
                delta.touched = InvalidationSet::MEMBERSHIP | InvalidationSet::METADATA;
                Ok(((), delta))
            },
        )
        .unwrap();
    let after_merge = search(&library, listener, "paper");
    assert_eq!(library.search_cache().build_count(), before_proj_builds + 1);
    // Recording merged into rec_b -> old title gone, canonical recording found under its title.
    let rec_b_title: String = library
        .read(|c| {
            Ok(c.query_row(
                "SELECT display_title FROM recording WHERE id = ?1",
                [rec_b],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(
        search(&library, listener, &rec_b_title)
            .songs
            .iter()
            .any(|s| s.heard.plays == 1),
        "merged recording must appear under canonical title; old search={after_merge:?}"
    );
    let (stamp_after_proj, _) = library.history().search_index_stamp().unwrap();
    assert_ne!(
        stamp_after_proj, stamp0,
        "projection must move search stamp"
    );

    // 2. External SQLite writer (simulating replica row apply / out-of-band writer)
    //    moves `library_meta.rev` past `last_known_rev` -> stamp switches to External and rebuilds.
    let before_ext_builds = library.search_cache().build_count();
    {
        let raw = rusqlite::Connection::open(&lib_path).unwrap();
        raw.execute(
            "UPDATE recording SET display_title = 'Replica Applied Title' WHERE id = ?1",
            [rec_b],
        )
        .unwrap();
        raw.execute(
            "UPDATE library_meta SET rev = rev + 1,
                    projected_catalog_revision = rev + 1
             WHERE id = 1",
            [],
        )
        .unwrap();
    }
    let (stamp_ext, cacheable_ext) = library.history().search_index_stamp().unwrap();
    assert!(cacheable_ext);
    assert!(
        matches!(stamp_ext, SearchIndexStamp::External { .. }),
        "external writer/replica apply must be detected as External stamp: {stamp_ext:?}"
    );
    assert_ne!(stamp_ext, stamp_after_proj);
    let ext_res = search(&library, listener, "replica applied");
    assert_eq!(library.search_cache().build_count(), before_ext_builds + 1);
    assert_eq!(ext_res.songs.len(), 1);
    assert_eq!(ext_res.songs[0].title, "Replica Applied Title");

    // 3. Restoring from backup opens a store whose stamp differs from the live post-mutation stamp.
    library.close().unwrap();
    let restored = LibraryStore::open(&backup_path, server.server_id, clock, entropy).unwrap();
    let (stamp_restored, _) = restored.history().search_index_stamp().unwrap();
    assert_ne!(
        stamp_restored, stamp_ext,
        "restored backup must carry a distinct stamp from the pre-restore live DB"
    );
    let restored_res = search(&restored, listener, "paper");
    assert_eq!(restored_res.songs.len(), 1);
    restored.close().unwrap();
}

#[test]
fn no_ingest_path_can_store_local_date_without_local_hour() {
    let rig = rig();
    let library = &rig.library;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();

    // 1. Live listen WITHOUT zone (zoneless) and WITH captured zone.
    let (l1, s1) = listen_record(
        library,
        0x51,
        listener,
        rig.appearances[0],
        T0 - 4 * DAY,
        150_000,
        None,
    );
    history.ingest_listen(&l1, s1, None).unwrap();
    let (l2, s2) = listen_record(
        library,
        0x52,
        listener,
        rig.appearances[0],
        T0 - 3 * DAY,
        150_000,
        Some("America/New_York"),
    );
    history.ingest_listen(&l2, s2, None).unwrap();

    // 2. Last.fm scrobble import BEFORE any zone period exists (zoneless), then another after.
    rig.ingest(&batch(
        vec![record(T0 - 5 * DAY, "Zone Test Band", "No Zone Yet", 0)],
        T0 - 6 * DAY,
        T0 - 4 * DAY,
    ));

    // 3. Spotify stream import.
    history
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x53; 16]),
            vec![SpotifyStream {
                ended_at_ms: T0 - 2 * DAY,
                played_ms: 180_000,
                track_uri: "spotify:track:localhourcheck".to_owned(),
                title: "Stream Hour".to_owned(),
                artist: "Zone Test Band".to_owned(),
                album: Some("Clocks".to_owned()),
                reason_start: None,
                reason_end: None,
                shuffle: None,
                skipped: None,
                offline: None,
                offline_timestamp: None,
                incognito: None,
                platform: None,
                hardware_kind: None,
                via: None,
            }],
            "test-reader".to_owned(),
        )
        .unwrap();

    let assert_invariant = |phase: &str| {
        let broken: i64 = library
            .read(|c| {
                Ok(c.query_row(
                    "SELECT count(*) FROM play_event
                     WHERE (local_date_ymd IS NULL) <> (local_hour IS NULL)
                        OR (local_date_ymd IS NULL) <> (local_dow IS NULL)
                        OR (local_date_ymd IS NULL) <> (month_day IS NULL)",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(
            broken, 0,
            "{phase}: play_event must never store local_date_ymd without \
             local_hour/local_dow/month_day"
        );
    };

    assert_invariant("before zone periods");

    // 4. Set a partial zone period covering only the newer half of plays, then rebuild.
    library
        .history()
        .set_zone_periods(
            WriteRequest {
                method: "history.setTimeZones",
                command: None,
                client: None,
            },
            listener,
            None,
            vec![ZonePeriodRow {
                zone_name: "America/New_York".to_owned(),
                from_ms: Some(T0 - 3 * DAY - HOUR),
                to_ms: None,
            }],
            |n| n.to_string(),
        )
        .unwrap();
    assert_invariant("after partial zone period");

    history
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            false,
            |r| r.after.to_string(),
        )
        .unwrap();
    assert_invariant("after history rebuild");

    // Verify `day_hour` sums match `day` and `month` over the dated range.
    let scope = ritornel_contract::HistoryScope {
        from_date: Some("2026-11-01".to_owned()),
        to_date: Some("2026-11-30".to_owned()),
        ..Default::default()
    };
    let by_day = history
        .history_span(
            listener,
            HistorySpanParams {
                by: SpanGranularity::Day,
                scope: Some(scope.clone()),
                top_kind: None,
                top_limit: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let by_day_hour = history
        .history_span(
            listener,
            HistorySpanParams {
                by: SpanGranularity::DayHour,
                scope: Some(scope),
                top_kind: None,
                top_limit: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let day_sum: u64 = by_day.buckets.iter().map(|b| b.plays).sum();
    let hour_sum: u64 = by_day_hour.buckets.iter().map(|b| b.plays).sum();
    assert!(day_sum >= 2);
    assert_eq!(
        day_sum, hour_sum,
        "day_hour sum must equal day sum on ingested plays"
    );
}

#[test]
fn conditional_branches_portraits_find_names_and_match_scrobbles() {
    use crate::scan_tests::Rig as ScanRig;

    // 1. `images.import` (portrait): does NOT invalidate HistorySearchIndex, yet
    //    the new portrait `imageId` and `portrait: true` appear on next search
    //    via query-time winner hydration!
    let mut srig = ScanRig::new();
    srig.put("Moss Arcade/Tin Weather/02.flac", "a.flac");
    srig.scan();
    let listener = srig.library.history().default_listener().unwrap().unwrap();
    set_zone(&srig.library, listener, "UTC");
    let app_id: Id = srig
        .library
        .read(|c| {
            Ok(Id::from_bytes(c.query_row(
                "SELECT public_uuid FROM track LIMIT 1",
                [],
                |r| r.get(0),
            )?))
        })
        .unwrap();
    let (l61, s61) = listen_record(
        &srig.library,
        0x61,
        listener,
        app_id,
        T0 - DAY,
        150_000,
        Some("UTC"),
    );
    srig.library
        .history()
        .ingest_listen(&l61, s61, None)
        .unwrap();

    let before_pic = search(&srig.library, listener, "moss");
    assert_eq!(before_pic.artists.len(), 1);
    assert_ne!(before_pic.artists[0].portrait, Some(true));
    let before_pic_builds = srig.library.search_cache().build_count();

    let pic_dir = tempfile::tempdir().unwrap();
    srig.server
        .add_root("artists", pic_dir.path().to_str().unwrap())
        .unwrap();
    std::fs::write(
        pic_dir.path().join("index.json"),
        r#"{"format": 1, "artists": []}"#,
    )
    .unwrap();
    let artist_dir = pic_dir.path().join("12121212-3434-4565-8787-909090909090");
    std::fs::create_dir_all(&artist_dir).unwrap();
    let mut jpg = Vec::new();
    let img = image::RgbImage::from_pixel(16, 16, image::Rgb([220, 40, 40]));
    image::codecs::jpeg::JpegEncoder::new(&mut jpg)
        .encode_image(&img)
        .unwrap();
    std::fs::write(artist_dir.join("face.jpg"), &jpg).unwrap();
    std::fs::write(
        artist_dir.join("manifest.json"),
        concat!(
            r#"{"format":1,"artist":{"name":"Moss Arcade"},"#,
            r#""files":[{"file":"face.jpg","kind":"portrait","source":"owner"}],"#,
            r#""chosen":{"portrait":{"file":"face.jpg","by":"owner","#,
            r#""at":"2026-01-01","why":"test"}}}"#,
        ),
    )
    .unwrap();
    let folder = crate::artist_pictures::check_picture_folder(pic_dir.path()).unwrap();
    srig.library
        .import_artist_pictures(
            WriteRequest {
                method: "images.import",
                command: None,
                client: None,
            },
            "artists",
            &folder,
            |_, _| String::new(),
        )
        .unwrap();

    let after_pic = search(&srig.library, listener, "moss");
    assert_eq!(
        srig.library.search_cache().build_count(),
        before_pic_builds,
        "images.import must NOT rebuild HistorySearchIndex"
    );
    let portrait_id = after_pic.artists[0]
        .image_id
        .expect("new artist portrait must appear immediately via query-time hydration");
    assert_eq!(after_pic.artists[0].portrait, Some(true));

    // `image.color`: computing and storing the portrait's dominant colour must NOT
    // rebuild HistorySearchIndex, yet must appear immediately via winner hydration.
    let cache_dir = tempfile::tempdir().unwrap();
    let covers = crate::covers::Covers::new(cache_dir.path()).unwrap();
    let stored_color = covers
        .color(&srig.library, &srig.server, portrait_id.into())
        .unwrap();
    assert!(stored_color.is_some());
    let after_color = search(&srig.library, listener, "moss");
    assert_eq!(
        srig.library.search_cache().build_count(),
        before_pic_builds,
        "image.color must NOT rebuild HistorySearchIndex"
    );
    assert_eq!(
        after_color.artists[0].dominant_color, stored_color,
        "image.color must be visible immediately via query-time winner hydration"
    );

    // 2. `identity.matchScrobbles`: ingest an unbound scrobble for an artist not yet
    //    in the library, add the matching file and scan, then run `match_library`.
    let account = srig
        .library
        .history()
        .ensure_service_account("lastfm", "match-test", None)
        .unwrap();
    let scrobble_batch = Batch {
        records: vec![ImportRecord {
            source_key: b"match-scrobble-1".to_vec(),
            played_at_ms: T0 - 2 * DAY,
            track: TrackText {
                artist: "Moss Arcade".to_owned(),
                album: Some("Tin Weather".to_owned()),
                title: "Paper Kites".to_owned(),
            },
            ids: Identifiers::default(),
            payload_json: "{}".to_owned(),
        }],
        span: Span {
            from_ms: T0 - 3 * DAY,
            to_ms: T0 - DAY,
        },
        cursor: r#"{"c":1}"#.to_owned(),
    };
    srig.library
        .history()
        .ingest(Observations::Imports {
            account,
            batch: &scrobble_batch,
            full: false,
        })
        .unwrap();
    // Unbind it first so `match_library` has a real binding change to make.
    srig.library
        .write(
            WriteRequest {
                method: "test.unbind_scrobble",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            |write| {
                write.connection().execute(
                    "DELETE FROM placement
                     WHERE source_item_id IN (
                       SELECT id FROM source_item WHERE item_kind = 'scrobble_subject'
                     )",
                    [],
                )?;
                write.connection().execute(
                    "UPDATE source_item SET current_recording_id = NULL
                     WHERE item_kind = 'scrobble_subject'",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let _ = search(&srig.library, listener, "moss");
    let before_match_builds = srig.library.search_cache().build_count();
    let matched = srig.library.history().match_library().unwrap();
    assert!(
        matched > 0,
        "match_library must re-bind the unbound scrobble"
    );
    let _ = search(&srig.library, listener, "moss");
    assert_eq!(
        srig.library.search_cache().build_count(),
        before_match_builds + 1,
        "identity.matchScrobbles must invalidate HistorySearchIndex"
    );

    // 3. `history.deliver` conditional invalidating branch: settling a delivery
    //    that matches an already-imported scrobble at the same second deduplicates
    //    the echo and MUST invalidate. `ScanRig`'s clock is fixed at 1_763_000_000_000.
    let scan_t0: i64 = 1_763_000_000_000;
    let echo_at_ms = ((scan_t0 - 4 * HOUR) / 1000) * 1000;
    let (l62, s62) = listen_record(
        &srig.library,
        0x62,
        listener,
        app_id,
        echo_at_ms,
        150_000,
        Some("UTC"),
    );
    srig.library
        .history()
        .ingest_listen(&l62, s62, None)
        .unwrap();
    srig.library
        .history()
        .plan_deliveries(account, echo_at_ms - MINUTE)
        .unwrap();
    let due = srig
        .library
        .history()
        .take_due_deliveries(account, echo_at_ms - MINUTE, 10)
        .unwrap();
    assert!(!due.is_empty());
    // Import an unbound scrobble at the delivery's exact `sent_at_s` with an
    // alternate title BEFORE settling, so it does not auto-pair on ingest and
    // only deduplicates when `settle_deliveries` records the accepted title.
    let target_due = due
        .iter()
        .find(|d| d.timestamp_s == echo_at_ms / 1000)
        .unwrap_or(&due[0]);
    let target_ms = target_due.timestamp_s * 1000;
    let echo_batch = Batch {
        records: vec![ImportRecord {
            source_key: b"echo-scrobble-1".to_vec(),
            played_at_ms: target_ms,
            track: TrackText {
                artist: "Moss Arcade".to_owned(),
                album: Some("Tin Weather".to_owned()),
                title: "Paper Kites (Echo)".to_owned(),
            },
            ids: Identifiers::default(),
            payload_json: "{}".to_owned(),
        }],
        span: Span {
            from_ms: target_ms - 1000,
            to_ms: target_ms + 1000,
        },
        cursor: r#"{"c":2}"#.to_owned(),
    };
    srig.library
        .history()
        .ingest(Observations::Imports {
            account,
            batch: &echo_batch,
            full: false,
        })
        .unwrap();
    let before_echo = search(&srig.library, listener, "moss");
    let before_echo_plays = before_echo.artists[0].heard.plays;
    let before_echo_builds = srig.library.search_cache().build_count();
    srig.library
        .history()
        .settle_deliveries(vec![(
            target_due.delivery,
            Settled::Accepted {
                artist: "Moss Arcade".to_owned(),
                title: "Paper Kites (Echo)".to_owned(),
            },
        )])
        .unwrap();
    let after_echo = search(&srig.library, listener, "moss");
    assert_eq!(
        srig.library.search_cache().build_count(),
        before_echo_builds + 1,
        "settle_deliveries echo deduplication must invalidate HistorySearchIndex"
    );
    assert!(
        after_echo.artists[0].heard.plays < before_echo_plays,
        "echo deduplication must lower counted plays from {before_echo_plays} to {}",
        after_echo.artists[0].heard.plays
    );

    // 4. `library.editMetadata` on a real scanned recording renames it through
    //    `catalog.project`, invalidating search and making the new title found.
    let scanned_rec_id: Id = srig
        .library
        .read(|c| {
            Ok(Id::from_bytes(c.query_row(
                "SELECT public_uuid FROM recording LIMIT 1",
                [],
                |r| r.get(0),
            )?))
        })
        .unwrap();
    let before_edit_builds = srig.library.search_cache().build_count();
    srig.library
        .set_metadata_edit(
            WriteRequest {
                method: "library.editMetadata",
                command: None,
                client: None,
            },
            crate::EntityKind::Recording,
            scanned_rec_id,
            "title",
            "Renamed By Edit",
        )
        .unwrap();
    let after_edit = search(&srig.library, listener, "renamed by edit");
    assert_eq!(
        srig.library.search_cache().build_count(),
        before_edit_builds + 1,
        "library.editMetadata + catalog.project must invalidate HistorySearchIndex"
    );
    assert!(
        !after_edit.songs.is_empty(),
        "projected metadata edit must appear in search immediately"
    );

    // 5. `scan.step` conditional invalidating branch: on a library where
    //    "Moss Arcade" has ONLY an unbound scrobble (linked via `library_artist_id`
    //    to the scanned artist), retiring the artist's last file causes
    //    `find_names_again` to unlink `library_artist_id` and MUST invalidate.
    let mut retire_rig = ScanRig::new();
    retire_rig.put("Moss Arcade/Tin Weather/02.flac", "a.flac");
    retire_rig.scan();
    let retire_listener = retire_rig
        .library
        .history()
        .default_listener()
        .unwrap()
        .unwrap();
    set_zone(&retire_rig.library, retire_listener, "UTC");
    let retire_acct = retire_rig
        .library
        .history()
        .ensure_service_account("lastfm", "retire-test", None)
        .unwrap();
    let unbound_moss_batch = Batch {
        records: vec![ImportRecord {
            source_key: b"unbound-moss-for-retire".to_vec(),
            played_at_ms: scan_t0 - 3 * HOUR,
            track: TrackText {
                artist: "Moss Arcade".to_owned(),
                album: Some("Unowned Single".to_owned()),
                title: "Never Owned".to_owned(),
            },
            ids: Identifiers::default(),
            payload_json: "{}".to_owned(),
        }],
        span: Span {
            from_ms: scan_t0 - 4 * HOUR,
            to_ms: scan_t0 - 2 * HOUR,
        },
        cursor: r#"{"c":3}"#.to_owned(),
    };
    retire_rig
        .library
        .history()
        .ingest(Observations::Imports {
            account: retire_acct,
            batch: &unbound_moss_batch,
            full: false,
        })
        .unwrap();
    let before_retire = search(&retire_rig.library, retire_listener, "moss");
    assert_eq!(before_retire.artists.len(), 1);
    assert!(
        before_retire.artists[0].artist_id.is_some(),
        "before retiring file, unbound Moss Arcade must link to library artist"
    );
    let before_retire_builds = retire_rig.library.search_cache().build_count();
    retire_rig
        .library
        .write(
            WriteRequest {
                method: "scan.step",
                command: None,
                client: None,
            }
            .scoped(WriteScope::ItemsOnly, InvalidationSet::NONE)
            .search_conditional(),
            |write| {
                let conn = write.connection();
                conn.execute(
                    "UPDATE source_item SET retired_at_ms = ?1, rev = ?2
                     WHERE item_kind = 'file' AND retired_at_ms IS NULL",
                    (write.now_ms(), write.rev()),
                )?;
                if ritornel_history::find_names_again(conn, write.rev())? {
                    write.invalidate_search();
                }
                Ok(String::new())
            },
        )
        .unwrap();
    let after_retire = search(&retire_rig.library, retire_listener, "moss");
    assert_eq!(
        retire_rig.library.search_cache().build_count(),
        before_retire_builds + 1,
        "scan.step retiring file with find_names_again must invalidate HistorySearchIndex"
    );
    assert!(
        after_retire.artists[0].artist_id.is_none(),
        "after retiring last file, Moss Arcade must unlink back to an unbound key"
    );
}

#[cfg(feature = "portable-sync")]
#[test]
fn device_log_and_counter_conditional_invalidation_and_log_clock_rederive() {
    use ritornel_contract::DeviceLogClock;
    use ritornel_device::ClockPair;
    use ritornel_device_rockbox::RockboxDriver;

    let rig = rig();
    let library = &rig.library;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    let host = library.hub();
    set_zone(library, listener, "UTC");

    // Seed a portable Rockbox device with one synced file in its first epoch.
    let target = Id::from_bytes([0xd7; 16]);
    let target_hex: String = target
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    library
        .write(
            WriteRequest {
                method: "test.seed_device",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                let conn = write.connection();
                conn.execute_batch(&format!(
                    "INSERT INTO device
                       (id, public_uuid, kind, family, removable, name, setup, format_json,
                        id3v1, layout, music_root, when_full, on_connect, read_plays,
                        scrobble_plays, log_clock, created_at_ms, rev)
                     VALUES (1, X'{target_hex}', 'portable', 'rockbox', 1, 'Player', 'ready',
                             '{{}}', 0, 'artist_album', 'Music', 'ask', 'nothing', 1, 0,
                             'utc', 1, 1);
                     INSERT INTO device_epoch
                       (id, device_id, number, root_uuid, started_at_ms, rev)
                     VALUES (1, 1, 1, X'01010101010101010101010101010101', 1, 1);
                     INSERT INTO device_object
                       (id, device_id, epoch_id, track_id, source_item_id, source_revision_id,
                        object_key, projection_key, size_bytes, sampled_hash, file_hash,
                        written_at_ms, rev)
                     SELECT 1, 1, 1, t.id, si.id, si.current_revision_id,
                            'Music/Track.flac', zeroblob(32), 1024, zeroblob(32), zeroblob(32),
                            1, 1
                     FROM source_item si
                     JOIN track t ON t.recording_id = si.current_recording_id
                     WHERE si.item_kind = 'file' LIMIT 1;"
                ))?;
                Ok(String::new())
            },
        )
        .unwrap();

    // Warm search with one initial play.
    rig.ingest(&batch(
        vec![record(T0 - 2 * DAY, "Amber Window", "Plain Sight", 0)],
        T0 - 3 * DAY,
        T0 - DAY,
    ));
    let _ = search(library, listener, "a");

    // 1. `baseline_device_log`: clean (0 rebuilds).
    let before_base = library.search_cache().build_count();
    let driver = RockboxDriver::new(None);
    let clock_pair = ClockPair {
        host_ms: T0,
        device_ms: T0,
    };
    history
        .baseline_device_log(&crate::DeviceLogRead {
            target,
            log: ".scrobbler.log",
            bytes: b"#AUDIOSCROBBLER/1.1\n",
            host,
            clock: None,
            host_zone: Some("UTC"),
        })
        .unwrap();
    let _ = search(library, listener, "a");
    assert_eq!(
        library.search_cache().build_count(),
        before_base,
        "baseline_device_log must NOT invalidate HistorySearchIndex"
    );

    // 2. `ingest_device_logs` with a counted play -> MUST invalidate.
    let before_log_play = library.search_cache().build_count();
    let played_s = (T0 - HOUR) / 1000;
    let inv = crate::DeviceLogInventory::default();
    // Rockbox playback.log format: `<wall_s>:<elapsed_ms>:<length_ms>:<path>`
    let pl_bytes = format!("{played_s}:180000:200000:/Music/Track.flac\n");
    let ingested = history
        .ingest_device_logs(
            &[crate::DeviceLogRead {
                target,
                log: "playback.log",
                bytes: pl_bytes.as_bytes(),
                host,
                clock: Some(clock_pair),
                host_zone: Some("UTC"),
            }],
            &driver,
            &inv,
        )
        .unwrap();
    assert_eq!(ingested[0].lines, 1);
    let _ = search(library, listener, "a");
    assert_eq!(
        library.search_cache().build_count(),
        before_log_play + 1,
        "ingest_device_logs with counted play must invalidate HistorySearchIndex"
    );

    // 3. `devices.set` changing `log_clock` on a device with device_log plays -> MUST invalidate!
    let before_clock = library.search_cache().build_count();
    library
        .change_sync_target(
            WriteRequest {
                method: "devices.set",
                command: None,
                client: None,
            },
            target,
            crate::sync::TargetChanges {
                log_clock: Some(DeviceLogClock::Local),
                ..Default::default()
            },
        )
        .unwrap();
    let _ = search(library, listener, "a");
    assert_eq!(
        library.search_cache().build_count(),
        before_clock + 1,
        "devices.set log_clock change must invalidate HistorySearchIndex"
    );

    // 4. `history.deviceCounters`: baseline snapshot -> clean; new play count delta -> invalidates!
    let counter_target = Id::from_bytes([0xd8; 16]);
    let ct_hex: String = counter_target
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    library
        .write(
            WriteRequest {
                method: "test.seed_counter_device",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                write.connection().execute_batch(&format!(
                    "INSERT INTO device
                       (id, public_uuid, kind, family, removable, name, setup, format_json,
                        id3v1, layout, music_root, when_full, on_connect, read_plays,
                        scrobble_plays, created_at_ms, rev)
                     VALUES (2, X'{ct_hex}', 'portable', 'zune', 1, 'Zune', 'ready',
                             '{{}}', 0, 'artist_album', 'Music', 'ask', 'nothing', 1, 0, 1, 1);
                     INSERT INTO device_epoch
                       (id, device_id, number, root_uuid, started_at_ms, rev)
                     VALUES (2, 2, 1, X'02020202020202020202020202020202', 1, 1);
                     INSERT INTO device_object
                       (id, device_id, epoch_id, track_id, source_item_id, source_revision_id,
                        object_key, projection_key, size_bytes, sampled_hash, file_hash,
                        written_at_ms, rev)
                     SELECT 2, 2, 2, t.id, si.id, si.current_revision_id,
                            'zune:1', zeroblob(32), 1024, zeroblob(32), zeroblob(32),
                            1, 1
                     FROM source_item si
                     JOIN track t ON t.recording_id = si.current_recording_id
                     WHERE si.item_kind = 'file' LIMIT 1;"
                ))?;
                Ok(String::new())
            },
        )
        .unwrap();
    let _ = search(library, listener, "a");
    let before_ct_base = library.search_cache().build_count();
    let base_entries = [crate::CounterEntry {
        object_key: "zune:1".to_owned(),
        play_count: 0,
        rating: 0,
    }];
    let base_res = history
        .ingest_device_counters(&crate::DeviceCounterRead {
            target: counter_target,
            host,
            entries: &base_entries,
            heart_rating: None,
            run: None,
        })
        .unwrap();
    assert_eq!(base_res.plays, 0);
    let _ = search(library, listener, "a");
    assert_eq!(
        library.search_cache().build_count(),
        before_ct_base,
        "device counter baseline with 0 plays must NOT invalidate HistorySearchIndex"
    );
    let before_ct_play = library.search_cache().build_count();
    let play_entries = [crate::CounterEntry {
        object_key: "zune:1".to_owned(),
        play_count: 2,
        rating: 0,
    }];
    let play_res = history
        .ingest_device_counters(&crate::DeviceCounterRead {
            target: counter_target,
            host,
            entries: &play_entries,
            heart_rating: None,
            run: None,
        })
        .unwrap();
    assert_eq!(play_res.plays, 2);
    let _ = search(library, listener, "a");
    assert_eq!(
        library.search_cache().build_count(),
        before_ct_play + 1,
        "device counter delta with new plays must invalidate HistorySearchIndex"
    );
}
