//! `server.backup`, and what `server.status` says about backups. See
//! `crate::backup`.

use ritornel_contract::{
    BackedUp, BackupFailure, BackupMade, BackupParams, BackupReason, BackupStatus, ErrorCode,
    ErrorReason, Receipt, RpcError,
};
use ritornel_engine::{BackupFailed, BackupTaken, ServerStore};
use tracing::{info, warn};

use super::{Core, Stores};
use crate::backup::{About, BackupError, Backups, Taken};

/// Keeps in `server.db` what a backup did: one written, or one that
/// failed. Losing the record loses no backup, so a failure to keep it is
/// only logged.
pub(crate) fn record_backup(
    store: &ServerStore,
    at_ms: i64,
    taken: Option<&Taken>,
    failed: Option<&str>,
) {
    let kept = match (taken, failed) {
        (Some(taken), _) => store.backup_taken(&BackupTaken {
            at_ms: taken.at_ms,
            path: taken.path.to_string_lossy().into_owned(),
            reason: taken.reason.as_str().to_owned(),
        }),
        (None, Some(message)) => store.backup_failed(&BackupFailed {
            at_ms,
            message: message.to_owned(),
        }),
        (None, None) => Ok(()),
    };
    if let Err(error) = kept {
        warn!(%error, "what a backup did could not be recorded in server.db");
    }
}

/// Backups, as `server.status` says them, kept in `store`.
fn backup_status(store: &ServerStore, place: Option<String>, show_paths: bool) -> BackupStatus {
    // Each is read on its own: one that cannot be read hides nothing of
    // the other.
    let last = store.last_backup().unwrap_or_else(|error| {
        warn!(%error, "the last backup could not be read from server.db");
        None
    });
    let failed = store.last_backup_failure().unwrap_or_else(|error| {
        warn!(%error, "the last failed backup could not be read from server.db");
        None
    });
    // A last backup whose reason this server does not know, which it never
    // keeps, is not said, and hides no failure after it.
    let last = last.and_then(|taken| match BackupReason::parse(&taken.reason) {
        reason if reason.is_known() => Some((taken, reason)),
        _ => {
            warn!(reason = %taken.reason, "the last backup kept names an unknown reason");
            None
        }
    });
    BackupStatus {
        place,
        last: last.map(|(taken, reason)| BackupMade {
            made_at_ms: taken.at_ms,
            present: std::path::Path::new(&taken.path).is_dir(),
            path: show_paths.then_some(taken.path),
            reason,
        }),
        failed: failed.map(|failed| BackupFailure {
            failed_at_ms: failed.at_ms,
            message: show_paths.then_some(failed.message),
        }),
    }
}

impl Core {
    pub(crate) fn backups(&self) -> Option<&Backups> {
        self.services.backups.as_ref()
    }

    pub(super) fn backup_place(&self, show_paths: bool) -> Option<String> {
        show_paths
            .then(|| self.backups()?.place())
            .flatten()
            .map(|place| place.to_string_lossy().into_owned())
    }

    /// Backups, as `server.status` says them. Paths and OS failure text are
    /// omitted when `show_paths` is false (caller lacks `folders:manage`).
    pub(super) fn backup_status(&self, stores: &Stores, show_paths: bool) -> BackupStatus {
        backup_status(stores.server(), self.backup_place(show_paths), show_paths)
    }

    /// `server.backup`: a backup now, while the server goes on playing.
    /// Taking one again takes another, so the receipt is made and not
    /// stored.
    pub(super) fn server_backup(
        &self,
        stores: &Stores,
        params: &BackupParams,
        show_paths: bool,
    ) -> Result<BackedUp, RpcError> {
        let backups = self
            .backups()
            .ok_or_else(|| refused(&BackupError::NoPlace))?;
        let library = stores
            .library
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|library| (library.library_id(), library.schema_version()));
        let about = About {
            server_id: Some(self.server_id),
            library_id: library.map(|(id, _)| id),
            server_schema: Some(self.schema_version),
            library_schema: library.map(|(_, schema)| schema),
        };
        let at_ms = self.clock.now_ms();
        let taken = backups
            .take(&self.dir, at_ms, BackupReason::OnDemand, about)
            .map_err(|e| handle_backup_error(stores.server(), at_ms, &e, show_paths))?;
        info!(path = %taken.path.display(), "backed up");
        record_backup(stores.server(), at_ms, Some(&taken), None);
        Ok(BackedUp {
            receipt: Receipt::done(params.command_id, None),
            backup: BackupMade {
                made_at_ms: taken.at_ms,
                path: show_paths.then(|| taken.path.to_string_lossy().into_owned()),
                reason: taken.reason,
                present: true,
            },
        })
    }
}

