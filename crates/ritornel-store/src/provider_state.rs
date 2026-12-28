//! Provider controls, quota deadlines and the last failed attempt for an input.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, RwLock};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::sql_row::SelectSpec;
use crate::{Command, Error, ServerStore, sql_row};

/// The `server_setting` row that keeps what a call set of the providers.
const PROVIDERS_SETTING: &str = "providers";

/// What a call set of the providers. What is not here is as the settings that the
/// server starts with have it. No credential is ever among it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProviderSettings {
    /// Whether any provider is asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The settings of each, by its key.
    pub providers: BTreeMap<String, ProviderSetting>,
}

/// What a call set of one provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProviderSetting {
    /// Its switch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
    /// Whether it is searched by names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_by_names: Option<bool>,
}

impl ProviderSettings {
    /// These with what is set of `newer` in its place.
    pub fn with(mut self, newer: Self) -> Self {
        self.enabled = newer.enabled.or(self.enabled);
        for (key, newer) in newer.providers {
            let kept = self.providers.entry(key).or_default();
            kept.on = newer.on.or(kept.on);
            kept.search_by_names = newer.search_by_names.or(kept.search_by_names);
        }
        self
    }

    fn read(db: &Connection) -> Result<Self, Error> {
        let stored: Option<String> = db
            .query_row(
                "SELECT value_json FROM server_setting WHERE key = ?1",
                [PROVIDERS_SETTING],
                sql_row::scalar,
            )
            .optional()?;
        let settings = stored.map(|json| serde_json::from_str(&json)).transpose()?;
        Ok(settings.unwrap_or_default())
    }
}

/// Read without SQLite at the point of admission. Only the store writer updates it.
#[derive(Debug, Clone, Default)]
pub struct Pauses(Arc<RwLock<HashSet<String>>>);

impl Pauses {
    pub(crate) fn load(db: &rusqlite::Connection) -> Result<Self, Error> {
        let mut query = db.prepare("SELECT provider FROM provider_pause")?;
        let rows = query.query_map([], sql_row::scalar)?;
        Ok(Self(Arc::new(RwLock::new(rows.collect::<Result<_, _>>()?))))
    }

    /// Whether a provider is asked nothing, by its own pause or that of all.
    pub fn contains(&self, provider: &str) -> bool {
        self.is_set(None) || self.is_set(Some(provider))
    }

    /// Whether this one pause is set: that of a provider, or with none that of all.
    pub fn is_set(&self, provider: Option<&str>) -> bool {
        let scope = provider.unwrap_or(ALL);
        self.0.read().map_or(true, |set| set.contains(scope))
    }
}

