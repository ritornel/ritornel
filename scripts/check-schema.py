# Checks schema invariants and bans SQL JSON extraction in production code:
#   1. When schema/tables.toml is present, verifies every table in library.sql,
#      server.sql, and replica.sql is classified with role, backup, replica,
#      ops_public_columns, and provenance; every durable_immutable table has
#      <name>_no_update and <name>_no_delete triggers; and every secret_* column
#      lives only in server.sql and never appears in ops_public_columns.
#   2. Bans production SQL calls to json_extract(, ->, ->>, and json_each(<col>)
#      while allowing json_each(?N) / json_each(:param) on bound parameters.

import argparse
import pathlib
import re
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent

VALID_ROLES = {"durable_immutable", "durable_mutable", "derived", "fts"}
VALID_PROVENANCE = {"actor_session", "library_revision", "system_only"}

# Legacy v0.1 monolith retired during v0.2 storage/runtime lanes.
LEGACY_SQL_JSON_DIRS = ("crates/ritornel-engine/",)

CREATE_TABLE_RE = re.compile(
    r"\bCREATE\s+(?:(VIRTUAL)\s+)?TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?(?:\"?(\w+)\"?)",
    re.IGNORECASE,
)
CREATE_TRIGGER_RE = re.compile(
    r"\bCREATE\s+TRIGGER\s+(?:IF\s+NOT\s+EXISTS\s+)?(?:\"?(\w+)\"?)",
    re.IGNORECASE,
)
SQL_STATEMENT_HINT_RE = re.compile(
    r"(?:\bSELECT\b.+\bFROM\b|\bINSERT\s+(?:OR\s+\w+\s+)?INTO\b|\bUPDATE\s+\w+\s+SET\b|\bDELETE\s+FROM\b|\bCREATE\s+(?:VIRTUAL\s+)?(?:TABLE|INDEX|TRIGGER|VIEW)\b|\bWITH\s+(?:RECURSIVE\s+)?\w+\s+AS\s*\()",
    re.IGNORECASE | re.DOTALL,
)
JSON_EXTRACT_RE = re.compile(r"\bjson_extract\s*\(", re.IGNORECASE)
JSON_ARROW_RE = re.compile(r"(?:->>|->)\s*(?:['\"?:@$])")
JSON_EACH_RE = re.compile(r"\bjson_each\s*\(\s*([^)]+?)\s*\)", re.IGNORECASE)
BOUND_PARAM_RE = re.compile(r"^(?:\?\d*|[:@$][A-Za-z_][A-Za-z0-9_]*)$")
CFG_TEST_RE = re.compile(r"^#\[cfg\((?:test|all\(test\s*,.*\))\)\]$")
MOD_RE = re.compile(r"^(?:pub(?:\([^)]*\))?\s+)?mod\b")


def is_excluded_test_file(rel: pathlib.Path) -> bool:
    if any(d in rel.parts[:-1] for d in ("target", "tests", "benches", "examples")):
        return True
    name = rel.name
    return (
        name in ("tests.rs", "test.rs", "fake.rs")
        or name.endswith(("_tests.rs", "_test.rs"))
        or name.startswith("test_")
    )


def strip_sql_comments(sql: str) -> str:
    out = re.sub(r"--[^\n]*", "", sql)
    out = re.sub(r"/\*.*?\*/", "", out, flags=re.DOTALL)
    return out


def parse_sql_schema(sql_path: pathlib.Path) -> tuple[dict[str, set[str]], set[str]]:
    """Return (table_name -> set of secret_* columns, set of trigger names)."""
    text = strip_sql_comments(sql_path.read_text(encoding="utf-8"))
    tables: dict[str, set[str]] = {}
    triggers = {m.group(1) for m in CREATE_TRIGGER_RE.finditer(text)}

    for m in CREATE_TABLE_RE.finditer(text):
        is_virtual = m.group(1) is not None
        name = m.group(2)
        secrets: set[str] = set()
        if not is_virtual:
            open_paren = text.find("(", m.end())
            if open_paren != -1:
                depth = 0
                end_paren = open_paren
                for i in range(open_paren, len(text)):
                    if text[i] == "(":
                        depth += 1
                    elif text[i] == ")":
                        depth -= 1
                        if depth == 0:
                            end_paren = i
                            break
                body = text[open_paren + 1 : end_paren]
                for col_line in body.splitlines():
                    cm = re.match(r"^\s*\"?(secret_[A-Za-z0-9_]+)\"?\b", col_line)
                    if cm:
                        secrets.add(cm.group(1))
        tables[name] = secrets
    return tables, triggers


