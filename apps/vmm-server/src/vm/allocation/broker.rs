//! A single renderer owns each card's pool. Reserve the VM name under the
//! database lock, then drop the lock before discovery, process start or I/O.
//! An assignment is never advertised as active just because it was saved.
use super::{policies, validate};
use libcorevm::gpu::ffi::broker::REQUIRED_BYTES;
use rusqlite::Connection;
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder},
    io::{self, BufRead, BufReader},
    os::unix::{
        fs::DirBuilderExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, LazyLock, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};
use vmm_core::gpu::{valid_bdf, Policy, Runtime, Session};

type Launch = Arc<OnceLock<Result<Worker, String>>>;
struct Pool {
    revision: u64,
    policy: Policy,
    users: BTreeMap<String, bool>,
    launch: Launch,
    closing: bool,
}
static POOLS: LazyLock<Mutex<BTreeMap<String, Pool>>> = LazyLock::new(Default::default);

pub(crate) struct Attachment {
    bdf: String,
    vm: String,
    taken: bool,
}

pub(super) fn busy(bdf: &str) -> bool {
    POOLS.lock().map_or(true, |p| p.contains_key(bdf))
}

pub(crate) fn reserve(db: &Connection, vm: &str) -> Result<Option<Attachment>, String> {
    let all = policies(db).map_err(|e| e.1)?;
    let mut matched = all.into_iter().filter(|(_, (_, p))| p.ids().contains(&vm));
    let Some((bdf, (revision, policy))) = matched.next() else {
        return Ok(None);
    };
    if matched.next().is_some() || !valid_bdf(&bdf) || revision == 0 {
        return Err("Ambiguous vGPU assignment".into());
    }
    let mut pools = POOLS.lock().map_err(|_| "vGPU pool unavailable")?;
    let pool = pools.entry(bdf.clone()).or_insert_with(|| Pool {
        revision,
        policy: policy.clone(),
        users: BTreeMap::new(),
        launch: Default::default(),
        closing: false,
    });
    if pool.closing
        || pool.revision != revision
        || pool.policy != policy
        || pool.users.contains_key(vm)
    {
        return Err("vGPU pool busy or configuration changed".into());
    }
    pool.users.insert(vm.into(), false);
    Ok(Some(Attachment {
        bdf,
        vm: vm.into(),
        taken: false,
    }))
}

impl Attachment {
    pub(crate) fn take_stream(&mut self) -> Result<(UnixStream, i32), String> {
        let worker = std::env::current_exe()
            .map_err(|e| e.to_string())?
            .with_file_name("vmm-vgpu");
        self.connect(&worker)
    }
    fn connect(&mut self, binary: &Path) -> Result<(UnixStream, i32), String> {
        if std::mem::replace(&mut self.taken, true) {
            return Err("vGPU attachment already used".into());
        }
        let (launch, policy, revision) = {
            let pools = POOLS.lock().map_err(|_| "vGPU registry unavailable")?;
            let pool = pools.get(&self.bdf).ok_or("vGPU pool missing")?;
            (pool.launch.clone(), pool.policy.clone(), pool.revision)
        };
        let handle =
            tokio::runtime::Handle::try_current().map_err(|_| "Missing GPU inventory runtime")?;
        let inventory = handle
            .block_on(crate::api::gpu::inventory::discover())
            .map_err(|e| e.1)?;
        let mut cards = inventory.devices.iter().filter(|d| d.bdf == self.bdf);
        let capacity = cards
            .next()
            .and_then(|d| d.vram_bytes)
            .ok_or("Cannot confirm GPU capacity")?;
        if cards.next().is_some() {
            return Err("Ambiguous GPU address".into());
        }
        validate(&policy, Some(capacity)).map_err(|e| e.1)?;
        let w = launch
            .get_or_init(|| {
                Worker::start(binary, &self.bdf, revision, &policy, capacity)
                    .map_err(|e| format!("Cannot start shared vGPU worker: {e}"))
            })
            .as_ref()
            .map_err(Clone::clone)?;
        if w.capacity != capacity {
            return Err("GPU capacity changed".into());
        }
        let socket = w.listeners.get(&self.vm).ok_or("Unknown GPU session")?;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let pid = w.pid().ok_or("Shared vGPU worker exited")?;
            match socket.accept() {
                Ok((stream, _)) => return Ok((stream, pid)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(_) => return Err("Worker did not connect to its vGPU session".into()),
            }
        }
    }
    pub(crate) fn running(&self) {
        if let Ok(mut pools) = POOLS.lock() {
            if let Some(active) = pools
                .get_mut(&self.bdf)
                .and_then(|p| p.users.get_mut(&self.vm))
            {
                *active = true
            }
        }
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        // Retain a closing entry until the previous process has been reaped.
        let launch = {
            let Ok(mut pools) = POOLS.lock() else { return };
            let Some(pool) = pools.get_mut(&self.bdf) else {
                return;
            };
            pool.users.remove(&self.vm);
            if !pool.users.is_empty() {
                return;
            }
            pool.closing = true;
            std::mem::take(&mut pool.launch)
        };
        drop(launch);
        if let Ok(mut pools) = POOLS.lock() {
            pools.remove(&self.bdf);
        }
    }
}

