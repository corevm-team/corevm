//! COM1 device state. Host writers and readers must be fenced separately.
use super::Serial;
use crate::backend::kvm::register_state::Generation;
use std::collections::VecDeque;

const MAGIC: &[u8; 8] = b"CVUART\0\0";
pub const VERSION: u32 = 1;
const LIMIT: usize = 1024 * 1024;
const HEADER: usize = 48;

#[derive(Debug, PartialEq, Eq)]
pub enum SerialError {
    Version,
    Generation,
    Profile,
    Malformed,
    TooLarge,
    Allocation,
}

fn header(g: Generation) -> [u8; HEADER] {
    let mut h = [0; HEADER];
    h[..8].copy_from_slice(MAGIC);
    h[8..12].copy_from_slice(&VERSION.to_le_bytes());
    h[12..28].copy_from_slice(&g.stream.id);
    h[28..36].copy_from_slice(&g.stream.epoch.to_le_bytes());
    h[36..44].copy_from_slice(&g.sequence.to_le_bytes());
    h[44..46].copy_from_slice(&0x3f8u16.to_le_bytes());
    h[46] = 4; // IRQ
    h
}

fn validate(reg: &[u8], rx: usize, tx: usize) -> Result<(), SerialError> {
    if rx > LIMIT || tx > LIMIT {
        return Err(SerialError::TooLarge);
    }
    // Preserve the actual IRQ edge and THRE latch. Reading IIR or clearing
    // the receive FIFO can leave these independent of queue contents.
    if reg[2] > 15
        || !matches!(reg[3] & 63, 1 | 2 | 4)
        || reg[3] >> 6 != (reg[4] & 1) * 3
        || reg[7] != 0x60 | u8::from(rx != 0)
        || reg[12] > 1
        || reg[13] > 1
    {
        return Err(SerialError::Malformed);
    }
    Ok(())
}

pub(crate) fn encode(s: &Serial, g: Generation) -> Result<Vec<u8>, SerialError> {
    let regs = [
        s.rbr,
        s.thr,
        s.ier,
        s.iir,
        s.fcr,
        s.lcr,
        s.mcr,
        s.lsr,
        s.msr,
        s.scratch,
        s.dll,
        s.dlm,
        s.irq_pending as u8,
        s.thre_raised as u8,
    ];
    let (rx, tx) = (s.input.len(), s.output.len());
    validate(&regs, rx, tx)?;
    let mut out = Vec::new();
    out.try_reserve_exact(HEADER + 22 + rx + tx)
        .map_err(|_| SerialError::Allocation)?;
    out.extend(header(g));
    out.extend(regs);
    out.extend((rx as u32).to_le_bytes());
    out.extend((tx as u32).to_le_bytes());
    out.extend(&s.input);
    out.extend(&s.output);
    Ok(out)
}

pub(crate) fn decode(frame: &[u8], g: Generation) -> Result<Serial, SerialError> {
    let h = header(g);
    if frame.get(..12) != Some(&h[..12]) {
        return Err(SerialError::Version);
    }
    if frame.get(12..44) != Some(&h[12..44]) {
        return Err(SerialError::Generation);
    }
    let body = frame
        .strip_prefix(h.as_slice())
        .ok_or(SerialError::Profile)?;
    let fields = body.get(..22).ok_or(SerialError::Malformed)?;
    let rx = u32::from_le_bytes(fields[14..18].try_into().unwrap()) as usize;
    let tx = u32::from_le_bytes(fields[18..22].try_into().unwrap()) as usize;
    validate(fields, rx, tx)?;
    if body.len() != 22 + rx + tx {
        return Err(SerialError::Malformed);
    }
    let queue = |bytes: &[u8]| {
        let mut q = VecDeque::new();
        q.try_reserve_exact(bytes.len())
            .map_err(|_| SerialError::Allocation)?;
        q.extend(bytes);
        Ok(q)
    };
    let [rbr, thr, ier, iir, fcr, lcr, mcr, lsr, msr, scratch, dll, dlm, irq, thre]: [u8; 14] =
        fields[..14].try_into().unwrap();
    Ok(Serial {
        rbr,
        thr,
        ier,
        iir,
        fcr,
        lcr,
        mcr,
        lsr,
        msr,
        scratch,
        dll,
        dlm,
        irq_pending: irq != 0,
        thre_raised: thre != 0,
        input: queue(&body[22..22 + rx])?,
        output: queue(&body[22 + rx..])?,
    })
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
        sequence: 8,
    };
    #[test]
    fn loopback_dlab_and_fifo_order_survive() {
        let mut s = Serial::new();
        for (port, value) in [
            (2, 1),
            (1, 1),
            (0, 65),
            (4, 0x1f),
            (0, 66),
            (7, 75),
            (3, 0x80),
            (0, 33),
            (1, 44),
        ] {
            s.write(0x3f8 + port, 1, value).unwrap();
        }
        s.send_input(b"CD");
        let bytes = encode(&s, G).unwrap();
        let mut t = decode(&bytes, G).unwrap();
        assert_eq!(encode(&t, G).unwrap(), bytes);
        assert!(t.irq_pending);
        assert_eq!(t.read(0x3f8, 1).unwrap(), 33);
        assert_eq!(t.read(0x3f9, 1).unwrap(), 44);
        assert_eq!(t.read(0x3fa, 1).unwrap(), 0xc4);
        t.write(0x3fb, 1, 0).unwrap();
        for byte in b"BCD" {
            assert_eq!(t.read(0x3f8, 1).unwrap(), *byte as u32);
        }
        assert_eq!(t.take_output(), b"A");
        assert_eq!(s.take_output(), b"A");
        assert_eq!(t.lsr, 0x60);
    }
    #[test]
    fn consumed_thre_does_not_duplicate_irq() {
        let mut s = Serial::new();
        s.write(0x3f9, 1, 2).unwrap();
        assert_eq!(s.read(0x3fa, 1).unwrap(), 2);
        s.irq_pending = false;
        let mut t = decode(&encode(&s, G).unwrap(), G).unwrap();
        t.write(0x3f9, 1, 2).unwrap();
        assert!(!t.irq_pending);
        t.write(0x3f8, 1, 5).unwrap();
        assert!(t.irq_pending);
        assert_eq!(t.read(0x3fa, 1).unwrap(), 2);
    }
    #[test]
    fn version_identity_profile_flags_and_lengths_are_checked() {
        let mut s = Serial::new();
        let f = encode(&s, G).unwrap();
        for n in 0..f.len() {
            assert!(decode(&f[..n], G).is_err());
        }
        for i in [0, 8, 12, 28, 36, 44, 46, 47, 50, 51, 55, 60, 61, 62, 69] {
            let mut bad = f.clone();
            bad[i] ^= 0x80;
            assert!(decode(&bad, G).is_err(), "{i}");
        }
        let mut extra = f;
        extra.push(0);
        assert!(decode(&extra, G).is_err());
        s.output.resize(LIMIT + 1, 0);
        assert_eq!(encode(&s, G), Err(SerialError::TooLarge));
    }
}
