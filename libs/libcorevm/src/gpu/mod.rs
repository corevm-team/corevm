//! Read-only host GPU discovery and fail-closed admission before VM allocation.
//! Inventory is never a lease. Neither SR-IOV counts nor mdev descriptions
//! certify scheduling, memory isolation or exclusive ownership.
use alloc::{string::String, vec, vec::Vec};
use core::convert::Infallible;

#[cfg(all(feature = "linux", target_os = "linux"))]
mod linux;
#[cfg(all(feature = "linux", target_os = "linux"))]
pub mod booking;
#[cfg(all(feature = "linux", target_os = "linux"))]
pub mod cvb1;
#[cfg(all(feature = "linux", target_os = "linux"))]
pub mod ffi;
pub mod scheduler;

#[derive(Debug, PartialEq, Eq)]
pub struct Profile {
    pub id: String,
    pub name: Option<String>,
    pub device_api: Option<String>,
    pub available_instances: Option<u32>,
    pub description: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Group {
    pub id: u32,
    pub members: Vec<String>,
    pub domain_type: Option<String>,
    pub vfio_node: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Device {
    pub bdf: String,
    pub vendor: u16,
    pub device: u16,
    pub model: Option<String>,
    pub driver: Option<String>,
    pub boot_vga: Option<bool>,
    pub vram_bytes: Option<u64>,
    pub group: Option<Group>,
    pub sriov_total_vfs: Option<u32>,
    pub sriov_num_vfs: Option<u32>,
    pub physical_function: Option<String>,
    /// None means unreadable. An absent mdev interface gives an empty list.
    pub profiles: Option<Vec<Profile>>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Inventory {
    pub devices: Vec<Device>,
    pub vfio_control: bool,
    pub unsafe_noiommu: Option<bool>,
}

#[derive(Clone, Copy, Debug)]
pub enum Mode<'a> {
    Exclusive,
    Shared {
        profile: &'a str,
        compute_percent: u8,
        vram_bytes: u64,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    pub bdf: &'a str,
    pub mode: Mode<'a>,
}

macro_rules! blockers {
    ($($name:ident,)+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Blocker { $($name,)+ }
        impl Blocker {
            /// Stable API codes. Renaming a variant breaks the wire contract.
            pub const fn code(self) -> &'static str {
                match self { $(Self::$name => stringify!($name),)+ }
            }
        }
    };
}

blockers! {
    UnsupportedHost,
    InventoryUnreadable,
    InvalidBdf,
    DeviceNotFound,
    BootDisplay,
    BootDisplayUnknown,
    DriverNotVfioPci,
    IommuGroupMissing,
    GroupNotExclusive,
    VfioControlMissing,
    VfioGroupMissing,
    UnsafeNoIommu,
    NoIommuPolicyUnknown,
    ActiveVirtualFunctions,
    VirtualFunctionStateUnknown,
    InvalidComputePercent,
    InvalidVram,
    InsufficientVram,
    ProfilesUnreadable,
    NoProfiles,
    ProfileRequired,
    ProfileNotFound,
    ProfileExhausted,
    ProfileCapacityUnknown,
    ProfileApiUnsupported,
    ComputeGuaranteeMissing,
    VramGuaranteeMissing,
    GuestAssignmentUnavailable,
}

pub fn discover() -> Result<Inventory, Blocker> {
    #[cfg(all(feature = "linux", target_os = "linux"))]
    return linux::scan(std::path::Path::new("/")).map_err(|_| Blocker::InventoryUnreadable);
    #[cfg(not(all(feature = "linux", target_os = "linux")))]
    Err(Blocker::UnsupportedHost)
}

fn valid_bdf(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 12
        && b[8] <= b'1'
        && b[11] <= b'7'
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b':',
            10 => *c == b'.',
            _ => c.is_ascii_hexdigit() && !c.is_ascii_uppercase(),
        })
}

