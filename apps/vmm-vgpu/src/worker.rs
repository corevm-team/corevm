//! One trusted local broker endpoint per VM. No guest-controlled routing.
//! Reader credits cover pending, executing and unwritten results together.
use super::{hardware, next_request, schedule, PIXELS, STAGING};
use libcorevm::gpu::scheduler::{Allocation, Scheduler};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::{Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::PathBuf,
    sync::mpsc::{self, SyncSender},
    thread,
    time::{Duration, Instant},
};

pub const PAYLOAD: u64 = STAGING + PIXELS as u64 + 16;
const DEPTH: usize = 4;
use libcorevm::gpu::ffi::broker::MAX_SESSIONS;
const _: () = assert!(PAYLOAD == libcorevm::gpu::ffi::broker::REQUIRED_BYTES);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Weighted,
    Cap,
    Vdrs,
}

#[derive(Clone)]
struct Config {
    vm: u64,
    epoch: Option<u64>,
    percent: u8,
    limit: u64,
    mode: Mode,
    path: PathBuf,
}

impl Config {
    fn parse(arg: &str) -> Result<Self, String> {
        let mut fields = arg.splitn(5, ':');
        let mut next = || {
            fields
                .next()
                .ok_or("Expected VM:PERCENT:BYTES:weighted|cap:SOCKET")
        };
        let identity = next()?;
        let (vm, epoch) = Self::identity(identity)?;
        let percent = next()?.parse().map_err(|_| "Invalid percent")?;
        let limit = next()?.parse().map_err(|_| "Invalid bytes")?;
        let mode = match next()? {
            "weighted" => Mode::Weighted,
            "cap" => Mode::Cap,
            _ => return Err("Invalid mode".into()),
        };
        let path = PathBuf::from(next()?);
        if !path.is_absolute() {
            return Err("Require absolute socket path".into());
        }
        Ok(Self {
            vm,
            epoch,
            percent,
            limit,
            mode,
            path,
        })
    }

    fn parse_vdrs(arg: &str) -> Result<Self, String> {
        let (identity, path) = arg.split_once(':').ok_or("Expected VM@STARTGEN:SOCKET")?;
        let (vm, epoch) = Self::identity(identity)?;
        let path = PathBuf::from(path);
        if epoch.is_none() || !path.is_absolute() {
            return Err("Require generation and absolute broker path".into());
        }
        Ok(Self {
            vm,
            epoch,
            path,
            mode: Mode::Vdrs,
            percent: 0,
            limit: 0,
        })
    }

    fn identity(identity: &str) -> Result<(u64, Option<u64>), String> {
        let (vm, epoch) = match identity.split_once('@') {
            Some((vm, generation)) => {
                let epoch = generation
                    .parse::<u64>()
                    .map_err(|_| "Invalid VM generation")?;
                if epoch == 0 {
                    return Err("Invalid VM generation".into());
                }
                (vm, Some(epoch))
            }
            None => (identity, None),
        };
        let vm = vm.parse().map_err(|_| "Invalid VM")?;
        if epoch.is_some() && vm == 0 {
            return Err("Invalid VM".into());
        }
        Ok((vm, epoch))
    }
}

fn worker_pool(capacity: u64, dynamic: bool) -> Result<Scheduler, String> {
    if dynamic {
        if capacity < PAYLOAD {
            return Err("vDRS pool cannot fit a frame".into());
        }
        schedule(Scheduler::new_vdrs(capacity))
    } else {
        schedule(Scheduler::new(capacity))
    }
}

fn reserve(capacity: u64, configs: &[Config]) -> Result<Scheduler, String> {
    reserve_plan(capacity, configs).map(|(pool, _)| pool)
}

fn reserve_plan(
    capacity: u64,
    configs: &[Config],
) -> Result<(Scheduler, BTreeMap<u64, Allocation>), String> {
    if !(1..=MAX_SESSIONS).contains(&configs.len()) {
        return Err("Expected 1..32 sessions".into());
    }
    let mut pool = worker_pool(capacity, configs[0].mode == Mode::Vdrs)?;
    let mut allocations = BTreeMap::new();
    for c in configs {
        if c.mode == Mode::Vdrs {
            schedule(pool.register_vdrs(c.vm))?;
            continue;
        }
        let outcome = pool
            .register(c.vm, c.percent, c.limit)
            .and_then(|_| pool.allocate(c.vm, PAYLOAD));
        let id = outcome.map_err(|reason| {
            format!(
                "vgpu_reject vm={} generation=0 percent={} limit_bytes={} pool_bytes={capacity} required_bytes={PAYLOAD} violations=1 reason={reason:?}",
                c.vm, c.percent, c.limit
            )
        })?;
        allocations.insert(c.vm, id);
    }
    Ok((pool, allocations))
}

