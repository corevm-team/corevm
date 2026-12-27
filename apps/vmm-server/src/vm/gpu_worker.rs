//! Observe one server-owned CVG1 worker on its blocking supervisor thread.
//! Every reservation stays held until the controller reconciles this evidence
//! against its own current generation and budget ledger. Never use a booking
//! snapshot, EOF or process status alone as authorization to reuse a device.
use libcorevm::gpu::booking::{
    release::{Key, Release, Session},
    Binding, Booking, Event, Reader, Record, SessionBudget, Snapshot,
};
use std::io::{self, BufReader};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

pub(crate) mod control;
pub(crate) mod pool;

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

// The initial plan belongs to the controller. Equal totals cannot rule out
// two VMs exchanging their time shares or VRAM. A reconnect keeps its
// VM's budget until the broker separately confirms a change.
fn matches_initial(rows: &[SessionBudget], plan: &[(Key, Booking)]) -> bool {
    !rows.is_empty()
        && !plan.is_empty()
        && plan.iter().all(|(key, budget)| {
            rows.iter().any(|row| {
                row.vm == key.vm
                    && row.vm_generation == key.vm_generation
                    && row.generation == 0
                    && row.budget == *budget
            })
        })
}

fn read_sessions(
    reader: &mut Reader,
    pipe: &mut impl io::BufRead,
    sessions: &mut [Session],
    initial: Option<(&[(Key, Booking)], &pool::Updates)>,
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
            Record::Booking(snapshot) => {
                match snapshot.event {
                    Event::Start => {
                        let rows = reader.session_rows()?;
                        if initial.is_some_and(|(plan, _)| !matches_initial(rows, plan)) {
                            return None;
                        }
                    }
                    Event::Update => {}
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
                }
                if let Some((_, updates)) = initial {
                    updates.group(reader)?;
                }
            }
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
    run(command, binding, keys, None, |_, _| Ok(None))
}

// A damaged session stream can precede the control handshake or arrive
// while the broker is blocked waiting for an ACK. Serialize both cases
// without holding a lock across the control transaction.
#[derive(Default)]
struct Observation {
    failed: bool,
    interrupt: Option<libcorevm::gpu::cvb1::Interrupt>,
}

