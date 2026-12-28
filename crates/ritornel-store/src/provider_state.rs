//! Provider controls, quota deadlines and the last failed attempt for an input.

use std::collections::HashSet;
use std::sync::{Arc, RwLock};

use crate::sql_row::SelectSpec;
use crate::{Error, ServerStore, sql_row};

/// Read without SQLite at the point of admission. Only the store writer updates it.
#[derive(Debug, Clone, Default)]
pub struct Pauses(Arc<RwLock<HashSet<String>>>);

impl Pauses {
    /// None represents the independent global switch.
    pub(crate) fn set(
        &self,
        writer: &crate::sqlite::Writer,
        provider: Option<&str>,
        paused: bool,
    ) -> Result<(), Error> {
        if matches!(provider, Some("*" | "")) {
            return Err(Error::Invalid("invalid provider key"));
        }
        let scope = provider.unwrap_or("*").to_owned();
        let pauses = self.clone();
        writer.call(move |tx| {
            let sql = if paused {
                "INSERT INTO provider_pause(provider) VALUES (?1) ON CONFLICT DO NOTHING"
            } else {
                "DELETE FROM provider_pause WHERE provider = ?1"
            };
            tx.execute(sql, [&scope])?;
            let mut set = pauses
                .0
                .write()
                .map_err(|_| Error::Invalid("pause lock failed"))?;
            if paused {
                set.insert(scope);
            } else {
                set.remove(&scope);
            }
            Ok(())
        })
    }

    pub(crate) fn load(db: &rusqlite::Connection) -> Result<Self, Error> {
        let mut query = db.prepare("SELECT provider FROM provider_pause")?;
        let rows = query.query_map([], sql_row::scalar)?;
        Ok(Self(Arc::new(RwLock::new(rows.collect::<Result<_, _>>()?))))
    }

    pub fn contains(&self, provider: &str) -> bool {
        self.0
            .read()
            .map_or(true, |set| set.contains("*") || set.contains(provider))
    }
}

sql_row! {
    #[derive(Debug)]
    pub struct Wait {
        pub cause: String,
        pub until_ms: i64,
    }
}

/// The complete identity of one unmet need. Subject includes its kind.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct AttemptKey {
    pub subject: String,
    pub provider: String,
    pub operation: String,
    pub input_version: Vec<u8>,
}

/// Why a need could not be met, and when it may be asked for again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub failed_at_ms: i64,
    pub failure: String,
    pub retry_at_ms: i64,
}

sql_row! {
    struct AttemptRow {
        subject: String,
        provider: String,
        operation: String,
        input_version: Vec<u8>,
        failed_at_ms: i64,
        failure: String,
        retry_at_ms: i64,
    }
}

impl ServerStore {
    pub fn provider_waits(&self, bucket: &str) -> Result<Vec<Wait>, Error> {
        self.read(|db| {
            Ok(Wait::query_all(
                db,
                "FROM provider_wait WHERE bucket = ?1",
                [bucket],
            )?)
        })
    }

    /// Repair a provider deadline once at startup so restarts cannot renew it.
    pub fn limit_provider_waits(&self, bucket: String, latest: i64) -> Result<(), Error> {
        self.transact(move |tx, _, _| {
            tx.execute(
                "UPDATE provider_wait SET until_ms = ?2
                 WHERE bucket = ?1 AND cause IN ('provider', 'search') AND until_ms > ?2",
                (bucket, latest),
            )?;
            Ok(())
        })
    }

    /// Concurrent replies may extend a deadline but never shorten it.
    pub fn wait_until(&self, bucket: String, cause: &'static str, until: i64) -> Result<(), Error> {
        self.transact(move |tx, _, _| {
            tx.execute(
                "INSERT INTO provider_wait (bucket, cause, until_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(bucket, cause) DO UPDATE SET
                 until_ms = max(until_ms, excluded.until_ms)",
                (bucket, cause, until),
            )?;
            Ok(())
        })
    }

    /// What failed and is not to be asked again by `now`. The rest holds nothing back any
    /// more, and is forgotten.
    pub fn provider_failures(&self, now: i64) -> Result<Vec<(AttemptKey, Failure)>, Error> {
        self.transact(move |tx, _, _| {
            tx.execute(
                "DELETE FROM provider_attempt WHERE retry_at_ms <= ?1",
                [now],
            )?;
            Ok(())
        })?;
        self.read(|db| {
            let rows = AttemptRow::query_all(db, "FROM provider_attempt", [])?;
            let failures = rows.into_iter().map(|row| {
                let key = AttemptKey {
                    subject: row.subject,
                    provider: row.provider,
                    operation: row.operation,
                    input_version: row.input_version,
                };
                let failure = Failure {
                    failed_at_ms: row.failed_at_ms,
                    failure: row.failure,
                    retry_at_ms: row.retry_at_ms,
                };
                (key, failure)
            });
            Ok(failures.collect())
        })
    }

