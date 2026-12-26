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
        rows = conn.execute("SELECT value FROM node_settings WHERE key='node_id'").fetchmany(2)
        if len(rows) != 1 or str(uuid.UUID(rows[0][0])) != rows[0][0]:
            raise ValueError("Invalid CoreSAN identity")


db = Path(sys.argv[1])
wal = db.with_suffix(".db-wal")
for suffix in ("-wal", "-shm", "-journal"):
    sidecar = Path(str(db) + suffix)
    if sidecar.is_symlink() or (sidecar.exists() and not sidecar.is_file()):
        sys.exit(1)
if wal.exists() and wal.stat().st_size:
    # immutable ignores WAL commits. Replay only on a private disposable snapshot.
    with tempfile.TemporaryDirectory() as tmp:
        snapshot = Path(tmp) / db.name
        shutil.copyfile(db, snapshot)
        shutil.copyfile(wal, Path(tmp) / wal.name)
        verify(snapshot, "?mode=ro")
else:
    verify(db, "?mode=ro&immutable=1")
