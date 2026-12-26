//! Exercise the controller's single blocking stderr pipe, without Vulkan.
use super::release::Release;
use libcorevm::gpu::booking::{read_record, Binding, Booking, Reader, RECORD_BYTES};
use std::io::{pipe, BufReader, ErrorKind, PipeReader, Write};

const START: &str = "vgpu_booking booked_percent=35 booked_bytes=2147483648 seq=1 event=start\n";
const UPDATE: &str = "vgpu_booking booked_percent=20 booked_bytes=1073741824 seq=2 event=update\n";

fn reader() -> Reader {
    Reader::new(Binding {
        host: "lab".into(),
        bdf: "0000:01:00.0".into(),
        inventory_generation: 9,
        process_generation: 17,
        limits: Booking {
            percent: 35,
            bytes: 2 << 30,
        },
    })
    .unwrap()
}

// Keep writes below PIPE_BUF. Even coalesced writes are split by the
// bounded BufReader, so fragmentation does not depend on thread timing.
fn input(chunk: usize, data: &[u8]) -> BufReader<PipeReader> {
    let (rx, mut tx) = pipe().unwrap();
    assert!(data.len() <= 4096);
    for part in data.chunks(7) {
        tx.write_all(part).unwrap();
    }
    BufReader::with_capacity(chunk, rx)
}

#[test]
fn shared_pipe_preserves_fragmented_records() {
    let release = END;
    let data = [START, UPDATE, release].concat();
    for chunk in [1, 7, 64, 512] {
        let mut source = input(chunk, data.as_bytes());
        let mut state = reader();
        let mut buf = [0; RECORD_BYTES];
        let mut seq = Vec::new();
        let mut released = Vec::new();
        while let Some(line) = read_record(&mut source, &mut buf).unwrap() {
            if let Some(s) = state.ingest(line).unwrap() {
                seq.push(s.seq);
            }
            if let Some(report) = Release::parse(17, line).unwrap() {
                released.push(report.key.vm);
            }
        }
        assert_eq!(seq, [1, 2]);
        assert_eq!(released, [7]);
    }
}

#[test]
fn incomplete_pipe_event_never_replaces_the_last_booking() {
    for cut in 1..UPDATE.len() {
        let data = [START, &UPDATE[..cut]].concat();
        let mut source = input(3, data.as_bytes());
        let mut state = reader();
        let mut buf = [0; RECORD_BYTES];
        let first = read_record(&mut source, &mut buf).unwrap().unwrap();
        assert_eq!(state.ingest(first).unwrap().unwrap().seq, 1);
        assert_eq!(
            read_record(&mut source, &mut buf).unwrap_err().kind(),
            ErrorKind::UnexpectedEof
        );
        assert_eq!(state.ingest(START).unwrap(), None);
    }
}