def validate_tables_toml(root: pathlib.Path, errors: list[str]) -> int:
    tables_toml = root / "schema" / "tables.toml"
    if not tables_toml.exists():
        return 0

    spec = tomllib.loads(tables_toml.read_text(encoding="utf-8"))
    db_files = {
        "library": root / "schema" / "library.sql",
        "server": root / "schema" / "server.sql",
        "replica": root / "schema" / "replica.sql",
    }

    total_tables = 0
    for db_name, sql_path in db_files.items():
        if not sql_path.exists():
            continue
        actual_tables, triggers = parse_sql_schema(sql_path)
        declared = spec.get(db_name, {})
        if not isinstance(declared, dict):
            errors.append(f"schema/tables.toml: section [{db_name}] must be a table of tables")
            continue

        for tname, secrets in sorted(actual_tables.items()):
            total_tables += 1
            if db_name != "server" and secrets:
                errors.append(
                    f"schema/{db_name}.sql: table {tname!r} defines secret columns {sorted(secrets)} outside server.sql"
                )
            if tname not in declared:
                errors.append(f"schema/tables.toml: missing [{db_name}.{tname}] entry for schema/{db_name}.sql")
                continue
            entry = declared[tname]
            role = entry.get("role")
            if role not in VALID_ROLES:
                errors.append(f"schema/tables.toml [{db_name}.{tname}]: invalid role {role!r}")
            for flag in ("backup", "replica"):
                if not isinstance(entry.get(flag), bool):
                    errors.append(f"schema/tables.toml [{db_name}.{tname}]: {flag} must be a bool")
            if entry.get("provenance") not in VALID_PROVENANCE:
                errors.append(
                    f"schema/tables.toml [{db_name}.{tname}]: invalid provenance {entry.get('provenance')!r}"
                )
            pub_cols = entry.get("ops_public_columns")
            if not isinstance(pub_cols, list) or not all(isinstance(c, str) for c in pub_cols):
                errors.append(f"schema/tables.toml [{db_name}.{tname}]: ops_public_columns must be a list of strings")
                pub_cols = []
            for col in pub_cols:
                if col.startswith("secret_") or col in secrets:
                    errors.append(
                        f"schema/tables.toml [{db_name}.{tname}]: secret column {col!r} listed in ops_public_columns"
                    )
            if role == "durable_immutable":
                for suffix in ("_no_update", "_no_delete"):
                    trig = f"{tname}{suffix}"
                    if trig not in triggers:
                        errors.append(
                            f"schema/{db_name}.sql: durable_immutable table {tname!r} is missing trigger {trig!r}"
                        )

        for tname in sorted(declared.keys()):
            if tname not in actual_tables:
                errors.append(f"schema/tables.toml: stale [{db_name}.{tname}] not found in schema/{db_name}.sql")

    return total_tables


def check_sql_fragment(fragment: str, location: str, errors: list[str], check_arrows: bool) -> None:
    if JSON_EXTRACT_RE.search(fragment):
        errors.append(f"{location}: forbidden SQL json_extract() in production query")
    if check_arrows and JSON_ARROW_RE.search(fragment):
        errors.append(f"{location}: forbidden SQL JSON arrow operator (-> or ->>) in production query")
    for m in JSON_EACH_RE.finditer(fragment):
        arg = m.group(1).strip()
        if not BOUND_PARAM_RE.match(arg):
            errors.append(
                f"{location}: forbidden json_each({arg}) on table column/expression (only bound parameters like json_each(?1) are allowed)"
            )


