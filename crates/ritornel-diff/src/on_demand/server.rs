use std::collections::BTreeMap;

use ritornel_contract::{BackupReason, PermissionSet};
use ritornel_store::{BackupFailed, BackupTaken, jobs};
use rusqlite::{Connection, OptionalExtension, Transaction};

use crate::Result;

// The server rotates the owner credential, opens the library, then prunes receipts.
// It records no sweep time. Allow five minutes for a slow open, even without any
// holds to timestamp, so a later verification cannot extend the expiry window.
const STARTUP_SLACK_MS: i64 = 5 * 60_000;

/// Model the backup's unbind and the restored server's first start.
/// The stopped source also recorded the successful backup after copying server.db.
pub(super) fn expect_restore(
    db: &Transaction<'_>,
    counts: &mut BTreeMap<&str, usize>,
) -> Result<i64> {
    let current = |key| -> rusqlite::Result<String> {
        db.query_row(
            "SELECT value_json FROM server_setting WHERE key=?1",
            [key],
            |r| r.get(0),
        )
    };
    let last: BackupTaken = serde_json::from_str(
        &current("backup.last")
            .map_err(|e| format!("server.server_setting: missing source backup.last: {e}"))?,
    )
    .map_err(|e| format!("server.server_setting: invalid source backup.last: {e}"))?;
    if BackupReason::parse(&last.reason) != BackupReason::OnDemand
        || last.path.is_empty()
        || current("backup.failed").optional()?.is_some()
    {
        return Err("server.server_setting: expected a successful on-demand backup".into());
    }
    let mut settings = db.execute(
        "DELETE FROM server_setting WHERE key IN (
         SELECT service || '.scrobbling_place' FROM service_session
         WHERE scrobble_from_ms IS NOT NULL)",
        [],
    )?;
    counts.insert(
        "service_session",
        db.execute(
            "UPDATE service_session SET scrobble_from_ms=NULL WHERE scrobble_from_ms IS NOT NULL",
            [],
        )?,
    );

    // The preceding backup and failure are knowable only from the restored copy.
    let previous = |key| -> rusqlite::Result<Option<String>> {
        db.query_row(
            "SELECT value_json FROM restored.server_setting WHERE key=?1",
            [key],
            |r| r.get(0),
        )
        .optional()
    };
    if let Some(json) = previous("backup.last")? {
        let prior: BackupTaken = serde_json::from_str(&json)
            .map_err(|e| format!("server.server_setting: invalid previous backup.last: {e}"))?;
        if prior.at_ms > last.at_ms
            || prior.path.is_empty()
            || prior == last
            || !BackupReason::parse(&prior.reason).is_known()
        {
            return Err("server.server_setting: expected an earlier backup.last".into());
        }
        db.execute(
            "UPDATE server_setting SET value_json=?1 WHERE key='backup.last'",
            [serde_json::to_string(&prior)?],
        )?;
    } else {
        db.execute("DELETE FROM server_setting WHERE key='backup.last'", [])?;
    }
    settings += 1;
    if let Some(json) = previous("backup.failed")? {
        let failed: BackupFailed = serde_json::from_str(&json)
            .map_err(|e| format!("server.server_setting: invalid previous backup.failed: {e}"))?;
        if failed.at_ms > last.at_ms || failed.message.is_empty() {
            return Err("server.server_setting: invalid previous backup.failed".into());
        }
        settings += db.execute(
            "INSERT INTO server_setting(id,key,value_json)
             SELECT id,key,?1 FROM restored.server_setting WHERE key='backup.failed'",
            [serde_json::to_string(&failed)?],
        )?;
    }
    counts.insert("server_setting", settings);

    let issued: i64 = db
        .query_row(
            "SELECT created_at_ms FROM restored.session
             WHERE is_local_owner=1 AND revoked_at_ms IS NULL",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("server.session: missing active restored local owner: {e}"))?;
    counts.insert("session", rotate_owner(db, issued)?);

    // On the scratch copy only, skip deletions for rows still in the restore.
    // Even an expired receipt must match in full if the server kept it.
    db.execute_batch(
        "CREATE TEMP TRIGGER keep_restored_receipt BEFORE DELETE ON main.command_receipt
         WHEN EXISTS (SELECT 1 FROM restored.command_receipt WHERE id=OLD.id)
         BEGIN SELECT RAISE(IGNORE); END",
    )?;
    let pruned = jobs::prune_receipts(db, issued.saturating_add(STARTUP_SLACK_MS))?;
    counts.insert("command_receipt", pruned);
    Ok(last.at_ms)
}

fn rotate_owner(db: &Connection, issued: i64) -> Result<usize> {
    let revoked = db.execute(
        "UPDATE session SET revoked_at_ms=?1 WHERE is_local_owner=1 AND revoked_at_ms IS NULL",
        [issued],
    )?;
    if revoked != 1 {
        return Err("server.session: expected one active source local owner".into());
    }
    // Only the time and random credential material come from the newly issued row.
    let permissions = serde_json::to_string(&PermissionSet::ALL.to_vec())?;
    db.execute(
        "INSERT INTO session(public_uuid, actor_kind, label, is_local_owner, role,
            permissions_json, secret_token_hash, created_at_ms)
         SELECT public_uuid, 'person', 'local owner', 1, 'owner', ?1,
                secret_token_hash, created_at_ms
         FROM restored.session WHERE is_local_owner=1 AND revoked_at_ms IS NULL",
        [permissions],
    )
    .map_err(|e| format!("server.session: expected one newly issued local owner: {e}"))?;
    Ok(revoked + 1)
}
