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

sys.exit(1 if failed else 0)