struct Directory(PathBuf);
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[derive(Default)]
struct Sample {
    ns: u64,
    bytes: u64,
}
type Samples = Arc<Mutex<BTreeMap<usize, Sample>>>;

struct Worker {
    child: Mutex<Child>,
    listeners: BTreeMap<String, UnixListener>,
    _directory: Directory,
    capacity: u64,
    samples: Samples,
}

impl Worker {
    fn pid(&self) -> Option<i32> {
        let mut child = self.child.lock().ok()?;
        if child.try_wait().ok()?.is_some() {
            return None;
        }
        child.id().try_into().ok()
    }
    fn start(
        binary: &Path,
        bdf: &str,
        revision: u64,
        policy: &Policy,
        capacity: u64,
    ) -> io::Result<Self> {
        let root = std::env::temp_dir().join(format!("cvg1-{}", uuid::Uuid::new_v4().simple()));
        DirBuilder::new().mode(0o700).create(&root)?;
        let dir = Directory(root);
        let mut cmd = Command::new(binary);
        cmd.arg("--worker")
            .arg(format!("pci:{bdf}"))
            .arg(capacity.to_string());
        if matches!(policy, Policy::Vdrs { .. }) {
            cmd.arg("--vdrs");
        }
        // One private, stable endpoint per eligible VM. The worker can serve
        // repeated stops/starts of one VM while its peers remain running.
        cmd.args(["--reconnect", "65535"]);
        let mut listeners = BTreeMap::new();
        for (i, id) in policy.ids().iter().enumerate() {
            let slot = i + 1;
            let path = dir.0.join(slot.to_string());
            let sock = UnixListener::bind(&path)?;
            sock.set_nonblocking(true)?;
            listeners.insert(id.to_string(), sock);
            let budget = if let Policy::Fixed { assignments } = policy {
                let a = &assignments[i];
                format!("{}:{}:cap:", a.time_percent, a.vram_bytes)
            } else {
                String::new()
            };
            cmd.arg(format!("{slot}@{revision}:{budget}{}", path.display()));
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let pipe = child.stderr.take().unwrap();
        let samples = Samples::default();
        let worker = Worker {
            child: Mutex::new(child),
            listeners,
            _directory: dir,
            capacity,
            samples: samples.clone(),
        };
        thread::Builder::new()
            .name("vgpu-metrics".into())
            .spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    if let Some((id, sample)) = metric(&line, revision, capacity) {
                        if let Ok(mut m) = samples.lock() {
                            m.insert(id, sample);
                        }
                    }
                }
            })?;
        Ok(worker)
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let child = self.child.get_mut().unwrap_or_else(|e| e.into_inner());
        if !matches!(child.try_wait(), Ok(Some(_))) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn metric(line: &str, revision: u64, cap: u64) -> Option<(usize, Sample)> {
    let fields = line
        .strip_prefix("vgpu_vdrs ")?
        .split_whitespace()
        .map(|f| f.split_once('='))
        .collect::<Option<BTreeMap<_, _>>>()?;
    let number = |k: &str| fields.get(k)?.parse::<u64>().ok();
    let vm = number("vm")?;
    let bytes = number("used_bytes")?;
    if !(1..=32).contains(&vm)
        || number("vm_generation")? != revision
        || bytes > cap
        || number("pool_bytes")? != cap
    {
        return None;
    }
    Some((
        vm as usize,
        Sample {
            ns: number("gpu_ns")?,
            bytes,
        },
    ))
}

