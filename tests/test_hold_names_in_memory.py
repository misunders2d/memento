import contextlib
import importlib.util
import re
import sqlite3
from pathlib import Path

import pytest

path = Path(__file__).parents[1] / "packaging" / "hold_names_in_memory.py"
spec = importlib.util.spec_from_file_location("hold_names_in_memory", path)
hold = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hold)

NAMES = ("node_versions", "by_name", "candidates")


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


@pytest.fixture
def held(database):
    made = hold.Held(database, hold.page_size(database), 6 << 20)
    yield made
    made.close()


def pages(file, *names):
    with contextlib.closing(sqlite3.connect(file)) as db:
        return {page for n in names for (page,) in db.execute("SELECT pageno FROM dbstat WHERE name=?", (n,))}


def locked():
    status = Path("/proc/self/status").read_text()
    return int(re.search(r"VmLck:\s+(\d+) kB", status)[1]) * 1024


def test_holds_the_small_tables_with_their_indexes_and_no_message(database, held):
    before = locked()
    assert hold.round_(database, held)[1] == []
    assert held.pages == pages(database, *NAMES)
    assert locked() - before == len(held.pages) * held.size


def test_adds_new_pages_and_lets_go_of_old_ones(database, held):
    hold.round_(database, held)
    first = set(held.pages)
    with contextlib.closing(sqlite3.connect(database)) as db, db:
        db.executemany("INSERT INTO candidates VALUES(?,?)", [(str(n), "text" * 100) for n in range(900)])
        db.execute("DELETE FROM node_versions WHERE id>2500")
    before = locked()
    hold.round_(database, held)
    assert held.pages == pages(database, *NAMES)
    assert held.pages - first and first - held.pages
    assert locked() - before == (len(held.pages) - len(first)) * held.size


def test_never_holds_more_than_the_limit(database):
    held = hold.Held(database, 4096, 20 * 4096)
    before = locked()
    for _ in range(2):
        assert hold.round_(database, held)[1] == ["limit reached"]
        assert len(held.pages) == 20 and locked() - before == 20 * 4096
    held.close()
    assert locked() == before


def test_pages_no_longer_in_use_make_room_for_new_ones(database):
    now = len(pages(database, *NAMES))
    held = hold.Held(database, 4096, (now + 20) * 4096)
    before = locked()
    assert hold.round_(database, held)[1] == []
    with contextlib.closing(sqlite3.connect(database)) as db, db:
        # The same rows in other places: old and new together are more than the limit.
        db.execute("CREATE TABLE copy AS SELECT * FROM node_versions")
        db.execute("INSERT INTO candidates SELECT id, name FROM copy WHERE id<=2000")
        db.execute("DELETE FROM node_versions WHERE id<=2500")
    new = pages(database, *NAMES)
    assert len(new) <= now + 20 < len(new | held.pages)
    with contextlib.closing(sqlite3.connect(database)) as db:
        db.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    assert hold.round_(database, held)[1] == []
    assert held.pages == new and locked() - before == len(new) * 4096
    held.close()


def test_makes_no_more_room_than_needed(database, monkeypatch):
    held = hold.Held(database, 4096, len(pages(database, *NAMES)) * 4096)
    hold.round_(database, held)
    with contextlib.closing(sqlite3.connect(database)) as db:
        db.execute("INSERT INTO node_versions(name) VALUES(?)", ("name" * 1500,))
        db.commit()
        db.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    gone, each = [], held.each
    monkeypatch.setattr(held, "each", lambda name, some, *end: (gone.extend(some if name == "munlock" else []), each(name, some, *end)))
    assert hold.round_(database, held)[1] == ["limit reached"]
    assert len(gone) <= 4 and len(held.pages) == held.most // 4096
    held.close()


def test_a_round_that_takes_too_long_lets_go_of_nothing(database, held, monkeypatch):
    hold.round_(database, held)
    monkeypatch.setattr(hold, "LONGEST", -1)
    assert hold.round_(database, held)[1] == ["out of time"]
    assert held.pages == pages(database, *NAMES)


def test_locking_stops_when_the_round_is_out_of_time(held, monkeypatch):
    clock = [0.0]
    monkeypatch.setattr(hold.time, "monotonic", lambda: clock[0])
    monkeypatch.setattr(hold.time, "sleep", lambda _: None)
    monkeypatch.setattr(held, "call", lambda *_: clock.__setitem__(0, clock[0] + 1))
    held.each("mlock", range(1, 5 * hold.PART + 1), end=1.5)
    assert held.pages == set(range(1, 2 * hold.PART + 1))


