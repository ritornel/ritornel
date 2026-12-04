//! Compiles `schema/tables.toml` into static `SERVER_TABLES` metadata for
//! `ritornel-store`'s `SQLITE_DENY` ops authorizer and fixed-template `ops.table`.
//!
//! Uses a minimal built-in parser for `schema/tables.toml` instead of pulling
//! in a `toml` build-dependency (keeping the workspace dependency count flat);
//! `scripts/check-schema.py` validates the full manifest with Python's `tomllib`.

use std::error::Error;
use std::{env, fs, path::PathBuf};

#[derive(Default)]
struct Entry {
    name: String,
    layer: String,
    secret_columns: Vec<String>,
    ops_public_columns: Vec<String>,
    path_redacted_columns: Vec<String>,
}

fn unquote(raw: &str) -> Result<String, String> {
    raw.trim()
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .map(str::to_owned)
        .ok_or_else(|| format!("expected quoted TOML string: {raw}"))
}

fn parse_list(raw: &str) -> Result<Vec<String>, String> {
    let inner = raw
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| format!("expected TOML array: {raw}"))?
        .trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    inner
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(unquote)
        .collect()
}

fn parse_server_tables(content: &str) -> Result<Vec<Entry>, String> {
    let (mut tables, mut cur, mut in_server) = (Vec::new(), None::<Entry>, false);
    let (mut pending_key, mut pending_val) = (None::<String>, String::new());

    for raw in content.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(key) = pending_key.clone() {
            pending_val.push(' ');
            pending_val.push_str(line);
            if line.ends_with(']') {
                let entry = cur.as_mut().ok_or("key before section header")?;
                apply(entry, &key, &pending_val)?;
                pending_key = None;
                pending_val.clear();
            }
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if let Some(e) = cur.take() {
                tables.push(e);
            }
            in_server = sec.starts_with("server.");
            if let Some(name) = sec.strip_prefix("server.") {
                cur = Some(Entry {
                    name: name.to_owned(),
                    ..Entry::default()
                });
            }
            continue;
        }
        if !in_server {
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| format!("expected key = value: {line}"))?;
        let (k, v) = (k.trim(), v.trim());
        if v.starts_with('[') && !v.ends_with(']') {
            pending_key = Some(k.to_owned());
            pending_val = v.to_owned();
            continue;
        }
        apply(cur.as_mut().ok_or("key before section header")?, k, v)?;
    }
    if let Some(e) = cur {
        tables.push(e);
    }
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(tables)
}

fn apply(e: &mut Entry, k: &str, v: &str) -> Result<(), String> {
    match k {
        "role" => {
            let role = unquote(v)?;
            if !matches!(role.as_str(), "durable_immutable" | "durable_mutable") {
                return Err(format!("unknown role {role:?}"));
            }
        }
        "layer" => e.layer = unquote(v)?,
        "backup" | "replica" => {
            v.parse::<bool>().map_err(|_| format!("bad bool: {v}"))?;
        }
        "secret_columns" => e.secret_columns = parse_list(v)?,
        "ops_public_columns" => e.ops_public_columns = parse_list(v)?,
        "path_redacted_columns" => e.path_redacted_columns = parse_list(v)?,
        other => return Err(format!("unknown key in tables.toml: {other}")),
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let toml_path = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?).join("../../schema/tables.toml");
    println!("cargo:rerun-if-changed={}", toml_path.display());

    let tables = parse_server_tables(&fs::read_to_string(&toml_path)?)?;
    if tables.is_empty() {
        return Err("schema/tables.toml declared no [server.<table>] sections".into());
    }
    let mut out = String::from("pub const SERVER_TABLES: &[TableManifest] = &[\n");
    for e in &tables {
        if e.ops_public_columns.is_empty()
            || e.secret_columns
                .iter()
                .any(|c| !c.starts_with("secret_") || e.ops_public_columns.contains(c))
            || e.ops_public_columns
                .iter()
                .any(|c| c.starts_with("secret_"))
        {
            return Err(format!("invalid secret/public column split for server.{}", e.name).into());
        }
        let layer = match e.layer.as_str() {
            "evidence" => "ritornel_contract::TableLayer::Evidence",
            "decision" => "ritornel_contract::TableLayer::Decision",
            "rebuildable" => "ritornel_contract::TableLayer::Rebuildable",
            "bookkeeping" => "ritornel_contract::TableLayer::Bookkeeping",
            other => return Err(format!("unknown layer {other:?}").into()),
        };
        out.push_str(&format!(
            "    TableManifest {{ name: {:?}, layer: {layer}, secret_columns: &{:?}, ops_public_columns: &{:?}, path_redacted_columns: &{:?} }},\n",
            e.name, e.secret_columns, e.ops_public_columns, e.path_redacted_columns,
        ));
    }
    out.push_str("];\n");
    fs::write(
        PathBuf::from(env::var("OUT_DIR")?).join("tables_manifest.rs"),
        out,
    )?;
    Ok(())
}