impl Observation {
    fn attach(&mut self, client: &libcorevm::gpu::cvb1::Client) -> io::Result<()> {
        if self.failed {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.interrupt = Some(client.interrupt_handle());
        Ok(())
    }

    fn fail(&mut self) {
        self.failed = true;
        if let Some(interrupt) = self.interrupt.take() {
            interrupt.shutdown();
        }
    }
}

// Keep the PID reserved until the socket handshake has finished. Only the
// child launched here may be terminated if startup or the callback fails.
struct OwnedWorker(Child);

impl OwnedWorker {
    fn reap_failed(&mut self) -> io::Result<ExitStatus> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                self.0.kill()?;
                return self.0.wait();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for OwnedWorker {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn run(
    command: &mut Command,
    binding: Binding,
    keys: &[Key],
    initial: Option<(&[(Key, Booking)], &pool::Updates)>,
    connect: impl FnOnce(u32, &Mutex<Observation>) -> io::Result<Option<control::Control>>,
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
    // Server-owned workers emit per-session rows. Never retry a damaged
    // stream in the aggregate-only compatibility mode.
    let mut reader = Reader::new_strict(binding).map_err(|_| invalid())?;
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let observation = Mutex::new(Observation::default());
    std::thread::scope(|scope| {
        let mut child = OwnedWorker(child);
        let mut pipe = BufReader::new(child.0.stderr.take().expect("piped stderr"));
        // Consume stderr concurrently with updates. Otherwise a full pipe can
        // block the same worker that must send the control acknowledgement.
        let (done, outcome) = mpsc::sync_channel(1);
        let state = &observation;
        let observer = scope.spawn(move || {
            let releases = read_sessions(&mut reader, &mut pipe, &mut sessions, initial);
            let complete = initial.is_none_or(|(_, order)| order.close());
            let releases = releases.filter(|_| complete);
            if releases.is_none() {
                state.lock().unwrap().fail();
            }
            // Report the failure before draining. The child may keep stderr
            // open until its control connection closes or it is terminated.
            let _ = done.send(releases.is_some());
            if releases.is_none() {
                let _ = io::copy(&mut pipe, &mut io::sink());
            }
            (reader.last_booking().cloned(), releases)
        });
        let mut control = connect(child.0.id(), &observation)?;
        let complete = control.as_ref().is_none_or(|c| !c.failed()) && outcome.recv() == Ok(true);
        let status = if complete {
            child.0.wait()?
        } else {
            drop(control.take());
            child.reap_failed()?
        };
        let (last_booking, releases) = observer
            .join()
            .map_err(|_| io::Error::other("CVG1 observation failed"))?;
        let releases = releases.filter(|reports| {
            complete && status.success() && control.as_ref().is_none_or(|c| c.matches(reports))
        });
        Ok(ExitEvidence {
            status,
            last_booking,
            releases,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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
    const START: &str = concat!(
        "vgpu_session seq=1 index=1 count=1 vm=1 vm_generation=41 generation=0 percent=35 limit_bytes=2147483648\n",
        "vgpu_booking booked_percent=35 booked_bytes=2147483648 seq=1 event=start\n"
    );
    const OPEN: &str = concat!(
        "vgpu_session seq=2 index=1 count=1 vm=1 vm_generation=41 generation=1 percent=35 limit_bytes=2147483648\n",
        "vgpu_booking booked_percent=35 booked_bytes=2147483648 seq=2 event=open vm=1 vm_generation=41 generation=1\n"
    );
    const FINISH: &str = concat!(
        "vgpu_session seq=3 index=1 count=1 vm=1 vm_generation=41 generation=1 percent=35 limit_bytes=2147483648\n",
        "vgpu_booking booked_percent=35 booked_bytes=2147483648 seq=3 event=finish vm=1 vm_generation=41 generation=1\n"
    );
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
    fn aggregate_only_or_conflicting_worker_cannot_supply_release_evidence() {
        let old = [START, OPEN, FINISH].map(|s| s.split_once('\n').unwrap().1);
        assert!(emit(&[old[0], old[1], old[2], RELEASE], "0")
            .releases
            .is_none());
        for change in [
            OPEN.replace("percent=35 limit_bytes", "percent=34 limit_bytes"),
            OPEN.replace("limit_bytes=2147483648", "limit_bytes=2147483647"),
            OPEN.replace(
                "vm_generation=41 generation=1 percent",
                "vm_generation=42 generation=1 percent",
            ),
        ] {
            assert!(emit(&[START, &change, FINISH, RELEASE], "0")
                .releases
                .is_none());
        }
    }

    #[test]
    fn equal_totals_cannot_cover_up_swapped_session_reservations() {
        let second = Key {
            vm: 2,
            vm_generation: 42,
            ..FIRST
        };
        let a = Booking {
            percent: 35,
            bytes: 2 * GIB,
        };
        let b = Booking {
            percent: 55,
            bytes: 3 * GIB,
        };
        let plan = [(FIRST, a), (second, b)];
        let rows = plan.map(|(key, budget)| SessionBudget {
            vm: key.vm,
            vm_generation: key.vm_generation,
            generation: 0,
            budget,
        });
        assert!(matches_initial(&rows, &plan));
        let mut wrong = rows;
        wrong[0].budget.percent = b.percent;
        wrong[1].budget.percent = a.percent;
        assert!(!matches_initial(&wrong, &plan));
        let mut wrong = rows;
        wrong[0].budget.bytes = b.bytes;
        wrong[1].budget.bytes = a.bytes;
        assert!(!matches_initial(&wrong, &plan));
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

    pub(super) fn sample_report() -> Release {
        emit(&[START, OPEN, FINISH, RELEASE], "0").releases.unwrap()[0]
    }

    struct Lab(std::path::PathBuf);
    impl Lab {
        fn listener() -> (Self, std::os::unix::net::UnixListener) {
            use std::os::unix::fs::DirBuilderExt;
            let dir = std::env::temp_dir().join(format!("cvb1-{}", uuid::Uuid::new_v4()));
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            let lab = Self(dir);
            let socket = std::os::unix::net::UnixListener::bind(lab.0.join("ctl")).unwrap();
            (lab, socket)
        }
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0.join("ctl"));
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn card_reservation_precedes_spawn_and_survives_an_uncertain_launch() {
        let pool = pool::HostWorkers::reconciled("lab".into(), 9, 16, &[], &[]).unwrap();
        let second = Key { vm: 2, ..FIRST };
        let attempt = |owner: Binding, extra: Booking| {
            let (_dir, socket) = Lab::listener();
            let plan = [
                (
                    FIRST,
                    Booking {
                        percent: 35,
                        bytes: 2 * GIB,
                    },
                ),
                (second, extra),
            ]
            .map(|(key, budget)| {
                (
                    Key {
                        process: owner.process_generation,
                        ..key
                    },
                    budget,
                )
            });
            pool.supervise(
                &mut Command::new("/does/not/exist"),
                owner,
                &plan,
                socket,
                std::time::Duration::from_secs(2),
                |_| unreachable!(),
            )
            .unwrap_err()
            .kind()
        };
        for invalid in [
            Booking {
                percent: 66,
                bytes: GIB,
            },
            Booking {
                percent: 50,
                bytes: 4 * GIB + 1,
            },
        ] {
            assert_eq!(attempt(binding(), invalid), io::ErrorKind::InvalidInput);
            assert!(pool.held(&binding().bdf).unwrap().is_none());
        }
        let rest = Booking {
            percent: 65,
            bytes: 4 * GIB,
        };
        assert_eq!(attempt(binding(), rest), io::ErrorKind::NotFound);
        let successor = Binding {
            process_generation: 18,
            ..binding()
        };
        assert_eq!(attempt(successor, rest), io::ErrorKind::WouldBlock);
        assert_eq!(
            pool.held(&binding().bdf).unwrap(),
            Some((binding(), binding().limits))
        );
    }

    #[test]
    fn restart_requires_all_outstanding_cards_and_blocks_a_second_owner_before_spawn() {
        use libcorevm::gpu::booking::ledger::{Error, SavedReservation, SessionCheckpoint};
        let owner = binding();
        let initial = Booking {
            percent: 35,
            bytes: 2 * GIB,
        };
        let latest = Booking {
            percent: 45,
            bytes: 3 * GIB,
        };
        let saved = SavedReservation {
            binding: &owner,
            original: &[(FIRST, initial)],
            acks: &[(1, FIRST, latest)],
            confirmed_ordinal: 1,
            confirmed_total: latest,
            uncertain: true,
        };
        let checkpoint = SessionCheckpoint {
            binding: &owner,
            confirmed_ordinal: 1,
            sessions: &[(FIRST, latest)],
            uncertain: true,
        };
        let expected = std::slice::from_ref(&checkpoint);
        let restore = |claims: &[SessionCheckpoint<'_>], plans: &[SavedReservation<'_>]| {
            pool::HostWorkers::reconciled("lab".into(), 9, 17, claims, plans)
        };
        assert!(matches!(restore(expected, &[]), Err(Error::Unconfirmed)));
        assert!(matches!(restore(&[], &[saved]), Err(Error::Unconfirmed)));
        let successor = Binding {
            process_generation: 18,
            ..binding()
        };
        assert!(matches!(
            restore(
                &[SessionCheckpoint {
                    binding: &successor,
                    ..checkpoint
                }],
                &[saved]
            ),
            Err(Error::Unconfirmed)
        ));
        // The same total and sequence on a different connection do not match.
        assert!(matches!(
            restore(
                &[SessionCheckpoint {
                    sessions: &[(
                        Key {
                            generation: 2,
                            ..FIRST
                        },
                        latest
                    )],
                    ..checkpoint
                }],
                &[saved]
            ),
            Err(Error::Unconfirmed)
        ));
        let pool = restore(expected, &[saved]).unwrap();
        let (_dir, socket) = Lab::listener();
        let error = pool
            .supervise(
                &mut Command::new("/does/not/exist"),
                successor,
                &[(
                    Key {
                        process: 18,
                        ..FIRST
                    },
                    initial,
                )],
                socket,
                std::time::Duration::from_secs(2),
                |_| unreachable!(),
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(pool.held(&owner.bdf).unwrap(), Some((binding(), latest)));
    }

    #[test]
    fn invalid_group_before_control_connect_skips_callback_and_holds_card() {
        let (lab, listener) = Lab::listener();
        let pid_path = lab.0.join("worker.pid");
        // No connect and no EOF until the supervisor terminates this exact PID.
        // exec keeps the waiter in the shell's process, with no descendants.
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            r#"printf '%s' "$$" > "$1" || exit 91
printf '%s' "$2" >&2
exec /bin/sleep 12"#,
            "preconnect",
        ])
        .arg(&pid_path)
        .arg(START.replace("count=1", "count=2"));
        let pool = pool::HostWorkers::reconciled("lab".into(), 9, 16, &[], &[]).unwrap();
        let initial = Booking {
            percent: 35,
            bytes: 2 * GIB,
        };
        let mut called = false;
        let handshake = Duration::from_secs(8);
        let start = Instant::now();
        let result = pool.supervise(
            &mut cmd,
            binding(),
            &[(FIRST, initial)],
            listener,
            handshake,
            |_| called = true,
        );
        let elapsed = start.elapsed();
        let pid: u32 = std::fs::read_to_string(&pid_path).unwrap().parse().unwrap();
        std::fs::remove_file(pid_path).unwrap();
        // An unreaped zombie would still have a proc entry.
        assert_eq!(
            std::fs::metadata(format!("/proc/{pid}"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(!called);
        assert!(elapsed < handshake / 2, "early rejection took {elapsed:?}");
        assert_eq!(
            pool.held(&binding().bdf).unwrap(),
            Some((binding(), initial))
        );
        eprintln!("preconnect rejected after {elapsed:?}, PID {pid} reaped");
    }

    #[test]
    fn invalid_group_interrupts_pending_update_before_drain_and_holds_the_card() {
        use std::io::{Read, Write};
        const FIXTURE: &str = "COREVM_TEST_BAD_GROUP_SOCKET";
        if let Some(path) = std::env::var_os(FIXTURE) {
            let mut socket = std::os::unix::net::UnixStream::connect(path).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            eprint!("{START}{OPEN}");
            socket.read_exact(&mut [0; 36]).unwrap();
            // A missing second session row, then a worker that waits for
            // control EOF before writing more than a pipe's capacity.
            eprint!("{}", START.replace("count=1", "count=2"));
            assert_eq!(socket.read(&mut [0]).unwrap(), 0);
            std::io::stderr().write_all(&[b'x'; 262144]).unwrap();
            return;
        }
        let (lab, listener) = Lab::listener();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "vm::gpu_worker::tests::invalid_group_interrupts_pending_update_before_drain_and_holds_the_card",
            "--nocapture",
            "--test-threads=1",
        ]).env(FIXTURE, lab.0.join("ctl"));
        let pool = pool::HostWorkers::reconciled("lab".into(), 9, 16, &[], &[]).unwrap();
        let initial = Booking {
            percent: 35,
            bytes: 2 * GIB,
        };
        let start = Instant::now();
        let result = pool
            .supervise(
                &mut cmd,
                binding(),
                &[(FIRST, initial)],
                listener,
                Duration::from_secs(5),
                |control| {
                    let new = Booking {
                        percent: 17,
                        bytes: 3 * GIB,
                    };
                    assert!(matches!(
                        control.update(FIRST, new),
                        Err(libcorevm::gpu::cvb1::Error::Unconfirmed(_))
                    ));
                    assert_eq!(
                        control.update(FIRST, new),
                        Err(libcorevm::gpu::cvb1::Error::Closed)
                    );
                },
            )
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(4));
        assert!(result.status.success());
        assert_eq!(result.last_booking.unwrap().seq, 2);
        assert!(result.releases.is_none());
        assert_eq!(
            pool.held(&binding().bdf).unwrap(),
            Some((binding(), initial))
        );
    }

    #[test]
    fn acknowledged_update_without_worker_group_times_out_and_holds_initial_plan() {
        use std::io::{Read, Write};
        const FIXTURE: &str = "COREVM_TEST_ACK_ONLY_SOCKET";
        if let Some(path) = std::env::var_os(FIXTURE) {
            let mut socket = std::os::unix::net::UnixStream::connect(path).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            eprint!("{START}{OPEN}");
            let mut wire = [0; 36];
            socket.read_exact(&mut wire).unwrap();
            assert_eq!(&wire[..4], b"CVB1");
            socket.write_all(b"OK\n").unwrap();
            // Acknowledgement alone must not alter either host reservation.
            assert_eq!(socket.read(&mut [0]).unwrap(), 0);
            return;
        }
        let (lab, listener) = Lab::listener();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "vm::gpu_worker::tests::acknowledged_update_without_worker_group_times_out_and_holds_initial_plan",
            "--nocapture",
            "--test-threads=1",
        ]).env(FIXTURE, lab.0.join("ctl"));
        let pool = pool::HostWorkers::reconciled("lab".into(), 9, 16, &[], &[]).unwrap();
        let initial = Booking {
            percent: 35,
            bytes: 2 * GIB,
        };
        let start = Instant::now();
        let result = pool
            .supervise(
                &mut cmd,
                binding(),
                &[(FIRST, initial)],
                listener,
                Duration::from_secs(1),
                |control| {
                    let new = Booking {
                        percent: 14,
                        bytes: 3 * GIB,
                    };
                    assert_eq!(
                        control.update(FIRST, new),
                        Err(libcorevm::gpu::cvb1::Error::Unconfirmed(
                            io::ErrorKind::TimedOut
                        ))
                    );
                    assert_eq!(
                        control.update(FIRST, new),
                        Err(libcorevm::gpu::cvb1::Error::Closed)
                    );
                },
            )
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(4));
        assert!(result.status.success());
        assert!(result.releases.is_none());
        assert_eq!(
            pool.held(&binding().bdf).unwrap(),
            Some((binding(), initial))
        );
    }

    #[test]
    fn unresponsive_worker_after_invalid_group_is_reaped() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            r#"printf '%s' "$1" >&2; exec /bin/sleep 8"#,
            "fixture",
            &START.replace("count=1", "count=2"),
        ]);
        let start = Instant::now();
        let result = supervise(&mut cmd, binding(), &[FIRST]).unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!result.status.success());
        assert!(result.last_booking.is_none() && result.releases.is_none());
    }

