"""Embedded in vmm-appliance. Never let SQLite create sidecars on stored data."""
from contextlib import closing
from pathlib import Path
import shutil
import sqlite3
import sys
import tempfile
import uuid


def verify(db, options):
    with closing(sqlite3.connect(db.as_uri() + options, uri=True)) as conn:
        conn.execute("PRAGMA trusted_schema=OFF")
        if not conn.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='node_settings'").fetchone():
            sys.exit(3)
        rows = conn.execute("SELECT value FROM node_settings WHERE key='node_id'").fetchmany(2)
        if not rows or rows[0][0] in (None, ""):
            sys.exit(3)
        if len(rows) != 1 or str(uuid.UUID(rows[0][0])) != rows[0][0]:
            raise ValueError("Invalid CoreSAN identity")
        # A canonical nil UUID is a placeholder, never proof of initialization.
        if not uuid.UUID(rows[0][0]).int:
            sys.exit(7)
        if reported is not None:
            try:
                parsed = uuid.UUID(reported)
            except ValueError:
                sys.exit(4)
            if not parsed.int or str(parsed) != reported:
                sys.exit(4)
            if reported != rows[0][0]:
                sys.exit(5)


def generation(path):
    try:
        info = path.stat()
    except FileNotFoundError:
        return None
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


reported = sys.stdin.read(37) if sys.argv[2:] == ["compare"] else None
db = Path(sys.argv[1])
wal = db.with_suffix(".db-wal")
for suffix in ("-wal", "-shm", "-journal"):
    sidecar = Path(str(db) + suffix)
    if sidecar.is_symlink() or (sidecar.exists() and not sidecar.is_file()):
        sys.exit(1)
# Never diagnose a mismatch from a moving live snapshot.
before = generation(db), generation(wal)
try:
    if wal.exists() and wal.stat().st_size:
        # immutable ignores WAL commits. Replay only on a private disposable snapshot.
        with tempfile.TemporaryDirectory() as tmp:
            snapshot = Path(tmp) / db.name
            shutil.copyfile(db, snapshot)
            shutil.copyfile(wal, Path(tmp) / wal.name)
            verify(snapshot, "?mode=ro")
    else:
        verify(db, "?mode=ro&immutable=1")
finally:
    if reported is not None and before != (generation(db), generation(wal)):
        sys.exit(6)