pub(super) fn live(bdf: &str, revision: u64) -> Option<Runtime> {
    let pools = POOLS.lock().ok()?;
    let p = pools.get(bdf)?;
    if p.revision != revision || p.closing {
        return None;
    }
    let worker = p.launch.get()?.as_ref().ok()?;
    worker.pid()?;
    let samples = worker.samples.lock().ok()?;
    let ids = p.policy.ids();
    let active = || {
        ids.iter()
            .enumerate()
            .filter(|(_, id)| p.users.get(**id) == Some(&true))
    };
    let total: u128 = active()
        .filter_map(|(i, _)| samples.get(&(i + 1)))
        .map(|s| s.ns as u128)
        .sum();
    let sessions: Vec<_> = active()
        .map(|(i, id)| {
            let (time_percent, vram_bytes, used_bytes) = match &p.policy {
                Policy::Fixed { assignments } => {
                    let a = &assignments[i];
                    (a.time_percent, a.vram_bytes, REQUIRED_BYTES)
                }
                _ => {
                    let s = samples.get(&(i + 1));
                    let time = s.map_or(0, |s| 100 * s.ns as u128 / total.max(1));
                    (time as u8, worker.capacity, s.map_or(0, |s| s.bytes))
                }
            };
            Session {
                vm_id: id.to_string(),
                time_percent,
                vram_bytes,
                used_bytes,
            }
        })
        .collect();
    (!sessions.is_empty()).then_some(Runtime::Active { sessions })
}
#[cfg(test)]
mod tests {
    use super::super::access;
    use super::*;
    use vmm_core::gpu::{AllocationRequest, GpuAssignment};
    fn db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        db.execute_batch("INSERT INTO vms(id,name,config_json,owner_id) VALUES('a','Debian','{}',1),('b','Windows','{}',1)").unwrap();
        db
    }
    fn dynamic() -> Policy {
        Policy::Vdrs {
            vm_ids: vec!["a".into(), "b".into()],
        }
    }
    #[test]
    fn exclusive_member_and_last_drop_unlock() {
        let mut db = db();
        let card = "0000:03:00.0";
        let change = |revision, policy| Some(AllocationRequest { revision, policy });
        assert!(access(&mut db, card, change(0, dynamic()), Some(1 << 24)).is_ok());
        let a = reserve(&db, "a").unwrap().unwrap();
        assert!(reserve(&db, "a").is_err());
        let b = reserve(&db, "b").unwrap().unwrap();
        assert!(live(card, 1).is_none());
        assert!(access(&mut db, card, change(1, Policy::Off {}), None).is_err());
        drop(a);
        assert!(busy(card));
        drop(b);
        assert!(!busy(card));
        assert!(access(&mut db, card, change(1, Policy::Off {}), None).is_ok());
        assert!(reserve(&db, "b").unwrap().is_none());
    }
    #[test]
    fn membership_protects_vm_identity_and_respects_migration_fences() {
        let mut db = db();
        let card = "0000:04:00.0";
        let put = |revision, policy| Some(AllocationRequest { revision, policy });
        db.execute_batch(
            "CREATE TABLE migration_fences(vm_id TEXT PRIMARY KEY,task TEXT NOT NULL);
            INSERT INTO migration_fences VALUES('a','migration');",
        )
        .unwrap();
        assert!(access(&mut db, card, put(0, dynamic()), Some(1 << 24)).is_err());
        db.execute("DELETE FROM migration_fences", []).unwrap();
        assert!(access(&mut db, card, put(0, dynamic()), Some(1 << 24)).is_ok());
        assert!(db.execute("DELETE FROM vms WHERE id='a'", []).is_err());
        let fixed = Policy::Fixed {
            assignments: vec![GpuAssignment {
                vm_id: "a".into(),
                time_percent: 25,
                vram_bytes: 1 << 20,
            }],
        };
        assert!(access(&mut db, card, put(1, fixed), Some(1 << 24)).is_ok());
        assert!(db.execute("DELETE FROM vms WHERE id='a'", []).is_err());
        assert!(access(&mut db, card, put(2, Policy::Off {}), None).is_ok());
        assert_eq!(db.execute("DELETE FROM vms WHERE id='a'", []).unwrap(), 1);
    }

    #[test]
    fn measured_bytes_require_the_matching_revision_and_capacity() {
        let sample="vgpu_vdrs seq=1 event=complete vm=2 vm_generation=3 generation=1 active=2 runnable=1 gpu_ns=5432 used_bytes=0 pool_used_bytes=0 pool_bytes=32800";
        assert!(metric(sample, 2, 32800).is_none());
        assert!(metric(sample, 3, 20000).is_none());
        assert_eq!(metric(sample, 3, 32800).unwrap().1.ns, 5432);
    }
    #[tokio::test]
    #[ignore = "explicitly authorized shared GPU and compiled worker, no VM"]
    async fn private_db_two_broker_channels() {
        use std::io::{Read, Write};
        fn render(a: &mut Attachment, binary: &Path) -> (UnixStream, i32) {
            let (mut stream, pid) = a.connect(binary).unwrap();
            libcorevm::gpu::ffi::check_worker_peer(&stream, pid).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(8)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(8)))
                .unwrap();
            stream.write_all(b"CVG1").unwrap();
            stream.write_all(&[1, 2, 3, 4].repeat(4096)).unwrap();
            let mut out = vec![0; 16384];
            stream.read_exact(&mut out).unwrap();
            assert_eq!(out, [254, 253, 252, 4].repeat(4096));
            a.running();
            (stream, pid)
        }
        tokio::task::spawn_blocking(|| {
            let card = std::env::var("COREVM_TEST_GPU_BDF").unwrap();
            let binary = PathBuf::from(std::env::var_os("COREVM_TEST_GPU_WORKER").unwrap());
            let mut db = db();
            let fixed = Policy::Fixed {
                assignments: vec![
                    GpuAssignment {
                        vm_id: "a".into(),
                        time_percent: 25,
                        vram_bytes: 16 << 20,
                    },
                    GpuAssignment {
                        vm_id: "b".into(),
                        time_percent: 55,
                        vram_bytes: 32 << 20,
                    },
                ],
            };
            for (index, policy) in [dynamic(), fixed].into_iter().enumerate() {
                let req = Some(AllocationRequest {
                    revision: index as u64,
                    policy,
                });
                let rev = access(&mut db, &card, req, Some(64 << 20))
                    .ok()
                    .unwrap()
                    .revision;
                let mut a = reserve(&db, "a").unwrap().unwrap();
                let mut b = reserve(&db, "b").unwrap().unwrap();
                let (s1, pid) = render(&mut a, &binary);
                let (s2, pid2) = render(&mut b, &binary);
                assert_eq!(pid, pid2);
                let Runtime::Active { sessions } = live(&card, rev).unwrap() else {
                    panic!()
                };
                assert_eq!(sessions.len(), 2);
                if index == 0 {
                    assert!(sessions
                        .iter()
                        .all(|s| s.time_percent > 0 && s.used_bytes == 0))
                } else {
                    assert_eq!(sessions[1].time_percent, 55);
                    assert_eq!(sessions[1].vram_bytes, 32 << 20)
                }
                drop(s1);
                drop(a);
                let mut a = reserve(&db, "a").unwrap().unwrap();
                let (s3, pid3) = render(&mut a, &binary);
                assert_eq!(pid, pid3);
                drop((s2, s3));
                drop((a, b));
                assert!(!busy(&card));
                assert!(live(&card, rev).is_none());
            }
        })
        .await
        .unwrap()
    }
}
