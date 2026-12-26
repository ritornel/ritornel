#!/usr/bin/env python3
"""Checks a `ritornel-server` built the way it ships, with neither the
`test-hooks` nor the `invent` feature, and starts it once.

    python scripts/check-shipped-server.py [<ritornel-server>] [--desktop <desktop-binary>]

With only --desktop, scans the desktop executable without starting a server
(and, for Windows PE executables, checks that it embeds icon group ID 1 with
all standard 32-bit sizes).

The default is ritornel-server in the debug folder of `CARGO_TARGET_DIR`, or
of target, which `mise run shipped-server` builds with the default features
first. CI runs it on the headless hub's
build and on the arm64 player's release build.

It checks that the binary:

- holds no `RITORNEL_TEST_` variable name, so no test hook or fail point is
  in it;
- refuses `invent`, `identify` and `serve --invent-churn` as unknown
  arguments, and writes nothing to the data directory it was given;
- lists `--no-volumes`, `--no-media-session`, `--no-watch` and `--no-lookups`
  in its help, and not `invent` or `identify`;
- starts with all four switches on a new data directory, says it is ready,
  answers `GET /v1/descriptor` at the address `server.json` names while its
  standard input is still open, and stops cleanly once it closes, as
  `--owned` asks.
"""

from __future__ import annotations

import argparse
import json
import os
import queue
import struct
import subprocess
import sys
import tempfile
import threading
import urllib.request
from pathlib import Path

READY_WAIT_SECONDS = 120
STOP_WAIT_SECONDS = 60
EXIT_USAGE = 2
RT_GROUP_ICON = 14
REQUIRED_WINDOWS_ICON_SIZES = (16, 20, 24, 32, 40, 48, 64, 256)


def fail(message: str) -> None:
    print(f"check-shipped-server: {message}", file=sys.stderr)
    sys.exit(1)


def stop(child: subprocess.Popen[str]) -> None:
    """Kills a server that failed a check and waits for it, so that its data
    directory can be removed (on Windows, not while it is still open)."""
    child.kill()
    child.wait()


def bare(server_id: str) -> str:
    """A server ID's hex digits: the ready line writes it as a UUID, and the
    descriptor with a `server_` prefix."""
    return server_id.removeprefix("server_").replace("-", "").lower()


def descriptor(data_dir: Path, server_id: str) -> str | None:
    """Asks the running server for its public descriptor, at the address it
    wrote to `server.json`, and says what is wrong with the answer, if
    anything."""
    try:
        written = json.loads((data_dir / "server.json").read_text())
    except (OSError, ValueError) as error:
        return f"server.json cannot be read: {error}"
    endpoint = written.get("endpoint") if isinstance(written, dict) else None
    if not isinstance(endpoint, str):
        return f"server.json names no endpoint: {written!r}"
    # Loopback, so no proxy a caller set may stand in between.
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        url = f"http://{endpoint}/v1/descriptor"
        with opener.open(url, timeout=STOP_WAIT_SECONDS) as answer:
            status, body = answer.status, answer.read()
    except OSError as error:
        return f"GET /v1/descriptor failed: {error}"
    if status != 200:
        return f"GET /v1/descriptor answered {status}"
    try:
        answered = json.loads(body)
    except ValueError as error:
        return f"GET /v1/descriptor answered no JSON: {error}"
    if not isinstance(answered, dict):
        return f"GET /v1/descriptor answered no object: {answered!r}"
    said = answered.get("serverId")
    if not isinstance(said, str) or bare(said) != bare(server_id):
        return f"GET /v1/descriptor named server {said!r}, not {server_id!r}"
    return None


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


def check_no_test_hooks(binary: Path) -> bytes:
    if not binary.is_file():
        fail(f"no executable at {binary}")
    data = binary.read_bytes()
    if b"RITORNEL_TEST_" in data or "RITORNEL_TEST_".encode("utf-16le") in data:
        fail(f"{binary} contains RITORNEL_TEST_: built with test-hooks or dev-tools, "
             "or a test-only read is not cfg-gated")
    return data


def check_no_sandbox(binary: Path, data: bytes) -> None:
    """A shipped app takes no `--sandbox` (`parse_args` in the app's `main.rs`)."""
    if b"--sandbox needs --data-dir" in data:
        fail(f"{binary} takes --sandbox: built with dev-tools")


