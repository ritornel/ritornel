//! Read-only database inspection, provenance, conflicts, and revision log
//! types (`ops.*` and `ops.revisions`). See "Database inspection" in
//! docs/internals/contract.md.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Id;
use crate::{
    AudioAssetId, CommandId, ListenerId, PlayId, RecordingId, ReleaseId, ServerId, SessionId,
    SourceItemId, TrackId,
};

/// The most rows a single `ops.table`, `ops.conflicts`, or
/// `ops.revisions` call may return.
pub const MAX_INSPECT_ROWS: u32 = 200;

/// Which SQLite database an inspection call addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpsDb {
    /// The portable library database (`library.db`).
    Library,
    /// The machine-local server database (`server.db`).
    Server,
}

impl OpsDb {
    /// The wire name of this database.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Library => "library",
            Self::Server => "server",
        }
    }
}

/// Whether a schema object is a regular table or a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TableObjectKind {
    /// A regular SQLite table.
    Table,
    /// A SQLite view.
    View,
}

/// The durability and architectural role of a database table or view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TableLayer {
    /// Immutable or raw facts captured from files, sidecars, lookups, or history sources.
    Evidence,
    /// Durable owner or resolver choices, bindings, ratings, edits, and answers.
    Decision,
    /// Ownership, revisions, receipts, settings, queues, jobs, and server state.
    Bookkeeping,
    /// Derived projections and caches that can be recomputed from durable tables.
    Rebuildable,
}

/// Row sort order for `ops.table`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpsOrder {
    /// Ascending by primary key / rowid.
    #[default]
    Asc,
    /// Descending by primary key / rowid.
    Desc,
}

/// One applied migration recorded in `schema_migration`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct MigrationSummary {
    /// The migration's monotonic version number.
    pub version: u32,
    /// The migration's filename stem.
    pub name: String,
    /// Lowercase SHA-256 hex digest of the applied migration SQL.
    pub checksum: String,
    /// Unix timestamp in milliseconds when the migration was applied.
    pub applied_at_ms: i64,
}

/// One column in a SQLite table or view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ColumnSchema {
    /// The column's name.
    pub name: String,
    /// The declared SQLite column type (`INTEGER`, `TEXT`, `BLOB`, `REAL`, ...).
    pub col_type: String,
    /// Whether the column is declared `NOT NULL`.
    pub not_null: bool,
    /// Whether the column participates in the primary key.
    pub pk: bool,
    /// SQL default expression, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub default_value: Option<String>,
    /// Referenced foreign-key table, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub fk_table: Option<String>,
    /// Referenced foreign-key column, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub fk_column: Option<String>,
}

/// One index on a SQLite table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct IndexSchema {
    /// The index's name.
    pub name: String,
    /// Whether the index enforces uniqueness.
    pub unique: bool,
    /// Whether the index carries a `WHERE` filter.
    pub partial: bool,
    /// Indexed column names in index order.
    pub columns: Vec<String>,
}

/// Schema and row summary for one table or view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TableSchema {
    /// The table or view's name.
    pub name: String,
    /// Whether this object is a table or a view.
    pub kind: TableObjectKind,
    /// Architectural durability layer.
    pub layer: TableLayer,
    /// Whether `ops.table` permits reading rows from this table.
    pub browsable: bool,
    /// Current row count, when cheaply readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub row_count: Option<u64>,
    /// Columns in declaration order.
    pub columns: Vec<ColumnSchema>,
    /// Secondary and unique indexes on this table.
    pub indexes: Vec<IndexSchema>,
    /// Trigger names attached to this table.
    pub triggers: Vec<String>,
}

/// Storage, migration, and schema summary for one SQLite database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DbSummary {
    /// Which database this describes.
    pub db: OpsDb,
    /// Current migration version.
    pub schema_version: u32,
    /// Size of the main database file on disk in bytes. Left out for in-memory databases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub file_bytes: Option<u64>,
    /// Size of the `-wal` file on disk in bytes (0 when absent). Left out for in-memory databases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub wal_bytes: Option<u64>,
    /// SQLite page size in bytes.
    pub page_size_bytes: u64,
    /// Total SQLite pages allocated.
    pub page_count: u64,
    /// Unused pages on SQLite's freelist.
    pub freelist_count: u64,
    /// Applied migrations in version order.
    pub migrations: Vec<MigrationSummary>,
    /// Tables and views with their columns, indexes, triggers, and counts.
    pub tables: Vec<TableSchema>,
}

