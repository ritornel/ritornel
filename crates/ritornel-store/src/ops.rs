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
    ColumnSchema, DbSummary, Id, IndexSchema, InspectDb, InspectOrder, InspectTableParams,
    InspectedOutboxItem, MAX_INSPECT_ROWS, MigrationSummary, TableLayer, TableObjectKind,
    TablePage, TableSchema, hex,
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
    /// Inspection layer reported by `ops.db` / `inspect.db`.
    pub layer: TableLayer,
    /// Columns holding keys, token hashes, or service secrets (always blocked on ops).
    pub secret_columns: &'static [&'static str],
    /// Non-secret columns exposed by `ops.db` and `ops.table`.
    pub ops_public_columns: &'static [&'static str],
    /// Columns redacted to `null` (and forbidden from filtering) without `folders:manage`.
    pub path_redacted_columns: &'static [&'static str],
}

include!(concat!(env!("OUT_DIR"), "/tables_manifest.rs"));

/// Looks up a `server.db` table in the compiled manifest.
pub fn server_table(name: &str) -> Option<&'static TableManifest> {
    SERVER_TABLES
        .binary_search_by_key(&name, |entry| entry.name)
        .ok()
        .and_then(|idx| SERVER_TABLES.get(idx))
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

/// Validates and defaults a page limit for `ops.table` and `inspect.*`.
pub fn clamp_limit(limit: Option<u32>) -> Result<u32, OpsTableError> {
    let value = limit.unwrap_or(DEFAULT_OPS_LIMIT);
    if value == 0 || value > MAX_INSPECT_ROWS {
        return Err(OpsTableError::Invalid(format!(
            "limit must be between 1 and {MAX_INSPECT_ROWS}"
        )));
    }
    Ok(value)
}