pub fn start(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let name = args.next().ok_or("Missing adapter")?;
    let capacity = args
        .next()
        .ok_or("Missing pool bytes")?
        .parse()
        .map_err(|_| "Invalid pool")?;
    let mut args = args.peekable();
    let dynamic = args.next_if(|s| s == "--vdrs").is_some();
    let reconnects = if args.peek().is_some_and(|s| s == "--reconnect") {
        args.next();
        args.next()
            .ok_or("Missing reconnect count")?
            .parse::<u16>()
            .map_err(|_| "Invalid reconnect count")?
    } else {
        0
    };
    let control_path = if args.peek().is_some_and(|s| s == "--control") {
        if dynamic {
            return Err("vDRS excludes static control".into());
        }
        args.next();
        let path = PathBuf::from(args.next().ok_or("Missing control socket")?);
        if !path.is_absolute() {
            return Err("Require absolute control path".into());
        }
        Some(path)
    } else {
        None
    };
    let configs = args
        .map(|s| {
            if dynamic {
                Config::parse_vdrs(&s)
            } else {
                Config::parse(&s)
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Validate the entire policy before touching Vulkan or any broker.
    reserve(capacity, &configs)?;
    let mut endpoints = std::collections::BTreeSet::new();
    let mut pins = BTreeMap::new();
    for c in &configs {
        let pin = endpoint(c)?;
        if !endpoints.insert(pin) {
            return Err("Duplicate broker socket".into());
        }
        pins.insert(c.vm, pin);
    }
    let control = if let Some(path) = control_path {
        if configs.iter().any(|c| c.epoch.is_none()) {
            return Err("Control requires VM generations".into());
        }
        let pin = socket_identity(&path)?;
        if !endpoints.insert(pin) {
            return Err("Duplicate control socket".into());
        }
        let socket = connect_broker(&path).map_err(|e| e.to_string())?;
        if socket_identity(&path)? != pin {
            return Err("Control socket changed".into());
        }
        Some(sessions::Control::new(socket, capacity, &configs)?)
    } else {
        None
    };
    let gpu = hardware(&name)?;
    let streams = configs
        .iter()
        .map(|c| pinned(c, pins[&c.vm]))
        .collect::<Result<Vec<_>, _>>()?;
    eprintln!(
        "Vulkan adapter={name} sessions={} pool_bytes={capacity}",
        configs.len()
    );
    let mut pool = worker_pool(capacity, dynamic)?;
    serve(
        &mut pool,
        control,
        configs,
        streams,
        reconnects,
        move |c| pinned(c, pins[&c.vm]),
        |_| gpu.buffers(),
        |_, buf, frame| gpu.render(buf, frame),
        |_| {},
    )
}

// The broker is trusted. Reconnection is restricted to the same private
// listener, never a new endpoint that happens to reuse the pathname.
fn endpoint(c: &Config) -> Result<(u64, u64), String> {
    socket_identity(&c.path)
}
fn socket_identity(path: &std::path::Path) -> Result<(u64, u64), String> {
    let uid = fs::metadata("/proc/self").map_err(|e| e.to_string())?.uid();
    let dir =
        fs::symlink_metadata(path.parent().ok_or("Missing parent")?).map_err(|e| e.to_string())?;
    let socket = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !dir.is_dir()
        || dir.uid() != uid
        || dir.mode() & 0o077 != 0
        || !socket.file_type().is_socket()
        || socket.uid() != uid
    {
        return Err("Require private broker socket in owned 0700 directory".into());
    }
    Ok((socket.dev(), socket.ino()))
}

fn pinned(c: &Config, pin: (u64, u64)) -> Result<Channel, String> {
    if endpoint(c)? != pin {
        return Err("Broker socket changed".into());
    }
    let stream = Channel::open(&c.path).map_err(|e| e.to_string())?;
    if endpoint(c)? != pin {
        return Err("Broker socket changed".into());
    }
    Ok(stream)
}

// A blocking Unix connect can otherwise hang forever in a full accept
// queue, before the worker has a socket it could signal during shutdown.
fn connect_broker(path: &std::path::Path) -> std::io::Result<UnixStream> {
    use std::{
        io,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::ffi::OsStrExt,
        },
    };
    let bytes = path.as_os_str().as_bytes();
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    address.sun_family = libc::AF_UNIX as _;
    for (dst, src) in address.sun_path.iter_mut().zip(bytes) {
        *dst = *src as _;
    }
    let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // Own the descriptor before any fallible operation. Linux local stream
    // connect either completes immediately or fails (EAGAIN on saturation).
    let socket = unsafe { UnixStream::from_raw_fd(fd) };
    if unsafe {
        libc::connect(
            socket.as_raw_fd(),
            std::ptr::addr_of!(address).cast(),
            len as _,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    socket.set_nonblocking(false)?;
    Ok(socket)
}

struct Channel {
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    shutdown: Option<UnixStream>,
}
impl Channel {
    fn open(path: &PathBuf) -> std::io::Result<Self> {
        let socket = connect_broker(path)?;
        socket.set_write_timeout(Some(Duration::from_secs(5)))?;
        Ok(Self {
            reader: Box::new(socket.try_clone()?),
            writer: Box::new(socket.try_clone()?),
            shutdown: Some(socket),
        })
    }
}

type Frame = Box<[u8; PIXELS]>;
struct Reply {
    data: Vec<u8>,
    release: Instant,
}
pub(super) fn interval(ns: u64, percent: u8) -> Result<Duration, String> {
    if ns == 0 || !(1..=100).contains(&percent) {
        return Err("Invalid timing".into());
    }
    let period = (u128::from(ns) * 100).div_ceil(percent.into());
    Ok(Duration::from_nanos(
        period.try_into().map_err(|_| "Pacing overflow")?,
    ))
}

#[cfg(test)]
mod release;
mod sessions;
use sessions::serve;

pub(super) struct Single {
    pool: Scheduler,
    config: Config,
}

impl Single {
    pub(super) fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut capacity = 4 << 30;
        let mut config = Config {
            vm: 1,
            epoch: None,
            percent: 20,
            limit: 4 << 30,
            mode: Mode::Weighted,
            path: PathBuf::new(),
        };
        let mut seen = std::collections::BTreeSet::new();
        while let Some(key) = args.next() {
            if !seen.insert(key.clone()) {
                return Err(format!("Duplicate {key}"));
            }
            let value = args
                .next()
                .ok_or_else(|| format!("Missing value for {key}"))?;
            match key.as_str() {
                "--pool-bytes" => capacity = value.parse().map_err(|_| "Invalid pool")?,
                "--limit-bytes" => config.limit = value.parse().map_err(|_| "Invalid limit")?,
                "--percent" => config.percent = value.parse().map_err(|_| "Invalid percent")?,
                "--mode" => {
                    config.mode = match value.as_str() {
                        "cap" => Mode::Cap,
                        "weighted" => Mode::Weighted,
                        _ => return Err("Invalid mode".into()),
                    }
                }
                _ => return Err(format!("Unknown option {key}")),
            }
        }
        let pool = reserve(capacity, std::slice::from_ref(&config))?;
        Ok(Self { pool, config })
    }

    pub(super) fn execute(
        self,
        render: impl FnOnce() -> Result<(Vec<u8>, u64), String>,
    ) -> Result<(Vec<u8>, u64), String> {
        let Self { mut pool, config } = self;
        schedule(pool.set_ready(config.vm, true))?;
        let ticket = schedule(pool.dispatch())?.ok_or("Missing GPU dispatch")?;
        let start = Instant::now();
        let (data, ns) = render()?;
        schedule(pool.complete(ticket, ns))?;
        if config.mode == Mode::Cap {
            let period = interval(ns, config.percent)?;
            let deadline = start.checked_add(period).ok_or("Clock overflow")?;
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
        }
        Ok((data, ns))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod transport_test;
