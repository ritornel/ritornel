//! Compile-time binding between SQL `SELECT` column lists and row decoders.
//!
//! Direct calls to [`rusqlite::Row::get`] and [`rusqlite::Row::get_ref`] are
//! disallowed across `ritornel-store` by `clippy.toml`. Multi-column queries
//! declare a [`SelectSpec`] via [`sql_row!`](crate::sql_row!), which generates both the SQL
//! column projection and the sequential decoder from one field list. Single-
//! column queries use [`scalar`], which verifies that the row has exactly one
//! column before decoding it.

use std::fmt;

use rusqlite::types::{FromSql, Type};
use rusqlite::{Connection, OptionalExtension, Params, Row};

/// Returned when a SQLite query produces a different number of columns than
/// the [`SelectSpec`] or [`scalar`] decoder expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ColumnCountMismatch {
    expected: usize,
    actual: usize,
}

impl fmt::Display for ColumnCountMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "expected {} SQL column(s), got {}",
            self.expected, self.actual
        )
    }
}

impl std::error::Error for ColumnCountMismatch {}

/// Sequential column cursor used by [`sql_row!`](crate::sql_row!) decoders.
///
/// Advances strictly in declaration order and exposes no random-access index
/// parameter, preventing positional drift between `SELECT` clauses and Rust
/// decoders.
#[doc(hidden)]
#[derive(Debug)]
pub struct RowCursor<'a, 'stmt> {
    row: &'a Row<'stmt>,
    next: usize,
}

impl<'a, 'stmt> RowCursor<'a, 'stmt> {
    /// Creates a cursor after verifying that `row` has exactly `expected`
    /// columns.
    pub fn new(row: &'a Row<'stmt>, expected: usize) -> rusqlite::Result<Self> {
        let actual = row.as_ref().column_count();
        if actual != expected {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                0,
                Type::Null,
                Box::new(ColumnCountMismatch { expected, actual }),
            ));
        }
        Ok(Self { row, next: 0 })
    }

    /// Reads the next column in declaration order.
    #[expect(
        clippy::disallowed_methods,
        reason = "single column-decode primitive backing sql_row! and SelectSpec"
    )]
    pub fn next_col<T: FromSql>(&mut self) -> rusqlite::Result<T> {
        let index = self.next;
        self.next += 1;
        self.row.get(index)
    }
}

/// The error of a word read from column `index` that names nothing this
/// server knows, such as one a newer server wrote: `what` says where it was
/// read, by its column or field, and its table and row where the reader
/// knows them.
pub fn unknown_word(index: usize, what: impl fmt::Display, word: &str) -> rusqlite::Error {
    let why = format!("{what} holds `{word}`, which this server does not know");
    rusqlite::Error::FromSqlConversionFailure(index, Type::Text, why.into())
}

/// Decodes a single-column row, failing if the query returned more or fewer
/// than one column.
pub fn scalar<T: FromSql>(row: &Row<'_>) -> rusqlite::Result<T> {
    let mut cursor = RowCursor::new(row, 1)?;
    cursor.next_col()
}

/// A SQL `SELECT` projection paired with its row decoder.
///
/// Implement via [`sql_row!`](crate::sql_row!) so [`COLUMNS`](Self::COLUMNS),
/// [`COLUMN_COUNT`](Self::COLUMN_COUNT), and [`decode`](Self::decode) stay
/// locked together by construction.
pub trait SelectSpec: Sized {
    /// Comma-separated SQL select expressions, in the exact order
    /// [`decode`](Self::decode) reads them.
    const COLUMNS: &'static str;

    /// Number of columns selected by [`COLUMNS`](Self::COLUMNS).
    const COLUMN_COUNT: usize;