/// Operational queue depths across `server.db` and (on a hub) `library.db`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct QueueDepths {
    /// Rows waiting in `server.db`'s `outbox`.
    pub outbox: u64,
    /// Open listens currently staged in `server.db`'s `listen_staging`.
    pub listen_staging_open: u64,
    /// Closed listens still staged in `server.db`'s `listen_staging`.
    pub listen_staging_closed: u64,
    /// Pending rows in `library.db`'s `history_delivery`.
    pub history_delivery_pending: u64,
    /// Refused rows in `library.db`'s `history_delivery`.
    pub history_delivery_refused: u64,
    /// Unknown-outcome rows in `library.db`'s `history_delivery`.
    pub history_delivery_unknown: u64,
    /// Recorded rows in `library.db`'s `history_ingest_conflict`.
    pub history_ingest_conflicts: u64,
}

/// The result of `ops.db`: schema, sizes, migrations, and queue depths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DbInspection {
    /// This server's `server.db` summary.
    pub server: DbSummary,
    /// This hub's `library.db` summary. Left out on satellites or unassigned servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub library: Option<DbSummary>,
    /// Current `library_meta.rev`, when a library is open on this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub library_revision: Option<u64>,
    /// Queue and conflict counts.
    pub queues: QueueDepths,
}

/// The params of `ops.table`: paged read of one allowlisted table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpsTableParams {
    /// Which database holds the table.
    pub db: OpsDb,
    /// Exact allowlisted table or view name.
    pub table: String,
    /// Row offset (defaults to 0).
    #[serde(default)]
    pub offset: u64,
    /// Page size (1..=[`MAX_INSPECT_ROWS`], defaults to 50).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub limit: Option<u32>,
    /// Row order by primary key / rowid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub order: Option<OpsOrder>,
    /// Optional column name to filter by exact equality (paired with `equals`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub column: Option<String>,
    /// Exact value to match when `column` is given (matches integers, text, or UUID hex/strings).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub equals: Option<String>,
}

/// The result of `ops.table`: one page of redacted rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TablePage {
    /// Database queried.
    pub db: OpsDb,
    /// Table or view queried.
    pub table: String,
    /// Architectural durability layer.
    pub layer: TableLayer,
    /// Column definitions in row-cell order.
    pub columns: Vec<ColumnSchema>,
    /// Total matching rows in the table.
    pub total: u64,
    /// Offset of the first returned row.
    pub offset: u64,
    /// Effective page limit.
    pub limit: u32,
    /// Whether the page stopped before reaching `limit` to stay within the
    /// response byte budget; callers advance `offset` by `rows.len()`.
    pub truncated: bool,
    /// Rows as positional JSON cell arrays matching `columns`.
    pub rows: Vec<Vec<Value>>,
}

/// Which entity kind `ops.entity` resolves provenance for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpsEntityKind {
    /// A canonical or redirected recording (`recording.public_id`).
    Recording,
    /// A track on a release (`track_appearance.public_id`).
    Track,
    /// A release (`release.public_id`).
    Release,
    /// A scanned file or external source item (`source_item.public_id`).
    SourceItem,
    /// A hashed audio stream (`audio_asset.public_id`).
    AudioAsset,
}

/// The params of `ops.entity`: the entity to resolve provenance for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum OpsEntityParams {
    /// A canonical or redirected recording.
    Recording {
        /// The recording.
        recording_id: RecordingId,
    },
    /// A track on a release.
    Track {
        /// The track.
        track_id: TrackId,
    },
    /// A release.
    Release {
        /// The release.
        release_id: ReleaseId,
    },
    /// A scanned file or external source item.
    SourceItem {
        /// The source item.
        source_item_id: SourceItemId,
    },
    /// A hashed audio stream.
    AudioAsset {
        /// The audio asset.
        audio_asset_id: AudioAssetId,
    },
}