def strip_rust_tests(text: str) -> str:
    """Drop inline #[cfg(test)] mod ... { ... } blocks."""
    lines = text.splitlines()
    out: list[str] = []
    i = 0
    n = len(lines)
    while i < n:
        if CFG_TEST_RE.match(lines[i].strip()):
            j = i + 1
            while j < n:
                st = lines[j].strip()
                if st == "" or st.startswith("//"):
                    j += 1
                elif st.startswith("#["):
                    depth = 0
                    while j < n:
                        for ch in lines[j]:
                            if ch == "[":
                                depth += 1
                            elif ch == "]":
                                depth -= 1
                        j += 1
                        if depth <= 0:
                            break
                else:
                    break
            if j < n and MOD_RE.match(lines[j].strip()) and ("{" in lines[j] or ";" not in lines[j]):
                depth = 0
                found = False
                while j < n:
                    for ch in lines[j]:
                        if ch == "{":
                            depth += 1
                            found = True
                        elif ch == "}":
                            depth -= 1
                    j += 1
                    if found and depth <= 0:
                        break
                i = j
                continue
        out.append(lines[i])
        i += 1
    return "\n".join(out)


def extract_rust_string_literals(text: str) -> list[tuple[int, str]]:
    """Extract (1-based start line, string contents) for normal and raw Rust string literals."""
    results: list[tuple[int, str]] = []
    i = 0
    n = len(text)
    line = 1
    while i < n:
        ch = text[i]
        if ch == "\n":
            line += 1
            i += 1
            continue
        if text[i : i + 2] == "//":
            nl = text.find("\n", i)
            if nl == -1:
                break
            line += 1
            i = nl + 1
            continue
        if text[i : i + 2] == "/*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if text[i] == "\n":
                    line += 1
                    i += 1
                elif text[i : i + 2] == "/*":
                    depth += 1
                    i += 2
                elif text[i : i + 2] == "*/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        m_raw = re.match(r'b?r(#*)"', text[i:])
        if m_raw and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            start_line = line
            hashes = m_raw.group(1)
            i += m_raw.end()
            closing = '"' + hashes
            end = text.find(closing, i)
            if end == -1:
                break
            content = text[i:end]
            line += content.count("\n")
            results.append((start_line, content))
            i = end + len(closing)
            continue
        if ch == '"':
            start_line = line
            i += 1
            buf: list[str] = []
            while i < n:
                c = text[i]
                if c == "\\" and i + 1 < n:
                    if text[i + 1] == "\n":
                        line += 1
                    buf.append(text[i : i + 2])
                    i += 2
                elif c == '"':
                    i += 1
                    break
                else:
                    if c == "\n":
                        line += 1
                    buf.append(c)
                    i += 1
            results.append((start_line, "".join(buf)))
            continue
        i += 1
    return results


def check_sql_json_ban(root: pathlib.Path, errors: list[str]) -> None:
    for p in sorted(root.rglob("*.sql")):
        if "target" in p.parts:
            continue
        rel = p.relative_to(root).as_posix()
        if any(rel.startswith(prefix) for prefix in LEGACY_SQL_JSON_DIRS):
            continue
        cleaned = strip_sql_comments(p.read_text(encoding="utf-8"))
        check_sql_fragment(cleaned, rel, errors, check_arrows=True)

    for p in sorted(root.rglob("*.rs")):
        if "target" in p.parts:
            continue
        rel = p.relative_to(root)
        posix = rel.as_posix()
        if any(posix.startswith(prefix) for prefix in LEGACY_SQL_JSON_DIRS):
            continue
        if is_excluded_test_file(rel):
            continue
        body = strip_rust_tests(p.read_text(encoding="utf-8"))
        for start_line, lit in extract_rust_string_literals(body):
            if not SQL_STATEMENT_HINT_RE.search(lit):
                continue
            check_sql_fragment(strip_sql_comments(lit), f"{posix}:{start_line}", errors, check_arrows=True)


def main() -> None:
    parser = argparse.ArgumentParser(description="Check schema/tables.toml invariants and SQL JSON extraction ban")
    parser.add_argument("--root", type=pathlib.Path, default=ROOT)
    args = parser.parse_args()

    root = args.root.resolve()
    errors: list[str] = []
    tables_checked = validate_tables_toml(root, errors)
    check_sql_json_ban(root, errors)

    if errors:
        for e in errors:
            print(f"error: {e}", file=sys.stderr)
        sys.exit(1)

    if tables_checked:
        print(f"Schema checks: ok ({tables_checked} tables classified, SQL JSON ban clean).")
    else:
        print("Schema checks: ok (SQL JSON ban clean; schema/tables.toml not yet present).")


if __name__ == "__main__":
    main()
