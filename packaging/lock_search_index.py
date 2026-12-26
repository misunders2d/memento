"""Keep Memento's active search index files in RAM (mlock on the shared page cache).

Reads only. Stopping this process releases every lock.
"""
import ctypes, os, signal, stat, sys, time

ROOT = sys.argv[1]
LIMIT = 2 * 1024**3      # never lock more than this
CHUNK = 8 * 1024**2      # lock in small steps so recalls get disk turns
libc = ctypes.CDLL(None, use_errno=True)
libc.mmap.restype = ctypes.c_void_p
libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long]
libc.mlock.argtypes = libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
held = {}                # (inode, size) -> (address, size)


def wanted():
    out = {}
    for base, folders, names in os.walk(ROOT):
        folders[:] = [name for name in folders if name != "wal"]
        for name in names:
            path = os.path.join(base, name)
            try:
                st = os.stat(path, follow_symlinks=False)
            except FileNotFoundError:
                continue
            if not stat.S_ISREG(st.st_mode):
                continue
            # Mostly-empty files: locking their holes would waste RAM.
            if st.st_size and st.st_blocks * 512 * 2 >= st.st_size:
                out[(st.st_ino, st.st_size)] = path
    return out


def lock(path, size):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    try:
        at = libc.mmap(None, size, 1, 1, fd, 0)   # PROT_READ, MAP_SHARED
    finally:
        os.close(fd)
    if at in (None, ctypes.c_void_p(-1).value):
        raise OSError(ctypes.get_errno(), "mmap")
    for off in range(0, size, CHUNK):
        if libc.mlock(at + off, min(CHUNK, size - off)):
            err = ctypes.get_errno()
            libc.munmap(at, size)
            raise OSError(err, "mlock")
        time.sleep(0.02)
    return at, size


said = {}                # what was said about a file that could not be locked
while True:
    now = wanted()
    said = {key: error for key, error in said.items() if key in now}
    changed = False
    for key in [k for k in held if k not in now]:
        libc.munmap(*held.pop(key))
        changed = True
    for key, path in now.items():
        if key in held or sum(s for _, s in held.values()) + key[1] > LIMIT:
            continue
        try:
            held[key] = lock(path, key[1])
            changed = True
            said.pop(key, None)
        except OSError as error:
            if said.get(key) != error.errno:
                print("skipped one file:", type(error).__name__, error.errno, flush=True)
            said[key] = error.errno
    if changed:
        print(f"{len(held)} files, {sum(s for _, s in held.values()) / 1e6:.0f} MB locked", flush=True)
    time.sleep(20)