impl OpsEntityParams {
    /// The entity of this kind with this ID.
    pub fn of(kind: OpsEntityKind, id: Id) -> Self {
        match kind {
            OpsEntityKind::Recording => Self::Recording {
                recording_id: id.into(),
            },
            OpsEntityKind::Track => Self::Track {
                track_id: id.into(),
            },
            OpsEntityKind::Release => Self::Release {
                release_id: id.into(),
            },
            OpsEntityKind::SourceItem => Self::SourceItem {
                source_item_id: id.into(),
            },
            OpsEntityKind::AudioAsset => Self::AudioAsset {
                audio_asset_id: id.into(),
            },
        }
    }

    /// Its kind.
    pub const fn kind(self) -> OpsEntityKind {
        match self {
            Self::Recording { .. } => OpsEntityKind::Recording,
            Self::Track { .. } => OpsEntityKind::Track,
            Self::Release { .. } => OpsEntityKind::Release,
            Self::SourceItem { .. } => OpsEntityKind::SourceItem,
            Self::AudioAsset { .. } => OpsEntityKind::AudioAsset,
        }
    }

    /// Its ID, as the library stores it.
    pub fn id(self) -> Id {
        match self {
            Self::Recording { recording_id } => recording_id.into(),
            Self::Track { track_id } => track_id.into(),
            Self::Release { release_id } => release_id.into(),
            Self::SourceItem { source_item_id } => source_item_id.into(),
            Self::AudioAsset { audio_asset_id } => audio_asset_id.into(),
        }
    }
}

/// An entity named in the result of `ops.entity`: [`OpsEntityParams`] as a
/// result, to which a later contract may add fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum InspectedEntity {
    /// A canonical or redirected recording.
    Recording {
        /// The recording.
        recording_id: RecordingId,
    },
    /// A track on a release.
    Track {
        /// The track.
        track_id: TrackId,
    },
    /// A release.
    Release {
        /// The release.
        release_id: ReleaseId,
    },
    /// A scanned file or external source item.
    SourceItem {
        /// The source item.
        source_item_id: SourceItemId,
    },
    /// A hashed audio stream.
    AudioAsset {
        /// The audio asset.
        audio_asset_id: AudioAssetId,
    },
}

impl From<OpsEntityParams> for InspectedEntity {
    fn from(entity: OpsEntityParams) -> Self {
        match entity {
            OpsEntityParams::Recording { recording_id } => Self::Recording { recording_id },
            OpsEntityParams::Track { track_id } => Self::Track { track_id },
            OpsEntityParams::Release { release_id } => Self::Release { release_id },
            OpsEntityParams::SourceItem { source_item_id } => Self::SourceItem { source_item_id },
            OpsEntityParams::AudioAsset { audio_asset_id } => Self::AudioAsset { audio_asset_id },
        }
    }
}

/// One immutable snapshot in `source_item_revision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InspectedSourceRevision {
    /// Monotonic revision number within the source item.
    pub revision_no: u32,
    /// Unix timestamp in milliseconds when the revision was observed.
    pub observed_at_ms: i64,
    /// Lowercase hex digest of `payload_hash`.
    pub payload_hash: String,
    /// Audio asset linked to this revision, if audio was decoded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub audio_asset_id: Option<AudioAssetId>,
}

/// Hashed audio stream properties from `audio_asset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InspectedAudioAsset {
    /// Public UUID of the audio asset.
    pub audio_asset_id: AudioAssetId,
    /// Hash scheme version.
    pub hash_scheme: u32,
    /// Lowercase BLAKE3 hex digest of the decoded/packet audio stream.
    pub audio_hash: String,
    /// Lowercase FLAC STREAMINFO MD5 hex digest, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub flac_md5: Option<String>,
    /// Codec name (`flac`, `mp3`, `aac`, ...).
    pub codec: String,
    /// Sample rate in Hz.
    pub sample_rate_hz: u32,
    /// Channel layout description (`stereo`, `mono`, ...).
    pub channel_layout: String,
    /// Bits per sample, when lossless/known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub bit_depth: Option<u32>,
    /// Bitrate in kbps, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub bitrate_kbps: Option<u32>,
    /// Whether the audio stream is lossless.
    pub lossless: bool,
    /// Measured duration in milliseconds.
    pub duration_ms: u64,
}

/// One extracted identifier claim from `identifier_claim`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InspectedIdentifierClaim {
    /// Claim scope (`recording`, `release`, `artist`, ...).
    pub scope: String,
    /// Identifier namespace (`mb_recording`, `isrc`, ...).
    pub namespace: String,
    /// Claimed identifier value.
    pub value: String,
    /// Metadata source kind (`file_tags`, `musicbrainz`, ...).
    pub source: String,
}

