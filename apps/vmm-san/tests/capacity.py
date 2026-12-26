"""Small in-memory regression for volume and dedup capacity SQL."""
import re

from chunk_map import SRC, fixture, queries


def main():
    db = fixture()
    source = (SRC / "api/volumes.rs").read_text()
    stats = source.split("fn query_dedup_stats(", 1)[1].split("\n}", 1)[0]
    logical, physical, objects, pending = re.findall(r'db.query_row\(\s*"(SELECT [^"]+)"', stats)
    summary = queries((SRC / "api/files.rs").read_text())[0]

    def check(used, referenced, stored, count):
        # The map covers all files. Dedup stats cover only the shared store.
        actual = (db.execute(summary, ('e', 'local')).fetchone()[3], *(
            db.execute(sql, ('e',)).fetchone()[0] for sql in (logical, physical, objects, pending)
        ))
        expected = (used, referenced, stored, count, 0)
        assert actual == expected, (actual, expected)

    check(0, 0, 0, 0)
    # List and detail must use the same pool, even before the first write.
    pool = source.split("fn capacity_backends(", 1)[1].split('"')[1]
    assert db.execute(pool).fetchall() == []
    db.execute("UPDATE backends SET claimed_disk_id=id WHERE id IN ('a','b','c')")
    db.execute("UPDATE backends SET status='offline' WHERE id='c'")
    assert db.execute(pool).fetchall() == [(10, 1), (20, 2)]
    db.executescript("""
        INSERT INTO file_map(id,volume_id,rel_path,size_bytes) VALUES
            (4,'e','first',16),(5,'e','second',8),(6,'e','hole',3);
        INSERT INTO file_chunks(id,file_id,chunk_index,offset_bytes,size_bytes,sha256,dedup_sha256)
            VALUES (4,4,0,0,8,'shared','shared'), (5,4,1,8,8,'shared','shared'),
                   (6,5,0,0,8,'shared','shared');
        INSERT INTO chunk_replicas(chunk_id,backend_id,node_id,state)
            VALUES (4,'a','local','synced'), (5,'a','local','synced'), (6,'a','local','synced');
        INSERT INTO dedup_store(sha256,volume_id,backend_id,size_bytes,ref_count)
            VALUES ('shared','e','a',8,3), ('shared','x','a',8,1);
    """)
    check(27, 24, 8, 1)
    # A second physical copy on another backend has the same hash.
    db.executescript("""
        INSERT INTO chunk_replicas(chunk_id,backend_id,node_id,state)
            VALUES (6,'b','local','synced');
        INSERT INTO dedup_store(sha256,volume_id,backend_id,size_bytes,ref_count)
            VALUES ('shared','e','b',8,1);
    """)
    check(27, 24, 16, 2)
    # Like setattr, change EOF without rewriting shared objects.
    for size in (11, 8, 2, 0):
        db.execute("UPDATE file_map SET size_bytes=? WHERE id=4", (size,))
        check(size + 11, size + 8, 16, 2)
    db.execute("UPDATE file_map SET size_bytes=0 WHERE id IN (5,6)")
    check(0, 0, 16, 2)
    db.close()
    print("Capacity SQL passed: empty, shared, mirrored, sparse, truncated, zero length")


if __name__ == "__main__":
    main()
