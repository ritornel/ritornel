use super::*;
use crate::testing::{CountingEntropy, FixedClock};
use std::sync::Arc;

fn fixture(codec: Codec) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/audio")
        .join(format!("a.{}", codec.extension()))
}

fn pin(n: u8) -> Pin {
    Pin {
        id: Id::from_bytes([n; 16]),
        owner: PinOwner::SyncBatch,
    }
}

fn store() -> ServerStore {
    ServerStore::open_in_memory(
        Arc::new(FixedClock::at(100)),
        Arc::new(CountingEntropy::default()),
    )
    .unwrap()
}

fn spec(id: &EncoderId, n: u8) -> Derivative<'_> {
    Derivative {
        asset: AudioAsset {
            scheme: 1,
            hash: blake3::hash(&[n]),
        },
        encoder: id,
        profile: crate::transcode::tests::mp3(),
        gain_tags: GainTags::default(),
    }
}

fn encoder() -> EncoderId {
    EncoderId {
        family: "test",
        version: "1".into(),
    }
}

#[test]
fn a_hold_keeps_an_encode_over_the_budget_and_a_hit_only_touches_the_index() {
    let temp = tempfile::tempdir().unwrap();
    let db = store();
    let mut cache = TranscodeCache::open(&db, temp.path(), u64::MAX).unwrap();
    let id = encoder();
    let base = cache
        .derivative(&db, spec(&id, 1), pin(2), |p, _| {
            fs::copy(fixture(Codec::Mp3), p).map(|_| ())
        })
        .unwrap();
    let mtime = base.path().metadata().unwrap().modified().unwrap();
    assert_eq!(cache.usage(&db).unwrap(), (base.size_bytes, 1));
    assert_eq!(cache.active_pins(), 1);
    cache.budget = 0;
    for n in [5, 6] {
        cache
            .derivative(&db, spec(&id, 1), pin(n), |_, _| panic!())
            .unwrap();
    }
    assert_eq!(cache.active_pins(), 3);
    cache.release(&db, pin(2).id).unwrap();
    cache.release(&db, pin(5).id).unwrap();
    assert_eq!(cache.active_pins(), 1);
    assert_eq!(mtime, base.path().metadata().unwrap().modified().unwrap());
    cache.release(&db, pin(6).id).unwrap();
    assert!(!base.path().exists());
    assert_eq!(
        cache.size_hint(&db, base.key()).unwrap(),
        Some(base.size_bytes)
    );
    assert_eq!(cache.usage(&db).unwrap(), (0, 0));
}

#[test]
fn room_is_made_before_an_encode_is_published() {
    let temp = tempfile::tempdir().unwrap();
    let db = store();
    let cache = TranscodeCache::open(&db, temp.path(), 5).unwrap();
    let id = encoder();
    let build = |n: u8, held: u8| {
        cache
            .derivative(&db, spec(&id, n), pin(held), |p, _| fs::write(p, [n; 3]))
            .unwrap()
    };
    let first = build(1, 2);
    cache.release(&db, pin(2).id).unwrap();
    // Six bytes would not fit in five: the one not in use goes first.
    let second = build(2, 3);
    assert!(!first.path().exists());
    assert_eq!(cache.usage(&db).unwrap(), (3, 1));
    // Over the budget by what is in use, and by nothing else.
    let third = build(3, 4);
    assert!(second.path().exists() && third.path().exists());
    assert_eq!(cache.usage(&db).unwrap(), (6, 2));
    cache.release(&db, pin(3).id).unwrap();
    assert_eq!(cache.usage(&db).unwrap(), (3, 1));
}