/// One extracted metadata claim from `metadata_claim`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InspectedMetadataClaim {
    /// Claim scope (`recording`, `release`, `artist`, ...).
    pub scope: String,
    /// Field name (`title`, `artist`, `album`, ...).
    pub field: String,
    /// Raw claimed value.
    pub value: String,
    /// Metadata source kind (`file_tags`, `inferred`, ...).
    pub source: String,
}

/// One insert-only binding row from `assignment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InspectedAssignment {
    /// Internal assignment row ID.
    pub row_id: i64,
    /// Bound recording's public ID.
    pub recording_id: RecordingId,
    /// Bound track appearance's public ID, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub track_id: Option<TrackId>,
    /// `identity_decision.id` that created this assignment.
    pub decision_row_id: i64,
    /// When this assignment took effect.
    pub effective_from_at_ms: i64,
    /// When a later assignment superseded this row, if superseded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub superseded_at_ms: Option<i64>,
    /// Whether this row is the active assignment.
    pub current: bool,
}

/// One immutable audit row from `identity_decision`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InspectedIdentityDecision {
    /// Internal decision row ID.
    pub row_id: i64,
    /// Decision action (`bind`, `unbind`, `merge`, `unmerge`).
    pub action: String,
    /// Resolution method (`same_audio`, `identifier`, `tags_duration`, `new`, `user`, ...).
    pub method: String,
    /// Resolver version that made this decision.
    pub resolver_version: u32,
    /// Distance score in `0..=1`, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub score: Option<f64>,
    /// Gap to runner-up candidate, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub runner_up_gap: Option<f64>,
    /// Whether the decision was flagged for review.
    pub needs_review: bool,
    /// Who made the decision (`resolver`, `person`, `agent`, `server`).
    pub actor_kind: String,
    /// Public ID of the session it was made through, when made through one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub actor_session_id: Option<SessionId>,
    /// Optional human/resolver rationale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub rationale: Option<String>,
    /// Unix timestamp in milliseconds when decided.
    pub decided_at_ms: i64,
    /// Parsed structured evidence payload.
    pub evidence: Value,
}

/// One exclusion preventing a source item from binding to a recording.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InspectedIdentityExclusion {
    /// Internal exclusion row ID.
    pub row_id: i64,
    /// Excluded recording's public ID.
    pub recording_id: RecordingId,
    /// Who recorded the exclusion (`person`, `agent`, `server`).
    pub actor_kind: String,
    /// Public ID of the session it was recorded through, when recorded
    /// through one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub actor_session_id: Option<SessionId>,
    /// Optional reason text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<String>,
    /// Unix timestamp in milliseconds when created.
    pub created_at_ms: i64,
}

/// Full provenance chain for one `source_item`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InspectedSourceItem {
    /// Public UUID of the source item.
    pub source_item_id: SourceItemId,
    /// Source instance name (for example the folder name or Last.fm account).
    pub source_name: String,
    /// Source instance kind (`folder`, `lastfm`, ...).
    pub source_kind: String,
    /// Item kind (`file`, `scrobble_subject`, ...).
    pub item_kind: String,
    /// Server holding the root, when backed by a library root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub server_id: Option<ServerId>,
    /// Display name of the server holding the root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub server_name: Option<String>,
    /// Logical root name, when backed by a root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub root_name: Option<String>,
    /// Provider key (root-relative path for files, service key for external sources).
    pub rel_path: String,
    /// Absolute filesystem path on this server. Only included when the session holds
    /// `folders:manage` and the root is local to this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub abs_path: Option<String>,
    /// File size in bytes, for files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub size_bytes: Option<u64>,
    /// File modification timestamp in milliseconds, for files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub modified_at_ms: Option<i64>,
    /// When the file was first noticed missing, if missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub missing_since_at_ms: Option<i64>,
    /// When this source item was retired, if retired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub retired_at_ms: Option<i64>,
    /// When this item was first scanned/seen.
    pub first_seen_at_ms: i64,
    /// Current revision's hashed audio stream, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub audio_asset: Option<InspectedAudioAsset>,
    /// Revisions of this source item, newest first.
    pub revisions: Vec<InspectedSourceRevision>,
    /// Identifier claims from the current revision.
    pub identifier_claims: Vec<InspectedIdentifierClaim>,
    /// Metadata claims from the current revision.
    pub metadata_claims: Vec<InspectedMetadataClaim>,
    /// Insert-only assignment history, newest first.
    pub assignments: Vec<InspectedAssignment>,
    /// Identity decisions naming this source item, newest first.
    pub decisions: Vec<InspectedIdentityDecision>,
    /// Identity exclusions on this source item.
    pub exclusions: Vec<InspectedIdentityExclusion>,
}

