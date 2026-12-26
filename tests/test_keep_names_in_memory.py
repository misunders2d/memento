import contextlib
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
    with contextlib.closing(sqlite3.connect(file)) as db, db:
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
    with contextlib.closing(sqlite3.connect(file)) as db:
        return sum(db.execute("SELECT sum(pgsize) FROM dbstat WHERE name=?", (n,)).fetchone()[0] for n in names)


def test_finds_the_small_tables_with_their_indexes_and_no_message(database):
    pages, page, _, unfinished = keep.walk(database)
    assert len(pages) * page == size(database, "node_versions", "by_name", "candidates")
    assert len(set(pages)) == len(pages)
    assert unfinished == []


def test_a_transaction_ends_at_its_limit_and_the_table_waits(database):
    # Nothing fits into no time: each table is given up after two tries that got equally far.
    pages, _, longest, unfinished = keep.walk(database, one=0)
    assert sorted(unfinished) == ["by_name", "candidates", "node_versions"]
    assert 0 < len(pages) <= 3 * keep.LOOK
    assert longest < 0.1


def test_stops_when_the_tables_are_not_small_any_more(database):
    *_, unfinished = keep.walk(database, most=100_000)
    assert unfinished[-1] == "too much"


def test_reads_the_pages_again_from_the_file(database, monkeypatch):
    seen = []
    pread = keep.os.pread
    monkeypatch.setattr(keep.os, "pread", lambda file, size, at: seen.append((at, len(got := pread(file, size, at)))) or got)
    keep.touch(database, [1, 3], 4096)
    assert seen == [(0, 4096), (8192, 4096)]


def test_holds_no_transaction_after_a_round_and_changes_nothing(database):
    before = database.read_bytes()
    keep.walk(database)
    with contextlib.closing(sqlite3.connect(database, timeout=0.1)) as db:
        db.execute("INSERT INTO node_versions(name) VALUES('new')")
        db.rollback()
        assert db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()[0] == 0
    assert database.read_bytes() == before
