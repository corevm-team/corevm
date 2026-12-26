//! SAN Disk I/O client — connects to vmm-san's disk server via Unix Domain Socket.
//!
//! Provides pread/pwrite operations that go directly to vmm-san over UDS.
//! Used by vmm-server to serve VM disk I/O without FUSE.
//!
//! This module is ADDITIVE — does NOT change existing fd-based I/O.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;

// Inline protocol constants (same as vmm_core::san_disk but without the dependency)
const RESPONSE_MAGIC: u32 = 0x53414E52;
const REQUEST_MAGIC: u32 = 0x53414E31;

// Command codes matching vmm_core::san_disk::SanCommand
const CMD_OPEN: u32 = 0;
const CMD_READ: u32 = 1;
const CMD_WRITE: u32 = 2;
const CMD_FLUSH: u32 = 3;
const CMD_CLOSE: u32 = 4;
const CMD_GETSIZE: u32 = 5;

fn socket_path(volume_id: &str) -> Result<String, String> {
    // The native KVM barrier test must only contact its disposable daemon.
    // Keep the installed client and regular guest tests on their normal path.
    #[cfg(test)]
    if volume_id.starts_with("hv-barrier-") {
        return lab_socket_path(volume_id, std::env::var("VMM_SAN_SOCK_DIR").ok().as_deref());
    }
    Ok(format!("/run/vmm-san/{}.sock", volume_id))
}

#[cfg(test)]
fn lab_socket_path(id: &str, directory: Option<&str>) -> Result<String, String> {
    let dir = std::path::Path::new(directory.ok_or("Set VMM_SAN_SOCK_DIR for the KVM lab")?);
    if !dir.is_absolute() || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
        return Err("Invalid CoreSAN lab socket location".into());
    }
    let dir = dir.canonicalize().map_err(|e| format!("Missing CoreSAN lab directory: {e}"))?;
    if dir.starts_with("/run/vmm-san") || !dir.is_dir() {
        return Err("Use a private CoreSAN lab socket directory".into());
    }
    Ok(dir.join(format!("{id}.sock")).display().to_string())
}

#[repr(C)]
struct SanRequestHeader {
    magic: u32, cmd: u32, file_id: u64, offset: u64, size: u32, flags: u32,
}
impl SanRequestHeader {
    fn to_bytes(&self) -> [u8; 32] {
        let mut b = [0u8; 32];
        b[0..4].copy_from_slice(&self.magic.to_le_bytes());
        b[4..8].copy_from_slice(&self.cmd.to_le_bytes());
        b[8..16].copy_from_slice(&self.file_id.to_le_bytes());
        b[16..24].copy_from_slice(&self.offset.to_le_bytes());
        b[24..28].copy_from_slice(&self.size.to_le_bytes());
        b[28..32].copy_from_slice(&self.flags.to_le_bytes());
        b
    }
}

struct SanResponseHeader { _magic: u32, status: u32, size: u32, _reserved: u32 }
impl SanResponseHeader {
    const SIZE: usize = 16;
    fn from_bytes(b: &[u8; 16]) -> Self {
        Self {
            _magic: u32::from_le_bytes([b[0],b[1],b[2],b[3]]),
            status: u32::from_le_bytes([b[4],b[5],b[6],b[7]]),
            size: u32::from_le_bytes([b[8],b[9],b[10],b[11]]),
            _reserved: u32::from_le_bytes([b[12],b[13],b[14],b[15]]),
        }
    }
    fn is_ok(&self) -> bool { self.status == 0 }
}

/// Connection to a SAN disk — provides pread/pwrite over UDS.
pub struct SanDiskConnection {
    stream: Mutex<Option<UnixStream>>,
    pub file_id: u64,
    pub disk_size: u64,
    pub volume_id: String,
    pub rel_path: String,
}