/// The result of `ops.entity`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct EntityProvenance {
    /// The requested entity.
    pub entity: InspectedEntity,
    /// The canonical entity when the requested entity was merged/redirected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub canonical: Option<InspectedEntity>,
    /// Display title of the entity, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub title: Option<String>,
    /// Display artist credit of the entity, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist: Option<String>,
    /// Underlying source items and their provenance chains.
    pub source_items: Vec<InspectedSourceItem>,
    /// Entity-level merge/unmerge `identity_decision` rows naming this entity or
    /// its canonical target, newest first.
    pub entity_decisions: Vec<InspectedIdentityDecision>,
}

/// The params of `ops.play`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpsPlayParams {
    /// Public ID of the `play_event` to inspect.
    pub play_id: PlayId,
}

/// One raw `history_observation` attached to a derived `play_event`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InspectedObservation {
    /// Internal observation row ID.
    pub row_id: i64,
    /// Reporting endpoint display name.
    pub endpoint_name: String,
    /// Reporting endpoint kind (`player`, `service`, `import`, ...).
    pub endpoint_kind: String,
    /// Observation kind (`listen`, `import`, `device_log`, `correction`).
    pub kind: String,
    /// Role in the play event (`primary` or `corroborating`).
    pub role: String,
    /// Join/dedupe reason (`chain`, `echo`, `repeat`, `start`, `during`, `renamed`, `pin`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub joined_by: Option<String>,
    /// Source key (UUID string when 16 bytes, otherwise lowercase hex).
    pub source_key: String,
    /// Reporter wall clock timestamp in milliseconds.
    pub captured_at_ms: i64,
    /// Hub ingest timestamp in milliseconds.
    pub received_at_ms: i64,
    /// Measured sender-minus-hub clock skew in milliseconds, when stamped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub clock_skew_ms: Option<i64>,
    /// Rendered/reported milliseconds played, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub played_ms: Option<u64>,
    /// End reason (`finished`, `next`, `crash`, ...), for listens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub end_reason: Option<String>,
    /// Reported artist spelling, for imports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist: Option<String>,
    /// Reported title spelling, for imports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub title: Option<String>,
    /// Reported album spelling, for imports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub album: Option<String>,
    /// Verbatim JSON payload stored on the observation.
    pub payload: Value,
}

/// One outbound delivery row from `history_delivery`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InspectedDelivery {
    /// Internal delivery row ID.
    pub row_id: i64,
    /// Primary observation row ID.
    pub observation_row_id: i64,
    /// Destination endpoint display name.
    pub endpoint_name: String,
    /// Delivery state (`pending`, `sending`, `accepted`, `ignored`, `refused`, `unknown`, `withdrawn`).
    pub state: String,
    /// Unix timestamp in seconds sent to the service.
    pub sent_at_s: i64,
    /// Sent artist string.
    pub artist: String,
    /// Sent title string.
    pub title: String,
    /// Sent album string, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub album: Option<String>,
    /// Service-corrected artist string, when accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub accepted_artist: Option<String>,
    /// Service-corrected title string, when accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub accepted_title: Option<String>,
    /// Service ignore reason code, when ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub ignored_code: Option<i64>,
    /// Service detail or refusal/withdrawal reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub detail: Option<String>,
    /// Number of send attempts made.
    pub attempts: u32,
    /// Next retry timestamp in milliseconds, when pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub next_attempt_at_ms: Option<i64>,
    /// Last update timestamp in milliseconds.
    pub updated_at_ms: i64,
}