def check_windows_desktop_icon(binary: Path, data: bytes) -> bool:
    """On Windows, when `binary` is a PE executable, verify it embeds icon group
    ID 1 (what `gpui-pre-windows` loads) with all standard 32-bit sizes and that
    Win32 loads every size."""
    if sys.platform != "win32" or data[:2] != b"MZ":
        return False
    import ctypes
    import ctypes.wintypes as wt

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    user32 = ctypes.WinDLL("user32", use_last_error=True)
    kernel32.LoadLibraryExW.argtypes = [wt.LPCWSTR, wt.HANDLE, wt.DWORD]
    kernel32.LoadLibraryExW.restype = wt.HMODULE
    kernel32.FreeLibrary.argtypes = [wt.HMODULE]
    kernel32.FindResourceW.argtypes = [wt.HMODULE, ctypes.c_void_p, ctypes.c_void_p]
    kernel32.FindResourceW.restype = wt.HRSRC
    kernel32.LoadResource.argtypes = [wt.HMODULE, wt.HRSRC]
    kernel32.LoadResource.restype = wt.HGLOBAL
    kernel32.LockResource.argtypes = [wt.HGLOBAL]
    kernel32.LockResource.restype = ctypes.c_void_p
    kernel32.SizeofResource.argtypes = [wt.HMODULE, wt.HRSRC]
    kernel32.SizeofResource.restype = wt.DWORD
    user32.LoadImageW.argtypes = [
        wt.HINSTANCE, ctypes.c_void_p, wt.UINT, ctypes.c_int, ctypes.c_int, wt.UINT,
    ]
    user32.LoadImageW.restype = wt.HANDLE
    user32.DestroyIcon.argtypes = [wt.HICON]

    hmod = kernel32.LoadLibraryExW(str(binary.resolve()), None, 0x00000002)
    if not hmod:
        fail(f"{binary}: could not load Windows resources (winerror {ctypes.get_last_error()})")
    try:
        hrsrc = kernel32.FindResourceW(hmod, ctypes.c_void_p(1), ctypes.c_void_p(RT_GROUP_ICON))
        if not hrsrc:
            fail(f"{binary}: missing RT_GROUP_ICON resource ID 1")
        size = kernel32.SizeofResource(hmod, hrsrc)
        hglob = kernel32.LoadResource(hmod, hrsrc)
        ptr = kernel32.LockResource(hglob) if hglob else None
        if not ptr or size < 6:
            fail(f"{binary}: unreadable RT_GROUP_ICON resource ID 1")
        raw = ctypes.string_at(ptr, size)
        reserved, res_type, count = struct.unpack_from("<HHH", raw, 0)
        if reserved != 0 or res_type != 1 or size < 6 + count * 14:
            fail(f"{binary}: malformed RT_GROUP_ICON header")
        sizes: set[int] = set()
        for i in range(count):
            w, h, _, _, _, bpp, _, _ = struct.unpack_from("<BBBBHHIH", raw, 6 + i * 14)
            w, h = w or 256, h or 256
            if w == h and bpp == 32:
                sizes.add(w)
        missing = [s for s in REQUIRED_WINDOWS_ICON_SIZES if s not in sizes]
        if missing:
            fail(
                f"{binary}: RT_GROUP_ICON ID 1 is missing 32-bit sizes "
                f"{missing} (found {sorted(sizes)})"
            )
        for s in REQUIRED_WINDOWS_ICON_SIZES:
            hicon = user32.LoadImageW(hmod, ctypes.c_void_p(1), 1, s, s, 0)
            if not hicon:
                fail(f"{binary}: LoadImageW(id=1, {s}x{s}) failed")
            user32.DestroyIcon(wt.HICON(hicon))
    finally:
        kernel32.FreeLibrary(hmod)
    return True


def check_refused(server: Path, scratch: Path) -> None:
    data_dir = scratch / "refused"
    data_dir.mkdir()
    for name, args in (
        (
            "invent",
            ["invent", "--data-dir", str(data_dir), "--root", str(scratch / "root")]
            + ["--albums", "1"],
        ),
        ("identify", ["identify", "--data-dir", str(data_dir)]),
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
    for option in ("--no-volumes", "--no-media-session", "--no-watch", "--no-lookups"):
        if option not in done.stdout:
            fail(f"--help does not list {option}")
    for command in ("invent", "identify"):
        if command in done.stdout:
            fail(f"--help mentions {command}")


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
            "--no-watch",
            "--no-lookups",
            "--log-level",
            "warn",
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
        env=quiet_env(),
    )
    # Whatever goes wrong, the server is not left running, nor holding its
    # data directory open while it is removed.
    try:
        lines: queue.Queue[str] = queue.Queue()
        assert child.stdout is not None
        threading.Thread(target=lambda: lines.put(child.stdout.readline()), daemon=True).start()
        try:
            line = lines.get(timeout=READY_WAIT_SECONDS)
        except queue.Empty:
            fail(f"the server was not ready within {READY_WAIT_SECONDS} s")
        fields = dict(field.split("=", 1) for field in line.split()[1:] if "=" in field)
        if not line.startswith("ready ") or "server_id" not in fields:
            fail(f"the server's first line was not its ready line: {line.strip()!r}")
        # Its owner still holds standard input, so a server that answers now
        # is one that serves, and not one that said it was ready and left.
        wrong = descriptor(data_dir, fields["server_id"])
        if wrong is not None:
            fail(wrong)
        if child.poll() is not None:
            fail(f"the server stopped with exit {child.returncode} before its owner let go")
        assert child.stdin is not None
        child.stdin.close()
        try:
            code = child.wait(timeout=STOP_WAIT_SECONDS)
        except subprocess.TimeoutExpired:
            fail(f"the server did not stop within {STOP_WAIT_SECONDS} s of its owner letting go")
        if code != 0:
            fail(f"the server stopped with exit {code}")
    finally:
        if child.poll() is None:
            stop(child)


def main() -> None:
    parser = argparse.ArgumentParser(description="Check shipped server and desktop binaries")
    parser.add_argument("server", type=Path, nargs="?")
    parser.add_argument("--desktop", type=Path)
    args = parser.parse_args()
    if args.desktop is not None:
        data = check_no_test_hooks(args.desktop)
        check_no_sandbox(args.desktop, data)
        checked_icon = check_windows_desktop_icon(args.desktop, data)
        detail = " and embeds the Windows app icon" if checked_icon else ""
        print(f"check-shipped-server: {args.desktop} contains no test controls{detail}")
        if args.server is None:
            return
    default = Path(os.environ.get("CARGO_TARGET_DIR") or "target") / "debug" / "ritornel-server"
    if sys.platform == "win32":
        default = default.with_suffix(".exe")
    server = args.server or default
    check_no_test_hooks(server)
    with tempfile.TemporaryDirectory(prefix="ritornel-shipped-server-") as scratch:
        check_refused(server, Path(scratch))
        check_help(server)
        check_serves(server, Path(scratch))
    print(f"check-shipped-server: {server} is built as it ships, and serves")


if __name__ == "__main__":
    main()
