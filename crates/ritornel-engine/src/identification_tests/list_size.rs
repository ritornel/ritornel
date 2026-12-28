//! What a page of `identification.list` costs on a large library, straight
//! after a change to every release and once more. It is slow to set up, so it
//! is ignored by default. Run it with
//!
//! ```text
//! cargo test --release -p ritornel-engine identification_list_size -- --ignored --nocapture
//! ```

// What it measured is printed for whoever runs it.
#![allow(clippy::print_stderr)]

use std::time::Instant;

use ritornel_contract::{IdentificationList, IdentificationListParams, IdentificationOutcome};
use ritornel_store::{InvalidationSet, WriteScope};

use super::*;
use crate::invent::testing::NOW;
use crate::library_store::Write;
use crate::testing::{FixedClock, Scratch};
use crate::{LibraryStore, OsEntropy, ServerStore, WriteRequest};

const ALBUMS: usize = 2_000;

/// Runs `work` as one write that changes the catalog.
fn change(library: &LibraryStore, work: fn(&Write<'_>) -> Result<(), crate::Error>) {
    let request = WriteRequest {
        method: "test.change",
        command: None,
        client: None,
    };
    let scoped = request.scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    let written = library.write(scoped, move |write| {
        work(write)?;
        write.advance_catalog_and_projection();
        Ok(String::new())
    });
    written.unwrap();
}

/// A rip log of ten tracks in each folder.
fn rip_logs(write: &Write<'_>) -> Result<(), crate::Error> {
    let songs: Vec<Song> = (0..10).map(|number| ("", 15_000 + number)).collect();
    let text = log(&songs, 0);
    let connection = write.connection();
    let mut files = connection
        .prepare("SELECT source_id, provider_key FROM source_item WHERE item_kind = 'file'")?;
    let files = files.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut folders = std::collections::BTreeSet::new();
    for file in files {
        let (source, path) = file?;
        let (folder, _) = path.rsplit_once('/').unwrap_or_default();
        folders.insert((source, folder.to_owned()));
    }
    for (source, folder) in folders {
        connection.execute(
            "INSERT INTO sidecar
               (source_id, rel_path, current, content_hash, content_zstd, observed_at_ms,
                content_rev, size_bytes, mtime_ms, first_seen_at_ms, rev)
             VALUES (?1, ?2, 1, ?3, zstd_compress(?4), 1, ?5, 1, 1, 1, ?5)",
            (
                source,
                format!("{folder}/rip.log"),
                blake3::hash(folder.as_bytes()).as_bytes(),
                &text,
                write.rev(),
            ),
        )?;
    }
    Ok(())
}

#[test]
#[ignore = "slow: 2,000 albums; run it by name with --ignored"]
fn identification_list_size() {
    let scratch = Scratch::new();
    let clock = Arc::new(FixedClock::at(NOW));
    let entropy = Arc::new(OsEntropy);
    let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (identity, _) = servers.ensure_identity("desk").unwrap();
    let request = WriteRequest {
        method: "library.create",
        command: None,
        client: None,
    };
    let path = scratch.path().join("library.db");
    let made = LibraryStore::create(&path, &identity, request, |_| String::new(), clock, entropy);
    let (library, _) = made.unwrap();
    let plan = crate::invent::Plan {
        albums: ALBUMS,
        seed: 11,
        root: scratch.path().join("root"),
        now_ms: NOW,
        cover_sides: (16, 16),
    };
    let invented = crate::invent::seed(&library, &servers, &plan, |_, _| {}).unwrap();
    change(&library, rip_logs);

    // Every release is matched, and every tenth has a choice or a refusal.
    let read = library.identifiable().unwrap().unwrap();
    let releases: Vec<Id> = read.releases.iter().map(|(id, _)| *id).collect();
    let made_by = Versions {
        policy: "1".to_owned(),
        reader: READER.to_owned(),
    };
    let edition = crate::identification::candidate(&releases_of_ten_tracks(), None);
    let found = |evidence: &Evidence| StoredDecision {
        outcome: DecisionOutcome::Attached,
        step: Some("disc_id".to_owned()),
        reason: None,
        matched: Some(edition.clone()),
        tied: Vec::new(),
        near: None,
        evidence: evidence.hashes().unwrap(),
        versions: made_by.clone(),
    };
    let all: BTreeMap<_, _> = read
        .releases
        .iter()
        .map(|(id, of)| (*id, found(of)))
        .collect();
    assert!(library.store_decisions(read.mark, all.into()).unwrap());
    let decided = by_hand::decide_every(&library, &releases, 10);
    eprintln!("{invented:?}, {decided} decisions by hand");

    let page = |before, limit, outcome| -> IdentificationList {
        let params = IdentificationListParams {
            before_release_id: before,
            limit: Some(limit),
            outcome,
            ..Default::default()
        };
        library.identifications(&params, true).unwrap()
    };
    for _ in 0..3 {
        change(&library, |write| {
            let year = "UPDATE release SET display_year = coalesce(display_year, 1990) + 1";
            write.connection().execute(year, [])?;
            Ok(())
        });
        let began = Instant::now();
        let first = page(None, 100, None);
        let first_took = began.elapsed();
        let began = Instant::now();
        let second = page(first.next_release_id, 100, None);
        let second_took = began.elapsed();
        assert_eq!(
            (first.identifications.len(), second.identifications.len()),
            (100, 100)
        );
        let began = Instant::now();
        page(None, 1, None);
        let one_took = began.elapsed();
        let began = Instant::now();
        let ties = page(None, 100, Some(IdentificationOutcome::Tie));
        let none_took = began.elapsed();
        assert_eq!(ties.identifications, []);
        eprintln!(
            "100 rows after a change: {first_took:?}, the next 100: {second_took:?}, one row: \
             {one_took:?}, an outcome that none has: {none_took:?}"
        );
    }
    let began = Instant::now();
    library.identifiable().unwrap();
    eprintln!(
        "one read of the whole library, as the job does: {:?}",
        began.elapsed()
    );
    let few: Vec<Id> = releases.iter().step_by(ALBUMS / 10).copied().collect();
    let began = Instant::now();
    for release in &few {
        library.evidence_about(*release).unwrap();
    }
    let each = began.elapsed() / few.len() as u32;
    eprintln!("one release read alone, as the picker does: {each:?}");
}

fn releases_of_ten_tracks() -> ReleaseCredits {
    let songs: Vec<Song> = (0..10)
        .map(|number| ("Paper Tides", 15_000 + number))
        .collect();
    ReleaseCredits {
        tracks: tracks(&songs),
        ..releases(&["1"]).releases.remove(0)
    }
}
