# Tests scripts/check-clippy-config.py: no-merge guard, new v0.2 crate
# requirement, and layer-specific bans (domain clock, store Row::get, async block_on).

import pathlib
import subprocess
import sys
import tempfile

script = pathlib.Path(__file__).resolve().parent / "check-clippy-config.py"
failed = False

TEMPLATE = """disallowed-methods = [
    { path = "tokio::runtime::Runtime::new", reason = "no nested runtime" },
    { path = "std::thread::spawn", reason = "use pool" },
]
"""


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


with tempfile.TemporaryDirectory(prefix="ritornel-check-clippy-") as tmp:
    root = pathlib.Path(tmp)
    write(root / "clippy.template.toml", TEMPLATE)
    write(root / "Cargo.toml", '[workspace]\nmembers = ["crates/ritornel-domain", "crates/ritornel-store"]\n')
    write(
        root / "crates/ritornel-domain/clippy.toml",
        TEMPLATE[:-2]
        + '    { path = "std::time::SystemTime::now", reason = "pure" },\n'
        + '    { path = "std::time::Instant::now", reason = "pure" },\n]\n',
    )
    write(
        root / "crates/ritornel-store/clippy.toml",
        TEMPLATE[:-2]
        + '    { path = "rusqlite::Row::get", reason = "use sql_row!" },\n'
        + '    { path = "rusqlite::Row::get_ref", reason = "use sql_row!" },\n]\n',
    )

    def expect(want: bool, what: str) -> None:
        global failed
        if run_check(root) != want:
            print(f"error: check-clippy-config.py should {'pass' if want else 'fail'} {what}", file=sys.stderr)
            failed = True

    expect(True, "when every strict crate carries root and layer bans")

    # Dropping a root ban in a crate clippy.toml fails.
    write(
        root / "crates/ritornel-store/clippy.toml",
        'disallowed-methods = [\n'
        '    { path = "rusqlite::Row::get", reason = "use sql_row!" },\n'
        '    { path = "rusqlite::Row::get_ref", reason = "use sql_row!" },\n'
        ']\n',
    )
    expect(False, "when a crate clippy.toml drops root bans")

    # Restoring root bans but dropping a layer ban fails.
    write(root / "crates/ritornel-store/clippy.toml", TEMPLATE)
    expect(False, "when ritornel-store drops Row::get/get_ref bans")

    # Missing clippy.toml on a new v0.2 crate fails.
    (root / "crates/ritornel-store/clippy.toml").unlink()
    expect(False, "when a new v0.2 crate has no clippy.toml")

    # Async crate missing block_on / sleep ban fails; adding them passes.
    write(
        root / "crates/ritornel-store/clippy.toml",
        TEMPLATE[:-2]
        + '    { path = "rusqlite::Row::get", reason = "use sql_row!" },\n'
        + '    { path = "rusqlite::Row::get_ref", reason = "use sql_row!" },\n]\n',
    )
    write(root / "Cargo.toml", '[workspace]\nmembers = ["crates/ritornel-domain", "crates/ritornel-store", "crates/ritornel-catalog"]\n')
    write(root / "crates/ritornel-catalog/clippy.toml", TEMPLATE)
    expect(False, "when an async crate misses block_on / thread::sleep bans")
    write(
        root / "crates/ritornel-catalog/clippy.toml",
        TEMPLATE[:-2]
        + '    { path = "tokio::runtime::Handle::block_on", reason = "async" },\n'
        + '    { path = "tokio::runtime::Runtime::block_on", reason = "async" },\n'
        + '    { path = "futures::executor::block_on", reason = "async" },\n'
        + '    { path = "std::thread::sleep", reason = "async" },\n]\n',
    )
    expect(True, "when an async crate includes all root and async bans")

sys.exit(1 if failed else 0)
