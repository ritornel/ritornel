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

TEST_ALLOWANCES = """allow-unwrap-in-tests = true
allow-expect-in-tests = true
allow-panic-in-tests = true
allow-indexing-slicing-in-tests = true
"""

TEMPLATE = TEST_ALLOWANCES + """disallowed-methods = [
    { path = "tokio::runtime::Runtime::new", reason = "no nested runtime" },
    { path = "std::thread::spawn", reason = "use pool" },
]
"""


def write(path: pathlib.Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="\n")


def write_crate(path: pathlib.Path, lints: str) -> None:
    package = f'[package]\nname = "{path.parent.name}"\nversion = "0.1.0"\n'
    write(path, package + lints)


def run_check(root: pathlib.Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(script), "--root", str(root), "--skip-cargo"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
    )


with tempfile.TemporaryDirectory(prefix="ritornel-check-clippy-") as tmp:
    root = pathlib.Path(tmp)
    members = '[workspace]\nmembers = ["crates/*", "apps/*"]\n'
    baseline = '[workspace.lints.rust]\nunsafe_code = "forbid"\n[workspace.lints.clippy]\npanic = "warn"\n'
    workspace = members + baseline
    inherited = '[lints]\nworkspace = true\n'
    custom = '[lints.rust]\nunsafe_code = "forbid"\n[lints.clippy]\npanic = { level = "deny" }\n'
    domain = root / "crates/ritornel-domain/Cargo.toml"
    desktop = root / "apps/desktop/Cargo.toml"
    desktop_members = '[workspace]\nmembers = [".", "crates/ritornel-ui"]\n'
    for crate in gl.LEGACY_UNMIGRATED_CRATES | {"crates/ritornel-domain", "crates/ritornel-store"}:
        write_crate(root / crate / "Cargo.toml", inherited)
    # Desktop belongs to a separate Cargo build and initially declares its own lints.
    write_crate(desktop, custom)
    write(root / "clippy.template.toml", TEMPLATE)
    write(root / "Cargo.toml", workspace)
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
        if (result.returncode == 0) != want or diagnostic not in result.stderr or "Traceback" in result.stderr:
            print(f"error: check-clippy-config.py should {'pass' if want else 'fail'} {what}\n{result.stderr}", file=sys.stderr)
            failed = True

    expect(True, "when every strict crate carries root and layer bans")

    for path in (root / "clippy.template.toml", root / "crates/ritornel-domain/clippy.toml"):
        valid = path.read_text(encoding="utf-8")
        for setting in TEST_ALLOWANCES.splitlines():
            for replacement in ("", setting.replace("true", "false")):
                write(path, valid.replace(setting, replacement))
                expect(False, f"when {path.name} omits or disables {setting}", f"expected {setting}")
        write(path, valid)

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

    write_crate(domain, custom)
    expect(True, "with a stricter table-form lint")
    write_crate(domain, custom.split("[lints.clippy]")[0])
    expect(False, "when a local table drops a required lint", "clippy.panic")
    write_crate(domain, "")
    expect(False, "when inheritance and local lints are both missing", "clippy.panic")
    write_crate(domain, custom.replace('"deny"', '"allow"'))
    expect(False, "when a local table weakens a required lint", "clippy.panic")
    write_crate(domain, custom.replace('"forbid"', '"deny"'))
    expect(False, "when an ordinary crate relaxes unsafe_code", "rust.unsafe_code")
    write_crate(domain, inherited)

    write_crate(desktop, custom.replace('"forbid"', '"deny"'))
    expect(True, "when desktop keeps unsafe_code at deny")
    write_crate(desktop, custom.replace('"forbid"', '"warn"'))
    expect(False, "when desktop goes below its unsafe_code exception", "rust.unsafe_code")
    write_crate(desktop, custom)

    windows = root / "crates/ritornel-windows/Cargo.toml"
    write_crate(windows, '[lints.clippy]\npanic = "warn"\n')
    expect(True, "when the Win32 bindings use the default unsafe_code level")
    write_crate(windows, "")
    expect(False, "when the bindings also omit a required Clippy lint", "clippy.panic")
    write_crate(windows, inherited)

    for lint in ("disallowed_methods", "style"):
        write_crate(domain, custom + f'{lint} = "allow"\n')
        expect(False, f"when a crate allows {lint}", f"must not allow `{lint}`")
    write_crate(domain, inherited)

    write(root / "Cargo.toml", workspace + 'all = { level = "allow", priority = 1 }\n')
    expect(False, "when the root allows the Clippy all group", "must not allow `all`")
    write(root / "Cargo.toml", workspace)

    for unsafe in ('unsafe_code = "deny"\n', ''):
        write(root / "Cargo.toml", workspace.replace('unsafe_code = "forbid"\n', unsafe))
        expect(False, "when the root unsafe_code floor is weakened or removed", "error: Cargo.toml: rust.unsafe_code")
        expect(False, "when a crate inherits that weaker floor", "ritornel-domain/Cargo.toml: rust.unsafe_code")
    write(root / "Cargo.toml", workspace.replace('panic = "warn"', 'panic = "deny"'))
    for group in ("all", "correctness", "suspicious", "style", "complexity", "perf", "pedantic",
                  "restriction", "nursery", "cargo"):
        write_crate(domain, custom + f'{group} = {{ level = "allow", priority = 1 }}\n')
        expect(False, f"when a crate allows the {group} group", f"must not allow `{group}`")
    write_crate(domain, custom + 'suspicious = { level = "warn", priority = 1 }\n')
    expect(False, "when a weaker group has higher priority", "clippy.suspicious")
    write_crate(domain, custom.replace('level = "deny"', 'level = "deny", priority = -1') + 'suspicious = "warn"\n')
    expect(False, "when a required lint has lower priority than the group", "clippy.suspicious")
    write_crate(domain, custom + 'pedantic = "warn"\n')
    expect(False, "when a weaker group has equal priority", "clippy.pedantic")
    write_crate(domain, custom + 'pedantic = { level = "warn", priority = -1 }\n')
    expect(True, "when a weaker group has lower priority")
    write_crate(domain, custom.replace('[lints.clippy]', 'warnings = "allow"\n[lints.clippy]'))
    expect(False, "when rust.warnings is allowed", "must not allow `warnings`")
    write_crate(domain, custom.replace('[lints.clippy]', 'warnings = "deny"\n[lints.clippy]'))
    expect(False, "when rust.warnings is weaker at equal priority", "rust.warnings")
    write_crate(domain, custom.replace('level = "deny"', 'priority = 1'))
    expect(False, "when a lint table lacks its level", "clippy.panic")
    write_crate(domain, '[lints]\nclippy = "warn"\n')
    expect(False, "when a tool has no lint table", "clippy must be a table")
    write_crate(domain, inherited)
    write(root / "Cargo.toml", workspace)

    # Dropping a root ban in a crate clippy.toml fails.
    write(
        root / "crates/ritornel-store/clippy.toml",
        TEST_ALLOWANCES + 'disallowed-methods = [\n'
        '    { path = "rusqlite::Row::get", reason = "use sql_row!" },\n'
        '    { path = "rusqlite::Row::get_ref", reason = "use sql_row!" },\n'
        ']\n',
    )
    expect(False, "when a crate clippy.toml drops root bans", "drops root disallowed-methods")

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
    write_crate(desktop, desktop_members + baseline + custom)
    ui = root / "apps/desktop/crates/ritornel-ui"
    write_crate(ui / "Cargo.toml", inherited)
    expect(False, "when a nested desktop member has no clippy.toml", "missing clippy.toml")
    write(ui / "clippy.toml", TEMPLATE)
    expect(True, "when a nested member inherits equivalent lints")
    write_crate(desktop, desktop_members + baseline.replace('"forbid"', '"deny"') + custom)
    expect(False, "when a nested member inherits weaker lints", "ritornel-ui/Cargo.toml: rust.unsafe_code")

sys.exit(1 if failed else 0)
