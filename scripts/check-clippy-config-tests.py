# Tests scripts/check-clippy-config.py: no-merge guard, new crate requirement,
# layer-specific bans, `.clippy.toml` shadowing bypass, and Cargo.toml
# `disallowed_methods = "allow"` bypass.

import pathlib
import subprocess
import sys
import tempfile

import guardrails_lib as gl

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


def run_check(root: pathlib.Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(script), "--root", str(root), "--skip-cargo"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
    )


with tempfile.TemporaryDirectory(prefix="ritornel-check-clippy-") as tmp:
    root = pathlib.Path(tmp)
    for crate in gl.LEGACY_UNMIGRATED_CRATES:
        name = pathlib.Path(crate).name
        write(root / crate / "Cargo.toml", f'[package]\nname = "{name}"\nversion = "0.1.0"\n')
    workspace = '[workspace]\nmembers = ["crates/*", "apps/*"]\n'
    write(root / "clippy.template.toml", TEMPLATE)
    write(root / "Cargo.toml", workspace)
    write(root / "crates/ritornel-domain/Cargo.toml", '[package]\nname = "ritornel-domain"\nversion = "0.1.0"\n')
    write(root / "crates/ritornel-store/Cargo.toml", '[package]\nname = "ritornel-store"\nversion = "0.1.0"\n')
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

    def expect(want: bool, what: str, diagnostic: str = "") -> None:
        global failed
        result = run_check(root)
        if (result.returncode == 0) != want or diagnostic not in result.stderr:
            print(f"error: check-clippy-config.py should {'pass' if want else 'fail'} {what}\n{result.stderr}", file=sys.stderr)
            failed = True

    expect(True, "when every strict crate carries root and layer bans")

    if gl.LEGACY_UNMIGRATED_CRATES:
        legacy = root / sorted(gl.LEGACY_UNMIGRATED_CRATES)[0]
        write(legacy / "clippy.toml", TEMPLATE)
        expect(False, "when a migrated crate is still on the legacy list", "clippy.toml exists; remove crate")
        (legacy / "clippy.toml").unlink()
        removed = root / "removed-crate"
        legacy.rename(removed)
        expect(False, "when the legacy list names a missing workspace member", "remove missing crate")
        removed.rename(legacy)

    # Shadowing `.clippy.toml` dotfile fails.
    write(root / "crates/ritornel-domain/.clippy.toml", "")
    expect(False, "when a crate adds a shadowing `.clippy.toml`")
    (root / "crates/ritornel-domain/.clippy.toml").unlink()

    # Crate Cargo.toml disabling `disallowed_methods` fails.
    write(
        root / "crates/ritornel-domain/Cargo.toml",
        '[package]\nname = "ritornel-domain"\nversion = "0.1.0"\n[lints.clippy]\ndisallowed_methods = "allow"\n',
    )
    expect(False, "when a crate Cargo.toml sets disallowed_methods = allow")
    write(root / "crates/ritornel-domain/Cargo.toml", '[package]\nname = "ritornel-domain"\nversion = "0.1.0"\n')

    # Crate Cargo.toml disabling `style` group (silencing disallowed_methods) fails.
    write(
        root / "crates/ritornel-domain/Cargo.toml",
        '[package]\nname = "ritornel-domain"\nversion = "0.1.0"\n[lints.clippy]\nstyle = "allow"\n',
    )
    expect(False, "when a crate Cargo.toml sets clippy style = allow")
    write(root / "crates/ritornel-domain/Cargo.toml", '[package]\nname = "ritornel-domain"\nversion = "0.1.0"\n')

    # Workspace Cargo.toml disabling `all` group fails.
    write(
        root / "Cargo.toml",
        workspace + '[workspace.lints.clippy]\nall = { level = "allow", priority = 1 }\n',
    )
    expect(False, "when workspace Cargo.toml sets clippy all = allow")
    write(root / "Cargo.toml", workspace)

    # Dropping a root ban in a crate clippy.toml fails.
    write(
        root / "crates/ritornel-store/clippy.toml",
        'disallowed-methods = [\n'
        '    { path = "rusqlite::Row::get", reason = "use sql_row!" },\n'
        '    { path = "rusqlite::Row::get_ref", reason = "use sql_row!" },\n'
        ']\n',
    )
    expect(False, "when a crate clippy.toml drops root bans")

    # Dropping a layer ban fails.
    write(root / "crates/ritornel-store/clippy.toml", TEMPLATE)
    expect(False, "when ritornel-store drops Row::get/get_ref bans")

    # Missing clippy.toml on a new crate fails.
    (root / "crates/ritornel-store/clippy.toml").unlink()
    expect(False, "when a new crate has no clippy.toml")
    write(
        root / "crates/ritornel-store/clippy.toml",
        TEMPLATE[:-2]
        + '    { path = "rusqlite::Row::get", reason = "use sql_row!" },\n'
        + '    { path = "rusqlite::Row::get_ref", reason = "use sql_row!" },\n]\n',
    )

    # Nested workspace members under apps/desktop require clippy.toml too.
    if "apps/desktop" not in gl.LEGACY_UNMIGRATED_CRATES:
        write(root / "apps/desktop/clippy.toml", TEMPLATE)
    write(
        root / "apps/desktop/Cargo.toml",
        '[package]\nname = "desktop"\nversion = "0.1.0"\n'
        '[workspace]\nmembers = [".", "crates/ritornel-ui"]\n',
    )
    write(
        root / "apps/desktop/crates/ritornel-ui/Cargo.toml",
        '[package]\nname = "ritornel-ui"\nversion = "0.1.0"\n',
    )
    expect(False, "when a nested apps/desktop workspace member has no clippy.toml")
    write(root / "apps/desktop/crates/ritornel-ui/clippy.toml", TEMPLATE)
    expect(True, "when a nested apps/desktop workspace member carries clippy.toml")

sys.exit(1 if failed else 0)
