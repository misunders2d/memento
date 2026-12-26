"""Hold the small tables that every Memento recall reads in memory.

Names, aliases, candidates and their word indexes are less than one hundredth of the database,
and a recall reads them in thousands of places. Whenever the server is short of memory the system
drops some of them, and then each question waits for the disk. This finds their pages and locks
them (mlock); every few minutes it adds the new ones and lets go of those no longer in use.

Run it on the server, as the user that owns the data directory. It reads only, prints no
contents, and Memento does not depend on it: when it stops, the system lets go of the pages. Stop
it before `compact`, which needs the database for itself at its end.

    python3 -I hold_names_in_memory.py <data directory>/memory.sqlite [most MB]
"""
import array
import ctypes
import itertools
import os
import signal
import sqlite3
import sys
import time

EVERY = 300  # seconds between two rounds
ONE = 0.5  # longest read transaction in seconds: a longer one holds back the write-ahead log
PART = 256  # pages locked before looking at the clock
DISK = 0.02  # if they took longer they came from the disk: recalls get it as long again
MOST = 768  # MB; more is never locked
LONGEST = 600  # seconds for one round; what is missing then waits for the next one
ROOM = 64 << 30  # the database may grow by this much before a new start is needed
# The large tables that a recall also reads, evidence and messages, are not among them.
TABLES = """node_versions node_stats node_fts_data node_fts_idx node_fts_content node_fts_docsize
node_fts_documents alias_fts_data alias_fts_idx alias_fts_content alias_fts_docsize candidates
candidate_decisions candidate_entity_matches candidate_fts_data candidate_fts_idx
candidate_fts_content candidate_fts_docsize edge_versions entity_merges forgotten_targets
forgotten_sources memory_types recall_population_v1 historical_parked_candidates media_files
captured_media query_feedback""".split()


class Held:
    """The locked pages of one file."""

    def __init__(self, path, size, most):
        if not size or size % os.sysconf("SC_PAGE_SIZE"):
            sys.exit("no database, or one with smaller pages than the system's: nothing can be held")
        self.size, self.most, self.pages = size, most, set()
        self.c = ctypes.CDLL(None, use_errno=True)
        word, address = ctypes.c_size_t, ctypes.c_void_p
        self.c.mmap.restype = address
        self.c.mmap.argtypes = [address, word, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long]
        self.c.mlock.argtypes = self.c.munlock.argtypes = self.c.munmap.argtypes = [address, word]
        self.c.madvise.argtypes = [address, word, ctypes.c_int]
        file = os.open(path, os.O_RDONLY)
        try:
            now = os.fstat(file)
            self.path = path
            self.file = (now.st_dev, now.st_ino)
            self.length = now.st_size + ROOM
            self.start = self.c.mmap(None, self.length, 1, 1, file, 0)  # read only, shared
        finally:
            os.close(file)
        if self.start in (None, ctypes.c_void_p(-1).value):
            raise OSError(ctypes.get_errno(), "mmap")
        # Only the pages asked for: those between them belong to other tables.
        self.call("madvise", self.start, self.length, 1)

    def call(self, name, *values):
        if getattr(self.c, name)(*values):
            raise OSError(ctypes.get_errno(), f"{name}: {os.strerror(ctypes.get_errno())}")

    def same(self, path):
        now = os.stat(path)
        return self.file == (now.st_dev, now.st_ino) and now.st_size <= self.length

    def each(self, name, pages, end=float("inf")):
        """Locks or unlocks these pages, neighbours together, until `end` at the latest."""
        look, done = time.monotonic(), 0
        for _, run in itertools.groupby(enumerate(sorted(pages)), lambda x: x[1] - x[0]):
            run = [page for _, page in run]
            for at in range(0, len(run), PART):
                if time.monotonic() > end:
                    return
                some = run[at : at + PART]
                where = self.start + (some[0] - 1) * self.size, len(some) * self.size
                try:
                    self.call(name, *where)
                except OSError:
                    self.c.munlock(*where)  # a lock that failed counts all the same
                    self.pages.difference_update(some)
                    raise
                (self.pages.update if name == "mlock" else self.pages.difference_update)(some)
                done += len(some)
                if done >= PART:
                    if (took := time.monotonic() - look) > DISK:
                        time.sleep(min(took, ONE))
                    look, done = time.monotonic(), 0

    def add(self, pages, seen=frozenset(), end=float("inf")):
        """Locks those of the pages that fit under the limit; False if some did not. If room is
        short, pages not seen in this round go first, and no more of them than needed."""
        # The newest pages may still be in the write-ahead log only; the file has no place for them.
        there = os.stat(self.path).st_size // self.size
        new = sorted(page for page in set(pages) - self.pages if page <= there)
        room = lambda: max(0, self.most // self.size - len(self.pages))
        if len(new) > room():
            self.each("munlock", sorted(self.pages - set(pages) - seen)[: len(new) - room()])
        fits = len(new) <= room()
        self.each("mlock", new[: room()], end)
        return fits

    def keep(self, pages):
        """Lets go of all others."""
        self.each("munlock", self.pages - pages)

    def close(self):
        self.c.munmap(self.start, self.length)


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


def round_(path, held, one=ONE):
    """Finds the pages of the small tables and locks them: (longest transaction in seconds, what
    is not complete). Pages no longer in use are let go after a complete round, or when their place
    is needed."""
    db = sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=1, isolation_level=None)
    try:
        db.execute("PRAGMA cache_size=-1024")
        db.execute("PRAGMA mmap_size=0")
        marks = ",".join("?" * len(TABLES))
        names = db.execute(f"SELECT name FROM sqlite_master WHERE rootpage>0 AND tbl_name IN ({marks})", TABLES).fetchall()
        everything, longest, missing, end = set(), 0.0, [], time.monotonic() + LONGEST
        for (name,) in names:
            before = 0
            while True:
                start = time.monotonic()
                found, finished = part(db, name, one)
                longest = max(longest, time.monotonic() - start)
                # What was reached stays in memory now, so the next try gets further. If it does
                # not, the rest of the table waits for the next round.
                fits = held.add(found, everything, end)
                if finished or not fits or len(found) <= before or time.monotonic() > end:
                    break
                before = len(found)
            everything.update(found)
            if not fits:
                missing.append("limit reached")
                break
            if not finished:
                missing.append(name)
            if time.monotonic() > end:
                missing.append("out of time")
                break
        if not missing:
            held.keep(everything)
        return longest, missing
    finally:
        db.close()


def page_size(path):
    with open(path, "rb") as file:
        size = int.from_bytes(file.read(18)[16:], "big")
    return 65536 if size == 1 else size


def main():
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    path, most = sys.argv[1], int(sys.argv[2]) if len(sys.argv) > 2 else MOST
    held, told = Held(path, page_size(path), most << 20), None
    while True:
        try:
            if not held.same(path):
                sys.exit("another database file: starting again")
            start = time.monotonic()
            longest, missing = round_(path, held)
            now = missing or "all"
            if now != told:
                print(f"{len(held.pages) * held.size >> 20} MB held in {time.monotonic() - start:.1f} s, longest transaction {longest:.2f} s, missing: {missing or 'nothing'}", flush=True)
            told = now
        except (OSError, sqlite3.Error) as error:
            print(f"{type(error).__name__}: {error}; tried again in {EVERY} s", flush=True)
            told = None
        time.sleep(EVERY)


if __name__ == "__main__":
    main()
