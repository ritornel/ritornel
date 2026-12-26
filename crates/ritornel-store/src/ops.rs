//! Read-only ops inspection for `server.db` and `library.db`: manifest-driven
//! `SQLITE_DENY` public-column isolation and fixed-template `ops.table` browsing.
//!
//! Every `server.db` table is classified in `schema/tables.toml` (compiled into
//! [`SERVER_TABLES`] by `build.rs`). Read-only `server.db` ops connections are
//! private to this module: callers can only invoke [`ServerStore::ops_table`],
//! which executes fixed-template queries projecting explicit `ops_public_columns`
//! with `ORDER BY rowid` (closing covering-index sort-order leaks as well as
//! `EXPLAIN` and `SELECT *`). As defense in depth, every ops connection installs
//! a `SQLITE_DENY` SQLite authorizer allowing reads solely on declared
//! `ops_public_columns` (plus `rowid` and `COUNT(*)`), blocking all five
//! `secret_*` columns, `sqlite_schema`, `PRAGMA`, `ATTACH`, writes, DDL, and
//! non-allowlisted functions.

use std::collections::HashMap;

use ritornel_contract::{
    ColumnSchema, DbSummary, Id, IndexSchema, InspectedOutboxItem, MAX_INSPECT_ROWS,
    MigrationSummary, OpsDb, OpsOrder, OpsTableParams, TableLayer, TableObjectKind, TablePage,
    TableSchema, hex,
};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, ErrorCode, OptionalExtension};
use serde_json::{Value, json};

use crate::sql_row;
use crate::sql_row::{RowCursor, SelectSpec, scalar};
use crate::sqlite::{self, Location};
use crate::{Error, LibraryStore, ServerStore};

/// Static schema classification generated from `schema/tables.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableManifest {
    /// SQLite table name.
    pub name: &'static str,
    /// Inspection layer reported by `ops.db`.
    pub layer: TableLayer,
    /// Whether this table's rows are kept in durable-only online backups.
    pub backup: bool,
    /// Columns holding keys, token hashes, or service secrets (always blocked on ops).
    pub secret_columns: &'static [&'static str],
    /// Non-secret columns exposed by `ops.db` and `ops.table`.
    pub ops_public_columns: &'static [&'static str],
    /// Columns redacted to `null` (and forbidden from filtering) without `folders:manage`.
    pub path_redacted_columns: &'static [&'static str],
}

/// Static role classification for a `library.db` table from `schema/tables.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryTableRole {
    /// Append-only durable table with `_no_update` and `_no_delete` triggers.
    DurableImmutable,
    /// Mutable durable table backed up with the library.
    DurableMutable,
    /// Rebuildable catalog projection table writable by the catalog projector.
    DerivedCatalog,
    /// Rebuildable history projection table writable by the history projector.
    DerivedHistory,
}

#[cfg(test)]
impl LibraryTableRole {
    /// Whether this table holds durable data (blocked to catalog projection SQL).
    pub const fn is_durable(self) -> bool {
        matches!(self, Self::DurableImmutable | Self::DurableMutable)
    }
}

/// Static schema classification for a `library.db` table from `schema/tables.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LibraryTableManifest {
    /// SQLite table name.
    pub name: &'static str,
    /// Durability and projector ownership role.
    pub role: LibraryTableRole,
    /// Inspection layer reported by `ops.db` / `ops.table`.
    pub layer: TableLayer,
}

include!(concat!(env!("OUT_DIR"), "/tables_manifest.rs"));

/// Looks up a `server.db` table in the compiled manifest.
pub fn server_table(name: &str) -> Option<&'static TableManifest> {
    SERVER_TABLES
        .binary_search_by_key(&name, |entry| entry.name)
        .ok()
        .and_then(|idx| SERVER_TABLES.get(idx))
}

/// Looks up a `library.db` table in the compiled manifest.
pub fn library_table(name: &str) -> Option<&'static LibraryTableManifest> {
    LIBRARY_TABLES
        .binary_search_by_key(&name, |entry| entry.name)
        .ok()
        .and_then(|idx| LIBRARY_TABLES.get(idx))
}

/// Maximum text cell length returned by `ops.table` before truncation.
const MAX_CELL_TEXT_BYTES: usize = 2048;

/// Soft serialized JSON byte budget for one `ops.table` page.
const MAX_TABLE_PAGE_BYTES: usize = 512 * 1024;

/// Default page limit for `ops.table`.
const DEFAULT_OPS_LIMIT: u32 = 50;

/// Errors specific to ops table inspection and access control.
#[derive(Debug)]
pub enum OpsTableError {
    /// Column or query is denied by secret isolation or path redaction policy.
    Forbidden(String),
    /// Table does not exist or is not in the manifest.
    NotFound(String),
    /// Invalid limit, column name, or filter parameters.
    Invalid(String),
    /// Underlying database error.
    Engine(Error),
}

impl From<Error> for OpsTableError {
    fn from(error: Error) -> Self {
        Self::Engine(error)
    }
}

impl From<rusqlite::Error> for OpsTableError {
    fn from(error: rusqlite::Error) -> Self {
        if error.sqlite_error_code() == Some(ErrorCode::AuthorizationForStatementDenied) {
            return Self::Forbidden(error.to_string());
        }
        Self::Engine(Error::from(error))
    }
}