#[test]
fn the_folder_tagged_copies_were_kept_in_is_removed_when_the_cache_opens() {
    let temp = tempfile::tempdir().unwrap();
    let db = store();
    let retired = temp.path().join("packaged/aa");
    fs::create_dir_all(&retired).unwrap();
    fs::write(retired.join("copy.mp3"), b"tagged").unwrap();
    TranscodeCache::open(&db, temp.path(), 0).unwrap();
    assert!(!temp.path().join("packaged").exists());
    // It is not made again, and a cache with none of it opens.
    TranscodeCache::open(&db, temp.path(), 0).unwrap();
    assert!(!temp.path().join("packaged").exists());
}

#[test]
fn failed_production_and_restart_clear_partials_orphans_missing_rows_and_old_pins() {
    let temp = tempfile::tempdir().unwrap();
    let db = store();
    let cache = TranscodeCache::open(&db, temp.path(), 0).unwrap();
    let id = encoder();
    assert!(
        cache
            .derivative(&db, spec(&id, 1), pin(2), |p, _| {
                fs::write(p, b"incomplete")?;
                Err(io::Error::other("encoder failed"))
            })
            .is_err()
    );
    assert_eq!(temp.path().join("tmp").read_dir().unwrap().count(), 0);
    let entry = cache
        .derivative(&db, spec(&id, 1), pin(2), |p, _| fs::write(p, b"pinned"))
        .unwrap();
    let missing = cache
        .derivative(&db, spec(&id, 2), pin(2), |p, _| fs::write(p, b"missing"))
        .unwrap();
    fs::remove_file(missing.path()).unwrap();
    let orphan = temp
        .path()
        .join("transcodes/aa")
        .join(format!("{}.mp3", "aa".repeat(32)));
    fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    fs::write(&orphan, b"orphan").unwrap();
    let stale = temp.path().join("tmp/transcode-lost.part");
    fs::create_dir(&stale).unwrap();
    fs::write(stale.join("audio.part"), b"part").unwrap();
    let copy = temp.path().join("tmp/transfer-lost.part");
    fs::create_dir(&copy).unwrap();
    fs::write(copy.join("audio.part"), b"part").unwrap();
    let loose = temp.path().join("tmp/lost.part");
    fs::write(&loose, b"part").unwrap();
    TranscodeCache::open(&db, temp.path(), 0).unwrap();
    assert!(
        [entry.path(), &stale, &copy, &orphan]
            .iter()
            .all(|p| !p.exists())
    );
    assert!(
        loose.exists(),
        "the cover cache owns its loose staging files"
    );
    let count = db
        .read(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM transcode_entry WHERE present = 1",
                [],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn an_encode_in_a_codec_this_server_does_not_know_goes_when_the_cache_opens() {
    let temp = tempfile::tempdir().unwrap();
    let db = store();
    let cache = TranscodeCache::open(&db, temp.path(), 100).unwrap();
    let id = encoder();
    let [known, unknown] = [1, 2].map(|n| {
        cache
            .derivative(&db, spec(&id, n), pin(1), |p, _| fs::write(p, b"audio"))
            .unwrap()
    });
    let newer = unknown.path().with_extension("later");
    fs::rename(unknown.path(), &newer).unwrap();
    let beside = known.path().with_extension("bak");
    fs::write(&beside, b"keep").unwrap();
    let key = unknown.key().to_hex();
    db.transact(move |tx, _, _| {
        tx.execute(
            "UPDATE transcode_entry SET codec = 'later' WHERE cache_key = ?1",
            [key.as_str()],
        )?;
        Ok(())
    })
    .unwrap();

    let cache = TranscodeCache::open(&db, temp.path(), 100).unwrap();
    assert_eq!(cache.usage(&db).unwrap(), (5, 1));
    assert!(known.path().exists());
    assert!(beside.exists());
    assert!(!newer.exists());
}

#[test]
fn a_case_only_extension_rename_of_a_live_encode_is_not_swept() {
    let temp = tempfile::tempdir().unwrap();
    let db = store();
    let cache = TranscodeCache::open(&db, temp.path(), 100).unwrap();
    let id = encoder();
    let entry = cache
        .derivative(&db, spec(&id, 1), pin(1), |p, _| fs::write(p, b"audio"))
        .unwrap();
    let upper = entry.path().with_extension("MP3");
    fs::rename(entry.path(), &upper).unwrap();

    let cache = TranscodeCache::open(&db, temp.path(), 100).unwrap();
    assert!(upper.exists());
    if entry.path().exists() {
        assert_eq!(cache.usage(&db).unwrap(), (5, 1));
    }
}

#[test]
fn sampled_hash_uses_each_end_once() {
    let size = 3 << 20;
    let mut bytes = vec![0u8; size];
    bytes[1 << 20] = 1;
    bytes[size - 1] = 2;
    let mut file = tempfile::tempfile().unwrap();
    use std::io::Write;
    file.write_all(&bytes).unwrap();
    file.rewind().unwrap();
    let (length, full, sampled) = hashes(&mut file, &AtomicBool::new(false)).unwrap();
    assert_eq!(length, size as u64);
    assert_eq!(full, blake3::hash(&bytes));
    let mut ends = blake3::Hasher::new();
    ends.update(&bytes[..1 << 20]);
    ends.update(&bytes[2 << 20..]);
    assert_eq!(sampled, ends.finalize());
}

#[test]
fn a_hit_protects_the_recently_used_derivative_at_eviction() {
    let temp = tempfile::tempdir().unwrap();
    let clock = Arc::new(FixedClock::at(10));
    let db =
        ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default())).unwrap();
    let cache = TranscodeCache::open(&db, temp.path(), 2).unwrap();
    let id = encoder();
    let build = |n| {
        cache
            .derivative(&db, spec(&id, n), pin(2), |path, _| fs::write(path, [n]))
            .unwrap()
    };
    let first = build(1);
    cache.release(&db, pin(2).id).unwrap();
    clock.set(20);
    let second = build(2);
    cache.release(&db, pin(2).id).unwrap();
    clock.set(30);
    cache
        .derivative(&db, spec(&id, 1), pin(2), |_, _| panic!())
        .unwrap();
    cache.release(&db, pin(2).id).unwrap();
    clock.set(40);
    let third = build(3);
    assert!(first.path().exists() && third.path().exists());
    assert!(!second.path().exists());
}

