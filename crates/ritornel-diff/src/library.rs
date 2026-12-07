//! Read rebuilt library tables by meaning, so a rebuild may allocate credit IDs afresh and
//! order a claim collection differently.

use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;

use crate::{Layout, Result};

/// A claim collection has no ordering. Keep each member's type, content and multiplicity.
pub(super) fn register_comparison_functions(db: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_DIRECTONLY;
    db.create_scalar_function("ordered_claims", 1, flags, |ctx| {
        let json = ctx.get_raw(0).as_str()?;
        let mut claims: Vec<&serde_json::value::RawValue> = serde_json::from_str(json)
            .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
        claims.sort_unstable_by_key(|claim| claim.get());
        serde_json::to_string(&claims).map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))
    })
}

/// Select a derived table with each artist credit replaced by its names, in order.
pub(super) fn projection(table: &str, layout: &mut Layout) -> Result<String> {
    let credit = |id: &str| {
        format!(
            "(SELECT json_group_array(json_array(n.position,n.artist_id,
        n.credited_name,n.join_phrase) ORDER BY n.position) FROM artist_credit_name n
        WHERE n.artist_credit_id=t.{id})"
        )
    };
    let mut columns = Vec::new();
    for (i, col) in layout.columns.iter().enumerate() {
        let expression = match (table, col.as_str()) {
            ("source_item_facts", "claims_json") => "ordered_claims(t.claims_json)".into(),
            ("artist_credit", "id") | ("artist_credit_name", "artist_credit_id") => credit(col),
            ("artist_credit_name", "id") => {
                let parent = layout
                    .columns
                    .iter()
                    .position(|c| c == "artist_credit_id")
                    .ok_or("missing credit ID")?;
                layout.key = vec![parent, i];
                "t.position".into()
            }
            (_, "display_artist_credit_id") => format!("iif(t.{col} IS NULL,NULL,{})", credit(col)),
            _ => format!("t.{col}"),
        };
        columns.push(expression);
    }
    Ok(format!("SELECT {} FROM {table} t", columns.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_claims_ignores_order_but_keeps_multiplicity() -> Result<()> {
        let db = Connection::open_in_memory()?;
        register_comparison_functions(&db)?;
        let ordered = |json: &str| -> rusqlite::Result<String> {
            db.query_row("SELECT ordered_claims(?1)", [json], |r| r.get(0))
        };
        assert_eq!(ordered(r#"[{"b":1},"a"]"#)?, ordered(r#"["a",{"b":1}]"#)?);
        assert_ne!(ordered(r#"["a","a"]"#)?, ordered(r#"["a"]"#)?);
        assert_ne!(ordered("[1]")?, ordered(r#"["1"]"#)?);
        Ok(())
    }
}
