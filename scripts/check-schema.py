# Bans production SQL JSON extraction across SQL snapshots and non-test Rust
# source outside the legacy ritornel-engine crate being replaced in v0.2:
#   - json_extract(...) / jsonb_extract(...) (including quoted identifiers)
#   - json_tree(...) / jsonb_tree(...)
#   - json_each(<column>) / jsonb_each(<column>) while allowing bound parameters
#     such as json_each(?1) and json_each(?1, '$.ids')
#   - SQL JSON arrow operators (-> / ->>) against quotes, parameters, or integer
#     indices (e.g. `doc ->> '$.a'`, `doc ->> 0`)

import argparse
import pathlib
import re
import sqlite3
import sys
import tomllib
from collections.abc import Iterator
from typing import NamedTuple

import guardrails_lib as gl

ROOT = pathlib.Path(__file__).resolve().parent.parent

# Legacy v0.1 SQL JSON queries retired during the v0.2 storage rewrite.
LEGACY_SQL_JSON_PATHS = ("crates/ritornel-engine/",)


# Require uppercase SQL keywords (or paired SELECT...FROM / UPDATE...SET) so
# ordinary UI/log copy like "Select a folder -> Library" never false-positives.
SQL_CLAUSE_HINT_RE = re.compile(
    r"(?:\bSELECT\b|\bINSERT\s+(?:OR\s+\w+\s+)?INTO\b|\bUPDATE\s+\w+\s+SET\b|\bDELETE\s+FROM\b|\bCREATE\s+(?:VIRTUAL\s+)?(?:TABLE|INDEX|TRIGGER|VIEW)\b|\bWITH\s+(?:RECURSIVE\s+)?\w+\s+AS\s*\(|\bWHERE\b|\bAS\s+[A-Za-z_])",
    re.DOTALL,
)

JSON_EXTRACT_RE = re.compile(
    r'(?:(?<!\w)|["`\[]\s*)jsonb?_extract(?:["`\]]\s*|\b)\s*\(',
    re.IGNORECASE,
)
JSON_TREE_RE = re.compile(
    r'(?:(?<!\w)|["`\[]\s*)jsonb?_tree(?:["`\]]\s*|\b)\s*\(',
    re.IGNORECASE,
)
JSON_EACH_RE = re.compile(
    r'(?:(?<!\w)|["`\[]\s*)jsonb?_each(?:["`\]]\s*|\b)\s*\(\s*([^,)]+?)(?:\s*,\s*[^)]+)?\s*\)',
    re.IGNORECASE,
)
JSON_DOUBLE_ARROW_RE = re.compile(r"->>")
JSON_SINGLE_ARROW_RE = re.compile(r"(?<!-)->(?!>)")
# Unambiguous JSON path arrow even in bare column fragments without SQL keywords.
JSON_PATH_SINGLE_ARROW_RE = re.compile(r"(?<!-)->(?!>)\s*''")
BOUND_PARAM_RE = re.compile(r"^(?:\?\d*|[:@$][A-Za-z_][A-Za-z0-9_]*)$")

SEARCH_TEXT_SHADOW_TABLES = frozenset({
    "search_text_config",
    "search_text_content",
    "search_text_data",
    "search_text_docsize",
    "search_text_idx",
})
SHADOW_TABLE_DDL_RE = re.compile(
    r"\bCREATE\s+TABLE\s+"
    r"(?:\"search_text_(?:config|content|data|docsize|idx)\""
    r"|'search_text_(?:config|content|data|docsize|idx)'"
    r"|search_text_(?:config|content|data|docsize|idx)\b)\s*\([^;]+;",
    re.IGNORECASE,
)
FTS_TOKENIZE_RE = re.compile(
    r"""\btokenize\s*=\s*(?:'([^']*)'|"([^"]*)"|([A-Za-z0-9_]+))""",
    re.IGNORECASE,
)
VALID_ROLES = frozenset({"durable_immutable", "durable_mutable"})
VALID_LIBRARY_ROLES = frozenset(
    {"durable_immutable", "durable_mutable", "derived_catalog", "derived_history"}
)
VALID_LAYERS = frozenset({"evidence", "decision", "rebuildable", "bookkeeping"})


def _unquote_ident(groups: tuple[str | None, ...]) -> str:
    return next(g for g in groups if g is not None)


class Schema(NamedTuple):
    tables: dict[str, list[str]]
    fts: dict[str, tuple[list[str], str]]
    triggers: dict[str, set[str]]
    autoincrement: bool