impl SanDiskConnection {
    /// Open a SAN disk file. Connects to vmm-san, acquires write lease, returns connection.
    pub fn open(volume_id: &str, rel_path: &str) -> Result<Self, String> {
        let sock_path = socket_path(volume_id)?;

        let mut stream = UnixStream::connect(&sock_path)
            .map_err(|e| format!("Cannot connect to SAN at {}: {}", sock_path, e))?;

        stream.set_read_timeout(Some(std::time::Duration::from_secs(30)))
            .map_err(|e| format!("SAN read timeout: {e}"))?;
        stream.set_write_timeout(Some(std::time::Duration::from_secs(30)))
            .map_err(|e| format!("SAN write timeout: {e}"))?;

        // OPEN
        let path_bytes = rel_path.as_bytes();
        let req = SanRequestHeader {
            magic: REQUEST_MAGIC, cmd: CMD_OPEN,
            file_id: 0, offset: 0, size: path_bytes.len() as u32, flags: 0,
        };
        stream.write_all(&req.to_bytes()).map_err(|e| format!("Send OPEN: {}", e))?;
        stream.write_all(path_bytes).map_err(|e| format!("Send path: {}", e))?;

        let resp = read_response_from(&mut stream)?;
        if !resp.is_ok() || resp.size != 8 {
            return Err(format!("SAN OPEN failed: status={}", resp.status));
        }
        let mut fid_buf = [0u8; 8];
        stream.read_exact(&mut fid_buf).map_err(|e| format!("Read file_id: {}", e))?;
        let file_id = u64::from_le_bytes(fid_buf);

        // GETSIZE
        let req = SanRequestHeader {
            magic: REQUEST_MAGIC, cmd: CMD_GETSIZE,
            file_id, offset: 0, size: 0, flags: 0,
        };
        stream.write_all(&req.to_bytes()).map_err(|e| format!("Send GETSIZE: {}", e))?;
        let resp = read_response_from(&mut stream)?;
        let disk_size = if resp.is_ok() && resp.size == 8 {
            let mut buf = [0u8; 8];
            stream.read_exact(&mut buf).map_err(|e| format!("Read size: {}", e))?;
            u64::from_le_bytes(buf)
        } else {
            return Err("Cannot get disk size".into());
        };

        Ok(SanDiskConnection {
            stream: Mutex::new(Some(stream)),
            file_id, disk_size,
            volume_id: volume_id.to_string(),
            rel_path: rel_path.to_string(),
        })
    }

    /// Read data at offset — equivalent to pread(fd, buf, size, offset).
    pub fn pread(&self, buf: &mut [u8], offset: u64) -> Result<usize, String> {
        self.io(CMD_READ, "READ", offset, &[], buf)?;
        Ok(buf.len())
    }

    /// Write data at offset — equivalent to pwrite(fd, buf, size, offset).
    pub fn pwrite(&self, buf: &[u8], offset: u64) -> Result<(), String> {
        self.io(CMD_WRITE, "WRITE", offset, buf, &mut [])
    }

    /// Flush cached data to disk.
    pub fn flush(&self) -> Result<(), String> {
        self.io(CMD_FLUSH, "FLUSH", 0, &[], &mut [])
    }

    fn io(&self, cmd: u32, name: &str, offset: u64, send: &[u8], recv: &mut [u8]) -> Result<(), String> {
        let size = u32::try_from(send.len().max(recv.len())).map_err(|_| "SAN transfer too large")?;
        let req = SanRequestHeader {
            magic: REQUEST_MAGIC, cmd, file_id: self.file_id, offset, size, flags: 0,
        };
        let mut slot = self.stream.lock().map_err(|_| "SAN lock error")?;
        let stream = slot.as_mut().ok_or("SAN connection closed")?;
        // A partial request or reply makes all subsequent acknowledgements ambiguous.
        // Only a complete, well-framed error response permits a retry on this socket.
        match exchange(stream, &req, send, recv) {
            Ok(0) => Ok(()),
            Ok(status) => Err(format!("SAN {name} failed: status={status}")),
            Err(error) => {
                slot.take();
                Err(format!("SAN {name}: {error}"))
            }
        }
    }

    /// Consume the session on the first attempt, even if its acknowledgement is lost.
    /// A caller must keep the source fenced when this returns an error.
    pub fn close_confirmed(&mut self) -> Result<(), String> {
        let mut stream = self.stream.get_mut().map_err(|_| "SAN lock error")?
            .take().ok_or("SAN connection already closed")?;
        let req = SanRequestHeader {
            magic: REQUEST_MAGIC, cmd: CMD_CLOSE,
            file_id: self.file_id, offset: 0, size: 0, flags: 0,
        };
        match exchange(&mut stream, &req, &[], &mut []) {
            Ok(0) => Ok(()),
            Ok(status) => Err(format!("SAN CLOSE failed: status={status}")),
            Err(error) => Err(format!("SAN CLOSE unconfirmed: {error}")),
        }
    }
}

impl Drop for SanDiskConnection {
    fn drop(&mut self) {
        if matches!(self.stream.get_mut(), Ok(None)) {
            return;
        }
        if let Err(error) = self.close_confirmed() {
            eprintln!("[san] CLOSE not confirmed for file {}: {}", self.file_id, error);
        }
    }
}

fn exchange(stream: &mut UnixStream, req: &SanRequestHeader, send: &[u8], recv: &mut [u8])
    -> Result<u32, String>
{
    stream.write_all(&req.to_bytes()).map_err(|e| format!("send request: {e}"))?;
    stream.write_all(send).map_err(|e| format!("send data: {e}"))?;
    let response = read_response_from(stream)?;
    let expected = if response.is_ok() { recv.len() } else { 0 };
    if response.size as usize != expected {
        return Err(format!("unexpected response length {} (expected {expected})", response.size));
    }
    if response.is_ok() {
        stream.read_exact(recv).map_err(|e| format!("read data: {e}"))?;
    }
    Ok(response.status)
}

