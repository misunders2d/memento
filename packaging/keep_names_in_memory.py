"""Keep the small tables that every Memento recall reads in the system's file cache.

Names, aliases, candidates and their word indexes are less than one hundredth of the database,
and a recall reads them in thousands of places. Reading more of the rest than the service has
memory for, such as with a backup or deep questions to the archive, pushes many of them out, and
then each question waits for the disk. Reading them once a minute tells the system that they are
in use; from memory that takes about a second.

Run it on the server, as the user that owns the data directory. It reads only, prints no
contents, and Memento does not depend on it: stopping it only ends the protection. Stop it
before `compact`, which needs the database for itself at its end.

    python3 -I keep_names_in_memory.py <data directory>/memory.sqlite
"""
import array
import itertools
import os
import signal
import sqlite3
import sys
import time

EVERY = 60  # seconds between two rounds
ONE = 0.5  # longest read transaction in seconds: a longer one holds back the write-ahead log
DISK = 0.02  # LOOK pages that took longer came from the disk: recalls get it as long again
LOOK = 64
MOST = 1 << 30  # bytes; more is not small any more
SLOW = 10  # a round that took longer is printed
# The large tables that a recall also reads, evidence and messages, are not among them.
TABLES = """node_versions node_stats node_fts_data node_fts_idx node_fts_content node_fts_docsize
node_fts_documents alias_fts_data alias_fts_idx alias_fts_content alias_fts_docsize candidates
candidate_decisions candidate_entity_matches candidate_fts_data candidate_fts_idx
candidate_fts_content candidate_fts_docsize edge_versions entity_merges forgotten_targets
memory_types memory_dates_v1 recall_population_v1 historical_parked_candidates""".split()


def touch(path, pages, size):
    """Reads these pages from the file itself, without a transaction."""
    file = os.open(path, os.O_RDONLY)
    try:
        # Only these: the pages between them belong to other tables.
        os.posix_fadvise(file, 0, 0, os.POSIX_FADV_RANDOM)
        look = time.monotonic()
        for at, page in enumerate(sorted(pages), 1):
            os.pread(file, size, (page - 1) * size)
            if at % LOOK == 0:
                if (took := time.monotonic() - look) > DISK:
                    time.sleep(min(took, ONE))
                look = time.monotonic()
    finally:
        os.close(file)


def part(db, name, one):
    """The pages of one table or index, in at most `one` seconds: (pages, finished)."""
    start = time.monotonic()
    pages = array.array("L")
    # One row for each page, also those of long values. Closing the cursor ends the transaction.
    rows = db.execute("SELECT pageno FROM dbstat WHERE name=?", (name,))
    try:
        for (page,) in rows:
            pages.append(page)
            if time.monotonic() - start > one:
                return pages, False
        return pages, True
    finally:
        rows.close()


def walk(path, known, one=ONE, most=MOST):
    """Finds, and so reads, all pages of the small tables: ({table: pages}, size of a page,
    longest transaction in seconds, unfinished tables). An unfinished table keeps the pages
    `known` from the last round if these are more."""
    db = sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=1, isolation_level=None)
    try:
        db.execute("PRAGMA cache_size=-1024")
        db.execute("PRAGMA mmap_size=0")
        size = db.execute("PRAGMA page_size").fetchone()[0]
        marks = ",".join("?" * len(TABLES))
        names = db.execute(f"SELECT name FROM sqlite_master WHERE rootpage>0 AND tbl_name IN ({marks})", TABLES).fetchall()
        tables, longest, unfinished = {}, 0.0, []
        for (name,) in names:
            before = 0
            while True:
                start = time.monotonic()
                found, finished = part(db, name, one)
                took = time.monotonic() - start
                longest = max(longest, took)
                # What was reached is in memory now, so the next try gets further. If it does
                # not, the table waits for the next round.
                if finished or len(found) <= before:
                    break
                before = len(found)
                time.sleep(took)
            if not finished:
                unfinished.append(name)
                found = max(found, known.get(name, found), key=len)
            tables[name] = found
            if sum(map(len, tables.values())) * size > most:
                unfinished.append("too much")
                break
        return tables, size, longest, unfinished
    finally:
        db.close()


def main():
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    path, tables, size = sys.argv[1], {}, 0
    while True:
        start = time.monotonic()
        try:
            first = not tables
            if not first:
                # The pages of the last round: what was pushed out comes back without a transaction.
                touch(path, itertools.chain(*tables.values()), size)
            tables, size, longest, unfinished = walk(path, tables)
            took = time.monotonic() - start
            if first or took > SLOW or unfinished:
                print(f"{sum(map(len, tables.values())) * size >> 20} MB in {took:.1f} s, longest transaction {longest:.2f} s, unfinished {unfinished}", flush=True)
        except (OSError, sqlite3.Error) as error:
            print(f"not read, tried again in {EVERY} s: {type(error).__name__}: {error}", flush=True)
        time.sleep(EVERY)


if __name__ == "__main__":
    main()