def load_schema(path: pathlib.Path, errors: list[str], allow_search_text_shadows: bool = False) -> Schema | None:
    """Execute a SQL schema in memory and read its tables, FTS5 definitions and triggers."""
    sql_text = path.read_text(encoding="utf-8")
    cleaned = SHADOW_TABLE_DDL_RE.sub("", sql_text) if allow_search_text_shadows else sql_text
    conn = sqlite3.connect(":memory:")
    try:
        conn.executescript(cleaned)
        rows = conn.execute("SELECT type, name, tbl_name, sql FROM sqlite_master").fetchall()
        # SQLite makes `sqlite_sequence` for the first AUTOINCREMENT column.
        schema = Schema({}, {}, {}, any(name == "sqlite_sequence" for _, name, _, _ in rows))
        for kind, name, table, ddl in rows:
            if kind == "trigger":
                schema.triggers.setdefault(table, set()).add(name)
            if kind != "table" or name.startswith("sqlite_"):
                continue
            if allow_search_text_shadows and name in SEARCH_TEXT_SHADOW_TABLES:
                continue
            escaped = name.replace('"', '""')
            cols = [row[1] for row in conn.execute(f'PRAGMA table_xinfo("{escaped}")')]
            if allow_search_text_shadows and name == "search_text":
                tok_match = FTS_TOKENIZE_RE.search(ddl or "")
                tok = " ".join(next(g for g in tok_match.groups() if g is not None).split()) if tok_match else ""
                schema.fts[name] = (cols, tok)
            else:
                schema.tables[name] = cols
        return schema
    except sqlite3.Error as exc:
        errors.append(f"schema/{path.name}: failed to load SQL schema in SQLite: {exc}")
        return None
    finally:
        conn.close()


def classified(
    manifest: dict[str, object], db: str, schema: Schema, roles: frozenset[str], errors: list[str]
) -> Iterator[tuple[str, dict[str, object]]]:
    """Check what [library.*] and [server.*] have in common, and yield each table's entry."""
    declared = manifest.get(db)
    if not isinstance(declared, dict):
        errors.append(f"schema/tables.toml: missing [{db}.<table>] entries")
        return
    for missing in sorted(schema.tables.keys() - declared.keys()):
        errors.append(f"schema/tables.toml: {db}.db table '{missing}' is not classified")
    for extra in sorted(declared.keys() - schema.tables.keys()):
        errors.append(f"schema/tables.toml: [{db}.{extra}] does not exist in schema/{db}.sql")
    for name in sorted(schema.tables.keys() & declared.keys()):
        entry = declared[name]
        if not isinstance(entry, dict):
            errors.append(f"schema/tables.toml: [{db}.{name}] must be a table")
            continue
        role = entry.get("role")
        layer = entry.get("layer")
        if role not in roles:
            errors.append(f"schema/tables.toml: [{db}.{name}] invalid role {role!r}")
        if layer not in VALID_LAYERS:
            errors.append(f"schema/tables.toml: [{db}.{name}] invalid layer {layer!r}")
        for bool_field in ("backup", "replica"):
            if not isinstance(entry.get(bool_field), bool):
                errors.append(f"schema/tables.toml: [{db}.{name}] missing bool '{bool_field}'")
        if role == "durable_immutable":
            for trigger in (f"{name}_no_update", f"{name}_no_delete"):
                if trigger not in schema.triggers.get(name, set()):
                    errors.append(
                        f"schema/{db}.sql: durable_immutable table '{name}' is missing trigger '{trigger}'"
                    )
        yield name, entry


