use std::collections::BTreeMap;

use ritornel_store::active_curation_rows;
use rusqlite::Connection;

use crate::Result;
use crate::protection::{hold_keys, hold_time};

pub(super) fn expect_restore(
    db: &Connection,
    taken: i64,
    counts: &mut BTreeMap<&str, usize>,
) -> Result<()> {
    expect_holds(db, taken, counts)?;
    expect_no_downloaded_covers(db, counts)
}

/// Expects the holds of scrobbling, which are stamped as the library is opened.
fn expect_holds(db: &Connection, taken: i64, counts: &mut BTreeMap<&str, usize>) -> Result<()> {
    let keys = hold_keys(db)?;
    if keys.is_empty() {
        return Ok(());
    }

    let (rev, stamp) = expect_write(db, "history.deliver", counts)?;

    let mut settings = keys.len();
    for key in keys {
        let earlier = hold_time(db, &key, taken)?;
        db.execute(
            "INSERT INTO library_setting(key,value_json,rev)
             VALUES(?1,json_object('takenAtMs',?2,'sinceMs',?3),?4)
             ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,rev=excluded.rev",
            (key, earlier, stamp, rev),
        )?;
    }
    settings += db.execute(
        "DELETE FROM library_setting WHERE key GLOB 'scrobbling.restored.*'",
        [],
    )?;
    counts.insert("library_setting", settings);
    Ok(())
}

/// Expects one more write by this method, and gives its revision and when the
/// restored library says that it was.
fn expect_write(
    db: &Connection,
    method: &str,
    counts: &mut BTreeMap<&str, usize>,
) -> Result<(i64, i64)> {
    let (rev, catalog): (i64, i64) = db.query_row(
        "UPDATE library_meta SET rev=rev+1 WHERE id=1 RETURNING rev, catalog_revision",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let stamp: i64 = db
        .query_row(
            "SELECT committed_at_ms FROM restored.library_revision WHERE rev=?1",
            [rev],
            |r| r.get(0),
        )
        .map_err(|_| "library.library_revision: missing first-start revision")?;
    counts.insert("library_meta", 1);
    *counts.entry("library_revision").or_default() += db.execute(
        "INSERT INTO library_revision(rev,method,committed_at_ms,catalog_revision)
         VALUES(?1,?2,?3,?4)",
        (rev, method, stamp, catalog),
    )?;
    Ok((rev, stamp))
}

/// The part of a listener's choice of a cover that says which bytes it was.
#[derive(serde::Deserialize)]
struct Picked {
    hash: Option<String>,
}

/// No backup has the pictures that were downloaded, so the first start names none
/// of them any more, in one write before it serves anything. A cover that a listener
/// picked keeps its row, without a picture, unless a file has the same one.
fn expect_no_downloaded_covers(db: &Connection, counts: &mut BTreeMap<&str, usize>) -> Result<()> {
    db.execute_batch(
        "CREATE TEMP TABLE downloaded AS
         SELECT image_id FROM artwork_display
         WHERE image_id IS NOT NULL
           AND (override_own=0 OR image_id NOT IN (SELECT image_id FROM revision_image))
         UNION SELECT image_id FROM artwork_offer WHERE image_id IS NOT NULL",
    )?;
    // One that waits, as its files have other art by now, has a picture all the same.
    for (_, choice) in active_curation_rows(db, "cover_choice")? {
        let picked: Picked = serde_json::from_str(&choice)?;
        db.execute(
            "INSERT INTO downloaded SELECT id FROM image
             WHERE lower(hex(content_hash))=?1 AND id NOT IN (SELECT image_id FROM downloaded)
               AND id NOT IN (SELECT image_id FROM revision_image)
               AND id NOT IN (SELECT image_id FROM artist_image)",
            [picked.hash],
        )?;
    }
    let any: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM downloaded)", [], |r| r.get(0))?;
    if any {
        let (rev, stamp) = expect_write(db, "library.artwork", counts)?;
        let gone = db.execute(
            "DELETE FROM artwork_display WHERE image_id IS NOT NULL AND override_own=0",
            [],
        )?;
        let missing = db.execute(
            "UPDATE artwork_display
             SET image_id=NULL,source=NULL,reference=NULL,edition_unsure=0,credit_line=NULL,
                 credit_url=NULL,shown_at_ms=?1,rev=?2
             WHERE image_id IS NOT NULL
               AND image_id NOT IN (SELECT image_id FROM revision_image)",
            (stamp, rev),
        )?;
        counts.insert("artwork_display", gone + missing);
        let offers = db.execute(
            "UPDATE artwork_offer SET status='pending',image_id=NULL,updated_at_ms=?1,rev=?2
             WHERE status='stored'",
            (stamp, rev),
        )?;
        counts.insert("artwork_offer", offers);
        let images = db.execute(
            "DELETE FROM image WHERE id IN (SELECT image_id FROM downloaded)
               AND id NOT IN (SELECT image_id FROM revision_image)
               AND id NOT IN (SELECT image_id FROM artist_image)
               AND id NOT IN
                 (SELECT display_image_id FROM release WHERE display_image_id IS NOT NULL)",
            [],
        )?;
        counts.insert("image", images);
    }
    db.execute_batch("DROP TABLE downloaded")?;
    Ok(())
}