def test_pages_only_in_the_write_ahead_log_wait(database, held):
    with contextlib.closing(sqlite3.connect(database)) as writer:
        writer.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        end = database.stat().st_size // 4096
        writer.execute("PRAGMA wal_autocheckpoint=0")
        writer.executemany("INSERT INTO candidates VALUES(?,?)", [(str(n), "text" * 100) for n in range(2000)])
        writer.commit()
        before = locked()
        assert hold.round_(database, held)[1] == []
        assert max(pages(database, *NAMES)) > end >= max(held.pages)
        assert locked() - before == len(held.pages) * 4096
        writer.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        hold.round_(database, held)
        assert held.pages == pages(database, *NAMES)


def test_a_lock_that_failed_does_not_count(database, held):
    before, end = locked(), database.stat().st_size // 4096
    with pytest.raises(OSError, match="mlock"):
        held.each("mlock", [end, end + 1])
    assert held.pages == set() and locked() == before


def test_an_unfinished_table_goes_on_and_keeps_what_it_has(database, held, monkeypatch):
    whole, reach = hold.part, {}

    def slower(db, name, one):
        found, _ = whole(db, name, one)
        reach[name] = reach.get(name, 0) + 40
        return found[: reach[name]], reach[name] >= len(found)

    monkeypatch.setattr(hold, "part", slower)
    assert hold.round_(database, held)[1] == []
    assert held.pages == pages(database, *NAMES)
    # A round that gets no further than one page lets go of nothing.
    monkeypatch.setattr(hold, "part", whole)
    assert sorted(hold.round_(database, held, one=0)[1]) == sorted(NAMES)
    assert held.pages == pages(database, *NAMES)


def test_holds_no_transaction_between_two_tries(database, held, monkeypatch):
    whole, checked = hold.part, []
    monkeypatch.setattr(hold, "part", lambda db, name, one: (whole(db, name, one)[0][: 1 + len(checked)], len(checked) > 1))
    add = held.add

    def checkpoint(found, seen, end):
        with contextlib.closing(sqlite3.connect(database, timeout=0.1)) as db:
            db.execute("INSERT INTO node_versions(name) VALUES('new')")
            db.commit()
            checked.append(db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()[0])
        return add(found, seen, end)

    monkeypatch.setattr(held, "add", checkpoint)
    hold.round_(database, held)
    assert checked and set(checked) == {0}


def test_sees_what_the_service_writes_and_changes_nothing(database, held):
    before = database.read_bytes()
    hold.round_(database, held)
    assert database.read_bytes() == before
    with contextlib.closing(sqlite3.connect(database, timeout=0.1)) as db:
        db.execute("UPDATE node_versions SET name='other' WHERE id=7")
        db.commit()
        assert db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()[0] == 0
        assert db.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
        assert db.execute("SELECT name FROM node_versions WHERE id=7").fetchone()[0] == "other"


def test_pauses_as_long_as_the_disk_was_busy(held, monkeypatch):
    clock, sleeps = [0.0], []
    monkeypatch.setattr(hold.time, "monotonic", lambda: clock[0])
    monkeypatch.setattr(hold.time, "sleep", sleeps.append)
    monkeypatch.setattr(held, "call", lambda *_: clock.__setitem__(0, clock[0] + 0.1))
    held.each("mlock", range(1, 2 * hold.PART + 1))
    assert sleeps == pytest.approx([0.1, 0.1])


def test_another_file_in_its_place_is_noticed(database, held):
    assert held.same(database)
    copy = database.with_name("copy")
    copy.write_bytes(database.read_bytes())
    copy.rename(database)
    assert not held.same(database)


def test_a_failed_lock_says_why(held):
    with pytest.raises(OSError, match="mlock"):
        held.call("mlock", 4096, 4096)


def test_the_loop_goes_on_after_an_error_and_says_each_thing_once(database, monkeypatch, capsys):
    errors = iter([None, None, sqlite3.OperationalError("database is locked"), None])
    whole, rounds = hold.round_, []

    def once(path, held):
        rounds.append(1)
        if error := next(errors):
            raise error
        return whole(path, held)

    def stop(_):
        if len(rounds) == 4:
            raise KeyboardInterrupt

    monkeypatch.setattr(hold, "round_", once)
    monkeypatch.setattr(hold, "EVERY", -1)
    monkeypatch.setattr(hold.time, "sleep", lambda s: stop(s) if s == -1 else None)
    monkeypatch.setattr(hold.sys, "argv", ["hold", str(database), "6"])
    with pytest.raises(KeyboardInterrupt):
        hold.main()
    lines = capsys.readouterr().out.splitlines()
    assert [("held" in line, "locked" in line) for line in lines] == [(True, False), (False, True), (True, False)]


def test_every_table_exists_in_the_schema():
    root = Path(__file__).parents[1] / "crates"
    source = "\n".join(file.read_text() for file in root.rglob("*") if file.suffix in {".rs", ".sql"})
    for name in hold.TABLES:
        made = name.rsplit("_", 1)[0] if name.rsplit("_", 1)[-1] in {"data", "idx", "content", "docsize"} else name
        assert re.search(rf"CREATE (VIRTUAL )?TABLE (IF NOT EXISTS )?{made}\b", source), name