    /// Decodes one row whose columns match [`COLUMNS`](Self::COLUMNS).
    fn decode(row: &Row<'_>) -> rusqlite::Result<Self>;

    /// Builds `SELECT <COLUMNS> <rest>`.
    fn select_sql(rest: &str) -> String {
        format!("SELECT {} {rest}", Self::COLUMNS)
    }

    /// Runs `SELECT <COLUMNS> <rest>` via the connection's prepared-statement
    /// cache and decodes the single expected row.
    fn query_one<P: Params>(
        connection: &Connection,
        rest: &str,
        params: P,
    ) -> rusqlite::Result<Self> {
        let mut statement = connection.prepare_cached(&Self::select_sql(rest))?;
        statement.query_row(params, Self::decode)
    }

    /// Runs `SELECT <COLUMNS> <rest>` via the connection's prepared-statement
    /// cache and decodes an optional row.
    fn query_optional<P: Params>(
        connection: &Connection,
        rest: &str,
        params: P,
    ) -> rusqlite::Result<Option<Self>> {
        Self::query_one(connection, rest, params).optional()
    }

    /// Runs `SELECT <COLUMNS> <rest>` via the connection's prepared-statement
    /// cache and collects every matching row.
    fn query_all<P: Params>(
        connection: &Connection,
        rest: &str,
        params: P,
    ) -> rusqlite::Result<Vec<Self>> {
        let mut statement = connection.prepare_cached(&Self::select_sql(rest))?;
        let rows = statement.query_map(params, Self::decode)?;
        rows.collect()
    }
}

/// Declares a row struct and its [`SelectSpec`] implementation from a single
/// ordered field list.
///
/// Each field may omit `= "<sql>"` when the SQL column expression matches the
/// Rust field identifier:
///
/// ```
/// use ritornel_store::{SelectSpec, sql_row};
///
/// sql_row! {
///     #[derive(Debug, PartialEq, Eq)]
///     struct ExampleRow {
///         id: i64,
///         active: bool = "ended_at_ms IS NULL",
///     }
/// }
///
/// assert_eq!(ExampleRow::COLUMNS, "id, ended_at_ms IS NULL");
/// assert_eq!(ExampleRow::COLUMN_COUNT, 2);
/// ```
#[macro_export]
macro_rules! sql_row {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            $($body:tt)*
        }
    ) => {
        $crate::sql_row!(@parse
            [$(#[$meta])*] [$vis] [$name]
            []
            $($body)*
        );
    };

    (
        @parse
        [$($meta:tt)*] [$vis:vis] [$name:ident]
        [$($parsed:tt)*]
        $(#[$fmeta:meta])* $fvis:vis $fname:ident : $fty:ty = $expr:expr , $($rest:tt)*
    ) => {
        $crate::sql_row!(@parse
            [$($meta)*] [$vis] [$name]
            [$($parsed)* ($(#[$fmeta])* $fvis $fname : $fty = $expr)]
            $($rest)*
        );
    };
    (
        @parse
        [$($meta:tt)*] [$vis:vis] [$name:ident]
        [$($parsed:tt)*]
        $(#[$fmeta:meta])* $fvis:vis $fname:ident : $fty:ty = $expr:expr
    ) => {
        $crate::sql_row!(@emit
            [$($meta)*] [$vis] [$name]
            [$($parsed)* ($(#[$fmeta])* $fvis $fname : $fty = $expr)]
        );
    };

    (
        @parse
        [$($meta:tt)*] [$vis:vis] [$name:ident]
        [$($parsed:tt)*]
        $(#[$fmeta:meta])* $fvis:vis $fname:ident : $fty:ty , $($rest:tt)*
    ) => {
        $crate::sql_row!(@parse
            [$($meta)*] [$vis] [$name]
            [$($parsed)* ($(#[$fmeta])* $fvis $fname : $fty = stringify!($fname))]
            $($rest)*
        );
    };
    (
        @parse
        [$($meta:tt)*] [$vis:vis] [$name:ident]
        [$($parsed:tt)*]
        $(#[$fmeta:meta])* $fvis:vis $fname:ident : $fty:ty
    ) => {
        $crate::sql_row!(@emit
            [$($meta)*] [$vis] [$name]
            [$($parsed)* ($(#[$fmeta])* $fvis $fname : $fty = stringify!($fname))]
        );
    };

    (
        @parse
        [$($meta:tt)*] [$vis:vis] [$name:ident]
        [$($parsed:tt)*]
    ) => {
        $crate::sql_row!(@emit
            [$($meta)*] [$vis] [$name]
            [$($parsed)*]
        );
    };

    (@join $first:expr $(, $rest:expr)*) => {
        concat!($first $(, ", ", $rest)*)
    };

    (
        @emit
        [$(#[$meta:meta])*] [$vis:vis] [$name:ident]
        [ $( ( $(#[$fmeta:meta])* $fvis:vis $fname:ident : $fty:ty = $expr:expr ) )+ ]
    ) => {
        $(#[$meta])*
        $vis struct $name {
            $(
                $(#[$fmeta])*
                $fvis $fname: $fty,
            )*
        }

        impl $crate::sql_row::SelectSpec for $name {
            const COLUMNS: &'static str = $crate::sql_row!(@join $($expr),+);
            const COLUMN_COUNT: usize = 0usize $( + { let _ = stringify!($fname); 1usize } )+;

            fn decode(row: &$crate::rusqlite::Row<'_>) -> $crate::rusqlite::Result<Self> {
                let mut cursor = $crate::sql_row::RowCursor::new(row, Self::COLUMN_COUNT)?;
                Ok(Self {
                    $( $fname: cursor.next_col()?, )*
                })
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    sql_row! {
        #[derive(Debug, PartialEq, Eq)]
        struct NoteRow {
            id: i64,
            body: String,
            has_tag: bool = "tag IS NOT NULL",
        }
    }

    fn memory_notes() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE note (id INTEGER PRIMARY KEY, body TEXT NOT NULL, tag TEXT) STRICT;
             INSERT INTO note (id, body, tag) VALUES (1, 'first', NULL), (2, 'second', 'rock');",
        )
        .unwrap();
        conn
    }

    #[test]
    fn select_spec_projects_and_decodes_in_declaration_order() {
        let conn = memory_notes();
        assert_eq!(NoteRow::COLUMNS, "id, body, tag IS NOT NULL");
        assert_eq!(NoteRow::COLUMN_COUNT, 3);

        let all = NoteRow::query_all(&conn, "FROM note ORDER BY id", []).unwrap();
        assert_eq!(
            all,
            vec![
                NoteRow {
                    id: 1,
                    body: "first".to_owned(),
                    has_tag: false,
                },
                NoteRow {
                    id: 2,
                    body: "second".to_owned(),
                    has_tag: true,
                },
            ]
        );
        assert_eq!(
            NoteRow::query_optional(&conn, "FROM note WHERE id = ?1", [99]).unwrap(),
            None
        );
    }

    #[test]
    fn select_spec_rejects_mismatched_column_count() {
        let conn = memory_notes();
        let too_few = conn.query_row(
            "SELECT id, body FROM note WHERE id = 1",
            [],
            NoteRow::decode,
        );
        assert!(too_few.is_err(), "{too_few:?}");

        let too_many = conn.query_row(
            "SELECT id, body, tag, 42 FROM note WHERE id = 1",
            [],
            NoteRow::decode,
        );
        assert!(too_many.is_err(), "{too_many:?}");
    }

    #[test]
    fn scalar_rejects_multi_column_rows() {
        let conn = memory_notes();
        let single: i64 = conn
            .query_row("SELECT id FROM note WHERE id = 1", [], scalar)
            .unwrap();
        assert_eq!(single, 1);

        let multi = conn.query_row("SELECT id, body FROM note WHERE id = 1", [], scalar::<i64>);
        assert!(multi.is_err(), "{multi:?}");
    }
}
