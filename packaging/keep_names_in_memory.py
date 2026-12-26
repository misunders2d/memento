"""Keep the small tables that every Memento recall reads in the system's file cache.

Names, aliases, candidates and their word indexes are less than one hundredth of the database,
and a recall reads them in thousands of places. Whatever reads much of the rest once, such as a
backup or an import, pushes them out, and then each question waits for the disk. Reading them
once a minute tells the system that they are in use; from memory that takes under a second.

Run it on the server, as the user that owns the data directory. It reads only, prints no
contents, and Memento does not depend on it: stopping it only ends the protection.

    python3 -I keep_names_in_memory.py <data directory>/memory.sqlite
"""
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


def part(db, name, one):
    """Reads one table or index from its start, for at most `one` seconds: (bytes, finished)."""
    start = look = time.monotonic()
    size = 0
    # One row for each page, also those of long values. Closing the cursor ends the transaction.
    rows = db.execute("SELECT pgsize FROM dbstat WHERE name=?", (name,))
    try:
        while got := rows.fetchmany(LOOK):
            size += sum(row[0] for row in got)
            now = time.monotonic()
            if now - start > one:
                return size, False
            if now - look > DISK:
                time.sleep(min(now - look, one))
            look = time.monotonic()
        return size, True
    finally:
        rows.close()


def read(path, one=ONE, most=MOST):
    """One round over the small tables: (bytes, longest transaction in seconds, unfinished)."""
    db = sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=1, isolation_level=None)
    try:
        db.execute("PRAGMA cache_size=-1024")
        db.execute("PRAGMA mmap_size=0")
        marks = ",".join("?" * len(TABLES))
        names = db.execute(f"SELECT name FROM sqlite_master WHERE rootpage>0 AND tbl_name IN ({marks})", TABLES).fetchall()
        total, longest, unfinished = 0, 0.0, []
        for (name,) in names:
            before = -1
            while True:
                start = time.monotonic()
                size, finished = part(db, name, one)
                longest = max(longest, time.monotonic() - start)
                # What was reached is in memory now, so the next try gets further. If it does
                # not, the table waits for the next round.
                if finished or size <= before:
                    break
                before = size
                time.sleep(one / 2)
            total += size
            if not finished:
                unfinished.append(name)
            if total > most:
                unfinished.append("too much")
                break
        return total, longest, unfinished
    finally:
        db.close()


def main():
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    first = True
    while True:
        start = time.monotonic()
        try:
            size, longest, unfinished = read(sys.argv[1])
            took = time.monotonic() - start
            if first or took > SLOW or unfinished:
                print(f"{size >> 20} MB in {took:.1f} s, longest transaction {longest:.2f} s, unfinished {unfinished}", flush=True)
            first = False
        except sqlite3.Error as error:
            print(f"not read, tried again in {EVERY} s: {type(error).__name__}", flush=True)
        time.sleep(EVERY)


if __name__ == "__main__":
    main()