impl Inventory {
    /// Diagnostics only. Re-probe the host at the creation boundary.
    pub fn blockers(&self, req: Request<'_>) -> Vec<Blocker> {
        use Blocker::*;
        if !valid_bdf(req.bdf) {
            return vec![InvalidBdf];
        }
        let Some(gpu) = self.devices.iter().find(|d| d.bdf == req.bdf) else {
            return vec![DeviceNotFound];
        };
        let mut errors = Vec::new();
        match req.mode {
            Mode::Exclusive => {
                match gpu.boot_vga {
                    Some(true) => errors.push(BootDisplay),
                    None => errors.push(BootDisplayUnknown),
                    Some(false) => {}
                }
                if gpu.driver.as_deref() != Some("vfio-pci") {
                    errors.push(DriverNotVfioPci);
                }
                match gpu.sriov_num_vfs {
                    Some(n) if n > 0 => errors.push(ActiveVirtualFunctions),
                    None if gpu.sriov_total_vfs.is_some() => {
                        errors.push(VirtualFunctionStateUnknown)
                    }
                    _ => {}
                }
                if let Some(group) = &gpu.group {
                    if group.members.len() != 1 || group.members[0] != gpu.bdf {
                        errors.push(GroupNotExclusive);
                    }
                    if !group.vfio_node {
                        errors.push(VfioGroupMissing);
                    }
                } else {
                    errors.push(IommuGroupMissing);
                }
            }
            Mode::Shared {
                profile,
                compute_percent,
                vram_bytes,
            } => {
                if !(1..=100).contains(&compute_percent) {
                    errors.push(InvalidComputePercent);
                }
                if vram_bytes == 0 {
                    errors.push(InvalidVram);
                } else if gpu.vram_bytes.is_some_and(|total| total < vram_bytes) {
                    errors.push(InsufficientVram);
                }
                match &gpu.profiles {
                    None => errors.push(ProfilesUnreadable),
                    Some(p) if p.is_empty() => errors.push(NoProfiles),
                    Some(_) if profile.is_empty() => errors.push(ProfileRequired),
                    Some(p) => match p.iter().find(|p| p.id == profile) {
                        None => errors.push(ProfileNotFound),
                        Some(p) => {
                            if p.device_api.as_deref() != Some("vfio-pci") {
                                errors.push(ProfileApiUnsupported);
                            }
                            match p.available_instances {
                                None => errors.push(ProfileCapacityUnknown),
                                Some(0) => errors.push(ProfileExhausted),
                                Some(_) => {}
                            }
                        }
                    },
                }
                // Provider-specific enforcement must prove BOTH limits atomically.
                errors.extend([ComputeGuaranteeMissing, VramGuaranteeMissing]);
            }
        }
        if !self.vfio_control {
            errors.push(VfioControlMissing);
        }
        match self.unsafe_noiommu {
            Some(true) => errors.push(UnsafeNoIommu),
            None if self.vfio_control => errors.push(NoIommuPolicyUnknown),
            _ => {}
        }
        errors.push(GuestAssignmentUnavailable);
        errors
    }
}

/// No verified guest assignment backend yet. An uninhabited success type
/// prevents a future positive inventory check from silently dropping a GPU.
pub fn prepare(req: Request<'_>) -> Result<Infallible, Vec<Blocker>> {
    let host = discover().map_err(|e| vec![e])?;
    Err(host.blockers(req))
}

#[derive(Debug, PartialEq, Eq)]
pub enum CreateError {
    Rejected(Vec<Blocker>),
    VmCreationFailed,
}

/// Opt-in replacement for ffi::corevm_create for callers with GPU configuration.
/// Never retry a rejected request with None.
///
/// # Safety
/// Creation mutates the global VM registry. The caller must serialize every
/// registry operation and ensure no outstanding references into the VM list.
pub unsafe fn create_vm(ram_mb: u32, gpu: Option<Request<'_>>) -> Result<u64, CreateError> {
    create_checked(gpu, || crate::ffi::corevm_create(ram_mb))
}

fn create_checked(
    gpu: Option<Request<'_>>,
    create: impl FnOnce() -> u64,
) -> Result<u64, CreateError> {
    if let Some(req) = gpu {
        match prepare(req).map_err(CreateError::Rejected)? {}
    }
    match create() {
        0 => Err(CreateError::VmCreationFailed),
        handle => Ok(handle),
    }
}

#[cfg(all(test, feature = "linux", target_os = "linux"))]
mod tests;