/// One correction targeting an observation of a play.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InspectedPlayCorrection {
    /// Correction's `history_observation.id`.
    pub observation_row_id: i64,
    /// Correction verb (`exclude`, `set_listener`, `split`, `join`, `set_clock_offset`, `set_recording`, `revoke`).
    pub verb: String,
    /// Optional note attached to the correction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub note: Option<String>,
    /// Specific target observation ID, when targeted directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub target_observation_row_id: Option<i64>,
    /// Target recording public ID for `set_recording`, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub recording_id: Option<RecordingId>,
    /// Public ID of the session it was made through, when made through one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub actor_session_id: Option<SessionId>,
    /// When the correction observation was recorded.
    pub created_at_ms: i64,
}

/// The result of `ops.play`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PlayProvenance {
    /// Public ID of the derived `play_event`.
    pub play_id: PlayId,
    /// Listener public ID.
    pub listener_id: ListenerId,
    /// Listener display name.
    pub listener_name: String,
    /// Bound canonical recording public ID, if bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub recording_id: Option<RecordingId>,
    /// Bound track appearance public ID, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub track_id: Option<TrackId>,
    /// Source item public ID, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub source_item_id: Option<SourceItemId>,
    /// Display title of the bound recording, if bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub title: Option<String>,
    /// Display artist of the bound recording, if bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist: Option<String>,
    /// Derived start instant in Unix milliseconds, if dated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub event_at_ms: Option<i64>,
    /// Time anchor (`start`, `end`, `none`).
    pub time_anchor: String,
    /// Clock basis (`hub_age`, `server_wall`, `device_wall`, `device_offset`, `source_utc`, `none`).
    pub clock_basis: String,
    /// Resolved IANA time zone name, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub zone_name: Option<String>,
    /// Zone basis (`captured`, `assumed`, `offset_only`, `none`).
    pub zone_basis: String,
    /// Calendar basis (`zone`, `device_wall`, `offset`, `none`).
    pub calendar_basis: String,
    /// Evidence class (`observed`, `manual`).
    pub evidence_class: String,
    /// Played duration in milliseconds, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub played_ms: Option<u64>,
    /// Track duration in milliseconds, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub track_duration_ms: Option<u64>,
    /// Derived outcome (`listened`, `skipped`, `partial`, `unknown`).
    pub outcome: String,
    /// Whether this play counts toward play totals.
    pub counts: bool,
    /// How `counts` was decided (`play_rule`, `source_verdict`, `device_position`).
    pub count_basis: String,
    /// Play-rule version used to derive this row.
    pub play_rule_version: u32,
    /// Grouper version used to derive this row.
    pub grouper_version: u32,
    /// Whether an active `exclude` correction hides this play.
    pub excluded: bool,
    /// Raw observations that produced or corroborated this play.
    pub observations: Vec<InspectedObservation>,
    /// Outbound scrobble delivery rows for these observations.
    pub deliveries: Vec<InspectedDelivery>,
    /// Corrections targeting any of this play's observations.
    pub corrections: Vec<InspectedPlayCorrection>,
}

/// The params of `ops.conflicts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpsConflictsParams {
    /// Offset into each list (defaults to 0).
    #[serde(default)]
    pub offset: u64,
    /// Page size (1..=[`MAX_INSPECT_ROWS`], defaults to 50).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub limit: Option<u32>,
}

/// One row from `history_ingest_conflict`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InspectedIngestConflict {
    /// Internal conflict row ID.
    pub row_id: i64,
    /// Endpoint display name.
    pub endpoint_name: String,
    /// Endpoint kind.
    pub endpoint_kind: String,
    /// Conflicting source key (UUID string when 16 bytes, otherwise hex).
    pub source_key: String,
    /// Existing observation row ID that already claimed `(endpoint, source_key)`.
    pub existing_observation_row_id: i64,
    /// Received conflicting payload.
    pub payload: Value,
    /// Unix timestamp in milliseconds when the conflict arrived.
    pub received_at_ms: i64,
    /// Library revision that recorded this conflict.
    pub rev: u64,
}

/// One waiting row from `server.db`'s `outbox`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InspectedOutboxItem {
    /// Internal outbox row ID.
    pub row_id: i64,
    /// Outbox item kind (for example `history.ingest`).
    pub kind: String,
    /// Deduplication key (UUID string when 16 bytes, otherwise hex).
    pub dedupe_key: String,
    /// Number of delivery attempts made so far.
    pub attempts: u32,
    /// Next retry timestamp in milliseconds.
    pub next_attempt_at_ms: i64,
    /// Last delivery error message, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_error: Option<String>,
    /// Unix timestamp in milliseconds when queued.
    pub created_at_ms: i64,
}