fn read_response_from(stream: &mut dyn Read) -> Result<SanResponseHeader, String> {
    let mut buf = [0u8; SanResponseHeader::SIZE];
    stream.read_exact(&mut buf).map_err(|e| format!("Read response: {}", e))?;
    let response = SanResponseHeader::from_bytes(&buf);
    if response._magic != RESPONSE_MAGIC {
        return Err("Invalid SAN response magic".into());
    }
    if response._reserved != 0 {
        return Err("Invalid SAN reserved field".into());
    }
    Ok(response)
}

/// Implement DiskIoBackend so SanDiskConnection can be used directly by AHCI.
impl crate::devices::ahci::DiskIoBackend for SanDiskConnection {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.pread(buf, offset)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        self.pwrite(buf, offset)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
    }

    fn flush(&self) -> std::io::Result<()> {
        SanDiskConnection::flush(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn barrier_socket_requires_an_explicit_lab_directory() {
        let id = "hv-barrier-test";
        assert!(lab_socket_path(id, None).is_err());
        assert!(lab_socket_path(id, Some(".")).is_err());
        assert!(lab_socket_path(id, Some("/run/vmm-san")).is_err());
        assert!(lab_socket_path("hv-barrier-invalid/file", Some("/tmp")).is_err());
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(lab_socket_path(id, cwd.to_str()).unwrap(), cwd.join("hv-barrier-test.sock").to_str().unwrap());
        assert_eq!(socket_path("normal").unwrap(), "/run/vmm-san/normal.sock");
    }

    #[test]
    fn flush_requires_valid_reply_and_allows_retry_on_io_error() {
        let (client, mut peer) = UnixStream::pair().unwrap();
        let conn = SanDiskConnection { stream: Mutex::new(Some(client)), file_id: 7,
            disk_size: 512, volume_id: "volume".into(), rel_path: "disk".into() };
        let worker = std::thread::spawn(move || {
            for (cmd, status) in [(CMD_FLUSH, 3u32), (CMD_FLUSH, 0), (CMD_CLOSE, 0)] {
                let mut request = [0u8; 32];
                peer.read_exact(&mut request).unwrap();
                assert_eq!(&request[4..8], &cmd.to_le_bytes());
                let mut reply = [0u8; 16];
                reply[..4].copy_from_slice(&RESPONSE_MAGIC.to_le_bytes());
                reply[4..8].copy_from_slice(&status.to_le_bytes());
                peer.write_all(&reply).unwrap();
            }
        });
        assert!(conn.flush().is_err());
        conn.flush().unwrap();
        drop(conn);
        worker.join().unwrap();
        assert!(read_response_from(&mut &[0u8;16][..]).is_err());
        assert!(read_response_from(&mut &[0u8;8][..]).is_err());
    }

    fn pair() -> (SanDiskConnection, UnixStream) {
        let (client, peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
        (SanDiskConnection { stream: Mutex::new(Some(client)), file_id: 7,
            disk_size: 512, volume_id: "volume".into(), rel_path: "disk".into() }, peer)
    }

    #[test]
    fn close_is_terminal_even_if_reply_is_invalid_or_lost() {
        for (fields, len, confirmed) in [
            ([RESPONSE_MAGIC, 0, 0, 0], 16, true),
            ([RESPONSE_MAGIC, 3, 0, 0], 16, false),
            ([RESPONSE_MAGIC, 0, 8, 0], 16, false),
            ([RESPONSE_MAGIC, 0, 0, 1], 16, false),
            ([0, 0, 0, 0], 16, false),
            ([RESPONSE_MAGIC, 0, 0, 0], 15, false),
            ([RESPONSE_MAGIC, 0, 0, 0], 0, false),
        ] {
            let (mut conn, mut peer) = pair();
            let reply = fields.map(u32::to_le_bytes).concat();
            peer.write_all(&reply[..len]).unwrap();
            peer.shutdown(std::net::Shutdown::Write).unwrap();
            assert_eq!(conn.close_confirmed().is_ok(), confirmed);
            assert!(conn.flush().is_err());
            assert!(conn.pread(&mut [0], 0).is_err());
            assert!(conn.pwrite(&[1], 0).is_err());
            assert!(conn.close_confirmed().is_err());
            drop(conn);
            let mut sent = Vec::new();
            peer.read_to_end(&mut sent).unwrap();
            let expected = SanRequestHeader {
                magic: REQUEST_MAGIC, cmd: CMD_CLOSE, file_id: 7, offset: 0, size: 0, flags: 0,
            };
            assert_eq!(sent, expected.to_bytes());
        }
    }

    #[test]
    fn malformed_flush_cannot_supply_a_later_close_ack() {
        let (mut conn, mut peer) = pair();
        peer.write_all(&[RESPONSE_MAGIC, 0, 16, 0, RESPONSE_MAGIC, 0, 0, 0]
            .map(u32::to_le_bytes).concat()).unwrap();
        assert!(conn.flush().is_err());
        assert!(conn.close_confirmed().is_err());
    }
}
