//! Standalone vgpu_release consumer. Include by path, without renderer dependencies.
//! Process generations are assigned by the broker to authenticated stderr streams.
//! Never obtain the process generation from the current VM at delivery time.

// Keep the standalone test entry point on the controller's parser.
include!("../../../../libs/libcorevm/src/gpu/booking/release.rs");

#[cfg(test)]
mod stream_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};

    const FIRST: &str = concat!(
        "vgpu_release vm=7 generation=1 frames=1 gpu_ns=250 throttled=0 queue_peak=1 ",
        "discarded=0 reason=eof pool_used_bytes=32800 pool_reserved_bytes=2147483648 ",
        "vm_generation=51 percent=20 limit_bytes=4294967296 delivered=1\n"
    );
    const SECOND: &str = concat!(
        "vgpu_release vm=8 generation=12 frames=2 gpu_ns=18446744073709551616 ",
        "throttled=1 queue_peak=2 discarded=0 reason=write_error pool_used_bytes=0 ",
        "pool_reserved_bytes=0 vm_generation=62 percent=35 limit_bytes=2147483648 delivered=1\n"
    );

    // Exercise the line API behind a bounded reader, not a second parser.
    // Bind both sessions independently of the records arriving on this stream.
    fn consume(wire: &str, chunk: usize) -> ([Session; 2], Vec<Error>) {
        let process = 17;
        let mut sessions = [(7, 51, 1), (8, 62, 12)].map(|(vm, vm_generation, generation)| {
            Session::new(Key {
                process,
                vm,
                vm_generation,
                generation,
            })
            .unwrap()
        });
        let mut input = BufReader::with_capacity(chunk, wire.as_bytes());
        let mut errors = Vec::new();
        let mut line = String::new();
        loop {
            line.clear();
            // 512 payload bytes, LF and one byte to detect overflow.
            let n = input.by_ref().take(514).read_line(&mut line).unwrap();
            if n == 0 {
                break;
            }
            if !line.ends_with('\n') {
                // Even a partial type tag is unresolved. Never interpret a
                // suffix of an oversized physical line as a new record.
                match Release::parse(process, &line) {
                    Err(Error::Framing) => errors.push(Error::Framing),
                    Ok(None) => {
                        // EOF before the type is identifiable. This is
                        // detected by the reader, not the record parser.
                        assert!(!line.starts_with("vgpu_release"));
                        errors.push(Error::Framing);
                    }
                    other => panic!("accepted or misclassified fragment: {other:?}"),
                }
                if n == 514 {
                    input.skip_until(b'\n').unwrap();
                }
                continue;
            }
            match Release::parse(process, &line) {
                Ok(Some(report)) => {
                    let slot = sessions.iter_mut().find(|s| s.key() == report.key).unwrap();
                    assert_eq!(slot.finish(report), Ok(Outcome::Applied));
                }
                Ok(None) => {}
                Err(error) => errors.push(error),
            }
        }
        (sessions, errors)
    }

    #[test]
    fn one_stream_preserves_sessions_across_fragment_boundaries() {
        let wire = format!("startup\n{SECOND}vgpu_delivery vm=7 delivered=1\n{FIRST}");
        for chunk in [1, 7, 13, 64, FIRST.len(), wire.len()] {
            let ([a, b], errors) = consume(&wire, chunk);
            assert!(errors.is_empty());
            let a = a.final_report().unwrap();
            let b = b.final_report().unwrap();
            assert_eq!(
                (a.reason, a.frames, a.delivered, a.pool_used_bytes),
                (Reason::Eof, 1, 1, 32800)
            );
            assert_eq!(
                (b.reason, b.frames, b.delivered, b.gpu_ns),
                (Reason::WriteError, 2, 1, 1u128 << 64)
            );
        }
    }

    #[test]
    fn eof_at_every_offset_leaves_only_the_missing_release_unresolved() {
        let wire = format!("{FIRST}{SECOND}");
        for cut in 0..SECOND.len() {
            let ([a, b], errors) = consume(&wire[..FIRST.len() + cut], 11);
            assert_eq!(a.final_report().unwrap().reason, Reason::Eof);
            assert!(
                b.final_report().is_none(),
                "premature completion at byte {cut}"
            );
            if cut == 0 {
                // Clean stream EOF is not evidence that every session ended.
                assert!(errors.is_empty());
            } else {
                assert_eq!(errors, [Error::Framing]);
            }
        }
    }

    #[test]
    fn length_limit_and_resynchronization_preserve_the_next_session() {
        let padded = |n: usize| format!("{:width$}\n", FIRST.trim_end(), width = n);
        let ([a, b], errors) = consume(&format!("{}{SECOND}", padded(512)), 19);
        assert!(errors.is_empty() && a.final_report().is_some() && b.final_report().is_some());
        // A forged-looking suffix starts exactly after the bounded read.
        for bad in [padded(513), format!("{}{FIRST}", "x".repeat(514))] {
            let ([a, b], errors) = consume(&format!("{bad}{SECOND}"), 19);
            assert_eq!(errors, [Error::Framing]);
            assert!(a.final_report().is_none());
            assert_eq!(b.final_report().unwrap().reason, Reason::WriteError);
        }
    }
}
