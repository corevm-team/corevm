//! MC146818 userspace state, including the periodic IRQ8 source.
//! No host time sampling or status-C port reads while capturing.
use super::Cmos;
use crate::{
    backend::kvm::register_state::Generation,
    checkpoint::{component_body, component_header, ComponentDataError as Error},
};
const MAGIC: &[u8; 8] = b"CVRTC\0\0\0";
pub const VERSION: u32 = 1;
const PROFILE: [u8; 4] = [0x70, 0x71, 8, 15]; // ports, IRQ, log2(tick Hz)

fn validate(c: &Cmos) -> Result<(), Error> {
    // Changing rate A does not immediately consume the previous credit.
    // Use the largest possible interval, even if PIE is now disabled.
    if c.index > 127
        || c.periodic_tick_credit >= 1 << 14
        || c.data[0x0d] != 0x80
        || c.data[0x0c] != if c.irq_latched { 0xc0 } else { 0 }
    {
        return Err(Error::Malformed);
    }
    Ok(())
}
pub(crate) fn encode(c: &Cmos, g: Generation) -> Result<Vec<u8>, Error> {
    validate(c)?;
    let mut b = Vec::with_capacity(191);
    b.extend(component_header(MAGIC, VERSION, g));
    b.extend(PROFILE);
    b.extend([c.index, c.nmi_disabled as u8, c.irq_latched as u8]);
    b.extend(c.uip_counter.to_le_bytes());
    b.extend(c.periodic_tick_credit.to_le_bytes());
    b.extend(c.data);
    Ok(b)
}
pub(crate) fn decode(frame: &[u8], g: Generation) -> Result<Cmos, Error> {
    let b = component_body(frame, MAGIC, VERSION, g)?;
    if b.len() != 147 || b[..4] != PROFILE || b[5] > 1 || b[6] > 1 {
        return Err(Error::Malformed);
    }
    let c = Cmos {
        index: b[4],
        nmi_disabled: b[5] != 0,
        irq_latched: b[6] != 0,
        uip_counter: u32::from_le_bytes(b[7..11].try_into().unwrap()),
        periodic_tick_credit: u64::from_le_bytes(b[11..19].try_into().unwrap()),
        data: b[19..].try_into().unwrap(),
    };
    validate(&c)?;
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{checkpoint::Stream, io::IoHandler};
    const G: Generation = Generation {
        stream: Stream {
            id: [2; 16],
            epoch: 4,
        },
        sequence: 1,
    };

    #[test]
    fn rtc_irq8_credit_and_read_to_clear_survive_restore() {
        let mut c = Cmos::new(16 << 20);
        c.data[11] |= 0x40;
        assert!(!c.advance(31));
        c.write(0x70, 1, 0x8c).unwrap();
        let mut next = decode(&encode(&c, G).unwrap(), G).unwrap();
        assert!(next.advance(1));
        let saved = encode(&next, G).unwrap();
        assert_eq!(saved, encode(&next, G).unwrap());
        let mut restored = decode(&saved, G).unwrap();
        assert_eq!(restored.read(0x70, 1).unwrap(), 0x8c);
        assert!(!restored.advance(32));
        assert_eq!(restored.read(0x71, 1).unwrap(), 0xc0);
        assert_eq!(restored.read(0x71, 1).unwrap(), 0);
        assert!(restored.advance(32));
    }

    #[test]
    fn rtc_uip_and_previous_divider_phase_are_retained() {
        let mut c = Cmos::new(16 << 20);
        c.data[0] = 0x59;
        c.index = 10;
        c.data[10] = 0x2f;
        c.advance(16383);
        c.write(0x71, 1, 0x26).unwrap();
        for _ in 0..1023 {
            c.read(0x71, 1).unwrap();
        }
        let mut restored = decode(&encode(&c, G).unwrap(), G).unwrap();
        assert_eq!(restored.periodic_tick_credit, 16383);
        assert_eq!(restored.read(0x71, 1).unwrap() & 128, 0);
        assert_eq!(restored.data[0], 0);
        restored.advance(1);
        assert_eq!(restored.periodic_tick_credit, 0);
    }

    #[test]
    fn rtc_rejects_bad_irq_profile_and_generation() {
        let f = encode(&Cmos::new(16 << 20), G).unwrap();
        assert_eq!(f.len(), 191);
        for n in 0..f.len() {
            assert!(decode(&f[..n], G).is_err());
        }
        for i in [0, 8, 12, 28, 36, 44, 46, 48, 49, 50, 56, 75, 76] {
            let mut bad = f.clone();
            bad[i] ^= 128;
            assert!(decode(&bad, G).is_err(), "{i}");
        }
        let mut extra = f;
        extra.push(0);
        assert!(decode(&extra, G).is_err());
    }
}
