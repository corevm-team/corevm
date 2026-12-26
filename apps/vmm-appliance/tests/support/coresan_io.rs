//! Single-guest test client. Use the same binary headers as the appliance.
#[allow(dead_code)]
#[path = "../../../../libs/vmm-core/src/san_disk.rs"]
mod protocol;
use protocol::{SanCommand, SanRequestHeader, SanResponseHeader};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn main() -> std::io::Result<()> {
    assert_eq!(std::env::current_dir()?, std::path::Path::new("/lab"));
    assert_eq!(
        std::fs::read_to_string("/sys/block/vda/serial")?.trim(),
        "corevm-test1"
    );
    assert_eq!(std::fs::read_to_string("/sys/block/vdb/ro")?.trim(), "1");
    let volume = std::env::args().nth(1).unwrap();
    assert!(volume.len() == 36 && volume.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-'));
    let mut socket = UnixStream::connect(protocol::socket_path(&volume))?;
    socket.set_read_timeout(Some(Duration::from_secs(10)))?;
    socket.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut call =
        |cmd: SanCommand, file_id, body: &[u8], reply: usize| -> std::io::Result<Vec<u8>> {
            let size = if cmd == SanCommand::Read {
                reply
            } else {
                body.len()
            };
            let header = SanRequestHeader {
                magic: protocol::REQUEST_MAGIC,
                cmd: cmd as u32,
                file_id,
                offset: 0,
                size: size as u32,
                flags: 0,
            };
            socket.write_all(&header.to_bytes())?;
            socket.write_all(body)?;
            let mut bytes = [0; SanResponseHeader::SIZE];
            socket.read_exact(&mut bytes)?;
            let response = SanResponseHeader::from_bytes(&bytes);
            let (magic, status, size) = (response.magic, response.status, response.size);
            assert_eq!(
                (magic, status, size),
                (protocol::RESPONSE_MAGIC, 0, reply as u32),
                "{cmd:?}"
            );
            let mut result = vec![0; reply];
            socket.read_exact(&mut result)?;
            Ok(result)
        };
    let id = u64::from_le_bytes(
        call(SanCommand::Open, 0, b"upgrade.raw", 8)?
            .try_into()
            .unwrap(),
    );
    let marker = [0x5a; 4096];
    if std::env::args().nth(2).as_deref() == Some("write") {
        call(SanCommand::Write, id, &marker, 0)?;
        call(SanCommand::Flush, id, &[], 0)?;
    }
    assert!(call(SanCommand::Read, id, &[], marker.len())? == marker);
    call(SanCommand::Close, id, &[], 0)?;
    println!("CoreSAN UDS marker verified on {volume} file {id}");
    Ok(())
}
