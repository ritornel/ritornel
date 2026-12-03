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
        return {name: (kind, table, tokens(ddl)) for kind, name, table, ddl in db.execute(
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
    return all(not unsafe.intersection(c[1:]) for c in additions[len(columns):])


def changes(old, new):
    for name, entry in old.items():
        if entry == new.get(name):
            continue
        if name in new and entry[0] == new[name][0] == "table" and additive_table(entry[2], new[name][2]):
            continue
        yield f"replica schema changed {entry[0]} {name}"
    for name in new.keys() - old.keys():
        kind, table, _ = new[name]
        if kind != "table" and (kind != "index" or table in old):
            yield f"replica schema added {kind} {name}"
