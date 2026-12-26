import importlib.util
import sqlite3
from pathlib import Path

import pytest

path = Path(__file__).parents[1] / "packaging" / "keep_names_in_memory.py"
spec = importlib.util.spec_from_file_location("keep_names_in_memory", path)
keep = importlib.util.module_from_spec(spec)
spec.loader.exec_module(keep)


@pytest.fixture
def database(tmp_path):
    file = tmp_path / "memory.sqlite"
    with sqlite3.connect(file) as db:
        if not any(name == "ENABLE_DBSTAT_VTAB" for (name,) in db.execute("PRAGMA compile_options")):
            pytest.skip("this SQLite has no dbstat")
        db.execute("PRAGMA journal_mode=WAL")
        db.execute("CREATE TABLE candidates(id TEXT PRIMARY KEY, text TEXT) WITHOUT ROWID")
        db.execute("CREATE TABLE node_versions(id INTEGER PRIMARY KEY, name TEXT)")
        db.execute("CREATE INDEX by_name ON node_versions(name)")
        db.execute("CREATE TABLE episodes(seq INTEGER PRIMARY KEY, text TEXT)")
        db.executemany("INSERT INTO node_versions(name) VALUES(?)", [("name" * 50 + str(n),) for n in range(5000)])
        db.execute("INSERT INTO episodes(text) VALUES(?)", ("x" * 3_000_000,))
    yield file


def size(file, *names):
    with sqlite3.connect(file) as db:
        return sum(db.execute("SELECT sum(pgsize) FROM dbstat WHERE name=?", (n,)).fetchone()[0] for n in names)


def test_reads_the_small_tables_with_their_indexes_and_no_message(database):
    read, _, unfinished = keep.read(database)
    assert read == size(database, "node_versions", "by_name", "candidates")
    assert unfinished == []


def test_a_transaction_ends_at_its_limit_and_is_tried_again(database, monkeypatch):
    # A clock that moves 10 ms at each look: 1,000 pages do not fit into one short transaction.
    now = [0.0]

    def clock():
        now[0] += 0.01
        return now[0]

    monkeypatch.setattr(keep.time, "monotonic", clock)
    monkeypatch.setattr(keep.time, "sleep", lambda _: None)
    _, longest, unfinished = keep.read(database, one=0.05)
    assert longest < 0.1
    assert unfinished


def test_stops_when_the_tables_are_not_small_any_more(database):
    read, _, unfinished = keep.read(database, most=100_000)
    assert "too much" in unfinished
    assert read < size(database, "node_versions", "by_name", "candidates")


def test_holds_no_transaction_and_changes_nothing_after_a_round(database):
    before = database.read_bytes()
    keep.read(database)
    with sqlite3.connect(database, timeout=0.1) as db:
        assert db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()[0] == 0
    assert database.read_bytes() == before
