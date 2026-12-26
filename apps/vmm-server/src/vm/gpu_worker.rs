//! Observe one server-owned CVG1 worker on its blocking supervisor thread.
//! Every reservation stays held until the controller reconciles this evidence
//! against its own current generation and budget ledger. Never use a booking
//! snapshot, EOF or process status alone as authorization to reuse a device.
use libcorevm::gpu::booking::{
    release::{Key, Release, Session},
    Binding, Event, Reader, Record, Snapshot,
};
use std::io::{self, BufReader};
use std::process::{Command, ExitStatus, Stdio};

#[derive(Debug)]
pub(crate) struct ExitEvidence {
    pub status: ExitStatus,
    pub last_booking: Option<Snapshot>,
    /// None means that the entire plan still needs reconciliation.
    pub releases: Option<Vec<Release>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Pending,
    Open,
    Finished,
    Reported,
}

fn read_sessions(
    reader: &mut Reader,
    pipe: &mut impl io::BufRead,
    sessions: &mut [Session],
) -> Option<Vec<Release>> {
    let mut phases = vec![Phase::Pending; sessions.len()];
    let position = |sessions: &[Session], vm, vm_generation, generation| {
        sessions.iter().position(|s| {
            let k = s.key();
            (k.vm, k.vm_generation, k.generation) == (vm, vm_generation, generation)
        })
    };
    loop {
        match reader.read_next(pipe, sessions).ok()? {
            Record::Booking(snapshot) => match snapshot.event {
                Event::Start | Event::Update => {}
                Event::Open {
                    vm,
                    vm_generation,
                    generation,
                } => {
                    let i = position(sessions, vm, vm_generation, generation)?;
                    if phases[i] != Phase::Pending
                        || sessions.iter().enumerate().any(|(j, s)| {
                            s.key().vm == vm
                                && (matches!(phases[j], Phase::Open | Phase::Finished)
                                    || (phases[j] == Phase::Reported
                                        && s.key().generation >= generation))
                        })
                    {
                        return None;
                    }
                    phases[i] = Phase::Open;
                }
                Event::Finish {
                    vm,
                    vm_generation,
                    generation,
                } => {
                    let i = position(sessions, vm, vm_generation, generation)?;
                    if phases[i] != Phase::Open {
                        return None;
                    }
                    phases[i] = Phase::Finished;
                }
                // A never-opened allocation needs a separate controller decision.
                Event::Unused { .. } => return None,
            },
            Record::Released(report) => {
                let k = report.key;
                let i = position(sessions, k.vm, k.vm_generation, k.generation)?;
                let limits = reader.last_booking()?.binding.limits;
                if phases[i] != Phase::Finished
                    || report.percent > limits.percent
                    || report.limit_bytes > limits.bytes
                    || report.pool_reserved_bytes > limits.bytes
                {
                    return None;
                }
                phases[i] = Phase::Reported;
            }
            Record::Eof { last } => {
                last?;
                return sessions.iter().map(|s| s.final_report().copied()).collect();
            }
        }
    }
}