    #[test]
    fn other_process_cannot_supply_a_control_socket() {
        let (lab, socket) = Lab::listener();
        let _foreign = std::os::unix::net::UnixStream::connect(lab.0.join("ctl")).unwrap();
        let pool = pool::HostWorkers::reconciled("lab".into(), 9, 16, &[], &[]).unwrap();
        let error = pool
            .supervise(
                &mut Command::new("/bin/true"),
                binding(),
                &[(
                    FIRST,
                    Booking {
                        percent: 35,
                        bytes: 2 * GIB,
                    },
                )],
                socket,
                std::time::Duration::from_secs(2),
                |_| unreachable!(),
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(pool.held(&binding().bdf).unwrap().is_some());
    }

    #[test]
    #[ignore = "requires a reviewed CVB1 CPU test binary, no GPU"]
    fn controlled_child_confirms_independent_limits_and_refuses_overbooking() {
        use libcorevm::gpu::cvb1::{Error, Rejection};
        let (lab, listener) = Lab::listener();
        let mut cmd = Command::new(std::env::var_os("COREVM_CVB1_WORKER_TEST").unwrap());
        cmd.args([
            "--ignored",
            "--exact",
            "worker::tests::cvb1::external_cpu_worker",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("COREVM_CVB1_SOCKET", lab.0.join("ctl"));
        let second = Key {
            vm: 2,
            vm_generation: 42,
            ..FIRST
        };
        let pool = pool::HostWorkers::reconciled("lab".into(), 9, 16, &[], &[]).unwrap();
        let initial = [
            (
                FIRST,
                Booking {
                    percent: 20,
                    bytes: 4 * GIB,
                },
            ),
            (
                second,
                Booking {
                    percent: 60,
                    bytes: 2 * GIB,
                },
            ),
        ];
        let result = pool
            .supervise(
                &mut cmd,
                binding(),
                &initial,
                listener,
                std::time::Duration::from_secs(5),
                |control| {
                    let held = || pool.held(&binding().bdf).unwrap().unwrap().1;
                    assert_eq!(
                        held(),
                        Booking {
                            percent: 80,
                            bytes: 6 * GIB
                        }
                    );
                    let one = Booking {
                        percent: 20,
                        bytes: 3 * GIB,
                    };
                    let two = Booking {
                        percent: 80,
                        bytes: 2 * GIB,
                    };
                    for key in [
                        Key {
                            process: 18,
                            ..FIRST
                        },
                        Key {
                            generation: 2,
                            ..FIRST
                        },
                        Key {
                            vm_generation: 40,
                            ..FIRST
                        },
                    ] {
                        assert_eq!(control.update(key, one), Err(Error::InvalidInput));
                    }
                    for (percent, bytes, reject) in [
                        (41, 4 * GIB, Rejection::WeightExceeded),
                        (20, 4 * GIB + 1, Rejection::PoolExceeded),
                    ] {
                        assert_eq!(
                            control.update(FIRST, Booking { percent, bytes }),
                            Err(Error::Rejected(reject))
                        );
                    }
                    assert_eq!(
                        held(),
                        Booking {
                            percent: 80,
                            bytes: 6 * GIB
                        }
                    );
                    assert_eq!(control.update(FIRST, one), Ok(()));
                    assert_eq!(
                        held(),
                        Booking {
                            percent: 80,
                            bytes: 5 * GIB
                        }
                    );
                    assert_eq!(control.update(second, two), Ok(()));
                    assert_eq!(
                        held(),
                        Booking {
                            percent: 100,
                            bytes: 5 * GIB
                        }
                    );
                },
            )
            .unwrap();
        assert!(pool.held(&binding().bdf).unwrap().is_none());
        assert!(result.status.success());
        let last = result.last_booking.unwrap();
        assert_eq!(
            (last.seq, last.booked.percent, last.booked.bytes),
            (7, 100, 5 * GIB)
        );
        let reports = result.releases.unwrap();
        assert_eq!(reports.len(), 2);
        for (r, (key, percent, bytes)) in reports
            .iter()
            .zip([(FIRST, 20, 3 * GIB), (second, 80, 2 * GIB)])
        {
            assert_eq!(
                (r.key, r.percent, r.limit_bytes, r.delivered, r.discarded),
                (key, percent, bytes, 2, 0)
            );
        }
    }
}
