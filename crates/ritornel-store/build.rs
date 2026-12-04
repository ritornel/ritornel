//! Compiles `schema/tables.toml` into static `SERVER_TABLES` metadata for
//! `ritornel-store`'s `SQLITE_DENY` ops authorizer and fixed-template `ops.table`.
//!
//! `scripts/check-schema.py` validates the manifest against `schema/server.sql`
//! (roles, layers, the secret/public column split); this only reads it.

use std::error::Error;
use std::{env, fs, path::PathBuf};

fn strings(entry: &toml::Table, key: &str) -> Result<Vec<String>, String> {
    entry
        .get(key)
        .and_then(toml::Value::as_array)
        .ok_or_else(|| format!("missing string list {key}"))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("non-string in {key}"))
        })
        .collect()
}

fn main() -> Result<(), Box<dyn Error>> {
    let toml_path = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?).join("../../schema/tables.toml");
    println!("cargo:rerun-if-changed={}", toml_path.display());

    let manifest: toml::Table = fs::read_to_string(&toml_path)?.parse()?;
    let server = manifest
        .get("server")
        .and_then(toml::Value::as_table)
        .ok_or("schema/tables.toml declared no [server.<table>] sections")?;
    let mut entries: Vec<_> = server.iter().collect();
    entries.sort_by_key(|(a, _)| *a);
    let mut out = String::from("pub const SERVER_TABLES: &[TableManifest] = &[\n");
    for (name, entry) in entries {
        let entry = entry
            .as_table()
            .ok_or_else(|| format!("[server.{name}] is not a table"))?;
        let layer = match entry.get("layer").and_then(toml::Value::as_str) {
            Some("evidence") => "Evidence",
            Some("decision") => "Decision",
            Some("rebuildable") => "Rebuildable",
            Some("bookkeeping") => "Bookkeeping",
            other => return Err(format!("[server.{name}] unknown layer {other:?}").into()),
        };
        out.push_str(&format!(
            "    TableManifest {{ name: {name:?}, layer: ritornel_contract::TableLayer::{layer}, secret_columns: &{:?}, ops_public_columns: &{:?}, path_redacted_columns: &{:?} }},\n",
            strings(entry, "secret_columns")?,
            strings(entry, "ops_public_columns")?,
            strings(entry, "path_redacted_columns")?,
        ));
    }
    out.push_str("];\n");
    fs::write(
        PathBuf::from(env::var("OUT_DIR")?).join("tables_manifest.rs"),
        out,
    )?;
    Ok(())
}
