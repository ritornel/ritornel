#!/usr/bin/env python3
"""Build one binary and print its path: build-bin.py MANIFEST BIN [cargo build options]."""

import json
import subprocess
import sys
from pathlib import Path


def main(manifest: str, binary: str, *options: str) -> None:
    root = Path(__file__).resolve().parent.parent
    expected_manifest = (root / manifest).resolve()
    result = subprocess.run(
        [
            "cargo", "build", "--locked", "--message-format=json-render-diagnostics",
            "--manifest-path", manifest, "--bin", binary, *options,
        ],
        cwd=root,
        stdout=subprocess.PIPE,
    )
    if result.returncode:
        sys.exit(result.returncode)
    for line in reversed(result.stdout.splitlines()):
        if not line.startswith(b"{"):
            continue
        artifact = json.loads(line)
        if (
            artifact.get("reason") == "compiler-artifact"
            and artifact["target"]["name"] == binary
            and "bin" in artifact["target"]["kind"]
            and Path(artifact["manifest_path"]).resolve() == expected_manifest
            and artifact.get("executable")
        ):
            print(artifact["executable"])
            return
    sys.exit(f"Cargo did not report an executable for {binary}")


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8")
    if len(sys.argv) < 3:
        sys.exit("usage: build-bin.py MANIFEST BIN [cargo build options]")
    main(*sys.argv[1:])
