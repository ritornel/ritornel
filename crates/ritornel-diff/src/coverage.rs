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
}

impl Coverage {
    pub(super) fn start(db: &mut Connection, schema: &'static str) -> Result<Self> {
        let fields = db
            .prepare(
                "SELECT t.name,c.name FROM pragma_table_list t
            JOIN pragma_table_xinfo(t.name,?1) c WHERE t.schema=?1
            AND t.type IN ('table','virtual','shadow')
            AND (t.name NOT GLOB 'sqlite_*' OR t.name='sqlite_sequence') AND c.hidden<>1",
            )?
            .query_map([schema], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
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
        Ok(Self { fields, read })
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
        let mut fields = self
            .read
            .lock()
            .map_err(|_| "column accounting interrupted")?;
        for col in columns.split_whitespace() {
            let field = (table.to_owned(), col.to_owned());
            if !self.fields.contains(&field) {
                return Err(format!("missing source column {table}.{col}").into());
            }
            fields.insert(field);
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
        let mut counts = BTreeMap::new();
        for field in &self.fields {
            if read.contains(field) {
                continue;
            }
            let (table, col) = field;
            let discarded = discards
                .iter()
                .chain(INTERNAL)
                .any(|(t, cs)| *t == table && cs.split_whitespace().any(|c| c == col));
            if discarded {
                let count = match counts.get(table) {
                    Some(count) => *count,
                    None => {
                        let count =
                            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| {
                                r.get::<_, i64>(0)
                            })?;
                        counts.insert(table, count);
                        count
                    }
                };
                report
                    .ledger
                    .insert(format!("{name}.{table}.{col} discarded"), count);
            } else {
                report
                    .checks
                    .insert(format!("{name}.{table}.{col} unaccounted"), false);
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
