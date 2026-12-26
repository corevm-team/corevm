//! Optional x86 KVM write hints. Userspace DMA is invisible to KVM, so these
//! alone must never authorize an incremental restore.
use super::{
    sys_ioctl, KvmBackend, KvmUserspaceMemoryRegion, MemorySlot, VmError,
    KVM_SET_USER_MEMORY_REGION,
};

const KVM_MEM_LOG_DIRTY_PAGES: u32 = 1;
const KVM_GET_DIRTY_LOG: u64 = 0x4010_ae42;

#[repr(C)]
struct Log {
    slot: u32,
    padding: u32,
    bitmap: *mut u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RamSlot {
    pub id: u32,
    pub guest_phys: u64,
    pub offset: u64,
    pub size: u64,
}

fn ram_slots(slots: &[MemorySlot], base: usize, len: usize) -> Result<Vec<RamSlot>, VmError> {
    let mut ram = Vec::new();
    for s in slots.iter().filter(|s| matches!(s.id, 0 | 3 | 5)) {
        let offset = (s.host_ptr as usize)
            .checked_sub(base)
            .ok_or(VmError::MemoryMapFailed)? as u64;
        if s.size == 0
            || (s.size | s.guest_phys | offset) % 4096 != 0
            || s.guest_phys.checked_add(s.size).is_none()
            || offset
                .checked_add(s.size)
                .is_none_or(|end| end > len as u64)
        {
            return Err(VmError::MemoryMapFailed);
        }
        ram.push(RamSlot {
            id: s.id,
            guest_phys: s.guest_phys,
            offset,
            size: s.size,
        });
    }
    ram.sort_by_key(|s| s.offset);
    if !matches!(
        ram.first(),
        Some(RamSlot {
            id: 0,
            guest_phys: 0,
            offset: 0,
            ..
        })
    ) || ram.windows(2).any(|p| {
        p[0].offset + p[0].size > p[1].offset || p[0].guest_phys + p[0].size > p[1].guest_phys
    }) {
        return Err(VmError::MemoryMapFailed);
    }
    Ok(ram)
}

impl KvmBackend {
    /// Resolve actual RAM mappings relative to FlatMemory. ROM and VRAM
    /// are separate resources, even when registered as KVM memory.
    pub fn ram_slots(&self, memory: &crate::GuestMemory) -> Result<Vec<RamSlot>, VmError> {
        let (base, len) = memory.ram_ptr();
        ram_slots(&self.memory_slots, base as usize, len)
    }

    /// Configure individual slots before the baseline, with exclusive VM
    /// ownership. Re-registering a slot disables logging and invalidates it.
    pub fn set_dirty_logging(&mut self, id: u32, enabled: bool) -> Result<(), VmError> {
        let s = self
            .memory_slots
            .iter_mut()
            .find(|s| s.id == id && matches!(id, 0 | 3 | 5))
            .ok_or(VmError::MemoryMapFailed)?;
        if s.logging == enabled {
            return Ok(());
        }
        let region = KvmUserspaceMemoryRegion {
            slot: id,
            flags: if enabled { KVM_MEM_LOG_DIRTY_PAGES } else { 0 },
            guest_phys_addr: s.guest_phys,
            memory_size: s.size,
            userspace_addr: s.host_ptr as u64,
        };
        let rc = unsafe {
            sys_ioctl(
                self.vm_fd,
                KVM_SET_USER_MEMORY_REGION,
                &region as *const _ as u64,
            )
        };
        if rc != 0 {
            return Err(VmError::BackendErrorCtx(
                rc as i32,
                "KVM_SET_USER_MEMORY_REGION (dirty)",
            ));
        }
        s.logging = enabled;
        Ok(())
    }

    /// Consume one slot's kernel bitmap, bit zero = first 4 KiB page.
    /// On any gap/error discard the round and rescan the entire backing.
    pub fn take_dirty_log(&mut self, id: u32) -> Result<Vec<u64>, VmError> {
        let s = self
            .memory_slots
            .iter()
            .find(|s| s.id == id && s.logging)
            .ok_or(VmError::MemoryMapFailed)?;
        read_log(self.vm_fd, s)
    }
}

fn read_log(fd: i32, s: &MemorySlot) -> Result<Vec<u64>, VmError> {
    let mut words = vec![0u64; (s.size as usize).div_ceil(4096 * 64)];
    let log = Log {
        slot: s.id,
        padding: 0,
        bitmap: words.as_mut_ptr(),
    };
    let rc = unsafe { sys_ioctl(fd, KVM_GET_DIRTY_LOG, &log as *const _ as u64) };
    if rc != 0 {
        return Err(VmError::BackendErrorCtx(rc as i32, "KVM_GET_DIRTY_LOG"));
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dirty_log_ioctl_failure_is_not_an_empty_round() {
        let slot = MemorySlot {
            id: 0,
            guest_phys: 0,
            host_ptr: std::ptr::null_mut(),
            size: 65 * 4096,
            logging: true,
        };
        assert!(matches!(
            read_log(-1, &slot),
            Err(VmError::BackendErrorCtx(_, "KVM_GET_DIRTY_LOG"))
        ));
    }

    #[test]
    fn holes_aliases_and_non_ram_slots() {
        let slot = |id, guest_phys, offset: usize| MemorySlot {
            id,
            guest_phys,
            host_ptr: offset as *mut u8,
            size: 4096,
            logging: false,
        };
        let mut slots = [
            slot(3, 1 << 32, 16384),
            slot(0, 0, 4096),
            slot(5, 8192, 12288),
            slot(2, 4096, 1),
        ];
        let map = ram_slots(&slots, 4096, 16384).unwrap();
        assert_eq!(
            map.iter().map(|s| (s.id, s.offset)).collect::<Vec<_>>(),
            [(0, 0), (5, 8192), (3, 12288)]
        );
        assert!(ram_slots(&slots, 4096, 12288).is_err());
        slots[0].host_ptr = slots[2].host_ptr;
        assert!(ram_slots(&slots, 4096, 16384).is_err());
        assert_eq!(std::mem::size_of::<Log>(), 16);
    }
}