def check_tables_manifest(root: pathlib.Path, errors: list[str]) -> None:
    server_sql = root / "schema" / "server.sql"
    library_sql = root / "schema" / "library.sql"
    manifest_path = root / "schema" / "tables.toml"

    if library_sql.exists():
        library = load_schema(library_sql, errors, allow_search_text_shadows=True)
        if library is None:
            return
        for tbl, cols in sorted(library.tables.items()):
            for col in cols:
                if col.startswith("secret_"):
                    errors.append(
                        f"schema/library.sql: secret column {tbl}.{col} is forbidden in library.db"
                    )

    if not server_sql.exists():
        return

    server = load_schema(server_sql, errors)
    if server is None:
        return
    if server.autoincrement:
        errors.append("schema/server.sql: AUTOINCREMENT is forbidden in server.db")

    if not manifest_path.exists():
        errors.append("schema/tables.toml: missing table classification manifest for schema/server.sql")
        return

    try:
        manifest = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
    except tomllib.TOMLDecodeError as exc:
        errors.append(f"schema/tables.toml: invalid TOML: {exc}")
        return

    if library_sql.exists():
        for name, entry in classified(manifest, "library", library, VALID_LIBRARY_ROLES, errors):
            role = entry.get("role")
            expected_backup = isinstance(role, str) and role.startswith("durable")
            if entry.get("backup") is not expected_backup:
                errors.append(
                    f"schema/tables.toml: [library.{name}] backup={entry.get('backup')!r} "
                    f"must equal {expected_backup!r} for role {role!r}"
                )
        lib_declared = manifest.get("library")
        if isinstance(lib_declared, dict):
            replica_sql = root / "schema" / "replica.sql"
            if replica_sql.exists():
                replica = load_schema(replica_sql, errors, allow_search_text_shadows=True) or Schema({}, {}, {}, False)
                if replica.autoincrement:
                    errors.append("schema/replica.sql: AUTOINCREMENT is forbidden in replica")
                expected_rep = {
                    n
                    for n, e in lib_declared.items()
                    if isinstance(e, dict) and e.get("replica") is True and n != "search_text"
                }
                actual_rep = set(replica.tables)
                for missing in sorted(expected_rep - actual_rep):
                    errors.append(
                        f"schema/replica.sql: missing replica=true table '{missing}'"
                    )
                for extra in sorted(actual_rep - expected_rep):
                    errors.append(
                        f"schema/replica.sql: table '{extra}' is not marked replica=true"
                    )
                for name in sorted(actual_rep & set(library.tables)):
                    extra_cols = set(replica.tables[name]) - set(library.tables[name])
                    if extra_cols:
                        errors.append(
                            f"schema/replica.sql: {name} has unknown columns {sorted(extra_cols)}"
                        )
                    entry = lib_declared.get(name)
                    if isinstance(entry, dict) and entry.get("replica") is True:
                        allowed = entry.get("replica_columns")
                        if not isinstance(allowed, list) or not allowed or not all(isinstance(c, str) for c in allowed):
                            errors.append(
                                f"schema/tables.toml: [library.{name}] replica_columns must be a non-empty string list"
                            )
                            continue
                        allowed_set = set(allowed)
                        rep_set = set(replica.tables[name])
                        if not allowed_set <= set(library.tables[name]):
                            errors.append(
                                f"schema/tables.toml: [library.{name}] replica_columns has unknown columns "
                                f"{sorted(allowed_set - set(library.tables[name]))}"
                            )
                        if rep_set != allowed_set:
                            errors.append(
                                f"schema/replica.sql: {name} columns mismatch replica_columns "
                                f"(extra={sorted(rep_set - allowed_set)}, missing={sorted(allowed_set - rep_set)})"
                            )
                lib_search = library.fts.get("search_text")
                rep_search = replica.fts.get("search_text")
                if (rep_search is not None) != (lib_search is not None):
                    errors.append("schema/replica.sql: search_text FTS5 disagrees with library.sql")
                elif lib_search is not None and rep_search is not None:
                    lib_cols, lib_tok = lib_search
                    rep_cols, rep_tok = rep_search
                    if rep_cols != lib_cols:
                        errors.append(
                            f"schema/replica.sql: search_text columns mismatch library.sql "
                            f"(replica={rep_cols}, library={lib_cols})"
                        )
                    if rep_tok != lib_tok:
                        errors.append(
                            f"schema/replica.sql: search_text tokenizer mismatch library.sql "
                            f"(replica={rep_tok!r}, library={lib_tok!r})"
                        )
                    tok_args = rep_tok.lower().split()
                    if not tok_args or tok_args[0] != "trigram":
                        errors.append(
                            f"schema/replica.sql: search_text must use trigram tokenizer, "
                            f"got {rep_tok!r}"
                        )

    for name, entry in classified(manifest, "server", server, VALID_ROLES, errors):
        secret_cols = entry.get("secret_columns")
        public_cols = entry.get("ops_public_columns")
        redacted_cols = entry.get("path_redacted_columns")
        if not all(isinstance(v, list) and all(isinstance(s, str) for s in v) for v in (secret_cols, public_cols, redacted_cols)):
            errors.append(
                f"schema/tables.toml: [server.{name}] secret_columns, ops_public_columns, and path_redacted_columns must be string lists"
            )
            continue

        if not public_cols:
            errors.append(f"schema/tables.toml: [server.{name}] ops_public_columns must be non-empty")

        secret_set = set(secret_cols)
        public_set = set(public_cols)
        redacted_set = set(redacted_cols)
        actual_cols = set(server.tables[name])

        for col in sorted(secret_set):
            if not col.startswith("secret_"):
                errors.append(f"schema/tables.toml: [server.{name}] secret column '{col}' must start with secret_")
        for col in sorted(public_set):
            if col.startswith("secret_"):
                errors.append(f"schema/tables.toml: [server.{name}] secret column '{col}' must not appear in ops_public_columns")
        overlap = secret_set & public_set
        if overlap:
            errors.append(f"schema/tables.toml: [server.{name}] columns in both secret_columns and ops_public_columns: {sorted(overlap)}")
        bad_redacted = redacted_set - public_set
        if bad_redacted:
            errors.append(f"schema/tables.toml: [server.{name}] path_redacted_columns not in ops_public_columns: {sorted(bad_redacted)}")

        union_cols = secret_set | public_set
        if union_cols != actual_cols:
            missing_cols = sorted(actual_cols - union_cols)
            extra_cols = sorted(union_cols - actual_cols)
            errors.append(
                f"schema/tables.toml: [server.{name}] columns mismatch schema/server.sql "
                f"(missing={missing_cols}, extra={extra_cols})"
            )


