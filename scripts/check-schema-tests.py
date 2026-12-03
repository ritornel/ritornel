# Tests scripts/check-schema.py: schema/tables.toml coverage, immutable triggers,
# secret_* column containment, and SQL JSON extraction ban (rejecting json_extract,
# ->, ->>, json_each(col) while allowing bound json_each(?1)).

import pathlib
import subprocess
import sys
import tempfile

script = pathlib.Path(__file__).resolve().parent / "check-schema.py"
failed = False


def write(path: pathlib.Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="\n")


def run_check(root: pathlib.Path) -> bool:
    done = subprocess.run(
        [sys.executable, str(script), "--root", str(root)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return done.returncode == 0


VALID_LIB_SQL = """CREATE TABLE obs (
    id INTEGER PRIMARY KEY,
    record TEXT NOT NULL
);
CREATE TRIGGER obs_no_update BEFORE UPDATE ON obs BEGIN SELECT RAISE(ABORT, 'immutable'); END;
CREATE TRIGGER obs_no_delete BEFORE DELETE ON obs BEGIN SELECT RAISE(ABORT, 'immutable'); END;
"""

VALID_SRV_SQL = """CREATE TABLE session (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    secret_hash BLOB NOT NULL
);
"""

VALID_TABLES_TOML = """[library.obs]
role = "durable_immutable"
backup = true
replica = false
provenance = "actor_session"
ops_public_columns = ["id"]

[server.session]
role = "durable_mutable"
backup = true
replica = false
provenance = "system_only"
ops_public_columns = ["id", "name"]
"""


with tempfile.TemporaryDirectory(prefix="ritornel-check-schema-") as tmp:
    root = pathlib.Path(tmp)
    write(root / "schema/library.sql", VALID_LIB_SQL)
    write(root / "schema/server.sql", VALID_SRV_SQL)
    write(root / "schema/tables.toml", VALID_TABLES_TOML)
    write(
        root / "crates/ritornel-store/src/lib.rs",
        'pub fn bound_each() -> &\'static str {\n'
        '    "SELECT id FROM obs WHERE id IN (SELECT value FROM json_each(?1))"\n'
        '}\n'
        'pub fn log_arrow() -> &\'static str {\n'
        '    "transition from Idle -> Playing"\n'
        '}\n'
        'pub fn arrow_is_rust() -> i32 { 1 }\n'
        '#[cfg(test)]\n'
        'mod tests {\n'
        '    fn ok_in_test() { let _q = "SELECT json_extract(record, \'$.a\') FROM obs"; }\n'
        '}\n',
    )

    def expect(want: bool, what: str) -> None:
        global failed
        if run_check(root) != want:
            print(f"error: check-schema.py should {'pass' if want else 'fail'} {what}", file=sys.stderr)
            failed = True

    expect(True, "valid tables.toml, triggers, secrets, and bound json_each(?1)")

    # Missing table in tables.toml fails.
    write(root / "schema/tables.toml", '[server.session]\nrole = "durable_mutable"\nbackup = true\nreplica = false\nprovenance = "system_only"\nops_public_columns = ["id"]\n')
    expect(False, "when a library.sql table is missing from tables.toml")
    write(root / "schema/tables.toml", VALID_TABLES_TOML)

    # Missing _no_delete trigger on durable_immutable table fails.
    write(root / "schema/library.sql", VALID_LIB_SQL.replace("obs_no_delete", "obs_other"))
    expect(False, "when durable_immutable table misses _no_delete trigger")
    write(root / "schema/library.sql", VALID_LIB_SQL)

    # Secret column exposed in ops_public_columns fails.
    write(root / "schema/tables.toml", VALID_TABLES_TOML.replace('["id", "name"]', '["id", "secret_hash"]'))
    expect(False, "when secret_* column appears in ops_public_columns")
    write(root / "schema/tables.toml", VALID_TABLES_TOML)

    # Secret column in library.sql fails.
    write(root / "schema/library.sql", VALID_LIB_SQL.replace("record TEXT", "secret_tok TEXT"))
    expect(False, "when a secret_* column is placed in library.sql")
    write(root / "schema/library.sql", VALID_LIB_SQL)

    # json_extract in Rust SQL literal fails.
    write(root / "crates/ritornel-store/src/bad.rs", 'pub const Q: &str = "SELECT json_extract(record, \'$.a\') FROM obs";\n')
    expect(False, "when production Rust SQL calls json_extract()")

    # ->> operator in Rust SQL literal fails.
    write(root / "crates/ritornel-store/src/bad.rs", 'pub const Q: &str = "SELECT record ->> \'$.a\' FROM obs";\n')
    expect(False, "when production Rust SQL uses ->>")

    # json_each on table column fails.
    write(root / "crates/ritornel-store/src/bad.rs", 'pub const Q: &str = "SELECT value FROM obs, json_each(obs.record)";\n')
    expect(False, "when production Rust SQL calls json_each() on a table column")

    # Clean again after removing bad.rs.
    (root / "crates/ritornel-store/src/bad.rs").unlink()
    expect(True, "after removing offending SQL JSON queries")

sys.exit(1 if failed else 0)