/// SQLite `SQLITE_DENY` authorizer installed on every read-only `server.db` ops
/// connection. Only allowlisted public columns on manifest tables (plus `rowid`
/// and `COUNT(*)`) may be read; every `secret_*` column, system catalog,
/// `PRAGMA`, `ATTACH`, write, DDL, and non-allowlisted function is denied.
fn server_ops_authorizer(ctx: AuthContext<'_>) -> Authorization {
    match ctx.action {
        AuthAction::Select => Authorization::Allow,
        AuthAction::Transaction {
            operation: TransactionOperation::Begin | TransactionOperation::Rollback,
        } => Authorization::Allow,
        AuthAction::Read {
            table_name,
            column_name,
        } => {
            let Some(table) = server_table(table_name) else {
                return Authorization::Deny;
            };
            if column_name.is_empty()
                || column_name == "rowid"
                || table.ops_public_columns.contains(&column_name)
            {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }
        AuthAction::Function { function_name } if function_name.eq_ignore_ascii_case("count") => {
            Authorization::Allow
        }
        _ => Authorization::Deny,
    }
}

/// Dedicated read-only `server.db` connection guarded by the `SQLITE_DENY`
/// public-column allowlist authorizer. Kept private to this module so callers
/// can only run the fixed-template queries in [`ServerStore::ops_table`],
/// [`ServerStore::queue_depths`], and [`ServerStore::inspect_outbox`], and can
/// never supply arbitrary SQL.
#[derive(Debug)]
struct OpsConnection {
    connection: Connection,
}

impl OpsConnection {
    /// Opens a fresh read-only `server.db` connection and installs the
    /// `SQLITE_DENY` authorizer.
    fn open(location: &Location) -> Result<Self, Error> {
        let mut connection = location.open_reader()?;
        connection.authorizer(Some(server_ops_authorizer))?;
        Ok(Self { connection })
    }

    /// Underlying `rusqlite::Connection` with the `SQLITE_DENY` authorizer
    /// installed, exposed to tests to prove direct SQLite-level denials.
    #[cfg(test)]
    fn raw(&self) -> &Connection {
        &self.connection
    }
}

fn run_ops_snapshot<T>(
    connection: &Connection,
    work: impl FnOnce(&Connection) -> Result<T, OpsTableError>,
) -> Result<T, OpsTableError> {
    sqlite::snapshot(connection, |conn| Ok(work(conn)))?
}

/// Validates and defaults a page limit for `ops.table` and `ops.*`.
pub fn clamp_limit(limit: Option<u32>) -> Result<u32, OpsTableError> {
    let value = limit.unwrap_or(DEFAULT_OPS_LIMIT);
    if value == 0 || value > MAX_INSPECT_ROWS {
        return Err(OpsTableError::Invalid(format!(
            "limit must be between 1 and {MAX_INSPECT_ROWS}"
        )));
    }
    Ok(value)
}

/// A stored count or size, with a negative one read as zero.
pub fn unsigned(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// A stored count, with a negative or oversized one read as zero.
pub fn unsigned_u32(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

fn is_safe_ident(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// A 16-byte blob as an id; any other length is none.
pub fn id_from_blob(bytes: &[u8]) -> Option<Id> {
    let array: [u8; 16] = bytes.try_into().ok()?;
    Some(Id::from_bytes(array))
}

/// A stored key as its id when it is one, and as hex when it is not.
pub fn format_key(bytes: &[u8]) -> String {
    id_from_blob(bytes).map_or_else(|| hex::encode(bytes), |id| id.to_string())
}

fn is_hash_blob_column(column: &str) -> bool {
    matches!(
        column,
        "checksum"
            | "payload_hash"
            | "audio_hash"
            | "flac_md5"
            | "request_fingerprint"
            | "file_hash"
            | "sampled_hash"
            | "public_key"
            | "peer_public_key"
            | "hub_public_key"
    )
}

fn path_carrying_setting_key(key: &str) -> bool {
    matches!(
        key,
        "backup_dir" | "backup.last" | "backup.failed" | "discs.ripping" | "discs.profile_pending"
    )
}

/// Whether the stored receipt of a command can name a host path: that of
/// `sources.add`, kept in `library.db`, names its source's folder. The others
/// answer with a path, or with settings that may hold one, though what they
/// store today does not.
fn path_carrying_receipt_method(method: &str) -> bool {
    matches!(
        method,
        "sources.add" | "server.backup" | "history.export" | "server.setSettings"
    )
}

/// The receipt column `ops.table` hides from a session without
/// `folders:manage` whatever the method. A request's fingerprint is a hash of
/// its params, so it would confirm a guess at any path they name
/// (`sources.add`, `images.import`, `devices.addFolder`, `history.export`).
const REQUEST_FINGERPRINT: &str = "request_fingerprint";

/// Truncates a text value to the ops/inspect cell byte cap on a UTF-8 boundary.
pub fn truncate_text(mut text: String) -> String {
    if text.len() <= MAX_CELL_TEXT_BYTES {
        return text;
    }
    let mut end = MAX_CELL_TEXT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("… (truncated)");
    text
}

fn bind_filter_value(col_type: &str, raw: &str) -> SqlValue {
    match col_type.to_ascii_uppercase().as_str() {
        "BLOB" => {
            if let Ok(id) = raw.parse::<Id>() {
                SqlValue::Blob(id.as_bytes().to_vec())
            } else if let Some(bytes) = hex::decode(raw) {
                SqlValue::Blob(bytes)
            } else {
                SqlValue::Text(raw.to_owned())
            }
        }
        "INTEGER" => raw
            .parse::<i64>()
            .map_or_else(|_| SqlValue::Text(raw.to_owned()), SqlValue::Integer),
        _ => SqlValue::Text(raw.to_owned()),
    }
}

fn cell_to_json(column: &str, value: SqlValue) -> Value {
    match value {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(n) => Value::from(n),
        SqlValue::Real(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
        SqlValue::Text(s) => Value::String(truncate_text(s)),
        SqlValue::Blob(bytes) => {
            if bytes.len() == 16
                && !is_hash_blob_column(column)
                && let Some(id) = id_from_blob(&bytes)
            {
                Value::String(id.to_string())
            } else if bytes.len() <= 64 {
                Value::String(hex::encode(&bytes))
            } else {
                json!({ "blobBytes": bytes.len() })
            }
        }
    }
}

sql_row! {
    struct MigrationLedgerRow {
        version: i64,
        name: String,
        checksum: Vec<u8>,
        applied_at_ms: i64,
    }
}

sql_row! {
    struct ForeignKeyRow {
        _id: i64 = "id",
        _seq: i64 = "seq",
        to_table: String = "\"table\"",
        from_col: String = "\"from\"",
        to_col: String = "\"to\"",
        _on_update: String = "on_update",
        _on_delete: String = "on_delete",
        _match: String = "\"match\"",
    }
}

sql_row! {
    struct TableInfoRow {
        _cid: i64 = "cid",
        name: String,
        col_type: String = "type",
        not_null: i64 = "\"notnull\"",
        default_value: Option<String> = "dflt_value",
        pk: i64,
    }
}

sql_row! {
    struct IndexListRow {
        _seq: i64 = "seq",
        name: String,
        unique: i64 = "\"unique\"",
        _origin: String = "origin",
        partial: i64,
    }
}

sql_row! {
    struct IndexInfoRow {
        _seqno: i64 = "seqno",
        _cid: i64 = "cid",
        name: Option<String>,
    }
}

fn table_columns_schema(
    connection: &Connection,
    table: &str,
    allow: Option<&[&str]>,
) -> Result<Vec<ColumnSchema>, Error> {
    if !is_safe_ident(table) {
        return Ok(Vec::new());
    }
    let mut fk_map: HashMap<String, (String, String)> = HashMap::new();
    for fk in ForeignKeyRow::query_all(
        connection,
        &format!("FROM pragma_foreign_key_list('{table}')"),
        [],
    )? {
        fk_map
            .entry(fk.from_col)
            .or_insert((fk.to_table, fk.to_col));
    }

    Ok(TableInfoRow::query_all(
        connection,
        &format!("FROM pragma_table_info('{table}')"),
        [],
    )?
    .into_iter()
    .filter(|info| allow.is_none_or(|allowed| allowed.contains(&info.name.as_str())))
    .map(|info| {
        let (fk_table, fk_column) = fk_map.remove(&info.name).unzip();
        ColumnSchema {
            name: info.name,
            col_type: info.col_type,
            not_null: info.not_null != 0,
            pk: info.pk > 0,
            default_value: info.default_value,
            fk_table,
            fk_column,
        }
    })
    .collect())
}

fn table_indexes_schema(
    connection: &Connection,
    table: &str,
    blocked_columns: &[&str],
) -> Result<Vec<IndexSchema>, Error> {
    if !is_safe_ident(table) {
        return Ok(Vec::new());
    }
    let list = IndexListRow::query_all(
        connection,
        &format!("FROM pragma_index_list('{table}')"),
        [],
    )?;
    let mut indexes = Vec::new();
    for idx in list {
        if !is_safe_ident(&idx.name) {
            continue;
        }
        let cols: Vec<String> = IndexInfoRow::query_all(
            connection,
            &format!("FROM pragma_index_info('{}')", idx.name),
            [],
        )?
        .into_iter()
        .filter_map(|row| row.name)
        .collect();
        if cols
            .iter()
            .any(|col| blocked_columns.contains(&col.as_str()))
        {
            continue;
        }
        indexes.push(IndexSchema {
            name: idx.name,
            unique: idx.unique != 0,
            partial: idx.partial != 0,
            columns: cols,
        });
    }
    indexes.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(indexes)
}

fn table_triggers(connection: &Connection, table: &str) -> Result<Vec<String>, Error> {
    let mut stmt = connection.prepare(
        "SELECT name FROM sqlite_schema WHERE type = 'trigger' AND tbl_name = ?1 ORDER BY name",
    )?;
    let rows = stmt.query_map([table], sql_row::scalar::<String>)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// One table's or view's `ops.db` entry, leaving out indexes
/// over `blocked_columns`. A table that is not browsable is neither counted nor
/// has its indexes listed.
fn table_schema(
    connection: &Connection,
    name: &str,
    kind: TableObjectKind,
    layer: TableLayer,
    browsable: bool,
    columns: Vec<ColumnSchema>,
    blocked_columns: &[&str],
) -> Result<TableSchema, Error> {
    let is_table = kind == TableObjectKind::Table;
    let indexes = if is_table && browsable {
        table_indexes_schema(connection, name, blocked_columns)?
    } else {
        Vec::new()
    };
    let triggers = if is_table {
        table_triggers(connection, name)?
    } else {
        Vec::new()
    };
    let row_count = if browsable {
        connection
            .query_row(
                &format!("SELECT COUNT(*) FROM \"{name}\""),
                [],
                sql_row::scalar::<i64>,
            )
            .ok()
            .map(unsigned)
    } else {
        None
    };
    Ok(TableSchema {
        name: name.to_owned(),
        kind,
        layer,
        browsable,
        row_count,
        columns,
        indexes,
        triggers,
    })
}

/// The `ops.db` summary of one database: its sizes and pages,
/// its migrations, and `tables`.
fn db_summary(
    connection: &Connection,
    db: OpsDb,
    schema_version: u32,
    file_sizes: Option<(u64, u64)>,
    tables: Vec<TableSchema>,
) -> Result<DbSummary, Error> {
    let page_size: i64 = connection.query_row("PRAGMA page_size", [], sql_row::scalar)?;
    let page_count: i64 = connection.query_row("PRAGMA page_count", [], sql_row::scalar)?;
    let freelist_count: i64 = connection.query_row("PRAGMA freelist_count", [], sql_row::scalar)?;

    let migrations =
        MigrationLedgerRow::query_all(connection, "FROM schema_migration ORDER BY version", [])?
            .into_iter()
            .map(|row| MigrationSummary {
                version: unsigned_u32(row.version),
                name: row.name,
                checksum: hex::encode(&row.checksum),
                applied_at_ms: row.applied_at_ms,
            })
            .collect();
    Ok(DbSummary {
        db,
        schema_version,
        file_bytes: file_sizes.map(|(main, _)| main),
        wal_bytes: file_sizes.map(|(_, wal)| wal),
        page_size_bytes: unsigned(page_size),
        page_count: unsigned(page_count),
        freelist_count: unsigned(freelist_count),
        migrations,
        tables,
    })
}

/// Queue counts from `server.db`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ServerQueueDepths {
    /// Every ended capture in `observation_outbox` not yet delivered,
    /// quarantined ones included.
    pub pending: u64,
    /// Captures still being recorded in `observation_outbox`.
    pub open: u64,
}

/// Paged outbox items from `server.db`.
#[derive(Debug, Clone)]
pub struct ServerOutboxPage {
    /// Total queued rows in `observation_outbox`.
    pub total: u64,
    /// Paged queued rows from `observation_outbox`.
    pub items: Vec<InspectedOutboxItem>,
}

sql_row! {
    struct OutboxInspectRow {
        id: i64,
        observation_uuid: Vec<u8>,
        attempts: i64,
        next_attempt_at_ms: i64,
        quarantined_at_ms: Option<i64>,
        last_error: Option<String>,
        queued_at_ms: i64,
    }
}

impl ServerStore {
    /// Reads queue depths for `observation_outbox` over a `SQLITE_DENY` ops
    /// connection.
    pub fn queue_depths(&self) -> Result<ServerQueueDepths, Error> {
        let ops = OpsConnection::open(self.location())?;
        sqlite::snapshot(&ops.connection, |connection| {
            // An ended capture always has a next attempt and an open one none
            // (a CHECK on the table), so the two split every row.
            let pending: i64 = connection.query_row(
                "SELECT COUNT(*) FROM observation_outbox WHERE next_attempt_at_ms IS NOT NULL",
                [],
                scalar,
            )?;
            let open: i64 = connection.query_row(
                "SELECT COUNT(*) FROM observation_outbox WHERE ended_at_ms IS NULL",
                [],
                scalar,
            )?;
            Ok(ServerQueueDepths {
                pending: unsigned(pending),
                open: unsigned(open),
            })
        })
    }

    /// Reads paged queued listens from `observation_outbox`, oldest due first,
    /// over a `SQLITE_DENY` ops connection.
    pub fn inspect_outbox(
        &self,
        offset: u64,
        limit: Option<u32>,
        show_paths: bool,
    ) -> Result<ServerOutboxPage, OpsTableError> {
        let limit = clamp_limit(limit)?;
        let offset_i64 = i64::try_from(offset).unwrap_or(i64::MAX);
        let limit_i64 = i64::from(limit);
        let ops = OpsConnection::open(self.location())?;
        run_ops_snapshot(&ops.connection, |connection| {
            let total: i64 = connection.query_row(
                "SELECT COUNT(*) FROM observation_outbox WHERE next_attempt_at_ms IS NOT NULL",
                [],
                scalar,
            )?;
            let items = OutboxInspectRow::query_all(
                connection,
                "FROM observation_outbox
                 WHERE next_attempt_at_ms IS NOT NULL
                 ORDER BY quarantined_at_ms IS NOT NULL ASC, next_attempt_at_ms ASC, id ASC
                 LIMIT ?1 OFFSET ?2",
                [limit_i64, offset_i64],
            )?
            .into_iter()
            .map(|row| InspectedOutboxItem {
                row_id: row.id,
                kind: "history.ingest".to_owned(),
                dedupe_key: format_key(&row.observation_uuid),
                attempts: unsigned_u32(row.attempts),
                next_attempt_at_ms: if row.quarantined_at_ms.is_some() {
                    i64::MAX
                } else {
                    row.next_attempt_at_ms
                },
                last_error: show_paths.then_some(row.last_error).flatten(),
                created_at_ms: row.queued_at_ms,
            })
            .collect();
            Ok(ServerOutboxPage {
                total: unsigned(total),
                items,
            })
        })
    }

    /// Introspects `server.db` for `ops.db`: sizes, migrations,
    /// tables, public columns (omitting all five `secret_*` columns), public
    /// indexes, triggers, and row counts.
    pub fn ops_db(&self, file_sizes: Option<(u64, u64)>) -> Result<DbSummary, Error> {
        let schema_version = u32::try_from(self.schema_version()).unwrap_or(0);
        self.read(move |connection| {
            sqlite::snapshot(connection, |connection| {
                let mut tables = Vec::with_capacity(SERVER_TABLES.len());
                for manifest in SERVER_TABLES {
                    let columns = table_columns_schema(
                        connection,
                        manifest.name,
                        Some(manifest.ops_public_columns),
                    )?;
                    tables.push(table_schema(
                        connection,
                        manifest.name,
                        TableObjectKind::Table,
                        manifest.layer,
                        true,
                        columns,
                        manifest.secret_columns,
                    )?);
                }
                db_summary(
                    connection,
                    OpsDb::Server,
                    schema_version,
                    file_sizes,
                    tables,
                )
            })
        })
    }

    /// Reads one fixed-template page from `server.db` over a dedicated
    /// `SQLITE_DENY` ops connection, ordered by `rowid`, exposing only
    /// `ops_public_columns` and redacting host paths when `!show_paths`.
    pub fn ops_table(
        &self,
        params: &OpsTableParams,
        show_paths: bool,
    ) -> Result<TablePage, OpsTableError> {
        if params.db != OpsDb::Server {
            return Err(OpsTableError::Invalid(format!(
                "server ops_table cannot read {}",
                params.db.as_str()
            )));
        }
        let table = params.table.as_str();
        let Some(manifest) = server_table(table) else {
            return Err(OpsTableError::NotFound(format!(
                "table '{table}' is not available in server"
            )));
        };
        if let Some(col) = params.column.as_deref() {
            if manifest.secret_columns.contains(&col) {
                return Err(OpsTableError::Forbidden(format!(
                    "column '{table}.{col}' holds private credentials or keys"
                )));
            }
            if !show_paths && manifest.path_redacted_columns.contains(&col) {
                return Err(OpsTableError::Forbidden(format!(
                    "filtering '{table}.{col}' requires folders:manage"
                )));
            }
        }

        // Read public column metadata on the internal reader (strictly filtered
        // to `manifest.ops_public_columns`; PRAGMA is denied on OpsConnection).
        let columns = self.read(|connection| {
            table_columns_schema(connection, manifest.name, Some(manifest.ops_public_columns))
        })?;

        let position = |name: &str| columns.iter().position(|col| col.name == name);
        let (key_col_idx, method_col_idx) = (position("key"), position("method"));
        let redacted: Vec<(usize, bool)> = columns
            .iter()
            .enumerate()
            .filter(|(_, col)| manifest.path_redacted_columns.contains(&col.name.as_str()))
            .map(|(idx, col)| (idx, col.name == REQUEST_FINGERPRINT))
            .collect();
        let redact = |cells: &mut [Value]| {
            if show_paths {
                return;
            }
            let cell_at =
                |idx: Option<usize>| idx.and_then(|idx| cells.get(idx)).and_then(Value::as_str);
            let names_path = match table {
                "server_setting" => cell_at(key_col_idx).is_some_and(path_carrying_setting_key),
                "command_receipt" => {
                    cell_at(method_col_idx).is_some_and(path_carrying_receipt_method)
                }
                _ => true,
            };
            for &(idx, always) in &redacted {
                if (names_path || always)
                    && let Some(slot) = cells.get_mut(idx)
                {
                    *slot = Value::Null;
                }
            }
        };

        let ops = OpsConnection::open(self.location())?;
        run_ops_snapshot(&ops.connection, |conn| {
            read_page(
                conn,
                OpsDb::Server,
                params,
                manifest.layer,
                columns,
                &["rowid"],
                redact,
            )
        })
    }
}

sql_row! {
    struct SchemaObjectRow {
        name: String,
        object_type: String = "type",
    }
}

/// Whether `ops.table` may browse a `library.db` table or view: every one
/// but the FTS5 search index and its shadow tables, and SQLite's own. The
/// library holds no `secret_*` column (`scripts/check-schema.py` checks it).
fn library_browsable(name: &str) -> bool {
    is_safe_ident(name) && !name.starts_with("search_text") && !name.starts_with("sqlite_")
}

/// Which layer a `library.db` table belongs to, for `ops.db` and `ops.table`.
fn library_table_layer(name: &str) -> TableLayer {
    library_table(name).map_or(TableLayer::Rebuildable, |entry| entry.layer)
}

impl LibraryStore {
    /// Introspects `library.db`: sizes, migrations, tables, views, columns,
    /// indexes, triggers, and row counts.
    pub fn ops_db(&self, file_sizes: Option<(u64, u64)>) -> Result<DbSummary, Error> {
        let schema_version = u32::try_from(self.schema_version()).unwrap_or(0);
        self.read_snapshot(move |connection| {
            let objects = SchemaObjectRow::query_all(
                connection,
                "FROM sqlite_schema
                 WHERE type IN ('table', 'view')
                   AND name NOT LIKE 'sqlite_%'
                 ORDER BY name",
                [],
            )?;

            let mut tables = Vec::with_capacity(objects.len());
            for obj in objects {
                if obj.name.starts_with("search_text_") || !is_safe_ident(&obj.name) {
                    continue;
                }
                let kind = if obj.object_type == "view" {
                    TableObjectKind::View
                } else {
                    TableObjectKind::Table
                };
                let columns = table_columns_schema(connection, &obj.name, None)?;
                tables.push(table_schema(
                    connection,
                    &obj.name,
                    kind,
                    library_table_layer(&obj.name),
                    library_browsable(&obj.name),
                    columns,
                    &[],
                )?);
            }
            db_summary(
                connection,
                OpsDb::Library,
                schema_version,
                file_sizes,
                tables,
            )
        })
    }

    /// Reads one page of a browsable `library.db` table or view, ordered by its
    /// primary key (or by every column when it has none). When `!show_paths`, it
    /// hides `request_fingerprint` on every receipt and redacts `result_json` on
    /// the receipts that can name a host path.
    pub fn ops_table(
        &self,
        params: &OpsTableParams,
        show_paths: bool,
    ) -> Result<TablePage, OpsTableError> {
        if params.db != OpsDb::Library {
            return Err(OpsTableError::Invalid(format!(
                "library ops_table cannot read {}",
                params.db.as_str()
            )));
        }
        let table = params.table.as_str();
        let not_found = || {
            OpsTableError::NotFound(format!(
                "table '{table}' is not available in {}",
                OpsDb::Library.as_str()
            ))
        };
        if !library_browsable(table) {
            return Err(not_found());
        }
        let receipts = table == "library_revision" && !show_paths;
        if receipts
            && let Some(col @ ("result_json" | REQUEST_FINGERPRINT)) = params.column.as_deref()
        {
            return Err(OpsTableError::Forbidden(format!(
                "filtering '{table}.{col}' requires folders:manage"
            )));
        }
        self.read_snapshot(|connection| {
            let exists = connection
                .query_row(
                    "SELECT 1 FROM sqlite_schema WHERE type IN ('table', 'view') AND name = ?1",
                    [table],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !exists {
                return Ok(Err(not_found()));
            }
            let columns = table_columns_schema(connection, table, None)?;
            let position = |name: &str| columns.iter().position(|col| col.name == name);
            let (method, result) = (position("method"), position("result_json"));
            let fingerprint = position(REQUEST_FINGERPRINT);
            let redact = |cells: &mut [Value]| {
                if !receipts {
                    return;
                }
                let carries_path = method
                    .and_then(|idx| cells.get(idx))
                    .and_then(Value::as_str)
                    .is_some_and(path_carrying_receipt_method);
                let result = result.filter(|_| carries_path);
                for idx in [fingerprint, result].into_iter().flatten() {
                    if let Some(slot) = cells.get_mut(idx) {
                        *slot = Value::Null;
                    }
                }
            };
            let pks: Vec<String> = columns
                .iter()
                .filter(|col| col.pk)
                .map(|col| format!("\"{}\"", col.name))
                .collect();
            let order_by = if pks.is_empty() {
                columns
                    .iter()
                    .map(|col| format!("\"{}\"", col.name))
                    .collect()
            } else {
                pks
            };
            Ok(read_page(
                connection,
                OpsDb::Library,
                params,
                library_table_layer(table),
                columns,
                &order_by,
                redact,
            ))
        })?
    }
}

/// Runs the fixed-template count and page queries behind `ops.table` and
/// `ops.table`: `columns` in the order given, an optional `column = equals`
/// filter bound by the column's type, and `order_by` (trusted SQL terms) in the
/// requested direction. `redact` sees each row's cells before they are kept.
fn read_page(
    connection: &Connection,
    db: OpsDb,
    params: &OpsTableParams,
    layer: TableLayer,
    columns: Vec<ColumnSchema>,
    order_by: &[impl AsRef<str>],
    redact: impl Fn(&mut [Value]),
) -> Result<TablePage, OpsTableError> {
    let table = params.table.as_str();
    let limit = clamp_limit(params.limit)?;
    let filter = match (&params.column, &params.equals) {
        (None, None) => None,
        (Some(col), Some(raw)) => {
            let Some(schema) = columns.iter().find(|schema| schema.name == *col) else {
                return Err(OpsTableError::Invalid(format!(
                    "column '{col}' does not exist on '{table}'"
                )));
            };
            Some((col, bind_filter_value(&schema.col_type, raw)))
        }
        _ => {
            return Err(OpsTableError::Invalid(
                "column and equals must be provided together".to_owned(),
            ));
        }
    };

    let dir = match params.order.unwrap_or_default() {
        OpsOrder::Asc => "ASC",
        OpsOrder::Desc => "DESC",
    };
    let order_sql = order_by
        .iter()
        .map(|term| format!("{} {dir}", term.as_ref()))
        .collect::<Vec<_>>()
        .join(", ");
    let select_list = columns
        .iter()
        .map(|col| format!("\"{}\"", col.name))
        .collect::<Vec<_>>()
        .join(", ");
    let where_sql = filter
        .as_ref()
        .map_or_else(String::new, |(col, _)| format!(" WHERE \"{col}\" = ?1"));
    let offset_i64 = i64::try_from(params.offset).unwrap_or(i64::MAX);
    let limit_i64 = i64::from(limit);

    let mut values: Vec<&dyn rusqlite::ToSql> = Vec::new();
    if let Some((_, value)) = &filter {
        values.push(value);
    }
    let total: i64 = connection.query_row(
        &format!("SELECT COUNT(*) FROM \"{table}\"{where_sql}"),
        values.as_slice(),
        scalar,
    )?;
    let first = values.len() + 1;
    values.extend([&limit_i64 as &dyn rusqlite::ToSql, &offset_i64]);
    let mut stmt = connection.prepare(&format!(
        "SELECT {select_list} FROM \"{table}\"{where_sql} \
         ORDER BY {order_sql} LIMIT ?{first} OFFSET ?{}",
        first + 1
    ))?;
    let mut mapped = stmt.query_map(values.as_slice(), |row| {
        let mut cursor = RowCursor::new(row, columns.len())?;
        let mut cells = Vec::with_capacity(columns.len());
        for col in &columns {
            let val: SqlValue = cursor.next_col()?;
            cells.push(cell_to_json(&col.name, val));
        }
        redact(&mut cells);
        Ok(cells)
    })?;
    let (rows, truncated) = collect_bounded_rows(&mut mapped)?;

    Ok(TablePage {
        db,
        table: table.to_owned(),
        layer,
        columns,
        total: unsigned(total),
        offset: params.offset,
        limit,
        truncated,
        rows,
    })
}

fn collect_bounded_rows(
    mapped: &mut dyn Iterator<Item = rusqlite::Result<Vec<Value>>>,
) -> Result<(Vec<Vec<Value>>, bool), OpsTableError> {
    let mut rows = Vec::new();
    let mut truncated = false;
    let mut used_bytes: usize = 0;
    for row_res in mapped {
        let row = row_res?;
        let row_bytes = serde_json::to_string(&row).map_or(0, |s| s.len() + 1);
        if !rows.is_empty() && used_bytes.saturating_add(row_bytes) > MAX_TABLE_PAGE_BYTES {
            truncated = true;
            break;
        }
        used_bytes = used_bytes.saturating_add(row_bytes);
        rows.push(row);
    }
    Ok((rows, truncated))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::testing::{CountingEntropy, FixedClock};
    use crate::{Command, Fingerprint, HubLink, ScrobblingPlace, ServiceKey, SessionToken};

    const T0: i64 = 1_763_000_000_000;

    fn populated_store() -> (ServerStore, SessionToken) {
        let store = ServerStore::open_in_memory(
            Arc::new(FixedClock::at(T0)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        let (_, token) = store.ensure_identity("desk").unwrap();
        let token = token.unwrap();
        store.add_root("music", "/srv/music").unwrap();
        store
            .save_service_session(
                "lastfm",
                Id::from_bytes([7; 16]),
                "someone",
                &ServiceKey::new("SENTINEL_LASTFM_KEY"),
                false,
            )
            .unwrap();
        store
            .set_scrobbling(
                "lastfm",
                Some(&ScrobblingPlace::new(
                    "machine-1",
                    "/srv/private-data".to_owned(),
                )),
            )
            .unwrap();
        store
            .link_to_hub(
                &HubLink {
                    hub: Id::from_bytes([0x11; 16]),
                    hub_public_key: [0x22; 32],
                    hub_name: "attic".to_owned(),
                    library_id: Id::from_bytes([0x33; 16]),
                    hub_epoch: 1,
                    routes: vec!["127.0.0.1:4747".to_owned()],
                    token: SessionToken::new("SENTINEL_HUB_LINK_TOKEN"),
                    linked_at_ms: T0,
                },
                Command {
                    id: Id::from_bytes([0x44; 16]),
                    fingerprint: Fingerprint::of("link.join", b"{}"),
                },
            )
            .unwrap();
        (store, token)
    }

    fn assert_sqlite_denied(result: rusqlite::Result<rusqlite::Statement<'_>>, sql: &str) {
        match result {
            Err(err) => assert_eq!(
                err.sqlite_error_code(),
                Some(ErrorCode::AuthorizationForStatementDenied),
                "expected SQLITE_AUTH for `{sql}`, got {err:?}"
            ),
            Ok(_) => panic!("expected SQLITE_DENY for `{sql}`, but prepare succeeded"),
        }
    }

    fn assert_function_denied(result: rusqlite::Result<rusqlite::Statement<'_>>, sql: &str) {
        match result {
            Err(err) => assert!(
                err.sqlite_error_code() == Some(ErrorCode::AuthorizationForStatementDenied)
                    || err.to_string().contains("not authorized"),
                "expected authorizer denial for `{sql}`, got {err:?}"
            ),
            Ok(_) => panic!("expected SQLITE_DENY for `{sql}`, but prepare succeeded"),
        }
    }

    mod authorizer {
        use super::*;

        #[test]
        fn blocks_all_five_secret_columns() {
            let (store, _) = populated_store();
            let ops = OpsConnection::open(store.location()).unwrap();
            let raw = ops.raw();

            let secret_probes = [
                "SELECT secret_signing_key FROM server_identity",
                "SELECT id FROM server_identity WHERE secret_signing_key > x'00'",
                "SELECT id FROM server_identity ORDER BY secret_signing_key",
                "SELECT secret_token_hash FROM session",
                "SELECT id FROM session WHERE secret_token_hash > x'00' ORDER BY secret_token_hash",
                "SELECT count(secret_token_hash) FROM session",
                "SELECT secret_media_token_hash FROM session",
                "SELECT id FROM session WHERE secret_media_token_hash IS NOT NULL",
                "SELECT secret_session_key FROM service_session",
                "SELECT id FROM service_session WHERE secret_session_key = 'SENTINEL_LASTFM_KEY'",
                "SELECT secret_token FROM hub_link",
                "SELECT id FROM hub_link WHERE secret_token = 'SENTINEL_HUB_LINK_TOKEN'",
                "EXPLAIN SELECT secret_signing_key FROM server_identity",
                "EXPLAIN QUERY PLAN SELECT secret_token_hash FROM session",
                "SELECT * FROM server_identity",
                "SELECT * FROM session",
                "SELECT * FROM service_session",
                "SELECT * FROM hub_link",
            ];
            for sql in secret_probes {
                assert_sqlite_denied(raw.prepare(sql), sql);
            }
        }

        #[test]
        fn blocks_catalog_pragma_attach_writes_and_functions() {
            let (store, _) = populated_store();
            let ops = OpsConnection::open(store.location()).unwrap();
            let raw = ops.raw();

            let statement_blocks = [
                "SELECT name FROM sqlite_schema",
                "SELECT sql FROM sqlite_master",
                "SELECT name FROM sqlite_temp_schema",
                "SELECT COUNT(*) FROM sqlite_schema",
                "PRAGMA table_info(session)",
                "PRAGMA database_list",
                "PRAGMA query_only = OFF",
                "ATTACH DATABASE ':memory:' AS leak",
                "INSERT INTO server_setting (key, value_json) VALUES ('k', '1')",
                "UPDATE server_identity SET name = 'pwn'",
                "DELETE FROM root",
                "DROP TABLE session",
                "CREATE TABLE evil (x INTEGER)",
            ];
            for sql in statement_blocks {
                assert_sqlite_denied(raw.prepare(sql), sql);
            }

            let function_blocks = [
                "SELECT id FROM hub_link WHERE secret_token LIKE 'SENTINEL%'",
                "SELECT sqlite_version()",
                "SELECT hex(public_key) FROM server_identity",
            ];
            for sql in function_blocks {
                assert_function_denied(raw.prepare(sql), sql);
            }
        }

        #[test]
        fn allows_manifest_public_queries() {
            let (store, _) = populated_store();
            let ops = OpsConnection::open(store.location()).unwrap();
            let raw = ops.raw();

            for manifest in SERVER_TABLES {
                let cols = manifest
                    .ops_public_columns
                    .iter()
                    .map(|c| format!("\"{c}\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT {cols} FROM \"{}\" ORDER BY rowid ASC LIMIT 5 OFFSET 0",
                    manifest.name
                );
                raw.prepare(&sql).unwrap_or_else(|e| {
                    panic!("manifest query failed for {}: {e:?}", manifest.name)
                });
            }
        }

        #[test]
        fn fixed_template_orders_by_rowid_not_secret_covering_index() {
            let (store, _) = populated_store();
            // Insert two sessions whose `secret_media_token_hash` values sort
            // opposite to their `rowid` order. An unconstrained `SELECT id FROM
            // session` can scan the unique index on `secret_media_token_hash`,
            // leaking secret byte order; `ops_table`'s fixed `ORDER BY rowid`
            // template must always return rows in `rowid` order.
            store
                .transact(|tx, now, _| {
                    tx.execute(
                        "INSERT INTO session
                           (public_uuid, actor_kind, label, is_local_owner, role,
                            permissions_json, secret_token_hash, secret_media_token_hash,
                            created_at_ms)
                         VALUES (?1, 'person', 'first-high-secret', 0, 'guest', '[]', ?2, ?3, ?4)",
                        ([0xA1u8; 16], [0xB1u8; 32], [0xFFu8; 32], now),
                    )?;
                    tx.execute(
                        "INSERT INTO session
                           (public_uuid, actor_kind, label, is_local_owner, role,
                            permissions_json, secret_token_hash, secret_media_token_hash,
                            created_at_ms)
                         VALUES (?1, 'person', 'second-low-secret', 0, 'guest', '[]', ?2, ?3, ?4)",
                        ([0xA2u8; 16], [0xB2u8; 32], [0x01u8; 32], now),
                    )?;
                    Ok(())
                })
                .unwrap();

            let asc = store
                .ops_table(
                    &OpsTableParams {
                        db: OpsDb::Server,
                        table: "session".to_owned(),
                        offset: 0,
                        limit: Some(10),
                        order: Some(OpsOrder::Asc),
                        column: None,
                        equals: None,
                    },
                    true,
                )
                .unwrap();
            let label_idx = asc.columns.iter().position(|c| c.name == "label").unwrap();
            let labels_asc: Vec<&str> = asc
                .rows
                .iter()
                .filter_map(|r| r[label_idx].as_str())
                .collect();
            assert_eq!(
                labels_asc,
                vec!["local owner", "first-high-secret", "second-low-secret"]
            );

            let desc = store
                .ops_table(
                    &OpsTableParams {
                        db: OpsDb::Server,
                        table: "session".to_owned(),
                        offset: 0,
                        limit: Some(10),
                        order: Some(OpsOrder::Desc),
                        column: None,
                        equals: None,
                    },
                    true,
                )
                .unwrap();
            let labels_desc: Vec<&str> = desc
                .rows
                .iter()
                .filter_map(|r| r[label_idx].as_str())
                .collect();
            assert_eq!(
                labels_desc,
                vec!["second-low-secret", "first-high-secret", "local owner"]
            );
        }
    }

    mod ops_table {
        use super::*;

        #[test]
        fn omits_secret_columns_from_metadata_and_rows() {
            let (store, _) = populated_store();

            let summary = store.ops_db(None).unwrap();
            assert_eq!(summary.tables.len(), 14);
            for table in &summary.tables {
                assert!(table.browsable, "{} should be browsable", table.name);
                for col in &table.columns {
                    assert!(
                        !col.name.starts_with("secret_"),
                        "ops_db leaked secret column {}.{}",
                        table.name,
                        col.name
                    );
                }
                for idx in &table.indexes {
                    for col in &idx.columns {
                        assert!(
                            !col.starts_with("secret_"),
                            "ops_db leaked secret index column {}.{}",
                            table.name,
                            col
                        );
                    }
                }
            }

            for (tbl, secret_col) in [
                ("server_identity", "secret_signing_key"),
                ("session", "secret_token_hash"),
                ("session", "secret_media_token_hash"),
                ("service_session", "secret_session_key"),
                ("hub_link", "secret_token"),
            ] {
                let page = store
                    .ops_table(
                        &OpsTableParams {
                            db: OpsDb::Server,
                            table: tbl.to_owned(),
                            offset: 0,
                            limit: Some(10),
                            order: Some(OpsOrder::Asc),
                            column: None,
                            equals: None,
                        },
                        true,
                    )
                    .unwrap();
                assert!(!page.rows.is_empty(), "expected rows in {tbl}");
                assert!(
                    page.columns.iter().all(|c| c.name != secret_col),
                    "{secret_col} leaked in columns of {tbl}"
                );
                let rendered = serde_json::to_string(&page).unwrap();
                assert!(!rendered.contains("SENTINEL_LASTFM_KEY"));
                assert!(!rendered.contains("SENTINEL_HUB_LINK_TOKEN"));

                let filter_err = store
                    .ops_table(
                        &OpsTableParams {
                            db: OpsDb::Server,
                            table: tbl.to_owned(),
                            offset: 0,
                            limit: Some(10),
                            order: None,
                            column: Some(secret_col.to_owned()),
                            equals: Some("probe".to_owned()),
                        },
                        true,
                    )
                    .unwrap_err();
                assert!(matches!(filter_err, OpsTableError::Forbidden(_)));
            }
        }

        #[test]
        fn pending_disc_profile_requires_path_access() {
            let (store, _) = populated_store();
            let key = "discs.profile_pending";
            let value = r#"{"drive":"/sys/devices/example"}"#;
            store
                .update_server_setting(key, move |_| Ok(Some(value.into())))
                .unwrap();
            let query = OpsTableParams {
                db: OpsDb::Server,
                table: "server_setting".into(),
                offset: 0,
                limit: Some(1),
                order: None,
                column: Some("key".into()),
                equals: Some(key.into()),
            };
            for (show_paths, expected) in [(false, Value::Null), (true, Value::from(value))] {
                let page = store.ops_table(&query, show_paths).unwrap();
                let idx = page
                    .columns
                    .iter()
                    .position(|c| c.name == "value_json")
                    .unwrap();
                assert_eq!(page.rows[0][idx], expected);
            }
        }

        #[test]
        fn redacts_scrobbling_place_without_folders_manage() {
            let (store, _) = populated_store();

            let hidden = store
                .ops_table(
                    &OpsTableParams {
                        db: OpsDb::Server,
                        table: "service_session".to_owned(),
                        offset: 0,
                        limit: Some(20),
                        order: None,
                        column: None,
                        equals: None,
                    },
                    false,
                )
                .unwrap();
            let place_idx = hidden
                .columns
                .iter()
                .position(|c| c.name == "scrobbling_place_json")
                .unwrap();
            assert_eq!(hidden.rows.len(), 1);
            assert_eq!(hidden.rows[0][place_idx], Value::Null);

            let filter_err = store
                .ops_table(
                    &OpsTableParams {
                        db: OpsDb::Server,
                        table: "service_session".to_owned(),
                        offset: 0,
                        limit: Some(20),
                        order: None,
                        column: Some("scrobbling_place_json".to_owned()),
                        equals: Some("probe".to_owned()),
                    },
                    false,
                )
                .unwrap_err();
            assert!(matches!(filter_err, OpsTableError::Forbidden(_)));

            let shown = store
                .ops_table(
                    &OpsTableParams {
                        db: OpsDb::Server,
                        table: "service_session".to_owned(),
                        offset: 0,
                        limit: Some(20),
                        order: None,
                        column: None,
                        equals: None,
                    },
                    true,
                )
                .unwrap();
            assert!(
                shown.rows[0][place_idx]
                    .as_str()
                    .is_some_and(|v| v.contains("/srv/private-data"))
            );
        }

        #[test]
        fn redacts_receipt_fingerprints_without_folders_manage() {
            let (store, _) = populated_store();
            store
                .transact(|transaction, now_ms, _| {
                    for (byte, method) in [(1, "history.export"), (2, "test.local")] {
                        let command = Command {
                            id: Id::from_bytes([byte; 16]),
                            fingerprint: Fingerprint::of(method, br#"{"folder":"/srv/out"}"#),
                        };
                        let result = r#"{"path":"/srv/out/export"}"#;
                        crate::jobs::record_receipt(transaction, &command, method, result, now_ms)?;
                    }
                    Ok(())
                })
                .unwrap();
            let page = |show_paths, column: Option<&str>| {
                store.ops_table(
                    &OpsTableParams {
                        db: OpsDb::Server,
                        table: "command_receipt".to_owned(),
                        offset: 0,
                        limit: Some(20),
                        order: None,
                        column: column.map(str::to_owned),
                        equals: column.map(|_| "00".to_owned()),
                    },
                    show_paths,
                )
            };
            let cells = |show_paths| {
                let page = page(show_paths, None).unwrap();
                let of = |name: &str| page.columns.iter().position(|c| c.name == name).unwrap();
                let (method, fingerprint, result) =
                    (of("method"), of("request_fingerprint"), of("result_json"));
                page.rows
                    .iter()
                    .map(|row| {
                        let shown = |idx: usize| !row[idx].is_null();
                        (row[method].clone(), shown(fingerprint), shown(result))
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                cells(false),
                [
                    (json!("link.join"), false, true),
                    (json!("history.export"), false, false),
                    (json!("test.local"), false, true),
                ]
            );
            assert!(
                cells(true)
                    .iter()
                    .all(|&(_, fingerprint, result)| fingerprint && result)
            );
            for column in ["request_fingerprint", "result_json"] {
                assert!(matches!(
                    page(false, Some(column)),
                    Err(OpsTableError::Forbidden(_))
                ));
                assert!(page(true, Some(column)).is_ok(), "{column}");
            }
        }

        #[test]
        fn rejects_unknown_and_system_table_names() {
            let (store, _) = populated_store();

            for bad in ["sqlite_schema", "sync_plan", "session; DROP TABLE session"] {
                let err = store
                    .ops_table(
                        &OpsTableParams {
                            db: OpsDb::Server,
                            table: bad.to_owned(),
                            offset: 0,
                            limit: Some(5),
                            order: None,
                            column: None,
                            equals: None,
                        },
                        true,
                    )
                    .unwrap_err();
                assert!(matches!(err, OpsTableError::NotFound(_)), "{bad}: {err:?}");
            }
        }
    }

    mod manifest {
        use super::*;

        #[test]
        fn matches_migrated_server_schema() {
            let (store, _) = populated_store();
            let actual_tables: Vec<String> = store
                .read(|db| {
                    let mut stmt = db.prepare(
                        "SELECT name FROM sqlite_schema
                         WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
                         ORDER BY name",
                    )?;
                    Ok(stmt
                        .query_map([], sql_row::scalar::<String>)?
                        .collect::<Result<Vec<_>, _>>()?)
                })
                .unwrap();
            let manifest_tables: Vec<String> =
                SERVER_TABLES.iter().map(|t| t.name.to_owned()).collect();
            assert_eq!(actual_tables, manifest_tables);

            for manifest in SERVER_TABLES {
                let mut actual_cols: Vec<String> = store
                    .read(|db| {
                        Ok(TableInfoRow::query_all(
                            db,
                            &format!("FROM pragma_table_info('{}')", manifest.name),
                            [],
                        )?
                        .into_iter()
                        .map(|r| r.name)
                        .collect())
                    })
                    .unwrap();
                let mut declared_cols: Vec<String> = manifest
                    .ops_public_columns
                    .iter()
                    .chain(manifest.secret_columns.iter())
                    .map(|c| (*c).to_owned())
                    .collect();
                actual_cols.sort();
                declared_cols.sort();
                assert_eq!(
                    actual_cols, declared_cols,
                    "column mismatch for server.{}",
                    manifest.name
                );
            }
        }

        #[test]
        fn inspect_outbox_reports_no_retry_sentinel_for_quarantined_rows() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("server.db");
            let clock = Arc::new(FixedClock::at(1_760_000_000_000));

            // Seed a v1 database with a legacy i64::MAX quarantined row, then migrate to v2.
            let mut conn = rusqlite::Connection::open(&path).unwrap();
            crate::migrate::run(&mut conn, &crate::migrate::SERVER[..1], clock.as_ref()).unwrap();
            conn.execute(
                "INSERT INTO observation_outbox (
                   observation_uuid, player_uuid, listener_uuid, played_on_server_uuid,
                   track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                   source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
                   start_reason, start_position_ms, track_duration_ms, played_ms,
                   heard_ranges_json, heard_ranges_approximate, max_position_ms, seek_count,
                   pause_count, checkpoint_position_ms, checkpoint_at_ms, ended_at_ms,
                   ended_mono_ms, end_position_ms, end_reason, context_kind, shuffle,
                   queued_at_ms, attempts, next_attempt_at_ms, last_error
                 ) VALUES (
                   ?1, ?2, ?2, ?2, ?2, ?2, 'master', ?2, 1, 100, 10, ?2, 'user_pick', 0,
                   1000, 1000, '[]', 0, 1000, 0, 0, 1000, 500, 500, 50, 1000, 'finished',
                   'album', 0, 500, 1, ?3, 'migrated rejection'
                 )",
                ([0x11u8; 16], [0x01u8; 16], i64::MAX),
            )
            .unwrap();
            drop(conn);

            let store =
                ServerStore::open(&path, clock, Arc::new(CountingEntropy::default())).unwrap();
            store
                .transact(|tx, _, _| {
                    // Transient retry row (due at 1200) and newly quarantined v2 row.
                    for (uuid, next, quarantined, err) in [
                        ([0x22u8; 16], 1200, None, "hub unreachable"),
                        ([0x33u8; 16], 700, Some(900), "permanent rejection"),
                    ] {
                        tx.execute(
                            "INSERT INTO observation_outbox (
                               observation_uuid, player_uuid, listener_uuid,
                               played_on_server_uuid, track_uuid, audio_asset_uuid, copy_kind,
                               source_item_uuid, source_revision_number, started_at_ms,
                               started_mono_ms, boot_uuid, start_reason, start_position_ms,
                               track_duration_ms, played_ms, heard_ranges_json,
                               heard_ranges_approximate, max_position_ms, seek_count,
                               pause_count, checkpoint_position_ms, checkpoint_at_ms,
                               ended_at_ms, ended_mono_ms, end_position_ms, end_reason,
                               context_kind, shuffle, queued_at_ms, attempts,
                               next_attempt_at_ms, quarantined_at_ms, last_error
                             ) VALUES (
                               ?1, ?2, ?2, ?2, ?2, ?2, 'master', ?2, 1, 100, 10, ?2,
                               'user_pick', 0, 1000, 1000, '[]', 0, 1000, 0, 0, 1000, 500,
                               500, 50, 1000, 'finished', 'album', 0, 500, 1, ?3, ?4, ?5
                             )",
                            (uuid, [0x01u8; 16], next, quarantined, err),
                        )?;
                    }
                    Ok(())
                })
                .unwrap();

            let page = store.inspect_outbox(0, Some(10), true).unwrap();
            assert_eq!(page.total, 3);
            let got: Vec<(i64, Option<&str>)> = page
                .items
                .iter()
                .map(|item| (item.next_attempt_at_ms, item.last_error.as_deref()))
                .collect();
            assert_eq!(
                got,
                vec![
                    (1200, Some("hub unreachable")),
                    (i64::MAX, Some("migrated rejection")),
                    (i64::MAX, Some("permanent rejection")),
                ]
            );
        }
    }
}
