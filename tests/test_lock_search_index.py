import os
import subprocess
import sys
from pathlib import Path

script = Path(__file__).parents[1] / "packaging" / "lock_search_index.py"


def said(folder, wait=3):
    """What the helper prints within some seconds, and that it ends when told to."""
    helper = subprocess.Popen([sys.executable, "-I", script, folder], stdout=subprocess.PIPE, text=True)
    try:
        helper.wait(wait)
    except subprocess.TimeoutExpired:
        helper.terminate()
    out, _ = helper.communicate(timeout=10)
    assert helper.returncode == 0
    return out.splitlines()


def test_locks_the_index_files_and_nothing_else(tmp_path):
    index = tmp_path / "hot"
    (index / "0" / "wal").mkdir(parents=True)
    (index / "wal").mkdir()
    (index / "0" / "walk.bin").write_bytes(b"x" * 1_000_000)
    (index / "0" / "wal" / "log").write_bytes(b"x" * 1_000_000)
    (index / "wal" / "log").write_bytes(b"x" * 1_000_000)
    (index / "0" / "empty").touch()
    with open(index / "0" / "holes", "wb") as file:
        file.truncate(1_000_000)
    os.symlink(index / "0" / "walk.bin", index / "0" / ("link" * 20))
    for folder in (str(index), f"{index}/"):
        assert said(folder) == ["1 files, 1 MB locked"]
