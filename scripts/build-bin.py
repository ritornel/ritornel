#!/usr/bin/env python3
"""Build one binary and print its path: build-bin.py MANIFEST BIN [cargo build options]."""

import json
import subprocess
import sys
from pathlib import Path


def main(manifest: str, binary: str, *options: str) -> None:
    result = subprocess.run(
        [
            "cargo", "build", "--locked", "--message-format=json-render-diagnostics",
            "--manifest-path", manifest, "--bin", binary, *options,
        ],
        cwd=Path(__file__).resolve().parent.parent,
        stdout=subprocess.PIPE,
    )
    if result.returncode:
        sys.exit(result.returncode)
    for line in result.stdout.splitlines():
        artifact = json.loads(line)
        if (
            artifact["reason"] == "compiler-artifact"
            and artifact["target"]["name"] == binary
            and "bin" in artifact["target"]["kind"]
            and artifact.get("executable")
        ):
            print(artifact["executable"])
            return
    sys.exit(f"Cargo did not report an executable for {binary}")


if __name__ == "__main__":
    main(*sys.argv[1:])
