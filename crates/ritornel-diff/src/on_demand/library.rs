use std::collections::BTreeMap;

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

/// No backup has the pictures that were downloaded, so the first start names none
/// of them any more, in one write before it serves anything. A cover that a listener
/// picked keeps its row, without a picture, unless a file that is there or an artist's
/// portrait is the same one. What says which picture that is goes with the picture. A row
/// that says that the files' own cover shows (`own`) was never of a downloaded one.
fn expect_no_downloaded_covers(db: &Connection, counts: &mut BTreeMap<&str, usize>) -> Result<()> {
    db.execute_batch(
        "CREATE TEMP TABLE in_a_file AS
         SELECT image_id FROM artist_image
         UNION SELECT rp.image_id FROM revision_image rp
         JOIN source_item si ON si.current_revision_id=rp.revision_id
         WHERE si.retired_at_ms IS NULL AND si.missing_since_ms IS NULL;
         CREATE TEMP TABLE downloaded AS
         SELECT image_id FROM artwork_display
         WHERE source<>'own'
           AND (override_own=0 OR image_id NOT IN (SELECT image_id FROM in_a_file))
         UNION SELECT image_id FROM artwork_offer
         WHERE image_id IS NOT NULL
           AND (key_kind<>'picked' OR image_id NOT IN (SELECT image_id FROM in_a_file))",
    )?;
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
             WHERE source<>'own' AND image_id NOT IN (SELECT image_id FROM in_a_file)",
            (stamp, rev),
        )?;
        counts.insert("artwork_display", gone + missing);
        let held = db.execute(
            "DELETE FROM artwork_offer
             WHERE key_kind='picked' AND image_id NOT IN (SELECT image_id FROM in_a_file)",
            [],
        )?;
        if held > 0 {
            db.execute(
                "DELETE FROM artwork_lookup
                 WHERE key_kind='picked'
                   AND lookup_key NOT IN
                     (SELECT lookup_key FROM artwork_offer WHERE key_kind='picked')",
                [],
            )?;
            counts.insert("artwork_lookup", held);
        }
        let offers = db.execute(
            "UPDATE artwork_offer SET status='pending',image_id=NULL,updated_at_ms=?1,rev=?2
             WHERE status='stored' AND key_kind<>'picked'",
            (stamp, rev),
        )?;
        counts.insert("artwork_offer", held + offers);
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
    db.execute_batch("DROP TABLE downloaded; DROP TABLE in_a_file")?;
    Ok(())
}