fn handle_backup_error(
    server: &ServerStore,
    at_ms: i64,
    error: &BackupError,
    show_paths: bool,
) -> RpcError {
    // Asked for with no place, while another is taken, or while the
    // library is still settling is not a backup failure.
    let skip = matches!(
        error,
        BackupError::NoPlace | BackupError::Busy | BackupError::Settling
    );
    if !skip {
        warn!(%error, "a backup failed");
        record_backup(server, at_ms, None, Some(&error.to_string()));
    }
    if show_paths || skip {
        refused(error)
    } else {
        RpcError::new(ErrorCode::Unavailable, "backup failed")
    }
}

/// The error a client is given for a backup that could not be taken.
fn refused(error: &BackupError) -> RpcError {
    let (code, reason) = match error {
        BackupError::NoPlace => (ErrorCode::Invalid, ErrorReason::NoBackupPlace),
        BackupError::Missing(_) => (ErrorCode::Unavailable, ErrorReason::BackupPlaceMissing),
        BackupError::Inside(_) => (ErrorCode::Unavailable, ErrorReason::BackupPlaceInside),
        BackupError::Foreign { .. } => (ErrorCode::Unavailable, ErrorReason::BackupPlaceForeign),
        BackupError::Unclear { .. } => (ErrorCode::Unavailable, ErrorReason::BackupPlaceUnclear),
        BackupError::Busy => (ErrorCode::Unavailable, ErrorReason::BackupRunning),
        BackupError::Settling => (ErrorCode::Unavailable, ErrorReason::LibrarySettling),
        BackupError::Io { .. } | BackupError::Copy(..) | BackupError::UnknownReason(_) => {
            (ErrorCode::Unavailable, ErrorReason::BackupFailed)
        }
    };
    RpcError::new(code, error.to_string()).with_reason(reason)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ritornel_engine::{OsEntropy, SystemClock};

    use super::*;

    #[test]
    fn non_failure_refusals_do_not_record_backup_failed() {
        let dir = tempfile::tempdir().unwrap();
        let store = ServerStore::open(
            &dir.path().join("server.db"),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        for (error, code, reason) in [
            (
                BackupError::Settling,
                ErrorCode::Unavailable,
                ErrorReason::LibrarySettling,
            ),
            (
                BackupError::Busy,
                ErrorCode::Unavailable,
                ErrorReason::BackupRunning,
            ),
            (
                BackupError::NoPlace,
                ErrorCode::Invalid,
                ErrorReason::NoBackupPlace,
            ),
        ] {
            let err = handle_backup_error(&store, 1_000, &error, true);
            let expected = RpcError::new(code, "").with_reason(reason);
            assert_eq!(err.code, expected.code);
            assert_eq!(err.data, expected.data);
            assert_eq!(store.last_backup().unwrap(), None);
            assert_eq!(store.last_backup_failure().unwrap(), None);
        }

        let err = handle_backup_error(
            &store,
            2_000,
            &BackupError::Missing(std::path::PathBuf::from("/missing")),
            false,
        );
        assert_eq!(err.data, RpcError::new(ErrorCode::Unavailable, "").data);
        assert!(store.last_backup_failure().unwrap().is_some());
    }

    #[test]
    fn unknown_backup_reason_is_neither_kept_nor_said() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.db");
        let store = ServerStore::open(&path, Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        let taken = Taken {
            path: "/srv/backups/weekly".into(),
            at_ms: 1_000,
            reason: BackupReason::parse("weekly"),
        };
        record_backup(&store, 1_000, Some(&taken), None);
        assert_eq!(store.last_backup().unwrap(), None);
        assert_eq!(store.last_backup_failure().unwrap(), None);
        // One kept all the same is not said, and the failure after it is.
        let failed = BackupFailed {
            at_ms: 2_000,
            message: "the disk is full".to_owned(),
        };
        store.backup_failed(&failed).unwrap();
        let kept = r#"{"at_ms":1000,"path":"/srv/backups/weekly","reason":"weekly"}"#;
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO server_setting (key, value_json) VALUES ('backup.last', ?1)",
                [kept],
            )
            .unwrap();
        assert_eq!(store.last_backup().unwrap().unwrap().reason, "weekly");
        let status = backup_status(&store, None, true);
        assert_eq!(status.last, None);
        assert_eq!(
            status
                .failed
                .map(|failed| (failed.failed_at_ms, failed.message)),
            Some((2_000, Some(failed.message)))
        );
    }

    #[test]
    fn unreadable_last_backup_hides_no_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.db");
        let store = ServerStore::open(&path, Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        let failed = BackupFailed {
            at_ms: 2_000,
            message: "the disk is full".to_owned(),
        };
        store.backup_failed(&failed).unwrap();
        for kept in [r#"{"at_ms":1000,"path":"/srv/backups/a"}"#, r#"{"at_ms":"#] {
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute(
                    "INSERT INTO server_setting (key, value_json) VALUES ('backup.last', ?1)
                     ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
                    [kept],
                )
                .unwrap();
            assert!(store.last_backup().is_err(), "{kept}");
            let status = backup_status(&store, None, true);
            assert_eq!(status.last, None);
            assert_eq!(
                status.failed.map(|failed| failed.failed_at_ms),
                Some(2_000),
                "{kept}"
            );
        }
    }
}
