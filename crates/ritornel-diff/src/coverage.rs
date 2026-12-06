//! SQLite identifies the source columns read while it compiles each projection. Compare
//! that set with the input inventory, so even an empty unknown table or column fails.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

use crate::{Report, Result};

type Fields = BTreeSet<(String, String)>;

pub(super) struct Coverage {
    read: Arc<Mutex<Fields>>,
    fields: Fields,
    schema: &'static str,
}

impl Coverage {
    pub(super) fn start(db: &mut Connection, schema: &'static str) -> Result<Self> {
        let fields = crate::database::fields(db, schema)?;
        let read = Arc::new(Mutex::new(Fields::new()));
        let captured = Arc::clone(&read);
        db.authorizer(Some(move |ctx: AuthContext<'_>| {
            if ctx.database_name == Some(schema)
                && let AuthAction::Read {
                    table_name,
                    column_name,
                } = ctx.action
            {
                let Ok(mut fields) = captured.lock() else {
                    return Authorization::Deny;
                };
                fields.insert((table_name.into(), column_name.into()));
            }
            Authorization::Allow
        }))?;
        Ok(Self {
            fields,
            read,
            schema,
        })
    }

    pub(super) fn require_fields(&self, table: &str, columns: &str) -> Result<()> {
        for col in columns.split_whitespace() {
            if !self.fields.contains(&(table.into(), col.into())) {
                return Err(format!("missing source column {table}.{col}").into());
            }
        }
        Ok(())
    }

    /// A server-only comparison has no library output. Record exactly which fields travel
    /// across that boundary; hub parity additionally checks their values at the destination.
    pub(super) fn transferred(
        &self,
        table: &str,
        columns: &str,
        destination: &str,
        rows: i64,
        report: &mut Report,
    ) -> Result<()> {
        self.require_fields(table, columns)?;
        let mut fields = self
            .read
            .lock()
            .map_err(|_| "column accounting interrupted")?;
        for col in columns.split_whitespace() {
            fields.insert((table.into(), col.into()));
            report
                .ledger
                .insert(format!("server.{table}.{col} to {destination}"), rows);
        }
        Ok(())
    }

    pub(super) fn finish(
        self,
        db: &Connection,
        name: &str,
        discards: &[(&str, &str)],
        report: &mut Report,
    ) -> Result<()> {
        let read = self
            .read
            .lock()
            .map_err(|_| "column accounting interrupted")?
            .clone();
        let mut discarded = BTreeMap::<_, Vec<_>>::new();
        for (table, col) in self.fields.difference(&read) {
            if discards
                .iter()
                .chain(INTERNAL)
                .any(|(t, cs)| *t == table && cs.split_whitespace().any(|c| c == col))
            {
                discarded.entry(table).or_default().push(col);
            } else {
                report
                    .checks
                    .insert(format!("{name}.{table}.{col} unaccounted"), false);
            }
        }
        for (table, columns) in discarded {
            let from = format!(r#""{}"."{table}""#, self.schema);
            let total = self.fields.iter().filter(|(t, _)| t == table).count();
            if columns.len() == total {
                report.count(db, &format!("{name}.{table} discarded"), &from)?;
            } else {
                let sql = format!("SELECT count(*) FROM {from}");
                let count = db.query_row(&sql, [], |r| r.get(0))?;
                for col in columns {
                    report
                        .ledger
                        .insert(format!("{name}.{table}.{col} discarded"), count);
                }
            }
        }
        Ok(())
    }
}

// FTS5 rebuilds its physical index. Its rowids and all indexed text are compared separately.
const INTERNAL: &[(&str, &str)] = &[
    ("search_text_data", "id block"),
    ("search_text_idx", "segid term pgno"),
    ("search_text_content", "id c0 c1 c2"),
    ("search_text_docsize", "id sz"),
    ("search_text_config", "k v"),
    ("sqlite_sequence", "name seq"),
];
