//! CPU-only protocol oracle for the diskless test guest. No renderer,
//! host adapter, broker budget, fallback or production device path.
use crate::devices::virtio_gpu::cvg1::{FRAME_BYTES, REQUEST_BYTES};
use std::{
    io::{self, Read, Write},
    os::fd::AsRawFd,
    os::unix::net::UnixStream,
    thread,
};

// Match apps/vmm-vgpu/guest/cvg1-test.c::fill, including alpha and overflow.
fn pixel(i: usize, frame: usize) -> [u8; 4] {
    [
        (i % 64 + frame) as u8,
        (i / 64 + frame * 97) as u8,
        (i * 7 + frame * 53) as u8,
        (i * 17 + frame * 11) as u8,
    ]
}

fn respond(request: &mut [u8; REQUEST_BYTES], frame: Option<usize>) -> io::Result<()> {
    if &request[..4] != b"CVG1" {
        return Err(io::Error::other("invalid CVG1 magic"));
    }
    for (i, rgba) in request[4..].chunks_exact_mut(4).enumerate() {
        if frame.is_some_and(|n| rgba != pixel(i, n)) {
            return Err(io::Error::other("unexpected guest frame or pixel"));
        }
        for channel in &mut rgba[..3] {
            *channel = !*channel;
        }
    }
    Ok(())
}

fn readable(socket: &UnixStream, ms: i32) -> io::Result<()> {
    let mut fd = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    match unsafe { libc::poll(&mut fd, 1, ms) } {
        -1 => Err(io::Error::last_os_error()),
        0 => Err(io::ErrorKind::TimedOut.into()),
        _ => Ok(()),
    }
}

fn send_frame(socket: &mut UnixStream, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let n = socket.write_vectored(&[io::IoSlice::new(data)])?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        data = &data[n..];
    }
    Ok(())
}

fn serve(mut peer: UnixStream) -> io::Result<()> {
    // The prestart challenge has random pixels. Both subsequent frames must
    // be the exact ordered patterns produced by the Linux userspace probe.
    for frame in [None, Some(0), Some(1)] {
        let mut request = [0; REQUEST_BYTES];
        readable(&peer, 100_000)?;
        peer.read_exact(&mut request)?;
        respond(&mut request, frame)?;
        send_frame(&mut peer, &request[4..])?;
    }
    readable(&peer, 10_000)?;
    if peer.read(&mut [0])? != 0 {
        return Err(io::Error::other("unexpected fourth request"));
    }
    Ok(())
}

#[test]
#[ignore = "exclusive lab lock, KVM and QEMU Linux files, CPU transport only"]
fn kvm_cvg1_linux_cpu_transport() {
    let serial = std::fs::File::create_new(super::path("LAB").join("com1.raw")).unwrap();
    let (client, peer) = UnixStream::pair().unwrap();
    thread::scope(move |scope| {
        let responder = scope.spawn(move || serve(peer));
        let (vm, target, pci) = super::prepare();
        let verified = target.verify(client, std::process::id() as i32).unwrap();
        super::run_guest(vm, verified, serial, pci);
        responder.join().unwrap().unwrap();
    });
    eprintln!("CPU transport only: challenge, two exact guest frames, EOF");
}

#[test]
fn cpu_oracle_checks_pixels_order_and_magic() {
    let mut request = [0; REQUEST_BYTES];
    assert!(respond(&mut request, None).is_err());
    request[..4].copy_from_slice(b"CVG1");
    assert_eq!(pixel(4095, 1), [64, 160, 46, 250]);
    for (i, rgba) in request[4..].chunks_exact_mut(4).enumerate() {
        rgba.copy_from_slice(&pixel(i, 1));
    }
    assert!(respond(&mut request, Some(0)).is_err());
    request[REQUEST_BYTES - 1] ^= 1;
    assert!(respond(&mut request, Some(1)).is_err());
}

#[test]
fn cpu_oracle_requires_three_messages_then_eof() {
    for extra in [false, true] {
        let (mut client, peer) = UnixStream::pair().unwrap();
        let task = thread::spawn(move || serve(peer));

        for n in [2, 0, 1] {
            let mut frame = [0; FRAME_BYTES];
            for (i, rgba) in frame.chunks_exact_mut(4).enumerate() {
                rgba.copy_from_slice(&pixel(i, n));
            }
            send_frame(&mut client, b"CVG1").unwrap();
            send_frame(&mut client, &frame).unwrap();
            let mut reply = [0; FRAME_BYTES];
            readable(&client, 3000).unwrap();
            client.read_exact(&mut reply).unwrap();
            for (i, byte) in frame.into_iter().enumerate() {
                assert_eq!(reply[i], if i % 4 == 3 { byte } else { !byte });
            }
        }
        if extra {
            send_frame(&mut client, b"x").unwrap();
        }
        drop(client);
        assert_eq!(task.join().unwrap().is_ok(), !extra);
    }
}