#[test]
fn competing_producers_return_the_same_published_bytes_and_both_hold_pins() {
    let temp = tempfile::tempdir().unwrap();
    let db = store();
    let cache = TranscodeCache::open(&db, temp.path(), 0).unwrap();
    let id = encoder();
    let ready = std::sync::Barrier::new(2);
    let produce = |n| {
        cache
            .derivative(&db, spec(&id, 1), pin(n), |path, _| {
                fs::write(path, [n])?;
                ready.wait();
                Ok(())
            })
            .unwrap()
    };
    let (a, b) = std::thread::scope(|s| {
        let a = s.spawn(|| produce(2));
        let b = produce(3);
        (a.join().unwrap(), b)
    });
    assert_eq!(a.file_hash, b.file_hash);
    assert_eq!(a.file_hash, blake3::hash(&fs::read(a.path()).unwrap()));
    cache.release(&db, pin(2).id).unwrap();
    assert!(a.path().exists());
    cache.release(&db, pin(3).id).unwrap();
    assert!(!a.path().exists());
}

#[test]
fn eviction_can_skip_an_unremovable_file_and_meet_the_budget() {
    let temp = tempfile::tempdir().unwrap();
    let db = store();
    let cache = TranscodeCache::open(&db, temp.path(), 2).unwrap();
    let id = encoder();
    let build = |n| {
        cache
            .derivative(&db, spec(&id, n), pin(n + 1), |out, _| fs::write(out, [n]))
            .unwrap()
    };
    let first = build(1);
    let second = build(2);
    cache.release(&db, pin(2).id).unwrap();
    cache.release(&db, pin(3).id).unwrap();
    fs::remove_file(first.path()).unwrap();
    fs::create_dir(first.path()).unwrap();
    let third = build(3);
    assert!(third.path().is_file());
    assert!(!second.path().exists());
}

