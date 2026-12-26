//! Atomic policy preflight for one trusted local broker and one worker.
//! An argument is neither a live registry lease nor proof of a hardware quota.
use super::{cvg1, Target};
use crate::gpu::scheduler::{Error, Scheduler};

pub const REQUIRED_BYTES: u64 = 2 * cvg1::FRAME_BYTES as u64 + 32;
pub const MAX_SESSIONS: usize = 32;
pub const PREFIX_BYTES: usize = 96;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub handle: u64,
    pub generation: u64,
    pub limit_bytes: u64,
    pub percent: u32,
    /// 0 weighted, 1 cap. Reject unrecognized values at the ABI boundary.
    pub mode: u32,
}

impl Target {
    pub fn budget(self, percent: u32, limit_bytes: u64, mode: u32) -> Budget {
        Budget {
            handle: self.handle,
            generation: self.generation,
            limit_bytes,
            percent,
            mode,
        }
    }
}

/// Validate the complete plan before exposing any prefix. The broker appends
/// the private absolute socket path as part of the same argv element.
pub fn prefixes(capacity: u64, budgets: &[Budget]) -> Result<Vec<String>, Error> {
    if !(1..=MAX_SESSIONS).contains(&budgets.len()) {
        return Err(Error::InvalidBudget);
    }
    let mut pool = Scheduler::new(capacity)?;
    let mut args = Vec::with_capacity(budgets.len());
    for &Budget {
        handle,
        generation,
        limit_bytes,
        percent,
        mode,
    } in budgets
    {
        if handle == 0 || generation == 0 {
            return Err(Error::InvalidBudget);
        }
        let policy = match mode {
            0 => "weighted",
            1 => "cap",
            _ => return Err(Error::InvalidBudget),
        };
        pool.register(
            handle,
            percent.try_into().map_err(|_| Error::InvalidBudget)?,
            limit_bytes,
        )?;
        pool.allocate(handle, REQUIRED_BYTES)?;
        args.push(format!(
            "{handle}@{generation}:{percent}:{limit_bytes}:{policy}:"
        ));
    }
    Ok(args)
}

/// # Safety
/// Supply separate valid arrays of count input and output records. Output
/// remains untouched on rejection. No registry access or device operations.
#[no_mangle]
pub unsafe extern "C" fn corevm_gpu_cvg1_plan(
    capacity: u64,
    budgets: *const Budget,
    count: usize,
    out: *mut [u8; PREFIX_BYTES],
) -> i32 {
    if !(1..=MAX_SESSIONS).contains(&count) || budgets.is_null() || out.is_null() {
        return -16;
    }
    let records = unsafe { std::slice::from_raw_parts(budgets, count) };
    let args = match prefixes(capacity, records) {
        Ok(args) => args,
        Err(Error::DuplicateVm) => return -17,
        Err(Error::WeightExceeded) => return -18,
        Err(Error::PoolExceeded) => return -19,
        Err(Error::LimitExceeded) => return -20,
        Err(Error::Overflow) => return -21,
        Err(_) => return -16,
    };
    for (i, arg) in args.iter().enumerate() {
        // Three decimal u64s, one percentage, policy and delimiters fit in 96.
        let mut row = [0; PREFIX_BYTES];
        row[..arg.len()].copy_from_slice(arg.as_bytes());
        unsafe { out.add(i).write(row) };
    }
    0
}
