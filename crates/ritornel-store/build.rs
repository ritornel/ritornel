//! Compiles `schema/tables.toml` into static `SERVER_TABLES` and
//! `LIBRARY_TABLES` metadata for `ritornel-store`'s `SQLITE_DENY` ops
//! authorizer, fixed-template `ops.table`, and catalog projection authorizer.
//!
//! `scripts/check-schema.py` validates the manifest against `schema/server.sql`
//! and `schema/library.sql`; this only reads it.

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

fn layer_variant(section: &str, name: &str, entry: &toml::Table) -> Result<&'static str, String> {
    match entry.get("layer").and_then(toml::Value::as_str) {
        Some("evidence") => Ok("Evidence"),
        Some("decision") => Ok("Decision"),
        Some("rebuildable") => Ok("Rebuildable"),
        Some("bookkeeping") => Ok("Bookkeeping"),
        other => Err(format!("[{section}.{name}] unknown layer {other:?}")),
    }
}

fn library_role_variant(name: &str, entry: &toml::Table) -> Result<&'static str, String> {
    match entry.get("role").and_then(toml::Value::as_str) {
        Some("durable_immutable") => Ok("DurableImmutable"),
        Some("durable_mutable") => Ok("DurableMutable"),
        Some("derived_catalog") => Ok("DerivedCatalog"),
        Some("derived_history") => Ok("DerivedHistory"),
        other => Err(format!("[library.{name}] unknown role {other:?}")),
    }
}

fn backup_flag(section: &str, name: &str, entry: &toml::Table) -> Result<bool, String> {
    entry
        .get("backup")
        .and_then(toml::Value::as_bool)
        .ok_or_else(|| format!("[{section}.{name}] missing bool backup"))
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
        let layer = layer_variant("server", name, entry)?;
        let backup = backup_flag("server", name, entry)?;
        out.push_str(&format!(
            "    TableManifest {{ name: {name:?}, layer: ritornel_contract::TableLayer::{layer}, \
             backup: {backup}, secret_columns: &{:?}, ops_public_columns: &{:?}, \
             path_redacted_columns: &{:?} }},\n",
            strings(entry, "secret_columns")?,
            strings(entry, "ops_public_columns")?,
            strings(entry, "path_redacted_columns")?,
        ));
    }
    out.push_str("];\n\n");

    let library = manifest
        .get("library")
        .and_then(toml::Value::as_table)
        .ok_or("schema/tables.toml declared no [library.<table>] sections")?;
    let mut lib_entries: Vec<_> = library.iter().collect();
    lib_entries.sort_by_key(|(a, _)| *a);
    out.push_str("pub const LIBRARY_TABLES: &[LibraryTableManifest] = &[\n");
    for (name, entry) in lib_entries {
        let entry = entry
            .as_table()
            .ok_or_else(|| format!("[library.{name}] is not a table"))?;
        let role = library_role_variant(name, entry)?;
        let layer = layer_variant("library", name, entry)?;
        let backup = backup_flag("library", name, entry)?;
        out.push_str(&format!(
            "    LibraryTableManifest {{ name: {name:?}, role: LibraryTableRole::{role}, \
             layer: ritornel_contract::TableLayer::{layer}, backup: {backup} }},\n",
        ));
    }
    out.push_str("];\n");
    fs::write(
        PathBuf::from(env::var("OUT_DIR")?).join("tables_manifest.rs"),
        out,
    )?;
    Ok(())
}
