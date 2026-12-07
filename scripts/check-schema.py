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

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import guardrails_lib as gl

ROOT = pathlib.Path(__file__).resolve().parent.parent

# Legacy v0.1 SQL JSON queries retired during the v0.2 storage rewrite, and the
# two frozen in-place migrations, which `ritornel-migrate` runs only on a copy of
# a v0.1 library, that read JSON in SQL.
LEGACY_SQL_JSON_PATHS = (
    "crates/ritornel-engine/",
    "crates/ritornel-migrate/migrations/library/0005_artist_keys.sql",
    "crates/ritornel-migrate/migrations/library/0015_member_anchored_identity_and_curation_decision.sql",
)


def legacy(rel: str) -> bool:
    """An entry ending in `/` exempts the folder; any other, that file alone."""
    return any(
        rel.startswith(path) if path.endswith("/") else rel == path for path in LEGACY_SQL_JSON_PATHS
    )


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

CREATE_TABLE_HEAD_RE = re.compile(
    r'\bCREATE\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?(?:"([^"]+)"|`([^`]+)`|\[([^\]]+)\]|([A-Za-z_][A-Za-z0-9_]*))\s*\(',
    re.IGNORECASE,
)
CREATE_TRIGGER_RE = re.compile(
    r'\bCREATE\s+TRIGGER\s+(?:IF\s+NOT\s+EXISTS\s+)?(?:"([^"]+)"|`([^`]+)`|\[([^\]]+)\]|([A-Za-z_][A-Za-z0-9_]*))'
    r'.*?\bON\s+(?:"([^"]+)"|`([^`]+)`|\[([^\]]+)\]|([A-Za-z_][A-Za-z0-9_]*))\b',
    re.IGNORECASE | re.DOTALL,
)
TABLE_CONSTRAINT_KEYWORDS = frozenset({"PRIMARY", "UNIQUE", "CHECK", "FOREIGN", "CONSTRAINT"})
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


def parse_sql_schema(sql_text: str) -> tuple[dict[str, list[str]], dict[str, set[str]], bool]:
    """Extract {table: [column_names]}, {table: {trigger_names}}, and has_autoincrement."""
    cleaned = gl.mask_sql_string_literals(gl.strip_sql_comments(sql_text))
    tables: dict[str, list[str]] = {}
    pos = 0
    while True:
        m = CREATE_TABLE_HEAD_RE.search(cleaned, pos)
        if m is None:
            break
        table = _unquote_ident(m.groups())
        depth = 1
        i = m.end()
        n = len(cleaned)
        while i < n and depth > 0:
            ch = cleaned[i]
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
            i += 1
        body = cleaned[m.end() : i - 1]
        cols: list[str] = []
        for item in gl.split_top_level_commas(body):
            item = item.strip()
            if not item:
                continue
            head = re.match(r'^(?:"([^"]+)"|`([^`]+)`|\[([^\]]+)\]|([A-Za-z_][A-Za-z0-9_]*))', item)
            if head is None:
                continue
            name = _unquote_ident(head.groups())
            if name.upper() in TABLE_CONSTRAINT_KEYWORDS:
                continue
            cols.append(name)
        tables[table] = cols
        pos = i

    triggers: dict[str, set[str]] = {}
    for m in CREATE_TRIGGER_RE.finditer(cleaned):
        trig = _unquote_ident(m.groups()[:4])
        tbl = _unquote_ident(m.groups()[4:])
        triggers.setdefault(tbl, set()).add(trig)

    has_autoincrement = re.search(r"\bAUTOINCREMENT\b", cleaned, re.IGNORECASE) is not None
    return tables, triggers, has_autoincrement


def sqlite_table_columns(
    sql_text: str,
    rel_path: str,
    errors: list[str],
    allow_search_text_shadows: bool = False,
) -> tuple[dict[str, list[str]], dict[str, tuple[list[str], str]]] | None:
    """Execute SQL schema in memory and inspect tables and FTS5 definitions."""
    cleaned = SHADOW_TABLE_DDL_RE.sub("", sql_text) if allow_search_text_shadows else sql_text
    conn = sqlite3.connect(":memory:")
    try:
        conn.executescript(cleaned)
        rows = conn.execute(
            "SELECT name, sql FROM sqlite_master "
            "WHERE type = 'table' AND name NOT GLOB 'sqlite_*'"
        ).fetchall()
        tables: dict[str, list[str]] = {}
        fts_defs: dict[str, tuple[list[str], str]] = {}
        for name, ddl in rows:
            if allow_search_text_shadows and name in SEARCH_TEXT_SHADOW_TABLES:
                continue
            escaped = name.replace('"', '""')
            cols = [row[1] for row in conn.execute(f'PRAGMA table_xinfo("{escaped}")')]
            if allow_search_text_shadows and name == "search_text":
                tok_match = FTS_TOKENIZE_RE.search(ddl or "")
                tok = " ".join(_unquote_ident(tok_match.groups()).split()) if tok_match else ""
                fts_defs[name] = (cols, tok)
            else:
                tables[name] = cols
        return tables, fts_defs
    except sqlite3.Error as exc:
        errors.append(f"{rel_path}: failed to load SQL schema in SQLite: {exc}")
        return None
    finally:
        conn.close()