#[test]
fn known_all_reports_cached_entries_and_evicted_size_hints() {
    let temp = tempfile::tempdir().unwrap();
    let clock = Arc::new(FixedClock::at(10));
    let db =
        ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default())).unwrap();
    let cache = TranscodeCache::open(&db, temp.path(), 5).unwrap();
    let id = encoder();
    let first = cache
        .derivative(&db, spec(&id, 1), pin(2), |path, _| {
            fs::write(path, b"1234")
        })
        .unwrap();
    cache.release(&db, pin(2).id).unwrap();
    clock.set(20);
    let second = cache
        .derivative(&db, spec(&id, 2), pin(3), |path, _| {
            fs::write(path, b"12345")
        })
        .unwrap();
    // Evicting `first` leaves its size hint while `second` stays cached.
    let all = cache.known_all(&db).unwrap();
    assert_eq!(all.get(&first.key()), Some(&(4, false)));
    assert_eq!(all.get(&second.key()), Some(&(5, true)));
}

#[test]
fn eviction_keeps_only_newest_size_hints() {
    let temp = tempfile::tempdir().unwrap();
    let clock = Arc::new(FixedClock::at(10));
    let db =
        ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default())).unwrap();
    db.transact(|tx, _, _| {
        // A full set of hints, all older than anything evicted below.
        tx.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
             INSERT INTO transcode_entry (cache_key, present, size_bytes, last_used_at_ms)
             SELECT printf('%064x', i), 0, 1, i FROM n",
            [MAX_SIZE_HINTS],
        )?;
        Ok(())
    })
    .unwrap();
    let cache = TranscodeCache::open(&db, temp.path(), 0).unwrap();
    clock.set(MAX_SIZE_HINTS + 10);
    let evicted = cache
        .derivative(&db, spec(&encoder(), 1), pin(2), |path, _| {
            fs::write(path, b"1234")
        })
        .unwrap();
    cache.release(&db, pin(2).id).unwrap();

    let (hints, oldest): (i64, i64) = db
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*), min(last_used_at_ms) FROM transcode_entry WHERE present = 0",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(hints, MAX_SIZE_HINTS);
    assert_eq!(oldest, 2);
    assert_eq!(cache.size_hint(&db, evicted.key()).unwrap(), Some(4));
}

#[test]
fn hint_trim_failure_preserves_evicted_state_in_known_all_and_usage() {
    let temp = tempfile::tempdir().unwrap();
    let clock = Arc::new(FixedClock::at(10));
    let db =
        ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default())).unwrap();
    db.transact(|tx, _, _| {
        tx.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
             INSERT INTO transcode_entry (cache_key, present, size_bytes, last_used_at_ms)
             SELECT printf('%064x', i), 0, 1, i FROM n",
            [MAX_SIZE_HINTS],
        )?;
        Ok(())
    })
    .unwrap();
    let cache = TranscodeCache::open(&db, temp.path(), 0).unwrap();
    clock.set(MAX_SIZE_HINTS + 10);
    let evicted = cache
        .derivative(&db, spec(&encoder(), 1), pin(2), |path, _| {
            fs::write(path, b"1234")
        })
        .unwrap();
    db.transact(|tx, _, _| {
        tx.execute_batch(
            "CREATE TRIGGER fail_hint_trim BEFORE DELETE ON transcode_entry
             BEGIN SELECT RAISE(ABORT, 'injected trim failure'); END;",
        )?;
        Ok(())
    })
    .unwrap();

    assert!(cache.release(&db, pin(2).id).is_err());
    assert!(!evicted.path().exists());
    assert_eq!(cache.usage(&db).unwrap(), (0, 0));
    assert_eq!(
        cache.known_all(&db).unwrap().get(&evicted.key()),
        Some(&(4, false))
    );
}
