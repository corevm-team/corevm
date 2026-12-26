use super::{scheduler::*, Blocker::*, *};
use std::{fs, os::unix::fs::symlink, path::PathBuf};

const GIB: u64 = 1 << 30;
const BDF: &str = "0000:01:00.0";
const SHARED: Request = Request {
    bdf: BDF,
    mode: Mode::Shared {
        profile: "test-4g",
        compute_percent: 20,
        vram_bytes: 4 * GIB,
    },
};
const DIRECT: Request = Request {
    bdf: BDF,
    mode: Mode::Exclusive,
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "corevm-gpu-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        let host = Self(path);
        let p = host.pci();
        fs::create_dir_all(&p).unwrap();
        for (name, value) in [
            ("class", "0x030000"),
            ("vendor", "0x10de"),
            ("device", "0x2b85"),
            ("boot_vga", "0"),
            ("sriov_totalvfs", "1"),
            ("sriov_numvfs", "0"),
        ] {
            fs::write(p.join(name), value).unwrap();
        }
        let group = host.0.join("sys/kernel/iommu_groups/13");
        fs::create_dir_all(group.join("devices")).unwrap();
        for member in [BDF, "0000:01:00.1"] {
            symlink(p.with_file_name(member), group.join("devices").join(member)).unwrap();
        }
        symlink(group, p.join("iommu_group")).unwrap();
        symlink("../../drivers/nvidia", p.join("driver")).unwrap();
        let proc = host.0.join("proc/driver/nvidia/gpus").join(BDF);
        fs::create_dir_all(&proc).unwrap();
        fs::write(proc.join("information"), "Model: NVIDIA GeForce RTX 5090\n").unwrap();
        host
    }
    fn pci(&self) -> PathBuf {
        self.0.join("sys/bus/pci/devices").join(BDF)
    }
    fn scan(&self) -> Inventory {
        linux::scan(&self.0).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn rtx5090_sriov_is_not_a_budget() {
    let host = Fixture::new().scan();
    let d = &host.devices[0];
    assert_eq!((d.vendor, d.device), (0x10de, 0x2b85));
    assert_eq!(d.model.as_deref(), Some("NVIDIA GeForce RTX 5090"));
    assert_eq!(d.driver.as_deref(), Some("nvidia"));
    assert_eq!((d.sriov_total_vfs, d.sriov_num_vfs), (Some(1), Some(0)));
    let group = d.group.as_ref().unwrap();
    assert_eq!(group.id, 13);
    assert_eq!(group.members, [BDF, "0000:01:00.1"]);
    assert_eq!(
        host.blockers(SHARED),
        [
            NoProfiles,
            ComputeGuaranteeMissing,
            VramGuaranteeMissing,
            VfioControlMissing,
            GuestAssignmentUnavailable
        ]
    );
    assert_eq!(
        host.blockers(DIRECT),
        [
            DriverNotVfioPci,
            GroupNotExclusive,
            VfioGroupMissing,
            VfioControlMissing,
            GuestAssignmentUnavailable
        ]
    );
    assert_eq!(NoProfiles.code(), "NoProfiles");
}

#[test]
fn mdev_capacity_is_not_enforcement() {
    let f = Fixture::new();
    let p = f.pci().join("mdev_supported_types/test-4g");
    fs::create_dir_all(&p).unwrap();
    fs::write(p.join("device_api"), "vfio-pci\n").unwrap();
    fs::write(p.join("description"), "20% compute, 4 GiB").unwrap();
    for (count, reason) in [("bad", ProfileCapacityUnknown), ("0", ProfileExhausted)] {
        fs::write(p.join("available_instances"), count).unwrap();
        assert!(f.scan().blockers(SHARED).contains(&reason));
    }
    fs::write(p.join("available_instances"), "2").unwrap();
    fs::write(f.pci().join("mem_info_vram_total"), (2 * GIB).to_string()).unwrap();
    let mut host = f.scan();
    host.vfio_control = true;
    host.unsafe_noiommu = Some(false);
    assert_eq!(
        host.blockers(SHARED),
        [
            InsufficientVram,
            ComputeGuaranteeMissing,
            VramGuaranteeMissing,
            GuestAssignmentUnavailable
        ]
    );
    let invalid = Request {
        bdf: BDF,
        mode: Mode::Shared {
            profile: "",
            compute_percent: 101,
            vram_bytes: 0,
        },
    };
    assert!(host.blockers(invalid).starts_with(&[
        InvalidComputePercent,
        InvalidVram,
        ProfileRequired
    ]));
}

#[test]
fn vfio_nodes_alone_cannot_enable_assignment() {
    let mut host = Fixture::new().scan();
    let d = &mut host.devices[0];
    d.driver = Some("vfio-pci".into());
    let g = d.group.as_mut().unwrap();
    g.members.truncate(1);
    g.vfio_node = true;
    host.vfio_control = true;
    host.unsafe_noiommu = Some(true);
    assert_eq!(
        host.blockers(DIRECT),
        [UnsafeNoIommu, GuestAssignmentUnavailable]
    );
    host.unsafe_noiommu = Some(false);
    assert_eq!(host.blockers(DIRECT), [GuestAssignmentUnavailable]);
    host.devices[0].group = None;
    assert!(host.blockers(DIRECT).contains(&IommuGroupMissing));
    assert_eq!(
        host.blockers(Request {
            bdf: "0000:01:20.0",
            ..DIRECT
        }),
        [InvalidBdf]
    );
}

#[test]
fn creation_stops_before_ffi() {
    for req in [DIRECT, SHARED] {
        assert!(matches!(
            create_checked(Some(req), || panic!("unexpected VM allocation")),
            Err(CreateError::Rejected(_))
        ));
    }
    assert_eq!(create_checked(None, || 42), Ok(42));
    assert_eq!(
        create_checked(None, || 0),
        Err(CreateError::VmCreationFailed)
    );
}

#[test]
#[ignore = "read-only host inventory diagnostic"]
fn host_inventory() {
    let host = discover().unwrap();
    println!("{host:#?}");
    for d in &host.devices {
        for req in [DIRECT, SHARED] {
            let reasons = host.blockers(Request { bdf: &d.bdf, ..req });
            println!("{} {:?} {:?}", d.bdf, req.mode, reasons);
            assert!(reasons.contains(&GuestAssignmentUnavailable));
        }
    }
}

#[test]
fn reservations_and_rollback() {
    use Error::*;
    let mut s = Scheduler::new(8 * GIB).unwrap();
    assert_eq!(s.register(1, 0, 1), Err(InvalidBudget));
    s.register(1, 20, 4 * GIB).unwrap();
    assert_eq!(s.register(1, 20, 1), Err(DuplicateVm));
    assert_eq!(s.register(2, 81, 1), Err(WeightExceeded));
    assert_eq!(s.register(2, 80, 4 * GIB + 1), Err(PoolExceeded));
    s.register(2, 80, 4 * GIB).unwrap();
    assert_eq!(s.reserved_bytes(), 8 * GIB);
    let a = s.allocate(1, 4 * GIB).unwrap();
    assert_eq!(s.allocate(1, 1), Err(LimitExceeded));
    assert_eq!(s.free(2, a), Err(UnknownAllocation));
    assert_eq!(s.unregister(1), Err(OutstandingAllocations));
    let b = s.allocate(2, 4 * GIB).unwrap();
    assert_eq!(s.used_bytes(), 8 * GIB);
    s.free(1, a).unwrap();
    assert_eq!(s.free(1, a), Err(UnknownAllocation));
    s.unregister(1).unwrap();
    s.register(1, 20, 4 * GIB).unwrap();
    let replacement = s.allocate(1, 1).unwrap();
    assert_eq!(s.free(1, a), Err(UnknownAllocation));
    assert_eq!(s.used_bytes(), 4 * GIB + 1);
    s.free(1, replacement).unwrap();
    s.free(2, b).unwrap();
    s.unregister(1).unwrap();
    s.unregister(2).unwrap();
    assert_eq!((s.used_bytes(), s.reserved_bytes()), (0, 0));
}

#[test]
fn overflow_does_not_mutate_accounting() {
    let mut s = Scheduler::new(u64::MAX).unwrap();
    s.register(1, 20, u64::MAX).unwrap();
    assert_eq!(s.register(2, 20, 1), Err(Error::Overflow));
    let id = s.allocate(1, u64::MAX).unwrap();
    assert_eq!(s.allocate(1, 1), Err(Error::Overflow));
    assert_eq!(s.used_bytes(), u64::MAX);
    assert_eq!(s.usage(1).unwrap().used_bytes, u64::MAX);
    s.free(1, id).unwrap();
    assert_eq!(s.used_bytes(), 0);
}

#[test]
fn weighted_by_gpu_time_not_submission_count() {
    let mut s = Scheduler::new(12 * GIB).unwrap();
    for (vm, w) in [(1, 20), (2, 30), (3, 50)] {
        s.register(vm, w, 4 * GIB).unwrap();
        s.set_ready(vm, true).unwrap();
    }
    for _ in 0..10_000 {
        let t = s.dispatch().unwrap().unwrap();
        let ns = [0, 8000, 2000, 500][t.vm() as usize];
        s.complete(t, ns).unwrap();
    }
    let times = [1, 2, 3].map(|vm| s.usage(vm).unwrap().gpu_ns);
    let total = times.iter().sum::<u128>();
    for (time, percent) in times.into_iter().zip([20, 30, 50]) {
        assert!(time.abs_diff(total * percent / 100) <= 8000);
    }
    println!("Measured GPU ns by VM: {times:?}");
}

#[test]
fn idle_reentry_and_measurement_failures() {
    use Error::*;
    let mut s = Scheduler::new(2).unwrap();
    s.register(1, 50, 1).unwrap();
    s.register(2, 50, 1).unwrap();
    assert_eq!(s.dispatch(), Ok(None));
    s.set_ready(2, true).unwrap();
    let stale = s.dispatch().unwrap().unwrap();
    s.cancel(stale).unwrap();
    let t = s.dispatch().unwrap().unwrap();
    assert_eq!(s.complete(stale, 1), Err(InvalidTicket));
    assert_eq!(s.complete(t, 0), Err(MissingMeasurement));
    assert_eq!(s.dispatch(), Err(Busy));
    s.set_ready(2, false).unwrap();
    assert_eq!(s.unregister(2), Err(Busy));
    s.complete(t, u64::MAX).unwrap();
    assert_eq!(s.complete(t, 1), Err(InvalidTicket));
    s.set_ready(1, true).unwrap();
    s.set_ready(2, true).unwrap();
    for expected in [1, 2, 1, 2] {
        let t = s.dispatch().unwrap().unwrap();
        assert_eq!(t.vm(), expected);
        s.complete(t, 1).unwrap();
    }
}

#[test]
fn callbacks_cannot_cross_renderer_pools() {
    fn pool() -> (Scheduler, Allocation, Ticket) {
        let mut s = Scheduler::new(4 * GIB).unwrap();
        s.register(1, 20, 4 * GIB).unwrap();
        let a = s.allocate(1, GIB).unwrap();
        s.set_ready(1, true).unwrap();
        let t = s.dispatch().unwrap().unwrap();
        (s, a, t)
    }
    let (_, old_alloc, old_ticket) = pool();
    let (mut current, allocation, ticket) = pool();
    assert_eq!(current.free(1, old_alloc), Err(Error::UnknownAllocation));
    assert_eq!(current.complete(old_ticket, 10), Err(Error::InvalidTicket));
    assert_eq!(current.used_bytes(), GIB);
    current.complete(ticket, 10).unwrap();
    current.free(1, allocation).unwrap();
}

#[test]
fn reconnect_releases_capacity_but_keeps_service_debt() {
    let mut s = Scheduler::new(8 * GIB).unwrap();
    for (vm, weight) in [(1, 10), (2, 90)] {
        s.register(vm, weight, 4 * GIB).unwrap();
        s.set_ready(vm, true).unwrap();
    }
    let first = s.dispatch().unwrap().unwrap();
    assert_eq!(first.vm(), 1);
    s.complete(first, 100).unwrap();
    s.set_ready(1, false).unwrap();
    let detached = s.detach(1).unwrap();
    assert_eq!(s.reserved_bytes(), 4 * GIB);
    assert_eq!(s.usage(1), Err(Error::UnknownVm));
    s.reattach(detached).unwrap();
    s.set_ready(1, true).unwrap();
    let next = s.dispatch().unwrap().unwrap();
    assert_eq!(next.vm(), 2);
    s.complete(next, 100).unwrap();
    s.set_ready(1, false).unwrap();
    let mut other = Scheduler::new(8 * GIB).unwrap();
    assert_eq!(other.reattach(s.detach(1).unwrap()), Err(Error::WrongPool));
    assert_eq!(other.reserved_bytes(), 0);
}