/// What the pause of all providers is stored by. No provider has this key.
const ALL: &str = "*";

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
    /// What a call set of the providers.
    pub fn provider_settings(&self) -> Result<ProviderSettings, Error> {
        self.read(ProviderSettings::read)
    }

    /// Keeps what a command sets of the providers with its receipt, once: the same
    /// command again changes nothing. `pauses` has each pause to set or lift, by the
    /// key of its provider, or none for that of all, which holds for providers that
    /// are connected later too.
    pub fn set_providers(
        &self,
        command: Command,
        method: &'static str,
        settings: ProviderSettings,
        pauses: Vec<(Option<String>, bool)>,
    ) -> Result<(), Error> {
        if pauses
            .iter()
            .any(|(of, _)| matches!(of.as_deref(), Some(ALL | "")))
        {
            return Err(Error::Invalid("invalid provider key"));
        }
        let (clock, paused) = (Arc::clone(&self.clock), self.pauses.clone());
        self.writer.call(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if crate::jobs::receipt(&tx, &command)?.is_some() {
                return Ok(());
            }
            let settings = ProviderSettings::read(&tx)?.with(settings);
            tx.execute(
                "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
                (PROVIDERS_SETTING, serde_json::to_string(&settings)?),
            )?;
            for (provider, is_paused) in &pauses {
                let sql = if *is_paused {
                    "INSERT INTO provider_pause(provider) VALUES (?1) ON CONFLICT DO NOTHING"
                } else {
                    "DELETE FROM provider_pause WHERE provider = ?1"
                };
                tx.execute(sql, [provider.as_deref().unwrap_or(ALL)])?;
            }
            let now_ms = clock.now_ms();
            crate::jobs::record_receipt(&tx, &command, method, "true", now_ms)?;
            tx.commit()?;
            // On the writer's thread, so that the last to commit is the last here.
            if let Ok(mut held) = paused.0.write() {
                for (provider, is_paused) in pauses {
                    let scope = provider.unwrap_or_else(|| ALL.to_owned());
                    if is_paused {
                        held.insert(scope);
                    } else {
                        held.remove(&scope);
                    }
                }
            }
            Ok(())
        })
    }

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

    /// The last failure that is stored about each of these subjects, of an operation
    /// that begins with one of these words, with the key of who was asked: only this
    /// provider where there is one. It forgets
    /// none, unlike [`provider_failures`](Self::provider_failures).
    pub fn last_failures(
        &self,
        subjects: &BTreeSet<String>,
        operations: &[&str],
        provider: Option<&str>,
    ) -> Result<BTreeMap<String, (String, Failure)>, Error> {
        self.read(|db| {
            let mut last = BTreeMap::new();
            for subject in subjects {
                let rows = AttemptRow::query_all(
                    db,
                    "FROM provider_attempt WHERE subject = ?1 ORDER BY failed_at_ms DESC",
                    [subject],
                )?;
                let is_of = |row: &AttemptRow| {
                    let mut words = operations.iter();
                    let is_asked = provider.is_none_or(|of| of == row.provider);
                    is_asked && words.any(|of| row.operation.starts_with(of))
                };
                if let Some(row) = rows.into_iter().find(is_of) {
                    let failure = Failure {
                        failed_at_ms: row.failed_at_ms,
                        failure: row.failure,
                        retry_at_ms: row.retry_at_ms,
                    };
                    last.insert(subject.clone(), (row.provider, failure));
                }
            }
            Ok(last)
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

    fn command(id: u8) -> Command {
        Command {
            id: crate::Id::from_bytes([id; 16]),
            fingerprint: crate::Fingerprint::of("test", &[id]),
        }
    }

    fn pause(store: &ServerStore, id: u8, of: Option<&str>, on: bool) -> Result<(), Error> {
        let pauses = vec![(of.map(str::to_owned), on)];
        store.set_providers(command(id), "test", ProviderSettings::default(), pauses)
    }

    #[test]
    fn settings_are_merged_once_for_each_command() {
        let clock = Arc::new(FixedClock::at(100));
        let store = ServerStore::open_in_memory(clock, Arc::new(CountingEntropy::default()));
        let store = store.unwrap();
        let of = |key: &str, on, search_by_names| ProviderSettings {
            enabled: None,
            providers: [(
                key.to_owned(),
                ProviderSetting {
                    on,
                    search_by_names,
                },
            )]
            .into(),
        };
        let set = |id, settings| {
            let set = store.set_providers(command(id), "test", settings, Vec::new());
            set.unwrap();
            store.provider_settings().unwrap()
        };
        set(1, of("press", Some(false), None));
        let both = set(2, of("press", None, Some(true)));
        assert_eq!(both, of("press", Some(false), Some(true)));
        let off = ProviderSettings {
            enabled: Some(false),
            ..ProviderSettings::default()
        };
        let all = set(3, off);
        assert_eq!((all.enabled, all.providers), (Some(false), both.providers));
        // The first command again undoes nothing that came after it.
        set(4, of("press", Some(true), None));
        let press = set(1, of("press", Some(false), None)).providers["press"];
        assert_eq!(press.on, Some(true));
    }

    #[test]
    fn last_failure_is_read_and_stays() {
        let clock = Arc::new(FixedClock::at(100));
        let store = ServerStore::open_in_memory(clock, Arc::new(CountingEntropy::default()));
        let store = store.unwrap();
        for (operation, at) in [("offers/cover/a", 5), ("offers/cover/b", 9), ("links", 20)] {
            let key = AttemptKey {
                subject: "release/1".into(),
                provider: operation.into(),
                operation: operation.into(),
                input_version: vec![1],
            };
            let failure = Failure {
                failed_at_ms: at,
                failure: "timeout".into(),
                retry_at_ms: at + 1,
            };
            store.record_attempt(key, Some(failure)).unwrap();
        }
        let subjects = ["release/1".to_owned(), "release/2".to_owned()].into();
        for _ in 0..2 {
            let last = store
                .last_failures(&subjects, &["offers/cover"], None)
                .unwrap();
            let last: Vec<_> = last
                .values()
                .map(|(of, at)| (&**of, at.failed_at_ms))
                .collect();
            assert_eq!(last, [("offers/cover/b", 9)]);
        }
        let by = Some("offers/cover/a");
        let last = store.last_failures(&subjects, &["offers"], by).unwrap();
        assert_eq!(last["release/1"].1.failed_at_ms, 5);
    }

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
        pause(&store, 1, None, true).unwrap();
        assert!(pause(&store, 2, Some("*"), false).is_err());
        pause(&store, 3, Some("press"), true).unwrap();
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
        pause(&store, 4, None, false).unwrap();
        assert!(!store.provider_pauses().contains("connected-later"));
        assert!(store.provider_pauses().contains("press"));
        pause(&store, 5, Some("press"), false).unwrap();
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
