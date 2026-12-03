"""Read the replica DDL with SQLite; compare its objects and table declarations."""

import re
import sqlite3
from contextlib import closing

TOKEN = re.compile(
    r"""--[^\n]*|/\*.*?\*/|'(?:''|[^'])*'|"(?:""|[^"])*"|\x60[^\x60]*\x60|\[[^\]]*\]|[\w]+|[^\s]""",
    re.DOTALL,
)


def tokens(sql):
    return [t if t.startswith(("'", '"', "\x60", "[")) else t.lower()
            for t in TOKEN.findall(sql) if not t.startswith(("--", "/*"))]


def catalog(sql):
    if sql is None:
        return {}
    with closing(sqlite3.connect(":memory:")) as db:
        # A snapshot contains schema declarations only.
        def authorize(action, first, second, database, trigger):
            if action in (sqlite3.SQLITE_ATTACH, sqlite3.SQLITE_DETACH, sqlite3.SQLITE_PRAGMA):
                return sqlite3.SQLITE_DENY
            return sqlite3.SQLITE_OK
        db.set_authorizer(authorize)
        db.executescript(sql)
        return {(kind, name): (table, tokens(ddl)) for kind, name, table, ddl in db.execute(
            "SELECT type, name, tbl_name, sql FROM sqlite_schema WHERE sql IS NOT NULL"
        )}


def table_parts(ddl):
    start = ddl.index("(")
    depth = 0
    clauses = [[]]
    for i, t in enumerate(ddl[start + 1:], start + 1):
        if t == ")" and depth == 0:
            return ddl[:start], clauses, ddl[i + 1:]
        if t == "," and depth == 0:
            clauses.append([])
            continue
        clauses[-1].append(t)
        depth += (t == "(") - (t == ")")
    raise ValueError("unterminated CREATE TABLE")


def additive_table(old, new):
    if old[:2] != ["create", "table"] or new[:2] != old[:2]:
        return False
    prefix, existing, suffix = table_parts(old)
    new_prefix, clauses, new_suffix = table_parts(new)
    if prefix != new_prefix or suffix != new_suffix:
        return False
    # SQLite can append columns before trailing table constraints. Preserve
    # column order and every existing CHECK, key, default and table option.
    constraints = {"constraint", "primary", "unique", "check", "foreign"}
    columns = [c for c in existing if c[0] not in constraints]
    additions = [c for c in clauses if c[0] not in constraints]
    if additions[:len(columns)] != columns:
        return False
    if [c for c in clauses if c[0] in constraints] != [c for c in existing if c[0] in constraints]:
        return False
    unsafe = constraints | {"not", "references", "generated", "as"}
    for column in additions[len(columns):]:
        if unsafe.intersection(column[1:]):
            return False
        if any(t == "default" and value in {"(", "current_timestamp", "current_date", "current_time"}
               for t, value in zip(column, column[1:])):
            return False
    return True


def changes(old, new):
    for key, (table, ddl) in old.items():
        if (table, ddl) == new.get(key):
            continue
        kind, name = key
        if kind == "table" and key in new and additive_table(ddl, new[key][1]):
            continue
        yield f"replica schema changed {kind} {name}"
    for kind, name in new.keys() - old.keys():
        table, _ = new[kind, name]
        if kind != "table" and (kind != "index" or ("table", table) in old):
            yield f"replica schema added {kind} {name}"