/// The result of `ops.conflicts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ConflictsReport {
    /// Total rows in `history_ingest_conflict`.
    pub ingest_conflicts_total: u64,
    /// Paged rows from `history_ingest_conflict`, newest first.
    pub ingest_conflicts: Vec<InspectedIngestConflict>,
    /// Total stuck, refused, or unknown rows in `history_delivery`.
    pub stuck_deliveries_total: u64,
    /// Paged stuck, refused, or unknown rows in `history_delivery`, newest first.
    pub stuck_deliveries: Vec<InspectedDelivery>,
    /// Total rows waiting in this server's `outbox`.
    pub outbox_total: u64,
    /// Paged rows from this server's `outbox`, oldest due first.
    pub outbox: Vec<InspectedOutboxItem>,
}

/// The params of `ops.revisions`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpsRevisionsParams {
    /// Offset from the newest revision (defaults to 0).
    #[serde(default)]
    pub offset: u64,
    /// Page size (1..=[`MAX_INSPECT_ROWS`], defaults to 50).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub limit: Option<u32>,
}

/// One row from `library_revision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LibraryRevisionEntry {
    /// Monotonic library revision number.
    pub rev: u64,
    /// Client command ID, if the write came from an idempotent command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub command_id: Option<CommandId>,
    /// Contract method or internal writer name (`scan.step`, `library.setRating`, ...).
    pub method: String,
    /// Handling session's public ID, when initiated by a session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub client_session_id: Option<SessionId>,
    /// Handling session's subject kind (`person`, `agent`, `server`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub client_kind: Option<String>,
    /// Unix timestamp in milliseconds when committed.
    pub committed_at_ms: i64,
}

/// The result of `ops.revisions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LibraryRevisionsPage {
    /// Current `library_meta.rev`.
    pub current_rev: u64,
    /// Total rows in `library_revision`.
    pub total: u64,
    /// Revision log entries, newest first (`rev DESC`).
    pub revisions: Vec<LibraryRevisionEntry>,
}

/// The params of `ops.runtime`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpsRuntimeParams {
    /// Target satellite server ID when asking a hub to inspect a linked
    /// satellite. Omitting it (or naming this server) inspects this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub server_id: Option<ServerId>,
}

/// Outbox row counts by delivery readiness.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct OutboxDepths {
    /// Non-quarantined outbox rows awaiting delivery (both ready and backed off).
    pub pending: u64,
    /// Non-quarantined outbox rows currently due (`next_attempt_at_ms <= now`).
    pub ready: u64,
    /// Permanently rejected outbox rows quarantined until retried or discarded.
    pub quarantined: u64,
}

/// A since-boot diagnostic counter with the Unix millisecond timestamp when it
/// was last incremented.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RuntimeCounter {
    /// Cumulative count since this server process started.
    pub count: u64,
    /// Unix millisecond timestamp when this counter was last seen incrementing.
    /// Left out while `count == 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_seen_at_ms: Option<i64>,
}

/// Bounded disk-room and data-directory storage breakdown on
/// `ops.runtime`. Only inspects the server's own data directory paths,
/// never music roots.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct StorageStatus {
    /// Bytes available to this server on the data directory's filesystem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub available_bytes: Option<u64>,
    /// Total capacity in bytes of the data directory's filesystem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub total_bytes: Option<u64>,
    /// Bytes used by `library.db` (including `-wal` and `-shm`), when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub library_db_bytes: Option<u64>,
    /// Bytes used by `server.db` (including `-wal` and `-shm`).
    pub server_db_bytes: u64,
    /// Bytes used under `<data-dir>/cache/`.
    pub cache_bytes: u64,
    /// Bytes used under `<data-dir>/backups/` (local pre-migration fallback
    /// backups only; does not inspect an external `backup_dir`).
    pub local_backups_bytes: u64,
    /// Bytes used under `<data-dir>/logs/`.
    pub logs_bytes: u64,
    /// Whether any subdirectory walk hit its entry or depth bound or
    /// encountered unreadable directories or entries before visiting every
    /// file.
    pub truncated: bool,
}

