// Seed one disposable volume after the guest daemon creates its schema.
#include <stdio.h>
#include <unistd.h>
#include <string.h>
#include <sqlite3.h>

int main(int argc, char **argv) {
    if (argc != 1 && (argc != 2 || (strcmp(argv[1], "--ram") && strcmp(argv[1], "--barrier")))) return 1;
    char cwd[32];
    if (!getcwd(cwd, sizeof cwd) || strcmp(cwd, "/lab")) return 1;
    FILE *ro = fopen("/sys/block/vdb/ro", "r");
    if (!ro || fgetc(ro) != '1') return 1;
    fclose(ro);
    sqlite3 *db = NULL;
    if (sqlite3_open_v2("hv-data/vmm-san.db", &db, SQLITE_OPEN_READWRITE, NULL)) return 2;
    char *error = NULL;
    int rc = sqlite3_exec(db,
        "BEGIN;"
        "INSERT INTO volumes(id,name,status,chunk_size_bytes,ftt) VALUES('hv-test','hv-test','online',4096,0);"
        "INSERT INTO backends(id,node_id,path) VALUES('hv-backend',(SELECT value FROM node_settings WHERE key='node_id'),'/lab/hv-data');"
        "INSERT INTO file_map(id,volume_id,rel_path,size_bytes) VALUES(1455968328182591046,'hv-test','disk.raw',8192);",
        NULL, NULL, &error);
    if (!rc && argc == 2 && !strcmp(argv[1], "--ram"))
        rc = sqlite3_exec(db, "UPDATE file_map SET size_bytes=32768 WHERE id=1455968328182591046;",
                          NULL, NULL, &error);
    if (!rc && argc == 2 && !strcmp(argv[1], "--barrier"))
        rc = sqlite3_exec(db,
            "INSERT INTO file_map(id,volume_id,rel_path,size_bytes) VALUES"
            "(8931384326357056127,'hv-test','close.raw',8192),"
            "(9076697190742049906,'hv-test','close.iso',8192);", NULL, NULL, &error);
    if (!rc) rc = sqlite3_exec(db, "COMMIT;", NULL, NULL, &error);
    if (rc) fprintf(stderr, "fixture failed (%d) %s\n", rc, error ? error : "");
    sqlite3_free(error);
    sqlite3_close(db);
    return rc == SQLITE_OK ? 0 : 3;
}
