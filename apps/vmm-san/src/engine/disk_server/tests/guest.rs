//! Exercise the real service only inside the isolated single.py overlay.
use super::*;
use tokio::time::{sleep, timeout, Duration};

#[tokio::test]
#[ignore = "requires tests/qemu/single.py and the guest-only CoreSAN script"]
async fn guest_uds_flush_restart() {
    assert_eq!(std::env::current_dir().unwrap(), PathBuf::from("/lab"));
    assert_eq!(
        std::fs::read_to_string("/sys/block/vdb/ro").unwrap().trim(),
        "1"
    );
    assert_eq!(std::fs::read_dir("/sys/class/net").unwrap().count(), 1);
    let (dir, state, _rx) = fixture();
    let root = &dir.0;
    let file = chunk::deterministic_file_id("v", "disk");
    {
        let db = state.db.write();
        let node = crate::load_or_create_node_id(&db);
        db.execute("UPDATE backends SET node_id=?1", [node])
            .unwrap();
        db.execute("UPDATE volumes SET chunk_size_bytes=4096,ftt=0", [])
            .unwrap();
    }
    drop(state);
    let database = root.join("vmm-san.db");
    std::fs::rename(root.join("test.sqlite"), &database).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let config = root.join("guest.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[server]
bind="127.0.0.1"
port={port}
[peer]
secret="guest-only"
[data]
data_dir="{0}"
fuse_root="{0}/mounts"
[benchmark]
enabled=false
[dedup]
enabled=false
[logging]
level="info"
"#,
            root.display()
        ),
    )
    .unwrap();
    let socket = root.join("v.sock");
    const PAYLOAD: &[u8] = b"across-boundary";
    let mut previous: Option<serde_json::Value> = None;
    for boot in 1..=2 {
        let mut service = tokio::process::Command::new("./ld-linux-x86-64.so.2")
            .args(["--library-path", ".", "./vmm-san", "--config"])
            .arg(&config)
            .env("VMM_SAN_SOCK_DIR", root)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stream = timeout(Duration::from_secs(15), async {
            loop {
                assert!(
                    service.try_wait().unwrap().is_none(),
                    "service exited during startup"
                );
                if let Ok(stream) = tokio::net::UnixStream::connect(&socket).await {
                    break stream;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        use SanCommand::*;
        assert_eq!(
            request(&mut stream, Open, 0, b"disk", SanStatus::Ok).await,
            file.to_le_bytes()
        );
        if boot == 1 {
            request(&mut stream, Write, 4093, PAYLOAD, SanStatus::Ok).await;
            request(&mut stream, Flush, 0, b"", SanStatus::Ok).await;
        }
        // Check the persisted generation before CLOSE can flush a second time.
        let db = rusqlite::Connection::open_with_flags(
            &database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let version: i64 = db
            .query_row("SELECT version FROM file_map WHERE id=?1", [file], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(version, 1);
        let node: String = db
            .query_row(
                "SELECT value FROM node_settings WHERE key='node_id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            chunk::read_chunk_data(&db, file, 4093, PAYLOAD.len() as u64, "v", &node, 4096)
                .unwrap(),
            PAYLOAD
        );
        drop(db);
        assert_eq!(
            request(&mut stream, GetSize, 0, b"", SanStatus::Ok).await,
            (4093 + PAYLOAD.len() as u64).to_le_bytes()
        );
        assert_eq!(
            request(&mut stream, Read, 4093, &[0; PAYLOAD.len()], SanStatus::Ok).await,
            PAYLOAD
        );
        if boot == 2 {
            request(&mut stream, Flush, 0, b"", SanStatus::Ok).await;
        }
        let proof: serde_json::Value = reqwest::Client::new()
            .get(format!(
                "http://127.0.0.1:{port}/api/replication/v1/open-disks/v/{file}"
            ))
            .header(crate::auth::PEER_SECRET_HEADER, "guest-only")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(proof["client_pid"], std::process::id());
        assert_eq!(proof["node_id"], node);
        assert_eq!(proof["version"], 1);
        assert_eq!(proof["file_id"], file.to_string());
        assert!(proof["local_instance_id"].is_string());
        if let Some(old) = previous {
            assert_eq!(old["local_instance_id"], proof["local_instance_id"]);
            assert_ne!(old["session_id"], proof["session_id"]);
            assert_ne!(old["flush_id"], proof["flush_id"]);
        }
        previous = Some(proof);
        request(&mut stream, Close, 0, b"", SanStatus::Ok).await;
        drop(stream);
        let pid = service.id().unwrap();
        assert!(std::process::Command::new("/bin/bash")
            .args(["-c", r#"kill -INT "$1""#, "stop-coresan", &pid.to_string()])
            .status()
            .unwrap()
            .success());
        assert!(timeout(Duration::from_secs(12), service.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
        eprintln!("CoreSAN UDS boot {boot} pid {pid} verified version {version} and {} bytes across two chunks, clean exit",PAYLOAD.len());
    }
}