#[test]
fn oversized_pipe_line_cannot_inject_a_booking_suffix() {
    let mut data = vec![b'x'; RECORD_BYTES - 1];
    data.push(b'\n');
    data.extend([b'x'; RECORD_BYTES]);
    data.extend_from_slice(UPDATE.as_bytes());
    data.extend_from_slice(START.as_bytes());
    let mut source = input(9, &data);
    let mut buf = [0; RECORD_BYTES];
    assert_eq!(
        read_record(&mut source, &mut buf).unwrap().unwrap().len(),
        RECORD_BYTES
    );
    assert_eq!(
        read_record(&mut source, &mut buf).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(read_record(&mut source, &mut buf).unwrap(), Some(START));
    assert_eq!(read_record(&mut source, &mut buf).unwrap(), None);
}

use libcorevm::gpu::booking::{
    release::{Key, Session},
    Error, ReadError, Record,
};
const END: &str = concat!(
    "vgpu_release vm=7 generation=1 frames=1 gpu_ns=250 throttled=0 queue_peak=1 ",
    "discarded=0 reason=eof pool_used_bytes=0 pool_reserved_bytes=0 ",
    "vm_generation=51 percent=20 limit_bytes=1073741824 delivered=1\n"
);
const KEY: Key = Key {
    process: 17,
    vm: 7,
    vm_generation: 51,
    generation: 1,
};

#[test]
fn eof_is_distinct_from_finish_booking_and_explicit_release() {
    let finish = "vgpu_booking booked_percent=35 booked_bytes=2147483648 seq=2 event=finish vm=7 vm_generation=51 generation=1\n";
    for (wire, count, released) in [
        (String::new(), 0, false),
        ([START, finish].concat(), 2, false),
        ([START, finish, END, END].concat(), 2, true),
        (END.to_owned(), 0, true),
    ] {
        let mut state = reader();
        let mut pipe = input(3, wire.as_bytes());
        let mut sessions = [Session::new(KEY).unwrap()];
        let mut last = None;
        for _ in 0..count {
            let Record::Booking(s) = state.read_next(&mut pipe, &mut sessions).unwrap() else {
                panic!()
            };
            last = Some(s);
            assert!(sessions[0].final_report().is_none());
        }
        if released {
            let Record::Released(r) = state.read_next(&mut pipe, &mut sessions).unwrap() else {
                panic!()
            };
            assert_eq!(r.key, KEY);
        }
        assert_eq!(
            state.read_next(&mut pipe, &mut sessions),
            Ok(Record::Eof { last })
        );
        assert_eq!(sessions[0].final_report().is_some(), released);
        assert_eq!(
            state.read_next(&mut pipe, &mut sessions),
            Err(ReadError::Booking(Error::Closed))
        );
    }
}

#[test]
fn only_one_exact_authorized_session_may_finish() {
    for keys in [
        vec![],
        vec![KEY, KEY],
        vec![Key { process: 18, ..KEY }],
        vec![Key { vm: 8, ..KEY }],
        vec![Key {
            vm_generation: 52,
            ..KEY
        }],
        vec![Key {
            generation: 2,
            ..KEY
        }],
    ] {
        let mut state = reader();
        let mut pipe = input(5, END.as_bytes());
        let mut sessions: Vec<_> = keys.into_iter().map(|k| Session::new(k).unwrap()).collect();
        assert_eq!(
            state.read_next(&mut pipe, &mut sessions),
            Err(ReadError::UnexpectedSession)
        );
        assert_eq!(
            state.read_next(&mut pipe, &mut sessions),
            Ok(Record::Eof { last: None })
        );
        assert!(sessions.iter().all(|s| s.final_report().is_none()));
    }
    let mut pipe = input(2, [END, END].concat().as_bytes());
    let mut state = reader();
    let mut sessions = [
        Session::new(Key {
            vm_generation: 50,
            ..KEY
        })
        .unwrap(),
        Session::new(KEY).unwrap(),
    ];
    assert!(matches!(
        state.read_next(&mut pipe, &mut sessions),
        Ok(Record::Released(_))
    ));
    assert_eq!(
        state.read_next(&mut pipe, &mut sessions),
        Ok(Record::Eof { last: None })
    );
    assert!(sessions[0].final_report().is_none());
    assert!(sessions[1].final_report().is_some());
}

#[test]
fn invalid_last_sequence_or_truncated_release_preserves_history() {
    for (suffix, error) in [
        (
            UPDATE.replace("seq=2", "seq=4"),
            ReadError::Booking(Error::Gap),
        ),
        (
            UPDATE.replace("seq=2", "seq=0"),
            ReadError::Booking(Error::Fields),
        ),
        (
            START.replace("percent=35", "percent=25"),
            ReadError::Booking(Error::Conflict),
        ),
        (
            END.trim_end().to_owned(),
            ReadError::Io(ErrorKind::UnexpectedEof),
        ),
    ] {
        let mut state = reader();
        let mut pipe = input(1, [START, &suffix].concat().as_bytes());
        let mut sessions = [Session::new(KEY).unwrap()];
        let Record::Booking(first) = state.read_next(&mut pipe, &mut sessions).unwrap() else {
            panic!()
        };
        assert_eq!(
            state.read_next(&mut pipe, &mut sessions).unwrap_err(),
            error
        );
        assert_eq!(state.last_booking(), Some(&first));
        if !matches!(error, ReadError::Io(_)) {
            assert_eq!(
                state.read_next(&mut pipe, &mut sessions),
                Ok(Record::Eof { last: Some(first) })
            );
        }
        assert!(sessions[0].final_report().is_none());
    }
}
