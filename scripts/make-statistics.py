"""Makes the statistics that every library is given: crates/ritornel-store/statistics/.

SQLite plans a query by how many rows a table has and how many share a value. The
server gives it the same figures for every library, those of an ordinary one, so
that a plan is never made for the few albums somebody tried first. Run this after
a table or an index was added:

    mise run statistics                    invents a library, which takes minutes
    mise run statistics --data-dir <dir>   takes one that `ritornel-server invent` made
                                           with the options that `invented` gives it

Nothing in it is from a real library. What an invented one leaves empty is filled
with the amounts below, on a copy, and SQLite counts it all. The exact amounts
matter little. A plan changes with the size of a figure: whether a table has a few
rows or thousands, and whether a value picks out a few of them or most. So no value
may hold for a whole table where a library can have several, as a read for one of
them would then go through all. The script stops where the first columns of an index
of a thousand rows or more have the same values in every row. That is all it checks:
whether the other amounts are ordinary it cannot tell.
"""

import argparse
import pathlib
import random
import shutil
import sqlite3
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
OUT = ROOT / "crates/ritornel-store/statistics/library.tsv"
# A table that an invented library gives fewer rows than this needs an amount.
FEW = 1_000

# How many rows an ordinary library has, and of each column how many values there
# are: a number, the values themselves, or a pair of either and the share of rows
# that have one. A column that is not named has a value of its own in each row.
AMOUNTS = {
    "artist_image": (1_500, {"kind": ["portrait"]}),
    "artwork_display": (
        9_000,
        {"subject_kind": 4, "entity_id": (8_000, 0.9), "image_id": (8_000, 0.9)},
    ),
    "artwork_lookup": (
        30_000,
        {
            "subject_kind": 4,
            "subject_key": 10_000,
            "entity_id": (10_000, 0.9),
            "source": 6,
            "key_kind": 6,
            "lookup_key": 10_000,
            "match_scheme": (2, 0.5),
            "match_value": 8_000,
        },
    ),
    "artwork_offer": (
        40_000,
        {
            "subject_kind": 4,
            "subject_key": 10_000,
            "entity_id": (10_000, 0.9),
            "source": 6,
            "key_kind": 6,
            "lookup_key": 10_000,
            "image_id": (8_000, 0.2),
        },
    ),
    "credit_album": (12_000, {"match_scheme": 2, "match_value": 8_000, "source": 2}),
    "credit_document": (20_000, {"source": 2, "scheme": 4}),
    "curation_decision": (2_000, {"kind": 10, "withdraws_id": (1_000_000, 0.2)}),
    "device": (3, {"setup": ["ready"]}),
    "device_counter_snapshot": (
        20_000,
        {
            "endpoint_id": 2,
            "read_id": (50, 0.8),
            "device_object_id": 5_000,
            "object_key": 5_000,
        },
    ),
    "device_epoch": (6, {"device_id": 3, "number": 3, "ended_at_ms": (6, 0.5)}),
    "device_identity": (6, {"device_id": 3}),
    "device_object": (
        20_000,
        {
            "device_id": 3,
            "epoch_id": 6,
            "track_id": 8_000,
            "object_key": 10_000,
            "ended_at_ms": (1_000_000, 0.7),
        },
    ),
    "device_read": (
        300,
        {
            "kind": ["device_log", "device_counter"],
            "endpoint_id": 3,
            "read_group_uuid": (150, 0.5),
            "segment_ordinal": 2,
            "log_name": 2,
            "generation": 5,
        },
    ),
    "device_skip_choice": (100, {"device_id": 3}),
    "device_unmanaged": (3_000, {"device_id": 3}),
    "entity_emptied_memory": (2_000, {"entity_id": 1_000}),
    "entity_successor": (2_000, {"kind": 5, "successor_id": 1_500}),
    "history_adjustment": (500, {}),
    "history_adjustment_target": (
        1_500,
        {"adjustment_id": 500, "target_observation_id": 1_400},
    ),
    "history_delivery": (
        50_000,
        {
            "endpoint_id": 2,
            "state": ["accepted"] * 97 + ["pending", "unknown", "withdrawn"],
            "scrobble_observation_id": (1_000_000, 0.9),
        },
    ),
    "history_endpoint": (8, {"kind": ["player", "service", "import", "manual", "device_log"]}),
    "history_ingest_conflict": (20, {}),
    "import_run": (5, {}),
    "import_run_stream": (150_000, {"run_id": 5}),
    "library_meta": (1, {}),
    "library_revision": (100_000, {"command_uuid": (1_000_000_000, 0.2)}),
    "library_setting": (10, {}),
    "listener": (1, {}),
    "listener_rating": (
        10_000,
        {
            "listener_id": 1,
            "endpoint_id": (2, 0.5),
            "kind": 2,
            "source_item_id": 5_000,
        },
    ),
    "lookup_response": (
        3_000,
        {"catalog": 1, "request_kind": 1, "request_key": 2_500, "includes": 1},
    ),
    "release_identification": (8_600, {}),
    "schema_migration": (10, {}),
    "server": (3, {}),
    "service_account": (2, {}),
    "sidecar": (2_000, {"source_id": 3, "current": [1, 1, 1, 0]}),
    "source": (6, {"role": 3}),
    "sync_action": (
        2_000,
        {"run_id": 5, "device_id": 3, "state": ["done"] * 9 + ["planned"]},
    ),
    "sync_rule": (10, {"device_id": 3}),
    "sync_run": (300, {"device_id": 3, "ended_at_ms": (1_000_000, 0.99)}),
}