def check_sql_fragment(raw_sql: str, location: str, errors: list[str], check_single_arrow: bool) -> None:
    cleaned = gl.bare_sql(raw_sql)
    if JSON_EXTRACT_RE.search(cleaned):
        errors.append(f"{location}: forbidden SQL json_extract()/jsonb_extract() in production query")
    if JSON_TREE_RE.search(cleaned):
        errors.append(f"{location}: forbidden SQL json_tree()/jsonb_tree() in production query")
    if JSON_DOUBLE_ARROW_RE.search(cleaned):
        errors.append(f"{location}: forbidden SQL JSON arrow operator (->>) in production query")
    elif JSON_PATH_SINGLE_ARROW_RE.search(cleaned) or (check_single_arrow and JSON_SINGLE_ARROW_RE.search(cleaned)):
        errors.append(f"{location}: forbidden SQL JSON arrow operator (->) in production query")
    for m in JSON_EACH_RE.finditer(cleaned):
        first_arg = m.group(1).strip()
        if not BOUND_PARAM_RE.match(first_arg):
            errors.append(
                f"{location}: forbidden json_each({first_arg}) on table column/expression "
                f"(only bound parameters like json_each(?1) are allowed)"
            )


def main() -> None:
    parser = argparse.ArgumentParser(description="Enforce production SQL JSON extraction ban")
    parser.add_argument("--root", type=pathlib.Path, default=ROOT)
    args = parser.parse_args()

    root = args.root.resolve()
    errors: list[str] = []

    for p in sorted(root.rglob("*.sql")):
        if "target" in p.parts:
            continue
        rel = p.relative_to(root).as_posix()
        if rel.startswith(LEGACY_SQL_JSON_PATHS):
            continue
        check_sql_fragment(p.read_text(encoding="utf-8"), rel, errors, check_single_arrow=True)

    for p in sorted(root.rglob("*.rs")):
        if "target" in p.parts:
            continue
        rel = p.relative_to(root)
        posix = rel.as_posix()
        if posix.startswith(LEGACY_SQL_JSON_PATHS):
            continue
        if gl.is_excluded_test_file(rel):
            continue
        for start_line, lit in gl.scan_rust(p.read_text(encoding="utf-8").splitlines()).literals:
            # Always check explicit SQLite JSON functions and `->>` (including column fragments);
            # gate single `->` on SQL clause hints to avoid matching log arrows.
            check_single_arrow = SQL_CLAUSE_HINT_RE.search(lit) is not None
            check_sql_fragment(lit, f"{posix}:{start_line}", errors, check_single_arrow=check_single_arrow)

    check_tables_manifest(root, errors)

    if errors:
        for e in errors:
            print(f"error: {e}", file=sys.stderr)
        sys.exit(1)

    print("Schema checks: ok (SQL JSON ban and tables.toml manifest clean).")


if __name__ == "__main__":
    main()