/// Live audio output specification and ring fill when an output is open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ActiveOutputRuntime {
    /// Output name (`default`, `null`, or the hardware device name).
    pub name: String,
    /// Output sample rate in Hz.
    pub sample_rate_hz: u32,
    /// Output channel count.
    pub channels: u32,
    /// Whether the active decoder is resampling to match the output rate.
    pub resampling: bool,
    /// Ring buffer capacity between decoder and callback, in frames.
    pub ring_capacity_frames: u64,
    /// Current frames buffered in the ring.
    pub ring_fill_frames: u64,
}

/// Audio pipeline since-boot diagnostic counters and active output state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AudioRuntime {
    /// Ring buffer underrun callbacks since boot.
    pub underruns: RuntimeCounter,
    /// Missing frames filled with silence during underruns since boot.
    pub underrun_frames: RuntimeCounter,
    /// Audio callbacks arriving past their expected deadline since boot.
    pub late_callbacks: RuntimeCounter,
    /// Backend audio stream errors reported since boot.
    pub stream_errors: RuntimeCounter,
    /// Corrupt packets skipped by the decoder since boot.
    pub bad_packets: RuntimeCounter,
    /// Callback-to-control events dropped because the event ring was full.
    pub dropped_callback_events: RuntimeCounter,
    /// Active output specification and ring fill when open. Left out while the
    /// output is closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub output: Option<ActiveOutputRuntime>,
    /// Active output failure, when the output could not be opened or went away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub problem: Option<crate::OutputProblem>,
}

/// One completed master audio pull's size and transfer duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct MasterPullSample {
    /// Bytes transferred from the hub.
    pub bytes: u64,
    /// Transfer duration in milliseconds.
    pub duration_ms: u64,
}

/// Satellite uplink and master-pull telemetry (`ops.runtime`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkRuntime {
    /// Most recently completed master pull from the hub, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_pull: Option<MasterPullSample>,
    /// Slowest master pull from the hub since boot (by duration, breaking ties
    /// by bytes), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub worst_pull: Option<MasterPullSample>,
    /// Number of times a master was served from the local audio cache without
    /// pulling over the network.
    pub cache_hits: u64,
    /// Number of times a master was missing from the local audio cache and had
    /// to be pulled from the hub.
    pub cache_misses: u64,
    /// Number of cached master files currently in `cache/audio/`.
    pub cached_entries: u64,
    /// Total bytes of cached master files currently in `cache/audio/`.
    pub cached_bytes: u64,
    /// Number of times this satellite reconnected to its hub after an outage.
    pub reconnects: u64,
    /// Round-trip time of the most recent hub presence ping (`link.ping`) in
    /// milliseconds, when measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_rtt_ms: Option<u64>,
}

/// On-demand runtime, storage, audio pipeline, link, and outbox telemetry
/// (`ops.runtime`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSnapshot {
    /// Server ID of the server that produced this snapshot.
    pub server_id: ServerId,
    /// Display name of the server that produced this snapshot.
    pub name: String,
    /// Role of the server (`unassigned`, `hub`, `satellite`).
    pub role: crate::ServerRole,
    /// When this server process started, in Unix milliseconds.
    pub started_at_ms: i64,
    /// Monotonic milliseconds elapsed since this server process started.
    pub uptime_ms: u64,
    /// Server build display version.
    pub version: String,
    /// Contract version spoken by this server.
    pub contract_version: u32,
    /// Outbox depths for listen delivery on this server.
    pub outbox: OutboxDepths,
    /// Bounded disk-room and data-directory storage breakdown.
    pub storage: StorageStatus,
    /// Audio pipeline telemetry. Left out on servers with no audio output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub audio: Option<AudioRuntime>,
    /// Satellite uplink and master-pull telemetry. Left out on hubs and
    /// unassigned servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub link: Option<LinkRuntime>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn entity_params_refuse_unknown_fields_and_the_result_reads_them() {
        let release = ReleaseId::from(Id::from_bytes([0xe1; 16]));
        let sent = json!({ "type": "release", "releaseId": release, "futureField": true });
        let err = serde_json::from_value::<OpsEntityParams>(sent.clone()).unwrap_err();
        assert!(err.to_string().contains("futureField"), "{err}");
        let read = serde_json::from_value::<InspectedEntity>(sent).unwrap();
        assert_eq!(
            read,
            InspectedEntity::Release {
                release_id: release
            }
        );
    }
}
