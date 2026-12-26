import contextlib
import importlib.util
import re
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
    tables, page, _, unfinished = keep.walk(database, {})
    assert {name: len(pages) * page for name, pages in tables.items()} == {
        name: size(database, name) for name in ("node_versions", "by_name", "candidates")
    }
    assert len(set().union(*tables.values())) == sum(map(len, tables.values()))
    assert unfinished == []


def test_a_transaction_ends_at_its_limit_and_the_table_waits(database):
    # Nothing fits into no time: each table is given up after two tries that got equally far.
    tables, _, longest, unfinished = keep.walk(database, {}, one=0)
    assert sorted(unfinished) == ["by_name", "candidates", "node_versions"]
    assert {len(pages) for pages in tables.values()} == {1}
    assert longest < 0.1


def test_an_unfinished_table_keeps_the_pages_of_the_last_round(database):
    all_of_them, *_ = keep.walk(database, {})
    again, *_, unfinished = keep.walk(database, all_of_them, one=0)
    assert unfinished and again == all_of_them


def test_tries_a_table_again_as_long_as_it_gets_further(database, monkeypatch):
    # Each try reaches 40 pages more, and a pause as long as the try lies between them.
    whole, sleeps, reach = keep.part, [], {}

    def slower(db, name, one):
        pages, _ = whole(db, name, one)
        reach[name] = reach.get(name, 0) + 40
        return pages[: reach[name]], reach[name] >= len(pages)

    monkeypatch.setattr(keep, "part", slower)
    monkeypatch.setattr(keep.time, "sleep", sleeps.append)
    tables, page, _, unfinished = keep.walk(database, {})
    assert unfinished == [] and len(sleeps) > 2
    assert len(tables["node_versions"]) * page == size(database, "node_versions")


def test_holds_no_transaction_between_two_tries(database, monkeypatch):
    whole, checked = keep.part, []
    monkeypatch.setattr(keep, "part", lambda db, name, one: (whole(db, name, one)[0][: 1 + len(checked)], len(checked) > 1))

    def checkpoint(_):
        with contextlib.closing(sqlite3.connect(database, timeout=0.1)) as db:
            db.execute("INSERT INTO node_versions(name) VALUES('new')")
            db.commit()
            checked.append(db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()[0])

    monkeypatch.setattr(keep.time, "sleep", checkpoint)
    keep.walk(database, {})
    assert checked and set(checked) == {0}


def test_stops_when_the_tables_are_not_small_any_more(database):
    *_, unfinished = keep.walk(database, {}, most=100_000)
    assert unfinished[-1] == "too much"


def test_reads_the_pages_again_from_the_file(database, monkeypatch):
    seen = []
    pread = keep.os.pread
    monkeypatch.setattr(keep.os, "pread", lambda file, size, at: seen.append((at, len(got := pread(file, size, at)))) or got)
    keep.touch(database, [3, 1], 4096)
    assert seen == [(0, 4096), (8192, 4096)]


def test_pauses_as_long_as_the_disk_was_busy(database, monkeypatch):
    clock, sleeps = [0.0], []
    monkeypatch.setattr(keep.time, "monotonic", lambda: clock[0])
    monkeypatch.setattr(keep.time, "sleep", sleeps.append)
    monkeypatch.setattr(keep.os, "pread", lambda *_: clock.__setitem__(0, clock[0] + 0.001))
    keep.touch(database, range(1, 2 * keep.LOOK + 2), 4096)
    assert sleeps == pytest.approx([0.064, 0.064])


def test_every_table_exists_in_the_schema():
    root = Path(__file__).parents[1] / "crates"
    source = "\n".join(file.read_text() for file in root.rglob("*") if file.suffix in {".rs", ".sql"})
    for name in keep.TABLES:
        made = name.rsplit("_", 1)[0] if name.rsplit("_", 1)[-1] in {"data", "idx", "content", "docsize"} else name
        assert re.search(rf"CREATE (VIRTUAL )?TABLE (IF NOT EXISTS )?{made}\b", source), name


def test_holds_no_transaction_after_a_round_and_changes_nothing(database):
    before = database.read_bytes()
    keep.walk(database, {})
    with contextlib.closing(sqlite3.connect(database, timeout=0.1)) as db:
        db.execute("INSERT INTO node_versions(name) VALUES('new')")
        db.rollback()
        assert db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()[0] == 0
    assert database.read_bytes() == before
