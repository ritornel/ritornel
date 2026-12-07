//! Compare multisets of typed rows; only keys and fixed-size hashes survive each SQLite step.

use std::collections::BTreeSet;
use std::fmt;

use rusqlite::{Connection, types::ValueRef};
use serde::Serialize;

use crate::{Report, Result};

pub(crate) struct Layout {
    pub(crate) columns: Vec<String>,
    pub(crate) key: Vec<usize>,
}

impl Layout {
    pub(crate) fn new(db: &Connection, table: &str) -> Result<Self> {
        let mut stmt = db.prepare("SELECT name, pk FROM pragma_table_info(?1) ORDER BY cid")?;
        let rows = stmt.query_map([table], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?))
        })?;
        let mut columns = Vec::new();
        let mut key = Vec::new();
        for row in rows {
            let (name, pk) = row?;
            if pk > 0 {
                key.push((pk, columns.len()));
            }
            columns.push(name);
        }
        if table == "search_text" {
            key.push((1, columns.len()));
            columns.push("rowid".into());
        }
        if key.is_empty() {
            return Err(format!("missing primary key for {table}").into());
        }
        key.sort_unstable();
        Ok(Self {
            columns,
            key: key.into_iter().map(|(_, index)| index).collect(),
        })
    }

    pub(crate) fn select(&self, from: &str) -> String {
        format!("SELECT {} FROM {from}", self.columns.join(", "))
    }
}

