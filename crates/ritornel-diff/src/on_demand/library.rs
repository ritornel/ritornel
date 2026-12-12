use std::collections::BTreeMap;

use rusqlite::Connection;

use crate::Result;
use crate::protection::{hold_keys, hold_time};

pub(super) fn expect_restore(
    db: &Connection,
    taken: i64,
    counts: &mut BTreeMap<&str, usize>,
) -> Result<()> {
    let keys = hold_keys(db)?;
    if keys.is_empty() {
        return Ok(());
    }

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
    let backup_rev: i64 = db.query_row(
        "SELECT coalesce(max(rev),0) FROM library_revision",
        [],
        |r| r.get(0),
    )?;
    counts.insert("library_meta", 1);
    counts.insert(
        "library_revision",
        db.execute(
            "INSERT INTO library_revision(rev,method,committed_at_ms,catalog_revision)
             VALUES(?1,'history.deliver',?2,?3)",
            (rev, stamp, catalog),
        )?,
    );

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
    let deliveries = db.execute(
        "UPDATE history_delivery SET reason_code='restored_unmarked',
            detail='the library was restored before it was sent again',
            next_attempt_at_ms=NULL,updated_at_ms=?1,rev=?2
         WHERE state='unknown' AND reason_code='send_again'",
        (taken, backup_rev),
    )?;
    counts.insert("history_delivery", deliveries);
    Ok(())
}