/// The broker supplies the command and expected sessions before launch.
/// Run off the request executor. Only this process owns the stderr reader.
pub(crate) fn supervise(
    command: &mut Command,
    binding: Binding,
    keys: &[Key],
) -> io::Result<ExitEvidence> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid CVG1 launch binding");
    if keys.is_empty()
        || keys.iter().enumerate().any(|(i, k)| {
            k.process != binding.process_generation
                || keys[..i].iter().any(|other| {
                    other.vm == k.vm
                        && (other.vm_generation != k.vm_generation
                            || other.generation == k.generation)
                })
        })
    {
        return Err(invalid());
    }
    let mut sessions = keys
        .iter()
        .map(|&k| Session::new(k).map_err(|_| invalid()))
        .collect::<io::Result<Vec<_>>>()?;
    let mut reader = Reader::new(binding).map_err(|_| invalid())?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut pipe = BufReader::new(child.stderr.take().expect("piped stderr"));
    let releases = read_sessions(&mut reader, &mut pipe, &mut sessions);
    // Keep draining even if a record was rejected. A full pipe must not
    // prevent the worker from finishing and the parent from reaping it.
    if releases.is_none() {
        let _ = io::copy(&mut pipe, &mut io::sink());
    }
    drop(pipe);
    let status = child.wait()?;
    Ok(ExitEvidence {
        status,
        last_booking: reader.last_booking().cloned(),
        releases: if status.success() { releases } else { None },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use libcorevm::gpu::booking::Booking;
    const GIB: u64 = 1 << 30;
    fn binding() -> Binding {
        Binding {
            host: "lab".into(),
            bdf: "0000:01:00.0".into(),
            inventory_generation: 9,
            process_generation: 17,
            limits: Booking {
                percent: 100,
                bytes: 6 * GIB,
            },
        }
    }
    const FIRST: Key = Key {
        process: 17,
        vm: 1,
        vm_generation: 41,
        generation: 1,
    };
    const START: &str =
        "vgpu_booking booked_percent=35 booked_bytes=2147483648 seq=1 event=start\n";
    const OPEN: &str = "vgpu_booking booked_percent=35 booked_bytes=2147483648 seq=2 event=open vm=1 vm_generation=41 generation=1\n";
    const FINISH: &str = "vgpu_booking booked_percent=35 booked_bytes=2147483648 seq=3 event=finish vm=1 vm_generation=41 generation=1\n";
    const RELEASE: &str = concat!(
        "vgpu_release vm=1 generation=1 frames=1 gpu_ns=250 throttled=0 queue_peak=1 ",
        "discarded=0 reason=eof pool_used_bytes=0 pool_reserved_bytes=0 ",
        "vm_generation=41 percent=35 limit_bytes=2147483648 delivered=1\n"
    );

    fn emit(lines: &[&str], code: &str) -> ExitEvidence {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            r#"printf '%s' "$1" >&2; exec 2>&-; exit "$2""#,
            "fixture",
            &lines.concat(),
            code,
        ]);
        supervise(&mut cmd, binding(), &[FIRST]).unwrap()
    }

    #[test]
    fn only_a_complete_stream_and_a_successful_process_provide_release_evidence() {
        let all = [START, OPEN, FINISH, RELEASE];
        let good = emit(&all, "0");
        assert!(good.status.success());
        assert_eq!(good.last_booking.unwrap().seq, 3);
        assert_eq!(good.releases.unwrap()[0].key, FIRST);
        let bad = emit(&all, "2");
        assert_eq!(bad.status.code(), Some(2));
        assert!(bad.releases.is_none());
        assert_eq!(bad.last_booking.unwrap().seq, 3);
        for lines in [
            &all[..0],
            &all[..1],
            &all[..3],
            &[START, OPEN, RELEASE, FINISH],
            &[START, FINISH, RELEASE],
            &[START, OPEN, FINISH, RELEASE, "vgpu_booking"],
            &[
                START,
                OPEN,
                FINISH,
                &RELEASE.replace("2147483648", "6442450945"),
            ],
        ] {
            assert!(emit(lines, "0").releases.is_none());
        }
    }

    #[test]
    fn rejects_wrong_process_or_duplicate_session_before_spawn() {
        for keys in [
            vec![Key {
                process: 16,
                ..FIRST
            }],
            vec![FIRST, FIRST],
            vec![
                FIRST,
                Key {
                    vm_generation: 42,
                    ..FIRST
                },
            ],
            vec![],
        ] {
            let error =
                supervise(&mut Command::new("/does/not/exist"), binding(), &keys).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    #[ignore = "requires the reviewed CPU-only worker test binary, no GPU"]
    fn cpu_worker_reconnects_with_independent_budgets() {
        let mut cmd = Command::new(std::env::var_os("COREVM_CPU_WORKER_TEST").unwrap());
        cmd.args([
            "--exact",
            "worker::tests::budgets::live_broker_updates_are_generation_bound",
            "--nocapture",
            "--test-threads=1",
        ]);
        let keys = [
            FIRST,
            Key {
                generation: 2,
                ..FIRST
            },
            Key {
                vm: 2,
                vm_generation: 42,
                ..FIRST
            },
        ];
        let result = supervise(&mut cmd, binding(), &keys).unwrap();
        assert!(result.status.success());
        let last = result.last_booking.unwrap();
        assert_eq!(last.binding, binding());
        assert_eq!(
            (last.seq, last.booked.percent, last.booked.bytes),
            (10, 100, 3 * GIB + 32800)
        );
        let releases = result.releases.unwrap();
        assert_eq!(releases.len(), 3);
        for (i, (percent, bytes, frames)) in [(10, 3 * GIB, 4), (10, 32800, 2), (90, 3 * GIB, 1)]
            .into_iter()
            .enumerate()
        {
            let r = releases[i];
            assert_eq!(r.key, keys[i]);
            assert_eq!(
                (r.percent, r.limit_bytes, r.delivered, r.discarded),
                (percent, bytes, frames, 0)
            );
        }
    }
}
