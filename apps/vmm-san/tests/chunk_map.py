"""Small SQL-only regression for the CoreSAN chunk map, without a daemon or build."""
import re
import sqlite3
from pathlib import Path


SRC = Path(__file__).resolve().parents[1] / "src"


def queries(source):
    handler = source.split("pub async fn chunk_map(", 1)[1].split("\n}", 1)[0]
    return re.findall(r'db\.(?:query_row|prepare)\(\s*"(SELECT [^"]+)"', handler)


def fixture():
    db = sqlite3.connect(":memory:")
    schema = (SRC / "db/mod.rs").read_text().split('const SCHEMA: &str = r#"', 1)[1].split('"#;', 1)[0]
    db.executescript(schema)
    db.executescript("""
        ALTER TABLE file_chunks ADD COLUMN dedup_sha256 TEXT;
        INSERT INTO volumes(id,name,chunk_size_bytes) VALUES ('v','data',8),('e','empty',8),('x','other',8);
        INSERT INTO backends(id,node_id,path,total_bytes,free_bytes,status) VALUES
            ('a','local','/a',10,1,'online'), ('b','local','/b',20,2,'online'),
            ('c','peer','/c',40,3,'online'), ('d','other','/d',80,4,'online');
        INSERT INTO peers(node_id,address,hostname) VALUES ('peer','unused','remote-host');
        INSERT INTO file_map(id,volume_id,rel_path,size_bytes) VALUES
            (1,'v','disk',11),(2,'v','sparse',5),(3,'x','elsewhere',8);
        INSERT INTO file_chunks(id,file_id,chunk_index,offset_bytes,size_bytes,sha256,dedup_sha256)
            VALUES (1,1,0,0,8,'first','first'), (2,1,1,8,3,'last',NULL), (3,3,0,0,8,'other',NULL);
        INSERT INTO chunk_replicas(chunk_id,backend_id,node_id,state) VALUES
            (1,'a','local','stale'), (1,'b','local','synced'), (1,'','peer','syncing'),
            (2,'','peer','synced'), (3,'d','other','synced');
    """)
    return db


def main():
    db = fixture()
    summary, backends, chunks = queries((SRC / "api/files.rs").read_text())
    for volume, expected in [('e', ('empty', 8, 30, 0)), ('v', ('data', 8, 70, 16))]:
        statements = []
        db.set_trace_callback(statements.append)
        assert db.execute(summary, (volume, 'local')).fetchone() == expected
        assert len(db.execute(backends, ('local', 'local-host')).fetchall()) == 4
        rows = db.execute(chunks, (volume,)).fetchall()
        db.set_trace_callback(None)
        assert len(statements) == 3
        assert rows == ([] if volume == 'e' else [
            (0, 1, 'disk', 8, 'first', 'synced', 'a', '/a', 'local', 'local', 'first'),
            (0, 1, 'disk', 8, 'first', 'syncing', '', 'remote', 'peer', 'remote-host', 'first'),
            (1, 1, 'disk', 3, 'last', 'synced', '', 'remote', 'peer', 'remote-host', None),
        ])
    assert db.execute(summary, ('missing', 'local')).fetchone() is None
    db.close()
    print("Chunk map SQL passed: empty, mirrored, remote, sparse, unrelated, missing")


if __name__ == "__main__":
    main()