# Indexes of a few rows of a large table that an invented library has none of: how
# many it holds in an ordinary one, and how many of them share a value.
PARTIAL = {
    "observation_continuation": (2_000, 1),
    "observation_device_object": (20_000, 4),
}


# An invented history is one account's, with every play dated and counted, and its
# artists have no MusicBrainz ID. An ordinary one has several sources, one of them
# small, plays that were skipped, and imports from before anybody said where they lived.
SPREAD = """
    UPDATE history_observation SET endpoint_id =
      CASE WHEN id % 250 = 0 THEN 5 WHEN id % 20 < 8 THEN 1 WHEN id % 20 < 15 THEN 2
           WHEN id % 20 < 19 THEN 3 ELSE 4 END;
    UPDATE history_observation SET kind =
      CASE endpoint_id WHEN 2 THEN 'stream_import' WHEN 3 THEN 'capture'
                       WHEN 4 THEN 'device_log' ELSE 'scrobble_import' END;
    UPDATE play_event SET counts = id % 10 > 0, excluded = id % 200 = 1;
    UPDATE play_event SET local_date_ymd = NULL, month_day = NULL WHERE id % 3 = 0;
    UPDATE play_event_artist SET counted = play_event_id % 10 > 0;
    UPDATE play_event_artist SET local_date_ymd = NULL WHERE play_event_id % 3 = 0;
    UPDATE artist SET listed = 0 WHERE id % 20 = 0;
    INSERT INTO artist_key (key_kind, key_value, artist_id, rev)
      SELECT 'mbid', 'id of ' || artist_id, artist_id, 1 FROM artist_key WHERE id % 2;
"""

# Columns that have one value in an ordinary library.
ONE_VALUE = {
    "catalog",
    "hash_scheme",
    "includes",
    "listener_id",
    "request_kind",
}


def value(kind: str, number: int) -> object:
    match kind:
        case "INTEGER":
            return number
        case "REAL":
            return float(number)
        case "BLOB":
            return number.to_bytes(16)
        case _:
            return f"{number:012}"


def fill(db: sqlite3.Connection, table: str, rows: int, columns: dict) -> None:
    """Empties a table and fills it. Checks are off: only the amounts matter."""
    info = [c for c in db.execute(f'PRAGMA table_xinfo("{table}")') if c[6] == 0]
    if unknown := columns.keys() - {c[1] for c in info}:
        sys.exit(f"{table} has no column {', '.join(sorted(unknown))}: correct AMOUNTS")
    draw = random.Random(table)
    db.execute(f'DELETE FROM "{table}"')

    def one(row: int, name: str, kind: str) -> object:
        of = columns.get(name)
        if isinstance(of, tuple):
            of, share = of
            if draw.random() >= share:
                return None
        if isinstance(of, list):
            return of[row % len(of)]
        return value(kind, row if of is None else draw.randrange(of) + 1)

    marks = ", ".join("?" * len(info))
    db.executemany(
        f'INSERT OR IGNORE INTO "{table}" ({", ".join(c[1] for c in info)}) VALUES ({marks})',
        ([one(row, c[1], c[2]) for c in info] for row in range(1, rows + 1)),
    )


