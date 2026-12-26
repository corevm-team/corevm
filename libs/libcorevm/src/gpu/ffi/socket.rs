//! No registry access during I/O. Use a single monotonic deadline for both
//! directions; a worker sending one byte at a time cannot extend it.
use super::{cvg1, Error};
use std::{
    io::{self, Read, Write},
    mem::size_of,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    time::{Duration, Instant},
};

fn option(fd: RawFd, name: i32) -> Result<i32, Error> {
    let mut value = 0i32;
    let mut len = size_of::<i32>() as libc::socklen_t;
    // SO_DOMAIN and SO_TYPE return a single int.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            name,
            (&mut value as *mut i32).cast(),
            &mut len,
        )
    };
    if rc != 0 || len as usize != size_of::<i32>() {
        return Err(Error::WrongSocket);
    }
    Ok(value)
}

pub(super) fn duplicate(fd: RawFd) -> Result<UnixStream, Error> {
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if copy < 0 {
        return Err(
            if io::Error::last_os_error().raw_os_error() == Some(libc::EBADF) {
                Error::InvalidFd
            } else {
                Error::Io
            },
        );
    }
    // fcntl created a new owned descriptor. All early returns drop it.
    let owned = unsafe { OwnedFd::from_raw_fd(copy) };
    if option(copy, libc::SO_DOMAIN)? != libc::AF_UNIX
        || option(copy, libc::SO_TYPE)? != libc::SOCK_STREAM
    {
        return Err(Error::WrongSocket);
    }
    let flags = unsafe { libc::fcntl(copy, libc::F_GETFL) };
    if flags < 0 {
        return Err(Error::InvalidFd);
    }
    // Duplicates share file status flags. Never change a C caller's blocking mode.
    if flags & libc::O_NONBLOCK == 0 {
        return Err(Error::BlockingFd);
    }
    Ok(UnixStream::from(owned))
}

/// Check the peer of an owned worker socket against the unreaped child.
pub fn peer(stream: &UnixStream, pid: i32) -> Result<(), Error> {
    stream.peer_addr().map_err(|_| Error::WrongSocket)?;
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0
        || len as usize != size_of::<libc::ucred>()
        || pid <= 0
        || cred.pid != pid
        || cred.uid != unsafe { libc::geteuid() }
    {
        return Err(Error::WrongPeer);
    }
    Ok(())
}

fn poll(stream: &UnixStream, interest: i16, deadline: Option<Instant>) -> Result<(), Error> {
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: interest | libc::POLLRDHUP,
        revents: 0,
    };
    loop {
        let timeout = match deadline {
            None => 0,
            Some(end) => {
                let left = end
                    .checked_duration_since(Instant::now())
                    .ok_or(Error::Timeout)?;
                left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
            }
        };
        let rc = unsafe { libc::poll(&mut fd, 1, timeout) };
        if rc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted && deadline.is_some()
            {
                continue;
            }
            return Err(Error::Io);
        }
        if rc == 0 {
            return if deadline.is_some() {
                Err(Error::Timeout)
            } else {
                Ok(())
            };
        }
        if fd.revents & (libc::POLLHUP | libc::POLLRDHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return Err(Error::Disconnected);
        }
        if deadline.is_none() {
            return Err(Error::Protocol);
        }
        if fd.revents & interest != 0 {
            return Ok(());
        }
    }
}

pub(super) fn idle(stream: &UnixStream) -> Result<(), Error> {
    poll(stream, libc::POLLIN, None)
}

fn transfer(
    stream: &UnixStream,
    interest: i16,
    end: Instant,
    len: usize,
    mut step: impl FnMut(usize) -> io::Result<usize>,
) -> Result<(), Error> {
    let mut done = 0;
    while done < len {
        poll(stream, interest, Some(end))?;
        match step(done) {
            Ok(0) => return Err(Error::Disconnected),
            Ok(n) => done += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                continue
            }
            Err(_) => return Err(Error::Io),
        }
    }
    Ok(())
}

pub(super) fn probe(mut stream: &UnixStream, pid: i32, timeout: Duration) -> Result<(), Error> {
    if option(stream.as_raw_fd(), libc::SO_DOMAIN)? != libc::AF_UNIX
        || option(stream.as_raw_fd(), libc::SO_TYPE)? != libc::SOCK_STREAM
    {
        return Err(Error::WrongSocket);
    }
    peer(stream, pid)?;
    stream.set_nonblocking(true).map_err(|_| Error::Io)?;
    idle(stream)?;
    let end = Instant::now().checked_add(timeout).ok_or(Error::Timeout)?;
    let mut request = [0u8; cvg1::REQUEST_BYTES];
    request[..4].copy_from_slice(b"CVG1");
    // Fresh pixels distinguish the worker's response from an earlier frame.
    let pixels = &mut request[4..];
    let n = unsafe {
        libc::getrandom(
            pixels.as_mut_ptr().cast(),
            pixels.len(),
            libc::GRND_NONBLOCK,
        )
    };
    if n != pixels.len() as isize {
        return Err(Error::Io);
    }
    transfer(stream, libc::POLLOUT, end, request.len(), |i| {
        stream.write(&request[i..])
    })?;
    let mut reply = [0u8; cvg1::FRAME_BYTES];
    transfer(stream, libc::POLLIN, end, reply.len(), |i| {
        stream.read(&mut reply[i..])
    })?;
    for (i, &byte) in request[4..].iter().enumerate() {
        let expected = if i % 4 == 3 { byte } else { !byte };
        if reply[i] != expected {
            return Err(Error::Protocol);
        }
    }
    if Instant::now() >= end {
        return Err(Error::Timeout);
    }
    idle(stream)
}