fn encode(hash: &mut blake3::Hasher, value: ValueRef<'_>) {
    match value {
        ValueRef::Null => {
            hash.update(&[0]);
        }
        ValueRef::Integer(n) => {
            hash.update(&[1]);
            hash.update(&n.to_be_bytes());
        }
        ValueRef::Real(n) => {
            hash.update(&[2]);
            hash.update(&n.to_bits().to_be_bytes());
        }
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            let tag = if matches!(value, ValueRef::Text(_)) {
                3
            } else {
                4
            };
            hash.update(&[tag]);
            hash.update(&(bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(untagged)]
enum KeyPart {
    Integer(i64),
    Digest(String),
}

#[derive(Ord, PartialOrd, Eq, PartialEq)]
struct Entry {
    key: Vec<KeyPart>,
    hash: [u8; 32],
}

#[derive(Debug, Serialize)]
struct Summary {
    rows: usize,
    digest: String,
}

fn snapshot(db: &Connection, sql: &str, key: &[usize]) -> Result<(Summary, Vec<Entry>)> {
    let mut stmt = db.prepare(sql)?;
    let width = stmt.column_count();
    let mut rows = stmt.query([])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        let mut hash = blake3::Hasher::new();
        for col in 0..width {
            encode(&mut hash, row.get_ref(col)?);
        }
        let key = key
            .iter()
            .map(|&col| {
                Ok(match row.get_ref(col)? {
                    ValueRef::Integer(n) => KeyPart::Integer(n),
                    value => {
                        let mut hash = blake3::Hasher::new();
                        encode(&mut hash, value);
                        KeyPart::Digest(hash.finalize().to_hex().to_string())
                    }
                })
            })
            .collect::<rusqlite::Result<_>>()?;
        entries.push(Entry {
            key,
            hash: *hash.finalize().as_bytes(),
        });
    }
    entries.sort_unstable();
    let mut hash = blake3::Hasher::new();
    for entry in &entries {
        hash.update(&entry.hash);
    }
    Ok((
        Summary {
            rows: entries.len(),
            digest: hash.finalize().to_hex().to_string(),
        },
        entries,
    ))
}

#[derive(Debug, Serialize)]
pub(crate) struct Comparison {
    table: String,
    expected: Summary,
    actual: Summary,
    /// How many keys differ; `mismatched_keys` holds the first twenty.
    mismatches: usize,
    mismatched_keys: BTreeSet<Vec<KeyPart>>,
}

impl Comparison {
    pub(crate) fn matches(&self) -> bool {
        self.expected.digest == self.actual.digest && self.expected.rows == self.actual.rows
    }
}

impl Report {
    /// Drift: a mismatch fails the run until someone signs it off.
    pub(crate) fn compare(
        &mut self,
        table: String,
        expected: (&Connection, &str),
        actual: (&Connection, &str),
        key: &[usize],
    ) -> Result<()> {
        let comparison = comparison(table, expected, actual, key)?;
        self.comparisons.push(comparison);
        Ok(())
    }

    /// A check that compares rows: a mismatch fails it, and its keys go in `failures`.
    pub(crate) fn require(
        &mut self,
        name: String,
        expected: (&Connection, &str),
        actual: (&Connection, &str),
        key: &[usize],
    ) -> Result<()> {
        let comparison = comparison(name.clone(), expected, actual, key)?;
        self.checks.insert(name, comparison.matches());
        if !comparison.matches() {
            self.failures.push(comparison);
        }
        Ok(())
    }
}

fn comparison(
    table: String,
    expected: (&Connection, &str),
    actual: (&Connection, &str),
    key: &[usize],
) -> Result<Comparison> {
    let read = |(db, sql)| {
        snapshot(db, sql, key).map_err(|error| format!("unable to compare {table}: {error}"))
    };
    let (expected, left) = read(expected)?;
    let (actual, right) = read(actual)?;
    let mut mismatched_keys = BTreeSet::new();
    let (mut left, mut right) = (left.iter().peekable(), right.iter().peekable());
    loop {
        let entry = match (left.peek(), right.peek()) {
            (Some(a), Some(b)) if a == b => {
                left.next();
                right.next();
                continue;
            }
            (Some(a), Some(b)) if a < b => left.next(),
            (Some(_), Some(_)) | (None, Some(_)) => right.next(),
            (Some(_), None) => left.next(),
            (None, None) => break,
        };
        if let Some(entry) = entry {
            mismatched_keys.insert(&entry.key);
        }
    }
    Ok(Comparison {
        table,
        expected,
        actual,
        mismatches: mismatched_keys.len(),
        mismatched_keys: mismatched_keys.into_iter().take(20).cloned().collect(),
    })
}

impl fmt::Display for Comparison {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} rows {}",
            self.table, self.expected.rows, self.expected.digest
        )?;
        if !self.matches() {
            write!(
                f,
                " -> {} rows {}, {} mismatched keys, first {:?}",
                self.actual.rows, self.actual.digest, self.mismatches, self.mismatched_keys
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_distinguishes_sqlite_storage_classes() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let mut digests = BTreeSet::new();
        for value in ["1", "1.0", "'1'", "x'31'", "NULL"] {
            let (summary, _) = snapshot(&db, &format!("SELECT {value}"), &[])?;
            assert!(digests.insert(summary.digest), "{value}");
        }
        Ok(())
    }

    #[test]
    fn digest_preserves_field_boundaries() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let hash = |sql| snapshot(&db, sql, &[]).map(|(s, _)| s.digest);
        assert_ne!(hash("SELECT 'ab','c'")?, hash("SELECT 'a','bc'")?);
        Ok(())
    }

    #[test]
    fn counts_every_mismatched_key_but_samples_twenty() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let rows = |n| {
            format!(
                "WITH RECURSIVE k(v) AS (SELECT 1 UNION ALL SELECT v+1 FROM k WHERE v<25)
                SELECT v,{n} FROM k"
            )
        };
        let diff = comparison("t".into(), (&db, &rows(0)), (&db, &rows(1)), &[0])?;
        assert_eq!((diff.mismatches, diff.mismatched_keys.len()), (25, 20));
        Ok(())
    }

    #[test]
    fn digest_preserves_row_multiplicity() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let (single, _) = snapshot(&db, "SELECT 1", &[0])?;
        let (twice, _) = snapshot(&db, "SELECT 1 UNION ALL SELECT 1", &[0])?;
        assert_eq!(twice.rows, 2);
        assert_ne!(single.digest, twice.digest);
        Ok(())
    }
}
