#!/usr/bin/env python3
"""Checks a `ritornel-server` built the way it ships, with neither the
`test-hooks` nor the `invent` feature, and starts it once.

    python scripts/check-shipped-server.py [<ritornel-server>]

The default is target/debug/ritornel-server, which `mise run shipped-server`
builds with the default features first. CI runs it on the headless hub's
build and on the arm64 player's release build.

It checks that the binary:

- holds no `RITORNEL_TEST_` variable name, so no test hook or fail point is
  in it;
- refuses `invent` and `serve --invent-churn` as unknown arguments, and
  writes nothing to the data directory it was given;
- lists `--no-volumes` and `--no-media-session` in its help, and not
  `invent`;
- starts with both switches on a new data directory, says it is ready, and
  stops cleanly when its standard input closes, as `--owned` asks.
"""

from __future__ import annotations

import os
import queue
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

READY_WAIT_SECONDS = 120
STOP_WAIT_SECONDS = 60
EXIT_USAGE = 2


def fail(message: str) -> None:
    print(f"check-shipped-server: {message}", file=sys.stderr)
    sys.exit(1)


def quiet_env() -> dict[str, str]:
    """The environment without any `RITORNEL_*` variable a caller set."""
    return {name: value for name, value in os.environ.items() if not name.startswith("RITORNEL_")}


def run(server: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(server), *args],
        capture_output=True,
        text=True,
        env=quiet_env(),
        stdin=subprocess.DEVNULL,
        timeout=STOP_WAIT_SECONDS,
    )


def check_no_test_hooks(server: Path) -> None:
    if b"RITORNEL_TEST_" in server.read_bytes():
        fail(f"{server} holds RITORNEL_TEST_ names: it was built with test-hooks")


def check_refused(server: Path, scratch: Path) -> None:
    data_dir = scratch / "refused"
    data_dir.mkdir()
    for name, args in (
        (
            "invent",
            ["invent", "--data-dir", str(data_dir), "--root", str(scratch / "root"), "--albums", "1"],
        ),
        ("serve --invent-churn", ["serve", "--data-dir", str(data_dir), "--invent-churn", "1"]),
    ):
        done = run(server, *args)
        if done.returncode != EXIT_USAGE or "unknown argument" not in done.stderr:
            fail(
                f"`{name}` was not refused as an unknown argument "
                f"(exit {done.returncode}): {done.stderr.strip()}"
            )
    if any(data_dir.iterdir()):
        fail(f"a refused command wrote to {data_dir}")


def check_help(server: Path) -> None:
    done = run(server, "--help")
    if done.returncode != 0:
        fail(f"--help failed (exit {done.returncode}): {done.stderr.strip()}")
    for option in ("--no-volumes", "--no-media-session"):
        if option not in done.stdout:
            fail(f"--help does not list {option}")
    if "invent" in done.stdout:
        fail("--help mentions invent")


def check_serves(server: Path, scratch: Path) -> None:
    data_dir = scratch / "data"
    child = subprocess.Popen(
        [
            str(server),
            "serve",
            "--owned",
            "--data-dir",
            str(data_dir),
            "--listen",
            "127.0.0.1:0",
            "--output",
            "none",
            "--no-volumes",
            "--no-media-session",
            "--log-level",
            "warn",
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
        env=quiet_env(),
    )
    lines: queue.Queue[str] = queue.Queue()
    assert child.stdout is not None
    threading.Thread(target=lambda: lines.put(child.stdout.readline()), daemon=True).start()
    try:
        line = lines.get(timeout=READY_WAIT_SECONDS)
    except queue.Empty:
        child.kill()
        fail(f"the server was not ready within {READY_WAIT_SECONDS} s")
    if not line.startswith("ready "):
        child.kill()
        fail(f"the server's first line was not its ready line: {line.strip()!r}")
    assert child.stdin is not None
    child.stdin.close()
    try:
        code = child.wait(timeout=STOP_WAIT_SECONDS)
    except subprocess.TimeoutExpired:
        child.kill()
        fail(f"the server did not stop within {STOP_WAIT_SECONDS} s of its owner letting go")
    if code != 0:
        fail(f"the server stopped with exit {code}")


def main() -> None:
    default = Path("target/debug/ritornel-server")
    if sys.platform == "win32":
        default = default.with_suffix(".exe")
    server = Path(sys.argv[1]) if len(sys.argv) > 1 else default
    if not server.is_file():
        fail(f"no server at {server}")
    check_no_test_hooks(server)
    with tempfile.TemporaryDirectory(prefix="ritornel-shipped-server-") as scratch:
        check_refused(server, Path(scratch))
        check_help(server)
        check_serves(server, Path(scratch))
    print(f"check-shipped-server: {server} is built as it ships, and serves")


if __name__ == "__main__":
    main()
