//! Single-session CPU peer for the native Linux CVG1 boot test only.
use super::*;

// Match guest/cvg1-test.c::fill, including alpha and byte truncation.
fn guest_frame(bytes: &[u8; PIXELS], n: usize) -> bool {
    bytes.chunks_exact(4).enumerate().all(|(i, pixel)| {
        pixel
            == [
                (i % 64 + n) as u8,
                (i / 64 + n * 97) as u8,
                (i * 7 + n * 53) as u8,
                (i * 17 + n * 11) as u8,
            ]
    })
}

#[test]
#[ignore = "requires a private COREVM_CVG1_SESSION broker and an EOF after two guest frames"]
fn external_cpu_worker() {
    let c = Config::parse(&std::env::var("COREVM_CVG1_SESSION").unwrap()).unwrap();
    let epoch = c.epoch.expect("require VM generation");
    reserve(c.limit, std::slice::from_ref(&c)).unwrap();
    // pinned checks the private listener on both sides of connect_broker.
    let channel = pinned(&c, endpoint(&c).unwrap()).unwrap();
    let mut pool = Scheduler::new(c.limit).unwrap();
    let mut count = 0;
    let mut release = None;
    serve(
        &mut pool,
        None,
        vec![c.clone()],
        vec![channel],
        0,
        |_| unreachable!(),
        |_| Ok(()),
        |_, _, frame| {
            match count {
                0 => (), // Random prestart challenge, verified by the broker.
                1 | 2 if guest_frame(frame, count - 1) => (),
                _ => return Err("unexpected CVG1 guest frame or order".into()),
            }
            count += 1;
            Ok((invert(frame), 1_000_000)) // Synthetic service time only.
        },
        |m| assert!(release.replace(m).is_none()),
    )
    .unwrap();
    let m = release.expect("missing CVG1 release");
    assert_eq!((m.vm, m.vm_generation, m.generation), (c.vm, epoch, 1));
    assert_eq!((m.percent, m.limit_bytes), (c.percent, c.limit));
    assert_eq!(
        (count, m.frames, m.delivered, m.discarded, m.reason),
        (3, 3, 3, 0, "eof")
    );
    assert_eq!((m.pool_used, m.pool_reserved), (0, 0));
    assert_eq!((pool.used_bytes(), pool.reserved_bytes()), (0, 0));
}