    /// A successful answer clears only the failure it satisfies.
    pub fn record_attempt(&self, key: AttemptKey, failed: Option<Failure>) -> Result<(), Error> {
        self.transact(move |tx, _, _| {
            let AttemptKey {
                subject,
                provider,
                operation,
                input_version,
            } = key;
            if let Some(f) = failed {
                tx.execute(
                    "INSERT INTO provider_attempt
                     (subject, provider, operation, input_version,
                      failed_at_ms, failure, retry_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(subject, provider, operation, input_version) DO UPDATE SET
                     failed_at_ms = excluded.failed_at_ms, failure = excluded.failure,
                     retry_at_ms = excluded.retry_at_ms
                     WHERE excluded.failed_at_ms >= failed_at_ms",
                    (
                        subject,
                        provider,
                        operation,
                        input_version,
                        f.failed_at_ms,
                        f.failure,
                        f.retry_at_ms,
                    ),
                )?;
            } else {
                tx.execute(
                    "DELETE FROM provider_attempt WHERE subject = ?1 AND provider = ?2
                     AND operation = ?3 AND input_version = ?4",
                    (subject, provider, operation, input_version),
                )?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{CountingEntropy, FixedClock};

    #[test]
    fn controls_and_versions_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            ServerStore::open(
                &dir.path().join("server.db"),
                Arc::new(FixedClock::at(100)),
                Arc::new(CountingEntropy::default()),
            )
            .unwrap()
        };
        let store = open();
        let pauses = store.provider_pauses();
        store.pause_provider(None, true).unwrap();
        assert!(store.pause_provider(Some("*"), false).is_err());
        store.pause_provider(Some("press"), true).unwrap();
        assert!(pauses.contains("other"));
        for (cause, until) in [
            ("hub", 900),
            ("provider", 700),
            ("hub", 300),
            ("search", 950),
        ] {
            store.wait_until("press".into(), cause, until).unwrap();
        }
        let key = AttemptKey {
            subject: "album/1".into(),
            provider: "press".into(),
            operation: "release".into(),
            input_version: vec![1],
        };
        let failure = Failure {
            failed_at_ms: 500,
            failure: "timeout".into(),
            retry_at_ms: 700,
        };
        store
            .record_attempt(key.clone(), Some(failure.clone()))
            .unwrap();
        store.close().unwrap();
        let store = open();
        assert!(store.provider_pauses().contains("connected-later"));
        store.pause_provider(None, false).unwrap();
        assert!(!store.provider_pauses().contains("connected-later"));
        assert!(store.provider_pauses().contains("press"));
        store.pause_provider(Some("press"), false).unwrap();
        let mut waits: Vec<_> = store
            .provider_waits("press")
            .unwrap()
            .into_iter()
            .map(|w| (w.cause, w.until_ms))
            .collect();
        waits.sort();
        assert_eq!(
            waits,
            [
                ("hub".into(), 900),
                ("provider".into(), 700),
                ("search".into(), 950)
            ]
        );
        assert!(store.provider_waits("mirror").unwrap().is_empty());
        store.limit_provider_waits("press".into(), 800).unwrap();
        store.limit_provider_waits("press".into(), 850).unwrap();
        let waits = store.provider_waits("press").unwrap();
        for wait in waits {
            let expected = match wait.cause.as_str() {
                "search" => 800,
                "provider" => 700,
                _ => 900,
            };
            assert_eq!(wait.until_ms, expected);
        }
        for other in [
            AttemptKey {
                subject: "album/2".into(),
                ..key.clone()
            },
            AttemptKey {
                provider: "other".into(),
                ..key.clone()
            },
            AttemptKey {
                operation: "credits".into(),
                ..key.clone()
            },
            AttemptKey {
                input_version: vec![2],
                ..key.clone()
            },
        ] {
            store.record_attempt(other, None).unwrap();
        }
        let stored = [(key.clone(), failure.clone())];
        assert_eq!(store.provider_failures(699).unwrap(), stored);
        store.record_attempt(key.clone(), None).unwrap();
        assert_eq!(store.provider_failures(699).unwrap(), []);
        // One whose time has come holds nothing back, after a restart either.
        store.record_attempt(key, Some(failure)).unwrap();
        assert_eq!(store.provider_failures(700).unwrap(), []);
        assert_eq!(store.provider_failures(0).unwrap(), []);
    }
}