fn unsigned(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn unsigned_u32(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

fn is_safe_ident(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn id_from_blob(bytes: &[u8]) -> Option<Id> {
    let array: [u8; 16] = bytes.try_into().ok()?;
    Some(Id::from_bytes(array))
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
    matches!(key, "backup_dir" | "backup.last" | "backup.failed")
        || key.ends_with(".scrobbling_place")
}

fn path_carrying_receipt_method(method: &str) -> bool {
    matches!(
        method,
        "sources.add"
            | "sources.tracks"
            | "server.backup"
            | "history.export"
            | "server.setSettings"
    )
}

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

    let infos = TableInfoRow::query_all(
        connection,
        &format!("FROM pragma_table_info('{table}')"),
        [],
    )?;
    let build = |info: TableInfoRow| {
        let (fk_table, fk_column) = match fk_map.get(&info.name) {
            Some((t, c)) => (Some(t.clone()), Some(c.clone())),
            None => (None, None),
        };
        ColumnSchema {
            name: info.name,
            col_type: info.col_type,
            not_null: info.not_null != 0,
            pk: info.pk > 0,
            default_value: info.default_value,
            fk_table,
            fk_column,
        }
    };

    let Some(allowed) = allow else {
        return Ok(infos.into_iter().map(build).collect());
    };
    let mut by_name: HashMap<String, ColumnSchema> = infos
        .into_iter()
        .filter(|info| allowed.contains(&info.name.as_str()))
        .map(|info| {
            let schema = build(info);
            (schema.name.clone(), schema)
        })
        .collect();
    let mut ordered = Vec::with_capacity(allowed.len());
    for &col in allowed {
        if let Some(schema) = by_name.remove(col) {
            ordered.push(schema);
        }
    }
    Ok(ordered)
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

fn db_header(connection: &Connection) -> Result<(u64, u64, u64, Vec<MigrationSummary>), Error> {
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
    Ok((
        unsigned(page_size),
        unsigned(page_count),
        unsigned(freelist_count),
        migrations,
    ))
}

/// Queue counts from `server.db`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ServerQueueDepths {
    /// Closed listens queued for delivery in `observation_outbox`.
    pub outbox: u64,
    /// Open listens currently staged in `observation_outbox`.
    pub listen_staging_open: u64,
    /// Closed listens currently staged in `observation_outbox`.
    pub listen_staging_closed: u64,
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
        listen_uuid: Vec<u8>,
        attempts: i64,
        next_attempt_at_ms: i64,
        last_error: Option<String>,
        queued_at_ms: i64,
    }
}

fn format_listen_key(bytes: &[u8]) -> String {
    id_from_blob(bytes).map_or_else(|| hex::encode(bytes), |id| id.to_string())
}

impl ServerStore {
    /// Reads queue depths for `observation_outbox` over a `SQLITE_DENY` ops
    /// connection.
    pub fn queue_depths(&self) -> Result<ServerQueueDepths, Error> {
        let ops = OpsConnection::open(self.location())?;
        sqlite::snapshot(&ops.connection, |connection| {
            let outbox: i64 = connection.query_row(
                "SELECT COUNT(*) FROM observation_outbox WHERE next_attempt_at_ms IS NOT NULL",
                [],
                scalar,
            )?;
            let listen_staging_open: i64 = connection.query_row(
                "SELECT COUNT(*) FROM observation_outbox WHERE ended_at_ms IS NULL",
                [],
                scalar,
            )?;
            let listen_staging_closed: i64 = connection.query_row(
                "SELECT COUNT(*) FROM observation_outbox WHERE ended_at_ms IS NOT NULL",
                [],
                scalar,
            )?;
            Ok(ServerQueueDepths {
                outbox: unsigned(outbox),
                listen_staging_open: unsigned(listen_staging_open),
                listen_staging_closed: unsigned(listen_staging_closed),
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
                 ORDER BY next_attempt_at_ms ASC, id ASC
                 LIMIT ?1 OFFSET ?2",
                [limit_i64, offset_i64],
            )?
            .into_iter()
            .map(|row| InspectedOutboxItem {
                id: row.id,
                kind: "history.ingest".to_owned(),
                dedupe_key: format_listen_key(&row.listen_uuid),
                attempts: unsigned_u32(row.attempts),
                next_attempt_at_ms: row.next_attempt_at_ms,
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

    /// Introspects `server.db` for `ops.db` / `inspect.db`: sizes, migrations,
    /// tables, public columns (omitting all five `secret_*` columns), public
    /// indexes, triggers, and row counts.
    pub fn ops_db(&self, file_sizes: Option<(u64, u64)>) -> Result<DbSummary, Error> {
        let schema_version = u32::try_from(self.schema_version()).unwrap_or(0);
        self.read(move |connection| {
            sqlite::snapshot(connection, |connection| {
                let (page_size, page_count, freelist_count, migrations) = db_header(connection)?;
                let mut tables = Vec::with_capacity(SERVER_TABLES.len());
                for manifest in SERVER_TABLES {
                    let columns = table_columns_schema(
                        connection,
                        manifest.name,
                        Some(manifest.ops_public_columns),
                    )?;
                    let indexes =
                        table_indexes_schema(connection, manifest.name, manifest.secret_columns)?;
                    let triggers = table_triggers(connection, manifest.name)?;
                    let row_count = connection
                        .query_row(
                            &format!("SELECT COUNT(*) FROM \"{}\"", manifest.name),
                            [],
                            sql_row::scalar::<i64>,
                        )
                        .ok()
                        .map(unsigned);
                    tables.push(TableSchema {
                        name: manifest.name.to_owned(),
                        kind: TableObjectKind::Table,
                        layer: manifest.layer,
                        browsable: true,
                        row_count,
                        columns,
                        indexes,
                        triggers,
                    });
                }

                Ok(DbSummary {
                    db: InspectDb::Server,
                    schema_version,
                    file_bytes: file_sizes.map(|(main, _)| main),
                    wal_bytes: file_sizes.map(|(_, wal)| wal),
                    page_size,
                    page_count,
                    freelist_count,
                    migrations,
                    tables,
                })
            })
        })
    }

    /// Reads one fixed-template page from `server.db` over a dedicated
    /// `SQLITE_DENY` ops connection, ordered by `rowid`, exposing only
    /// `ops_public_columns` and redacting host paths when `!show_paths`.
    pub fn ops_table(
        &self,
        params: &InspectTableParams,
        show_paths: bool,
    ) -> Result<TablePage, OpsTableError> {
        if params.db != InspectDb::Server {
            return Err(OpsTableError::Invalid(
                "ops_table only serves server.db tables".to_owned(),
            ));
        }
        let table = params.table.as_str();
        let Some(manifest) = server_table(table) else {
            return Err(OpsTableError::NotFound(format!(
                "table '{table}' is not available in server"
            )));
        };

        let limit = clamp_limit(params.limit)?;
        let order = params.order.unwrap_or_default();

        // Read public column metadata on the internal reader (strictly filtered
        // to `manifest.ops_public_columns`; PRAGMA is denied on OpsConnection).
        let columns = self.read(|connection| {
            table_columns_schema(connection, manifest.name, Some(manifest.ops_public_columns))
        })?;

        let filter: Option<(&'static str, SqlValue)> = match (&params.column, &params.equals) {
            (None, None) => None,
            (Some(col), Some(raw)) => {
                if manifest.secret_columns.contains(&col.as_str()) {
                    return Err(OpsTableError::Forbidden(format!(
                        "column '{table}.{col}' holds private credentials or keys"
                    )));
                }
                let Some(&public_col) = manifest
                    .ops_public_columns
                    .iter()
                    .find(|&&name| name == col.as_str())
                else {
                    return Err(OpsTableError::Invalid(format!(
                        "column '{col}' does not exist on '{table}'"
                    )));
                };
                if !show_paths && manifest.path_redacted_columns.contains(&public_col) {
                    return Err(OpsTableError::Forbidden(format!(
                        "filtering '{table}.{public_col}' requires folders:manage"
                    )));
                }
                let col_type = columns
                    .iter()
                    .find(|schema| schema.name == public_col)
                    .map_or("", |schema| schema.col_type.as_str());
                Some((public_col, bind_filter_value(col_type, raw)))
            }
            _ => {
                return Err(OpsTableError::Invalid(
                    "column and equals must be provided together".to_owned(),
                ));
            }
        };

        let select_list = manifest
            .ops_public_columns
            .iter()
            .map(|col| format!("\"{col}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let dir = match order {
            InspectOrder::Asc => "ASC",
            InspectOrder::Desc => "DESC",
        };
        let offset_i64 = i64::try_from(params.offset).unwrap_or(i64::MAX);
        let limit_i64 = i64::from(limit);

        let key_col_idx = manifest
            .ops_public_columns
            .iter()
            .position(|&name| name == "key");
        let method_col_idx = manifest
            .ops_public_columns
            .iter()
            .position(|&name| name == "method");

        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Vec<Value>> {
            let mut cursor = RowCursor::new(row, manifest.ops_public_columns.len())?;
            let mut cells = Vec::with_capacity(manifest.ops_public_columns.len());
            for &col in manifest.ops_public_columns {
                let val: SqlValue = cursor.next_col()?;
                cells.push(cell_to_json(col, val));
            }
            if !show_paths {
                let setting_has_path = table == "server_setting"
                    && key_col_idx
                        .and_then(|idx| cells.get(idx))
                        .and_then(Value::as_str)
                        .is_some_and(path_carrying_setting_key);
                let receipt_has_path = table == "command_receipt"
                    && method_col_idx
                        .and_then(|idx| cells.get(idx))
                        .and_then(Value::as_str)
                        .is_some_and(path_carrying_receipt_method);
                for (idx, &col) in manifest.ops_public_columns.iter().enumerate() {
                    if !manifest.path_redacted_columns.contains(&col) {
                        continue;
                    }
                    let redact = match table {
                        "server_setting" => setting_has_path,
                        "command_receipt" => receipt_has_path,
                        _ => true,
                    };
                    if redact && let Some(slot) = cells.get_mut(idx) {
                        *slot = Value::Null;
                    }
                }
            }
            Ok(cells)
        };

        let ops = OpsConnection::open(self.location())?;
        run_ops_snapshot(&ops.connection, |conn| {
            let (count_sql, page_sql, count_params, page_params): (
                String,
                String,
                Vec<&dyn rusqlite::ToSql>,
                Vec<&dyn rusqlite::ToSql>,
            ) = match &filter {
                Some((col, val)) => (
                    format!("SELECT COUNT(*) FROM \"{table}\" WHERE \"{col}\" = ?1"),
                    format!(
                        "SELECT {select_list} FROM \"{table}\" WHERE \"{col}\" = ?1 \
                         ORDER BY rowid {dir} LIMIT ?2 OFFSET ?3"
                    ),
                    vec![val],
                    vec![val, &limit_i64, &offset_i64],
                ),
                None => (
                    format!("SELECT COUNT(*) FROM \"{table}\""),
                    format!(
                        "SELECT {select_list} FROM \"{table}\" \
                         ORDER BY rowid {dir} LIMIT ?1 OFFSET ?2"
                    ),
                    Vec::new(),
                    vec![&limit_i64, &offset_i64],
                ),
            };
            let total: i64 = conn.query_row(&count_sql, count_params.as_slice(), scalar)?;
            let mut stmt = conn.prepare(&page_sql)?;
            let mut mapped = stmt.query_map(page_params.as_slice(), map_row)?;
            let (rows, truncated) = collect_bounded_rows(&mut mapped)?;

            Ok(TablePage {
                db: InspectDb::Server,
                table: table.to_owned(),
                layer: manifest.layer,
                columns,
                total: unsigned(total),
                offset: params.offset,
                limit,
                truncated,
                rows,
            })
        })
    }
}

sql_row! {
    struct SchemaObjectRow {
        name: String,
        object_type: String = "type",
    }
}

impl LibraryStore {
    /// Introspects `library.db`: sizes, migrations, tables, views, columns,
    /// indexes, triggers, and row counts.
    pub fn ops_db(
        &self,
        file_sizes: Option<(u64, u64)>,
        allowlist: &[&str],
        layer_of: fn(&str) -> TableLayer,
    ) -> Result<DbSummary, Error> {
        let schema_version = u32::try_from(self.schema_version()).unwrap_or(0);
        self.read_snapshot(move |connection| {
            let (page_size, page_count, freelist_count, migrations) = db_header(connection)?;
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
                let browsable = allowlist.contains(&obj.name.as_str());
                let columns = table_columns_schema(connection, &obj.name, None)?;
                let indexes = if kind == TableObjectKind::Table && obj.name != "search_text" {
                    table_indexes_schema(connection, &obj.name, &[])?
                } else {
                    Vec::new()
                };
                let triggers = if kind == TableObjectKind::Table {
                    table_triggers(connection, &obj.name)?
                } else {
                    Vec::new()
                };
                let row_count = if obj.name == "search_text" {
                    None
                } else {
                    connection
                        .query_row(
                            &format!("SELECT COUNT(*) FROM \"{}\"", obj.name),
                            [],
                            sql_row::scalar::<i64>,
                        )
                        .ok()
                        .map(unsigned)
                };
                let layer = layer_of(&obj.name);
                tables.push(TableSchema {
                    name: obj.name,
                    kind,
                    layer,
                    browsable,
                    row_count,
                    columns,
                    indexes,
                    triggers,
                });
            }

            Ok(DbSummary {
                db: InspectDb::Library,
                schema_version,
                file_bytes: file_sizes.map(|(main, _)| main),
                wal_bytes: file_sizes.map(|(_, wal)| wal),
                page_size,
                page_count,
                freelist_count,
                migrations,
                tables,
            })
        })
    }

    /// Reads one allowlisted page from `library.db`.
    pub fn ops_table(
        &self,
        params: &InspectTableParams,
        allowlist: &[&str],
        layer_of: fn(&str) -> TableLayer,
    ) -> Result<TablePage, OpsTableError> {
        if params.db != InspectDb::Library {
            return Err(OpsTableError::Invalid(
                "library ops_table only serves library.db tables".to_owned(),
            ));
        }
        let table = params.table.as_str();
        if !allowlist.contains(&table) {
            return Err(OpsTableError::NotFound(format!(
                "table '{table}' is not available in {}",
                InspectDb::Library.as_str()
            )));
        }
        let limit = clamp_limit(params.limit)?;
        let order = params.order.unwrap_or_default();
        let offset = params.offset;
        let filter_spec = match (&params.column, &params.equals) {
            (None, None) => None,
            (Some(col), Some(raw)) => Some((col.as_str(), raw.as_str())),
            _ => {
                return Err(OpsTableError::Invalid(
                    "column and equals must be provided together".to_owned(),
                ));
            }
        };

        self.read_snapshot(move |connection| {
            Ok(query_library_page(
                connection,
                table,
                layer_of(table),
                limit,
                order,
                offset,
                filter_spec,
            ))
        })?
    }
}

fn query_library_page(
    connection: &Connection,
    table: &str,
    layer: TableLayer,
    limit: u32,
    order: InspectOrder,
    offset: u64,
    filter_spec: Option<(&str, &str)>,
) -> Result<TablePage, OpsTableError> {
    let exists = connection
        .query_row(
            "SELECT 1 FROM sqlite_schema WHERE type IN ('table', 'view') AND name = ?1",
            [table],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !exists {
        return Err(OpsTableError::NotFound(format!(
            "table '{table}' does not exist in {}",
            InspectDb::Library.as_str()
        )));
    }

    let columns = table_columns_schema(connection, table, None)?;
    let filter = match filter_spec {
        None => None,
        Some((col, raw)) => {
            let Some(schema) = columns.iter().find(|c| c.name == col) else {
                return Err(OpsTableError::Invalid(format!(
                    "column '{col}' does not exist on '{table}'"
                )));
            };
            Some((
                schema.name.clone(),
                bind_filter_value(&schema.col_type, raw),
            ))
        }
    };

    let order_cols: Vec<String> = {
        let pks: Vec<String> = columns
            .iter()
            .filter(|c| c.pk)
            .map(|c| format!("\"{}\"", c.name))
            .collect();
        if pks.is_empty() {
            columns.iter().map(|c| format!("\"{}\"", c.name)).collect()
        } else {
            pks
        }
    };
    let dir = match order {
        InspectOrder::Asc => "ASC",
        InspectOrder::Desc => "DESC",
    };
    let order_sql = if order_cols.is_empty() {
        String::new()
    } else {
        let clauses: Vec<String> = order_cols
            .iter()
            .map(|col| format!("{col} {dir}"))
            .collect();
        format!(" ORDER BY {}", clauses.join(", "))
    };
    let select_list = columns
        .iter()
        .map(|c| format!("\"{}\"", c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let offset_i64 = i64::try_from(offset).unwrap_or(i64::MAX);
    let limit_i64 = i64::from(limit);

    let (count_sql, page_sql, count_params, page_params): (
        String,
        String,
        Vec<&dyn rusqlite::ToSql>,
        Vec<&dyn rusqlite::ToSql>,
    ) = match &filter {
        Some((col, val)) => (
            format!("SELECT COUNT(*) FROM \"{table}\" WHERE \"{col}\" = ?1"),
            format!(
                "SELECT {select_list} FROM \"{table}\" WHERE \"{col}\" = ?1\
                 {order_sql} LIMIT ?2 OFFSET ?3"
            ),
            vec![val],
            vec![val, &limit_i64, &offset_i64],
        ),
        None => (
            format!("SELECT COUNT(*) FROM \"{table}\""),
            format!("SELECT {select_list} FROM \"{table}\"{order_sql} LIMIT ?1 OFFSET ?2"),
            Vec::new(),
            vec![&limit_i64, &offset_i64],
        ),
    };

    let total: i64 = connection.query_row(&count_sql, count_params.as_slice(), scalar)?;
    let mut stmt = connection.prepare(&page_sql)?;
    let mut mapped = stmt.query_map(page_params.as_slice(), |row| {
        let mut cursor = RowCursor::new(row, columns.len())?;
        let mut cells = Vec::with_capacity(columns.len());
        for col in &columns {
            let val: SqlValue = cursor.next_col()?;
            cells.push(cell_to_json(&col.name, val));
        }
        Ok(cells)
    })?;
    let (rows, truncated) = collect_bounded_rows(&mut mapped)?;

    Ok(TablePage {
        db: InspectDb::Library,
        table: table.to_owned(),
        layer,
        columns,
        total: unsigned(total),
        offset,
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
                    &InspectTableParams {
                        db: InspectDb::Server,
                        table: "session".to_owned(),
                        offset: 0,
                        limit: Some(10),
                        order: Some(InspectOrder::Asc),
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
                    &InspectTableParams {
                        db: InspectDb::Server,
                        table: "session".to_owned(),
                        offset: 0,
                        limit: Some(10),
                        order: Some(InspectOrder::Desc),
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
                        &InspectTableParams {
                            db: InspectDb::Server,
                            table: tbl.to_owned(),
                            offset: 0,
                            limit: Some(10),
                            order: Some(InspectOrder::Asc),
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
                        &InspectTableParams {
                            db: InspectDb::Server,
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
        fn redacts_scrobbling_place_without_folders_manage() {
            let (store, _) = populated_store();

            let hidden = store
                .ops_table(
                    &InspectTableParams {
                        db: InspectDb::Server,
                        table: "server_setting".to_owned(),
                        offset: 0,
                        limit: Some(20),
                        order: None,
                        column: None,
                        equals: None,
                    },
                    false,
                )
                .unwrap();
            let key_idx = hidden.columns.iter().position(|c| c.name == "key").unwrap();
            let val_idx = hidden
                .columns
                .iter()
                .position(|c| c.name == "value_json")
                .unwrap();
            let place_row = hidden
                .rows
                .iter()
                .find(|row| row[key_idx].as_str() == Some("lastfm.scrobbling_place"))
                .unwrap();
            assert_eq!(place_row[val_idx], Value::Null);

            let shown = store
                .ops_table(
                    &InspectTableParams {
                        db: InspectDb::Server,
                        table: "server_setting".to_owned(),
                        offset: 0,
                        limit: Some(20),
                        order: None,
                        column: None,
                        equals: None,
                    },
                    true,
                )
                .unwrap();
            let shown_place = shown
                .rows
                .iter()
                .find(|row| row[key_idx].as_str() == Some("lastfm.scrobbling_place"))
                .unwrap();
            assert!(
                shown_place[val_idx]
                    .as_str()
                    .is_some_and(|v| v.contains("/srv/private-data"))
            );
        }

        #[test]
        fn rejects_unknown_and_system_table_names() {
            let (store, _) = populated_store();

            for bad in ["sqlite_schema", "sync_plan", "session; DROP TABLE session"] {
                let err = store
                    .ops_table(
                        &InspectTableParams {
                            db: InspectDb::Server,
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
    }
}
