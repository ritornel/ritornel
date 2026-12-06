# Tests scripts/check-schema.py against adversarial SQL JSON extraction cases:
# json_extract, jsonb_extract, quoted "json_extract", json_tree, column json_each,
# SelectSpec column fragments, integer `->> 0`, harmless SQL string literals,
# bound `json_each(?1, '$.ids')`, and brace characters inside #[cfg(test)] modules.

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


with tempfile.TemporaryDirectory(prefix="ritornel-check-schema-") as tmp:
    root = pathlib.Path(tmp)
    write(
        root / "schema/library.sql",
        "CREATE TABLE obs (id INTEGER PRIMARY KEY, note TEXT DEFAULT 'json_extract(x) -> 0');\n",
    )
    write(
        root / "crates/ritornel-store/src/lib.rs",
        'pub fn bound_each() -> &\'static str {\n'
        '    "SELECT id FROM obs WHERE id IN (SELECT value FROM json_each(?1))"\n'
        '}\n'
        'pub fn bound_each_path() -> &\'static str {\n'
        '    "SELECT id FROM obs WHERE id IN (SELECT value FROM json_each(?1, \'$.ids\'))"\n'
        '}\n'
        'pub fn log_arrow() -> &\'static str {\n'
        '    "Select a folder -> Library"\n'
        '}\n'
        'pub fn sql_literal_mention() -> &\'static str {\n'
        '    "SELECT \'json_extract(x)\' FROM obs"\n'
        '}\n'
        '#[cfg(test)]\n'
        'mod tests {\n'
        '    fn ok_in_test() {\n'
        '        let _brace = "{";\n'
        '        let _q = "SELECT json_extract(record, \'$.a\') FROM obs";\n'
        '    }\n'
        '}\n',
    )

    def expect(want: bool, what: str) -> None:
        global failed
        if run_check(root) != want:
            print(f"error: check-schema.py should {'pass' if want else 'fail'} {what}", file=sys.stderr)
            failed = True

    expect(True, "bound json_each(?1), bound json_each(?1, '$.ids'), log arrow, and SQL string literals")

    bad_path = root / "crates/ritornel-store/src/bad.rs"

    for content, desc in (
        ('pub const Q: &str = "SELECT json_extract(record, \'$.a\') FROM obs";\n', "json_extract()"),
        ('pub const Q: &str = "SELECT jsonb_extract(record, \'$.a\') FROM obs";\n', "jsonb_extract()"),
        ('pub const Q: &str = "SELECT \\"json_extract\\"(record, \'$.a\') FROM obs";\n', 'quoted "json_extract"()'),
        ('pub const Q: &str = "SELECT value FROM obs, json_tree(obs.record)";\n', "json_tree()"),
        ('pub const Q: &str = "SELECT value FROM obs, json_each(obs.record)";\n', "json_each() on table column"),
        ('pub const Q: &str = "SELECT record ->> \'$.a\' FROM obs";\n', "->> string path"),
        ('pub const Q: &str = "SELECT record ->> 0 FROM obs";\n', "->> integer index"),
        ('pub const Q: &str = "SELECT doc ->> (0) FROM obs";\n', "->> parenthesized index"),
        ('pub const Q: &str = "SELECT doc ->> k FROM obs";\n', "->> column operand"),
        ('pub const Q: &str = "SELECT \'[17]\' ->> 0";\n', "->> without FROM clause"),
        ('pub const Q: &str = "SELECT \\"a--b\\", json_extract(doc, \'$[0]\') FROM obs";\n', "quoted identifier with -- before json_extract"),
        ('pub const Q: &str = "SELECT [a--b], json_extract(doc, \'$[0]\') FROM obs";\n', "bracket identifier with -- before json_extract"),
        ('pub const COLS: &str = "payload ->> \'$.a\'";\n', "bare column fragment with ->>"),
        ('pub const COLS: &str = "doc -> \'$[0]\'";\n', "bare column fragment with -> path"),
        ('pub const COLS: &str = "json_extract(payload, \'$.a\') AS a";\n', "SelectSpec column fragment without FROM"),
        (
            '#[cfg(test)]\nmod t { fn x() { let _b = "{"; } }\n'
            'pub const Q: &str = "SELECT json_extract(record, \'$.a\') FROM obs";\n',
            "production query after a test module containing a '{' string",
        ),
    ):
        write(bad_path, content)
        expect(False, desc)

    bad_path.unlink()
    expect(True, "after removing offending queries")

    # Manifest validation against schema/server.sql and secret_* ban in library.sql.
    good_server_sql = (
        "CREATE TABLE schema_migration (version INTEGER PRIMARY KEY, name TEXT NOT NULL) STRICT;\n"
        "CREATE TRIGGER schema_migration_no_update BEFORE UPDATE ON schema_migration BEGIN SELECT RAISE(ABORT, 'x'); END;\n"
        "CREATE TRIGGER schema_migration_no_delete BEFORE DELETE ON schema_migration BEGIN SELECT RAISE(ABORT, 'x'); END;\n"
        "CREATE TABLE session (id INTEGER PRIMARY KEY, label TEXT NOT NULL, secret_token_hash BLOB NOT NULL) STRICT;\n"
    )
    good_manifest = (
        "[library.obs]\n"
        'role = "durable_mutable"\n'
        'layer = "evidence"\n'
        "backup = true\n"
        "replica = false\n\n"
        "[server.schema_migration]\n"
        'role = "durable_immutable"\n'
        'layer = "bookkeeping"\n'
        "backup = true\n"
        "replica = false\n"
        "secret_columns = []\n"
        'ops_public_columns = ["version", "name"]\n'
        "path_redacted_columns = []\n\n"
        "[server.session]\n"
        'role = "durable_mutable"\n'
        'layer = "bookkeeping"\n'
        "backup = true\n"
        "replica = false\n"
        'secret_columns = ["secret_token_hash"]\n'
        'ops_public_columns = ["id", "label"]\n'
        "path_redacted_columns = []\n"
    )
    write(root / "schema/server.sql", good_server_sql)
    expect(False, "schema/server.sql without schema/tables.toml")

    write(root / "schema/tables.toml", good_manifest)
    expect(True, "valid schema/server.sql + schema/tables.toml manifest")

    # Secret column leaked into ops_public_columns.
    write(
        root / "schema/tables.toml",
        good_manifest.replace(
            'secret_columns = ["secret_token_hash"]\nops_public_columns = ["id", "label"]',
            'secret_columns = []\nops_public_columns = ["id", "label", "secret_token_hash"]',
        ),
    )
    expect(False, "secret_* column listed in ops_public_columns")

    # Missing table classification.
    write(root / "schema/tables.toml", good_manifest.split("[server.session]")[0])
    expect(False, "unclassified server.db table")

    # durable_immutable table missing _no_delete trigger.
    write(root / "schema/tables.toml", good_manifest)
    write(
        root / "schema/server.sql",
        good_server_sql.replace(
            "CREATE TRIGGER schema_migration_no_delete BEFORE DELETE ON schema_migration BEGIN SELECT RAISE(ABORT, 'x'); END;\n",
            "",
        ),
    )
    expect(False, "durable_immutable table missing _no_delete trigger")

    # AUTOINCREMENT forbidden in server.sql.
    write(
        root / "schema/server.sql",
        good_server_sql.replace("id INTEGER PRIMARY KEY", "id INTEGER PRIMARY KEY AUTOINCREMENT"),
    )
    expect(False, "AUTOINCREMENT in server.sql")

    # secret_* column forbidden in library.sql.
    write(root / "schema/server.sql", good_server_sql)
    write(
        root / "schema/library.sql",
        "CREATE TABLE leak (id INTEGER PRIMARY KEY, secret_key BLOB NOT NULL) STRICT;\n",
    )
    expect(False, "secret_* column in library.sql")

    # replica.sql column subset enforcement against tables.toml replica_columns.
    write(
        root / "schema/library.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL, "
        "path TEXT NOT NULL) STRICT;\n",
    )
    rep_manifest = good_manifest.replace(
        '[library.obs]\nrole = "durable_mutable"\nlayer = "evidence"\nbackup = true\nreplica = false',
        '[library.artist_image]\nrole = "durable_mutable"\nlayer = "rebuildable"\n'
        'backup = true\nreplica = true\nreplica_columns = ["id", "artist_id"]',
    )
    write(root / "schema/tables.toml", rep_manifest)
    write(
        root / "schema/replica.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL) STRICT;\n"
        "ALTER TABLE artist_image ADD COLUMN path TEXT;\n",
    )
    expect(False, "ALTER TABLE ADD COLUMN leaking hub column into schema/replica.sql")

    write(
        root / "schema/replica.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL) STRICT;\n",
    )
    expect(True, "valid schema/replica.sql subset matching replica_columns")

    write(
        root / "schema/replica.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL, "
        "path TEXT NOT NULL) STRICT;\n",
    )
    expect(False, "non-replica hub column leaked into schema/replica.sql")

    write(
        root / "schema/replica.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL) STRICT;\n",
    )
    write(
        root / "schema/tables.toml",
        rep_manifest.replace('replica_columns = ["id", "artist_id"]\n', ""),
    )
    expect(False, "replica=true table missing replica_columns in tables.toml")

    # Arbitrary search_text_* ordinary tables must still be classified (only FTS5 shadows are exempt).
    write(root / "schema/tables.toml", rep_manifest)
    write(
        root / "schema/replica.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL) STRICT;\n"
        "CREATE VIRTUAL TABLE search_text USING fts5(title, artist, album, tokenize = 'trigram remove_diacritics 1');\n",
    )
    write(
        root / "schema/library.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL, "
        "path TEXT NOT NULL) STRICT;\n"
        "CREATE VIRTUAL TABLE search_text USING fts5(title, artist, album, tokenize = 'trigram remove_diacritics 1');\n",
    )
    expect(True, "matching search_text FTS5 trigram tokenizer and columns across library and replica")

    write(
        root / "schema/library.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL, "
        "path TEXT NOT NULL) STRICT;\n"
        "CREATE TABLE search_text_archive (id INTEGER PRIMARY KEY) STRICT;\n"
        "CREATE VIRTUAL TABLE search_text USING fts5(title, artist, album, tokenize = 'trigram remove_diacritics 1');\n",
    )
    expect(False, "unclassified non-shadow search_text_archive table in library.sql")

    write(
        root / "schema/library.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL, "
        "path TEXT NOT NULL) STRICT;\n"
        "CREATE TABLE search_text_data_archive (id INTEGER PRIMARY KEY) STRICT;\n"
        "CREATE VIRTUAL TABLE search_text USING fts5(title, artist, album, tokenize = 'trigram remove_diacritics 1');\n",
    )
    expect(False, "unclassified search_text_data_archive table in library.sql")

    write(
        root / "schema/library.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL, "
        "path TEXT NOT NULL) STRICT;\n"
        "CREATE TABLE search_text_idx_backup (id INTEGER PRIMARY KEY) STRICT;\n"
        "CREATE VIRTUAL TABLE search_text USING fts5(title, artist, album, tokenize = 'trigram remove_diacritics 1');\n",
    )
    expect(False, "unclassified search_text_idx_backup table in library.sql")

    write(
        root / "schema/library.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL, "
        "path TEXT NOT NULL) STRICT;\n"
        "CREATE VIRTUAL TABLE search_text USING fts5(title, artist, album, tokenize = 'unicode61 tokenchars trigram');\n",
    )
    write(
        root / "schema/replica.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL) STRICT;\n"
        "CREATE VIRTUAL TABLE search_text USING fts5(title, artist, album, tokenize = 'unicode61 tokenchars trigram');\n",
    )
    expect(False, "search_text tokenizer with unicode61 before trigram")

    write(
        root / "schema/library.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL, "
        "path TEXT NOT NULL) STRICT;\n"
        "CREATE VIRTUAL TABLE search_text USING fts5(title, artist, album, tokenize = 'trigram remove_diacritics 1');\n",
    )
    write(
        root / "schema/replica.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL) STRICT;\n"
        "CREATE VIRTUAL TABLE search_text USING fts5(title, artist, album, tokenize = 'unicode61');\n",
    )
    expect(False, "replica.sql search_text tokenizer mismatch")

    write(
        root / "schema/replica.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL) STRICT;\n"
        "CREATE VIRTUAL TABLE search_text USING fts5(title, artist, tokenize = 'trigram remove_diacritics 1');\n",
    )
    expect(False, "replica.sql search_text missing album column")

    write(
        root / "schema/replica.sql",
        "CREATE TABLE artist_image (id INTEGER PRIMARY KEY, artist_id INTEGER NOT NULL) STRICT;\n"
        "CREATE VIRTUAL TABLE search_text USING fts5(title, artist, album, tokenize = 'trigram remove_diacritics 1');\n",
    )
    write(
        root / "schema/server.sql",
        good_server_sql + "CREATE TABLE search_text_data (id INTEGER PRIMARY KEY) STRICT;\n",
    )
    expect(False, "unclassified search_text_data table in server.sql")
    write(
        root / "schema/server.sql",
        good_server_sql + "CREATE TABLE sqlitecache (id INTEGER PRIMARY KEY) STRICT;\n",
    )
    expect(False, "unclassified sqlitecache table in server.sql")

sys.exit(1 if failed else 0)
