"""Check the wire against its trunk merge-base and released compatibility floor."""

import argparse
import hashlib
import json
import os
import pathlib
import re
import subprocess
import sys
import tomllib
import sqlite3
from dataclasses import dataclass

import contract_schema as schemas
import contract_replica as replica

os.chdir(pathlib.Path(__file__).resolve().parent.parent)

META = "contract/version.toml"
SCHEMA = "contract/contract.json"
SQL = "schema/replica.sql"
LEGACY = "contract/contract.version"
TRUNKS = ("origin/main", "origin/v0.2")


def fail(message: str) -> None:
    print(f"error: {message}", file=sys.stderr)
    sys.exit(1)


def git(*args: str) -> str | None:
    """Git's output, or None if it fails."""
    done = subprocess.run(
        ["git", *args], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, encoding="utf-8"
    )
    return done.stdout if done.returncode == 0 else None


def resolve_trunk_base() -> str:
    """Find the trunk merge-base against origin/main or origin/v0.2."""
    candidates: list[tuple[str, str]] = []
    for ref in TRUNKS:
        mb = (git("merge-base", "HEAD", ref) or "").strip()
        if mb:
            candidates.append((ref, mb))

    if not candidates:
        fail(
            "cannot find where this leaves origin/main or origin/v0.2: "
            "fetch them, or set RITORNEL_CONTRACT_BASE"
        )
    if len(candidates) == 1:
        return candidates[0][1]

    (_, mb_a), (_, mb_b) = candidates[0], candidates[1]
    if mb_a == mb_b:
        return mb_a
    if git("merge-base", "--is-ancestor", mb_a, mb_b) is not None:
        return mb_b
    if git("merge-base", "--is-ancestor", mb_b, mb_a) is not None:
        return mb_a
    fail(
        f"ambiguous trunk base: HEAD has incomparable merge-bases with "
        f"{candidates[0][0]} ({mb_a[:12]}) and {candidates[1][0]} ({mb_b[:12]}); "
        f"set RITORNEL_CONTRACT_BASE"
    )


def source(path, ref=None):
    if ref:
        return git("show", f"{ref}:{path}")
    p = pathlib.Path(path)
    return p.read_text(encoding="utf-8") if p.is_file() else None


@dataclass
class Contract:
    version: int
    floor: int
    wire: dict
    replica: dict
    digest: str

    @classmethod
    def read(cls, ref=None):
        text = source(SCHEMA, ref)
        if not text:
            raise ValueError(f"cannot read {SCHEMA} at {ref or 'HEAD'}")
        doc = json.loads(text)
        version = doc["contractVersion"]
        floor = doc.get("minContractVersion", version)
        if type(version) is not int or type(floor) is not int or not 0 < floor <= version:
            raise ValueError("invalid contractVersion/minContractVersion")
        schemas.validate(doc)
        wire = schemas.wire(doc)
        ddl = replica.catalog(source(SQL, ref))
        legacy = source(LEGACY, ref) or ""
        fingerprint = re.search(r"^digest ([0-9a-f]+)$", legacy, re.M)
        if not fingerprint or f"version {version}" not in legacy.splitlines():
            raise ValueError(f"{LEGACY} disagrees with {SCHEMA}")
        data = schemas.canonical([wire, ddl, fingerprint[1]]).encode()
        return cls(version, floor, wire, ddl, hashlib.sha256(data).hexdigest())

    def compare(self, old, ref, trunk):
        changed = (self.digest, self.floor) != (old.digest, old.floor)
        if trunk and self.version != old.version + int(changed):
            raise ValueError(f"expected CONTRACT_VERSION {old.version + int(changed)} against {ref}, got {self.version}")
        if not trunk and self.version == old.version and changed:
            raise ValueError(f"version {self.version} differs from pinned release {ref}")
        if self.floor < old.floor or self.version < old.version:
            raise ValueError(f"contract version or floor moved backwards against {ref}")
        if self.floor > old.version:
            return  # Peers at that revision are outside the supported range.
        diff = schemas.Comparison(old.wire, self.wire, old.version, self.version)
        problems = list(diff.changes()) + list(replica.changes(old.replica, self.replica))
        if problems:
            raise ValueError(f"breaks supported version {old.version} at {ref}: " + "; ".join(problems[:10]))


def check_versions(current):
    for file, pattern, expected in [
        ("crates/ritornel-contract/src/lib.rs", r"^pub const CONTRACT_VERSION: u32 = (\d+);$", current.version),
        ("contract/contract.ts", r"^export const CONTRACT_VERSION = (\d+);$", current.version),
        ("contract/RitornelContract.swift", r"^public let CONTRACT_VERSION = (\d+)$", current.version),
        ("contract/RitornelContract.swift", r"^public let MIN_CONTRACT_VERSION = (\d+)$", current.floor),
    ]:
        if re.findall(pattern, source(file) or "", re.M) != [str(expected)]:
            raise ValueError(f"{file} does not declare expected version {expected}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write-version", action="store_true")
    args = parser.parse_args()
    current = Contract.read()
    check_versions(current)
    meta = tomllib.loads(source(META) or "")
    pin = meta.get("floor_commit", "")
    if not isinstance(pin, str) or pin.startswith("-") or pin.strip() != pin:
        raise ValueError("invalid floor_commit")
    expected = dict(contract_version=current.version, min_contract_version=current.floor,
                    floor_commit=pin, wire_digest=current.digest)
    if args.write_version:
        pathlib.Path(META).write_text("".join(f"{k} = {json.dumps(v)}\n" for k, v in expected.items()),
                                      encoding="utf-8", newline="\n")
        return
    if meta != expected:
        raise ValueError(f"{META} disagrees with the generated contract; run mise run contract")
    ref = os.environ.get("RITORNEL_CONTRACT_BASE")
    if ref is None:
        ref = resolve_trunk_base()
    if not ref.strip():
        raise ValueError("empty RITORNEL_CONTRACT_BASE")
    old = Contract.read(ref)
    current.compare(old, ref, trunk=True)
    previous_pin = tomllib.loads(source(META, ref) or "").get("floor_commit", "")
    if previous_pin and not pin:
        raise ValueError("cannot clear the released floor_commit")
    if pin:
        floor = Contract.read(pin)
        if floor.version > current.floor:
            raise ValueError(f"floor_commit {pin} has version {floor.version}, above compatibility floor {current.floor}")
        current.compare(floor, pin, trunk=False)
    print(f"Contract version: ok ({current.version}, {ref} at {old.version}, floor {current.floor}).")


if __name__ == "__main__":
    try:
        main()
    except (KeyError, OSError, ValueError, sqlite3.Error) as error:
        fail(str(error))
