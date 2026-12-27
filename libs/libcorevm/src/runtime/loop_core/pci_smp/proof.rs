//! Observe overlapping dispatch intervals without introducing waits or
//! changing the PCI lock. One instance belongs to one single-use lab run.
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

#[derive(Default)]
pub(super) struct Trace {
    started: AtomicU32,
    ended: AtomicU32,
    active: AtomicU32,
    selects: AtomicU32,
    reads: [AtomicU32; 2],
    overlaps: AtomicU32,
    invalid: AtomicU32,
}

pub(in super::super) struct Sample<'a>(&'a AtomicU32, u32);
impl Drop for Sample<'_> {
    fn drop(&mut self) {
        self.0.fetch_and(!self.1, SeqCst);
    }
}

impl Trace {
    pub(super) fn enter(
        &self,
        cpu: u32,
        reason: u32,
        address: u64,
        size: u8,
        value: u32,
    ) -> Option<Sample<'_>> {
        if cpu > 1 || size != 4 {
            return None;
        }
        let bit = 1 << cpu;
        if reason == 1 && address == 0xcf8 {
            if value == 0x534d5000 + 4 * cpu {
                if self.started.fetch_or(bit, SeqCst) & bit != 0 {
                    self.invalid.store(1, SeqCst);
                }
            } else if value == 0x534d5100 + 4 * cpu {
                if self.started.load(SeqCst) != 3 || self.ended.fetch_or(bit, SeqCst) & bit != 0 {
                    self.invalid.store(1, SeqCst);
                }
            } else if self.started.load(SeqCst) & bit != 0 && self.ended.load(SeqCst) & bit == 0 {
                if cpu == 0
                    && value == 0x80000000
                    && self.selects.load(SeqCst) == self.reads[0].load(SeqCst)
                {
                    self.selects.fetch_add(1, SeqCst);
                } else {
                    self.invalid.store(1, SeqCst);
                }
            }
            return None;
        }
        if self.started.load(SeqCst) != 3 || self.ended.load(SeqCst) != 0 {
            return None;
        }
        if !matches!((cpu, reason, address), (0, 0, 0xcfc) | (1, 2, 0xb0000000)) {
            return None;
        }
        let n = self.reads[cpu as usize].fetch_add(1, SeqCst);
        if cpu == 0 && self.selects.load(SeqCst) != n + 1 {
            self.invalid.store(1, SeqCst);
        }
        let prev = self.active.fetch_or(bit, SeqCst);
        if prev & bit != 0 {
            self.invalid.store(1, SeqCst);
        }
        if prev == (3 ^ bit) {
            self.overlaps.fetch_add(1, SeqCst);
        }
        Some(Sample(&self.active, bit))
    }

    pub(super) fn verified(&self) -> Result<u32, String> {
        let reads = self.reads.each_ref().map(|n| n.load(SeqCst));
        let overlap = self.overlaps.load(SeqCst);
        let ended = self.ended.load(SeqCst);
        if self.invalid.load(SeqCst) != 0
            || self.active.load(SeqCst) != 0
            || ended != 3
            || reads != [4096, 4096]
            || self.selects.load(SeqCst) != 4096
            || overlap == 0
        {
            return Err(format!(
                "PCI-SMP incomplete reads={reads:?} overlap={overlap} ended={ended}"
            ));
        }
        Ok(overlap)
    }
}

#[derive(Default)]
pub(super) struct Console {
    line: Vec<u8>,
    step: usize,
}
impl Console {
    pub(super) fn feed(&mut self, data: &[u8]) -> Result<bool, String> {
        let proof = [
            "PCI-SMP online=0-1 ecam=b0000000",
            "PCI-SMP cpu0=cfc cpu1=ecam reads_each=4096 id=29c08086 PASS",
        ];
        for &b in data {
            if b != b'\n' {
                if self.line.len() >= 8192 {
                    return Err("serial line overflow".into());
                }
                self.line.push(b);
                continue;
            }
            let line = String::from_utf8_lossy(&self.line);
            let line = line.strip_suffix('\r').unwrap_or(&line);
            if line.contains("Kernel panic") {
                return Err(line.into());
            }
            if line.contains("PCI-SMP") {
                if proof.get(self.step) != Some(&line) {
                    return Err(line.into());
                }
                self.step += 1;
            }
            self.line.clear();
        }
        Ok(self.step == 2)
    }
}

#[test]
fn require_both_cpus_exact_counts_and_actual_overlap() {
    for mode in 0..5 {
        let t = Trace::default();
        for cpu in 0..2 {
            t.enter(cpu, 1, 0xcf8, 4, 0x534d5000 + 4 * cpu);
        }
        for _ in 0..4096 {
            t.enter(0, 1, 0xcf8, 4, 0x80000000);
            let a = t.enter(0, 0, 0xcfc, 4, 0);
            let _guard = if mode == 1 {
                drop(a);
                None
            } else {
                a
            };
            let _b = t.enter(
                if mode == 2 { 0 } else { 1 },
                2,
                0xb0000000,
                if mode == 3 { 2 } else { 4 },
                0,
            );
        }
        assert!(t.verified().is_err());
        for cpu in 0..2 {
            t.enter(cpu, 1, 0xcf8, 4, 0x534d5100 + 4 * cpu);
        }
        if mode == 4 {
            t.enter(0, 1, 0xcf8, 4, 0x534d5000);
        }
        assert_eq!(t.verified().ok(), (mode == 0).then_some(4096));
    }
}

#[test]
fn ordered_serial_evidence() {
    let mut c = Console::default();
    let start = b"PCI-SMP online=0-1 ecam=b0000000\r\n";
    let pass = b"PCI-SMP cpu0=cfc cpu1=ecam reads_each=4096 id=29c08086 PASS\n";
    assert!(Console::default().feed(pass).is_err());
    assert!(!c.feed(start).unwrap());
    assert!(!c.feed(&pass[..pass.len() - 1]).unwrap());
    assert!(c.feed(b"\n").unwrap());
    assert!(c.feed(pass).is_err());
    for line in ["PCI-SMP FAIL affinity", "PCI-SMP online=0", "Kernel panic"] {
        assert!(Console::default()
            .feed(format!("{line}\n").as_bytes())
            .is_err());
    }
}