def statistics(source: pathlib.Path) -> list[str]:
    log = source.with_name(source.name + "-wal")
    if log.exists() and log.stat().st_size:
        sys.exit(f"{log} is not empty: stop the server first, or a part would be missing")
    with tempfile.TemporaryDirectory() as scratch:
        path = pathlib.Path(scratch) / source.name
        shutil.copyfile(source, path)
        db = sqlite3.connect(path)
        db.executescript("PRAGMA foreign_keys = OFF; PRAGMA ignore_check_constraints = ON;")
        triggers = db.execute("SELECT name FROM sqlite_schema WHERE type = 'trigger'").fetchall()
        for (name,) in triggers:
            db.execute(f'DROP TRIGGER "{name}"')
        tables = db.execute(
            "SELECT name FROM sqlite_schema WHERE type = 'table'"
            " AND name NOT LIKE 'sqlite_%' AND name NOT LIKE 'search_text%'"
        ).fetchall()
        if gone := AMOUNTS.keys() - {name for (name,) in tables}:
            sys.exit(f"there is no table {', '.join(sorted(gone))}: correct AMOUNTS")
        for (table,) in tables:
            if table in AMOUNTS:
                fill(db, table, *AMOUNTS[table])
            elif db.execute(f'SELECT count(*) FROM "{table}"').fetchone()[0] < FEW:
                sys.exit(f"{table} is empty in an invented library: say in AMOUNTS what it holds")
        db.executescript(SPREAD)
        db.executescript("DROP TABLE IF EXISTS sqlite_stat1; ANALYZE;")
        found = {
            (table, index or ""): stat
            for table, index, stat in db.execute("SELECT tbl, idx, stat FROM sqlite_stat1")
        }
        for table, index in db.execute(
            "SELECT tbl_name, name FROM sqlite_schema WHERE type = 'index'"
        ).fetchall():
            if found.get((table, index), "0").startswith("0"):
                if index not in PARTIAL:
                    sys.exit(f"{index} holds nothing: say in AMOUNTS or PARTIAL what it holds")
                found[table, index] = " ".join(map(str, PARTIAL[index]))
            rows, *shares = map(int, found[table, index].split())
            columns = db.execute(f'PRAGMA index_info("{index}")').fetchall()
            for (_, _, column), share in zip(columns, shares, strict=True):
                if rows >= FEW and share == rows and column not in ONE_VALUE:
                    sys.exit(f"every row of {index} has one {column}: spread it, or add ONE_VALUE")
        db.close()
    return sorted(f"{table}\t{index}\t{stat}" for (table, index), stat in found.items())


def invented(scratch: pathlib.Path) -> pathlib.Path:
    data = scratch / "data"
    data.mkdir()
    (scratch / "root").mkdir()
    command = ["cargo", "run", "--locked", "--release", "--package", "ritornel-server"]
    command += ["--features", "invent", "--", "invent"]
    command += ["--albums", "8600", "--plays", "250000", "--zone", "Europe/Berlin"]
    command += ["--now", "1794744000000"]  # 15 November 2026
    command += ["--data-dir", str(data), "--root", str(scratch / "root")]
    subprocess.run(command, cwd=ROOT, check=True)
    return data


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--data-dir", type=pathlib.Path)
    given = parser.parse_args().data_dir
    with tempfile.TemporaryDirectory() as scratch:
        data = given or invented(pathlib.Path(scratch))
        rows = statistics(data / "library.db")
        OUT.write_text("\n".join(rows) + "\n", newline="\n")
        print(f"{OUT.relative_to(ROOT)}: {len(rows)} rows")


if __name__ == "__main__":
    main()
