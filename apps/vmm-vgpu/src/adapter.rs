//! Select the same adapter object whose identity was checked. PCI addresses
//! identify functions on this host, not immutable cards across hotplug.
use ash::vk;
use wgpu::{Adapter, DeviceType};

#[derive(Debug, PartialEq)]
pub(super) enum Target<'a> {
    Pci(&'a str),
    Name(&'a str),
}

impl<'a> Target<'a> {
    pub(super) fn parse(input: &'a str) -> Result<Self, String> {
        if input.trim().is_empty() {
            return Err("Missing adapter".into());
        }
        let bdf = match input.strip_prefix("pci:") {
            Some(id) => id,
            None if input.matches(':').count() >= 2 => input,
            None => return Ok(Self::Name(input)),
        };
        let b = bdf.as_bytes();
        if b.len() != 12
            || b[8] > b'1'
            || b[11] > b'7'
            || !b.iter().enumerate().all(|(i, c)| match i {
                4 | 7 => *c == b':',
                10 => *c == b'.',
                _ => c.is_ascii_hexdigit() && !c.is_ascii_uppercase(),
            })
        {
            return Err("Invalid PCI BDF".into());
        }
        Ok(Self::Pci(bdf))
    }

    pub(super) fn select<T>(
        self,
        cards: impl IntoIterator<Item = T>,
        info: impl Fn(&T) -> (DeviceType, String),
        pci: impl Fn(&T) -> Result<String, &'static str>,
    ) -> Result<T, String> {
        let mut selected = None;
        for card in cards {
            let (kind, name) = info(&card);
            if !matches!(kind, DeviceType::DiscreteGpu | DeviceType::IntegratedGpu) {
                continue;
            }
            let matches = match self {
                // An unidentified candidate prevents proving uniqueness.
                Self::Pci(id) => pci(&card)? == id,
                Self::Name(expected) => name == expected,
            };
            if matches && selected.replace(card).is_some() {
                return Err(match self {
                    Self::Pci(_) => "Ambiguous PCI adapter",
                    Self::Name(_) => "Ambiguous adapter name",
                }
                .into());
            }
        }
        selected.ok_or_else(|| "Hardware adapter unavailable".into())
    }
}

fn address(domain: u32, bus: u32, device: u32, function: u32) -> Option<String> {
    (domain <= 0xffff && bus <= 0xff && device <= 31 && function <= 7)
        .then(|| format!("{domain:04x}:{bus:02x}:{device:02x}.{function}"))
}

const UNKNOWN: &str = "PCI adapter identity unavailable";

fn check_pci_support(extension: bool, instance: u32, device: u32) -> Result<(), &'static str> {
    if !extension {
        return Err("Missing VK_EXT_pci_bus_info");
    }
    if instance < vk::API_VERSION_1_1 || device < vk::API_VERSION_1_1 {
        return Err(UNKNOWN);
    }
    Ok(())
}

pub(super) fn pci_address(adapter: &Adapter) -> Result<String, &'static str> {
    // SAFETY: immutable Vulkan queries only. Both handles come from this
    // borrowed HAL adapter. No handle is retained, destroyed or re-enumerated.
    unsafe {
        adapter.as_hal::<wgpu::hal::api::Vulkan, _, _>(|hal| {
            let hal = hal.ok_or(UNKNOWN)?;
            let instance = hal.shared_instance();
            let caps = hal.physical_device_capabilities();
            check_pci_support(
                caps.supports_extension(vk::ExtPciBusInfoFn::name()),
                instance.instance_api_version(),
                caps.properties().api_version,
            )?;
            // Never interpret an untouched result as 0000:00:00.0.
            let mut pci = vk::PhysicalDevicePCIBusInfoPropertiesEXT {
                pci_domain: u32::MAX,
                pci_bus: u32::MAX,
                pci_device: u32::MAX,
                pci_function: u32::MAX,
                ..Default::default()
            };
            let mut props = vk::PhysicalDeviceProperties2::builder().push_next(&mut pci);
            instance
                .raw_instance()
                .get_physical_device_properties2(hal.raw_physical_device(), &mut props);
            address(
                pci.pci_domain,
                pci.pci_bus,
                pci.pci_device,
                pci.pci_function,
            )
            .ok_or(UNKNOWN)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Existing gpuSwitchChecks fixture in apps/vmm-ui/tests/portal.cjs.
    const A: (u32, u64) = (1, 16 << 30);
    const B: (u32, u64) = (2, 8 << 30);

    #[test]
    fn missing_pci_extension_reaches_caller_even_after_a_match() {
        let api = vk::API_VERSION_1_1;
        let result = Target::parse("pci:0000:01:00.0").unwrap().select(
            [A, B],
            |_| (DeviceType::DiscreteGpu, "Test GPU".into()),
            |&(bus, _)| {
                check_pci_support(bus == A.0, api, api)?;
                address(0, bus, 0, 0).ok_or(UNKNOWN)
            },
        );
        assert_eq!(result.unwrap_err(), "Missing VK_EXT_pci_bus_info");
        assert_eq!(
            check_pci_support(true, api, vk::API_VERSION_1_0),
            Err(UNKNOWN)
        );
    }

    #[test]
    fn pci_selection_survives_order_and_rejects_missing_or_ambiguous_identity() {
        let select = |target: &str, cards: &[(u32, u64)]| {
            Target::parse(target)?.select(
                cards.iter().copied(),
                |_| (DeviceType::DiscreteGpu, "Test GPU".into()),
                |&(bus, _)| address(0, bus, 0, 0).ok_or(UNKNOWN),
            )
        };
        for cards in [[A, B], [B, A]] {
            assert_eq!(select("0000:01:00.0", &cards), Ok(A));
            assert_eq!(select("pci:0000:02:00.0", &cards), Ok(B));
            assert_eq!(
                select("Test GPU", &cards).unwrap_err(),
                "Ambiguous adapter name"
            );
        }
        let id = "pci:0000:01:00.0";
        for cards in [&[][..], &[B]] {
            assert_eq!(
                select(id, cards).unwrap_err(),
                "Hardware adapter unavailable"
            );
        }
        assert_eq!(select(id, &[A, A]).unwrap_err(), "Ambiguous PCI adapter");
        let unknown = (u32::MAX, B.1);
        for cards in [[A, unknown], [unknown, A]] {
            assert_eq!(
                select(id, &cards).unwrap_err(),
                "PCI adapter identity unavailable"
            );
        }
        assert_eq!(select("Test GPU", &[B]), Ok(B));
        for input in [
            "",
            "pci:",
            "pci:Test GPU",
            "0000:01:20.0",
            "0000:01:00.8",
            "0000:01:0A.0",
        ] {
            assert!(Target::parse(input).is_err());
        }
    }
}