def check_tables_manifest(root: pathlib.Path, errors: list[str]) -> None:
    server_sql = root / "schema" / "server.sql"
    library_sql = root / "schema" / "library.sql"
    manifest_path = root / "schema" / "tables.toml"

    lib_tables: dict[str, list[str]] = {}
    lib_fts: dict[str, tuple[list[str], str]] = {}
    lib_triggers: dict[str, set[str]] = {}
    lib_text = ""
    if library_sql.exists():
        lib_text = library_sql.read_text(encoding="utf-8")
        _, lib_triggers, _ = parse_sql_schema(lib_text)
        loaded = sqlite_table_columns(
            lib_text, "schema/library.sql", errors, allow_search_text_shadows=True
        )
        if loaded is None:
            return
        lib_tables, lib_fts = loaded
        for tbl, cols in sorted(lib_tables.items()):
            for col in cols:
                if col.startswith("secret_"):
                    errors.append(
                        f"schema/library.sql: secret column {tbl}.{col} is forbidden in library.db"
                    )

    if not server_sql.exists():
        return

    srv_text = server_sql.read_text(encoding="utf-8")
    _, srv_triggers, has_autoinc = parse_sql_schema(srv_text)
    loaded_srv = sqlite_table_columns(srv_text, "schema/server.sql", errors)
    if loaded_srv is None:
        return
    srv_tables, _ = loaded_srv
    if has_autoinc:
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
        lib_declared = manifest.get("library")
        if not isinstance(lib_declared, dict):
            errors.append("schema/tables.toml: missing [library.<table>] entries")
        else:
            actual_lib = set(lib_tables)
            declared_lib = set(lib_declared)
            for missing in sorted(actual_lib - declared_lib):
                errors.append(f"schema/tables.toml: library.db table '{missing}' is not classified")
            for extra in sorted(declared_lib - actual_lib):
                errors.append(
                    f"schema/tables.toml: [library.{extra}] does not exist in schema/library.sql"
                )
            for name in sorted(actual_lib & declared_lib):
                entry = lib_declared[name]
                if not isinstance(entry, dict):
                    errors.append(f"schema/tables.toml: [library.{name}] must be a table")
                    continue
                role = entry.get("role")
                layer = entry.get("layer")
                if role not in VALID_LIBRARY_ROLES:
                    errors.append(f"schema/tables.toml: [library.{name}] invalid role {role!r}")
                if layer not in VALID_LAYERS:
                    errors.append(f"schema/tables.toml: [library.{name}] invalid layer {layer!r}")
                for bool_field in ("backup", "replica"):
                    if not isinstance(entry.get(bool_field), bool):
                        errors.append(
                            f"schema/tables.toml: [library.{name}] missing bool '{bool_field}'"
                        )
                expected_backup = isinstance(role, str) and role.startswith("durable")
                if entry.get("backup") is not expected_backup:
                    errors.append(
                        f"schema/tables.toml: [library.{name}] backup={entry.get('backup')!r} "
                        f"must equal {expected_backup!r} for role {role!r}"
                    )
                if role == "durable_immutable":
                    trigs = lib_triggers.get(name, set())
                    for req in (f"{name}_no_update", f"{name}_no_delete"):
                        if req not in trigs:
                            errors.append(
                                f"schema/library.sql: durable_immutable table '{name}' "
                                f"is missing trigger '{req}'"
                            )
            replica_sql = root / "schema" / "replica.sql"
            if replica_sql.exists():
                rep_text = replica_sql.read_text(encoding="utf-8")
                _, _, rep_autoinc = parse_sql_schema(rep_text)
                loaded_rep = sqlite_table_columns(
                    rep_text, "schema/replica.sql", errors, allow_search_text_shadows=True
                )
                if loaded_rep is None:
                    rep_tables, rep_fts = {}, {}
                else:
                    rep_tables, rep_fts = loaded_rep
                if rep_autoinc:
                    errors.append("schema/replica.sql: AUTOINCREMENT is forbidden in replica")
                expected_rep = {
                    n
                    for n, e in lib_declared.items()
                    if isinstance(e, dict) and e.get("replica") is True and n != "search_text"
                }
                actual_rep = set(rep_tables)
                for missing in sorted(expected_rep - actual_rep):
                    errors.append(
                        f"schema/replica.sql: missing replica=true table '{missing}'"
                    )
                for extra in sorted(actual_rep - expected_rep):
                    errors.append(
                        f"schema/replica.sql: table '{extra}' is not marked replica=true"
                    )
                for name in sorted(actual_rep & set(lib_tables)):
                    extra_cols = set(rep_tables[name]) - set(lib_tables[name])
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
                        rep_set = set(rep_tables[name])
                        if not allowed_set <= set(lib_tables[name]):
                            errors.append(
                                f"schema/tables.toml: [library.{name}] replica_columns has unknown columns "
                                f"{sorted(allowed_set - set(lib_tables[name]))}"
                            )
                        if rep_set != allowed_set:
                            errors.append(
                                f"schema/replica.sql: {name} columns mismatch replica_columns "
                                f"(extra={sorted(rep_set - allowed_set)}, missing={sorted(allowed_set - rep_set)})"
                            )
                lib_search = lib_fts.get("search_text")
                rep_search = rep_fts.get("search_text")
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

    declared = manifest.get("server")
    if not isinstance(declared, dict):
        errors.append("schema/tables.toml: missing [server.<table>] entries")
        return

    actual_names = set(srv_tables)
    declared_names = set(declared)
    for missing in sorted(actual_names - declared_names):
        errors.append(f"schema/tables.toml: server.db table '{missing}' is not classified")
    for extra in sorted(declared_names - actual_names):
        errors.append(f"schema/tables.toml: [server.{extra}] does not exist in schema/server.sql")

    for name in sorted(actual_names & declared_names):
        entry = declared[name]
        if not isinstance(entry, dict):
            errors.append(f"schema/tables.toml: [server.{name}] must be a table")
            continue
        role = entry.get("role")
        layer = entry.get("layer")
        if role not in VALID_ROLES:
            errors.append(f"schema/tables.toml: [server.{name}] invalid role {role!r}")
        if layer not in VALID_LAYERS:
            errors.append(f"schema/tables.toml: [server.{name}] invalid layer {layer!r}")
        for bool_field in ("backup", "replica"):
            if not isinstance(entry.get(bool_field), bool):
                errors.append(f"schema/tables.toml: [server.{name}] missing bool '{bool_field}'")

        secret_cols = entry.get("secret_columns")
        public_cols = entry.get("ops_public_columns")
        redacted_cols = entry.get("path_redacted_columns")
        if not all(isinstance(v, list) and all(isinstance(s, str) for s in v) for v in (secret_cols, public_cols, redacted_cols)):
            errors.append(
                f"schema/tables.toml: [server.{name}] secret_columns, ops_public_columns, and path_redacted_columns must be string lists"
            )
            continue

        assert isinstance(secret_cols, list) and isinstance(public_cols, list) and isinstance(redacted_cols, list)
        if not public_cols:
            errors.append(f"schema/tables.toml: [server.{name}] ops_public_columns must be non-empty")

        secret_set = set(secret_cols)
        public_set = set(public_cols)
        redacted_set = set(redacted_cols)
        actual_cols = set(srv_tables[name])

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

        if role == "durable_immutable":
            trigs = srv_triggers.get(name, set())
            for req in (f"{name}_no_update", f"{name}_no_delete"):
                if req not in trigs:
                    errors.append(
                        f"schema/server.sql: durable_immutable table '{name}' is missing trigger '{req}'"
                    )


def check_sql_fragment(raw_sql: str, location: str, errors: list[str], check_single_arrow: bool) -> None:
    cleaned = gl.mask_sql_string_literals(gl.strip_sql_comments(raw_sql))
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
        if legacy(rel):
            continue
        check_sql_fragment(p.read_text(encoding="utf-8"), rel, errors, check_single_arrow=True)

    for p in sorted(root.rglob("*.rs")):
        if "target" in p.parts:
            continue
        rel = p.relative_to(root)
        posix = rel.as_posix()
        if legacy(posix):
            continue
        if gl.is_excluded_test_file(rel):
            continue
        _, _, literals = gl.scan_non_test_rust(p.read_text(encoding="utf-8").splitlines())
        for start_line, lit in literals:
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
