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
RELEASED = "origin/main"
# The one version amended in place: it has not shipped while the release
# branch carries an older one. Every later version is raised once instead.
UNRELEASED = 18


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


def released_version() -> int | None:
    """The contract version the release branch carries, or None where it cannot be read."""
    found = re.search(r"^version (\d+)$", source(LEGACY, RELEASED) or "", re.M)
    return int(found[1]) if found else None


def source(path, ref=None):
    if ref is not None:
        return git("show", f"{ref}:{path}")
    p = pathlib.Path(path)
    return p.read_text(encoding="utf-8") if p.is_file() else None


@dataclass
class Contract:
    version: int
    floor: int
    pin: str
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
        metadata = source(META, ref)
        if metadata is None and ref is not None and git("log", "-1", "--format=%H", ref, "--", META) == "":
            floor, pin = version, ""  # Historical contracts predate explicit floor policy.
        else:
            policy = tomllib.loads(metadata or "")
            if policy.keys() != {"min_contract_version", "floor_commit"}:
                raise ValueError(f"{META} must specify min_contract_version and floor_commit")
            floor, pin = policy["min_contract_version"], policy["floor_commit"]
        if type(version) is not int or type(floor) is not int or not 0 < floor <= version:
            raise ValueError("invalid contract version or minimum supported version")
        if "minContractVersion" in doc and doc["minContractVersion"] != floor:
            raise ValueError(f"{SCHEMA} disagrees with {META} about the floor")
        if not isinstance(pin, str) or pin.startswith("-") or pin.strip() != pin:
            raise ValueError("invalid floor_commit")
        schemas.validate(doc)
        wire = schemas.wire(doc)
        ddl = replica.catalog(source(SQL, ref))
        legacy = source(LEGACY, ref) or ""
        fingerprint = re.search(r"^digest ([0-9a-f]+)$", legacy, re.M)
        if not fingerprint or f"version {version}" not in legacy.splitlines():
            raise ValueError(f"{LEGACY} disagrees with {SCHEMA}")
        data = schemas.canonical([wire, sorted(ddl.items()), fingerprint[1]]).encode()
        return cls(version, floor, pin, wire, ddl, hashlib.sha256(data).hexdigest())

    def compare(self, old, ref, trunk, released=None):
        changed = (self.digest, self.floor) != (old.digest, old.floor)
        # Before the release branch carries it, no peer at the unreleased
        # version has shipped, so a change amends that version in place.
        amended = (trunk and changed and released is not None and released < UNRELEASED
                   and old.version == old.floor == self.version == self.floor == UNRELEASED)
        if trunk and not amended and self.version != old.version + int(changed):
            raise ValueError(f"expected CONTRACT_VERSION {old.version + int(changed)} against {ref}, got {self.version}")
        if not trunk and self.version == old.version and changed:
            raise ValueError(f"version {self.version} differs from pinned release {ref}")
        if self.floor < old.floor or self.version < old.version:
            raise ValueError(f"contract version or floor moved backwards against {ref}")
        if self.floor > old.version or amended:
            return amended  # Peers at that revision are outside the supported range, or never shipped.
        diff = schemas.Comparison(old.wire, self.wire, old.version, self.version)
        problems = list(diff.changes()) + list(replica.changes(old.replica, self.replica))
        if problems:
            raise ValueError(f"breaks supported version {old.version} at {ref}: " + "; ".join(problems[:10]))
        return False


def check_versions(current):
    for file, pattern, expected in [
        ("crates/ritornel-contract/src/lib.rs", r"^pub const CONTRACT_VERSION: u32 = (\d+);$", current.version),
        ("crates/ritornel-contract/src/lib.rs", r"^pub const MIN_CONTRACT_VERSION: u32 = (\d+);$", current.floor),
        ("contract/contract.ts", r"^export const CONTRACT_VERSION = (\d+);$", current.version),
        ("contract/contract.ts", r"^export const MIN_CONTRACT_VERSION = (\d+);$", current.floor),
        ("contract/RitornelContract.swift", r"^public let CONTRACT_VERSION = (\d+)$", current.version),
        ("contract/RitornelContract.swift", r"^public let MIN_CONTRACT_VERSION = (\d+)$", current.floor),
    ]:
        if re.findall(pattern, source(file) or "", re.M) != [str(expected)]:
            raise ValueError(f"{file} does not declare expected version {expected}")


def main():
    argparse.ArgumentParser(description=__doc__).parse_args()
    current = Contract.read()
    check_versions(current)
    pin = current.pin
    ref = os.environ.get("RITORNEL_CONTRACT_BASE")
    if ref is None:
        ref = resolve_trunk_base()
    if not ref.strip():
        raise ValueError("empty RITORNEL_CONTRACT_BASE")
    old = Contract.read(ref)
    released = released_version()
    amended = current.compare(old, ref, trunk=True, released=released)
    if old.pin and not pin:
        raise ValueError("cannot clear the released floor_commit")
    if pin:
        floor = Contract.read(pin)
        if floor.version > current.floor:
            raise ValueError(f"floor_commit {pin} has version {floor.version}, above compatibility floor {current.floor}")
        current.compare(floor, pin, trunk=False)
    note = f", amended in place above released {released}" if amended else ""
    print(f"Contract version: ok ({current.version}, {ref} at {old.version}, floor {current.floor}{note}).")


if __name__ == "__main__":
    try:
        main()
    except (KeyError, OSError, ValueError, sqlite3.Error) as error:
        fail(str(error))
