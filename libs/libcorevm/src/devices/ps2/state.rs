//! 8042, keyboard, mouse and the VM-side queue before corevm_poll_irqs.
use super::{Ps2Controller, STATUS_MOUSE_DATA, STATUS_OUTPUT_FULL};
use crate::{
    backend::kvm::register_state::Generation,
    checkpoint::{component_header, ComponentDataError as Error},
};
use std::collections::VecDeque;

pub const VERSION: u32 = 1;
const MAGIC: &[u8; 8] = b"CV8042\0\0";
const LIMIT: usize = 1024 * 1024;
type Motion = (i16, i16, u8, i8);
#[derive(Debug)]
pub(crate) struct Decoded {
    pub controller: Ps2Controller,
    pub pending: Vec<Motion>,
}

fn validate(c: &Ps2Controller) -> Result<(), Error> {
    // Controller responses can be appended behind an unread byte and set
    // STATUS_MOUSE_DATA immediately. Preserve the observed status as-is.
    if c.status & !(STATUS_OUTPUT_FULL | STATUS_MOUSE_DATA) != 0
        || (c.status & STATUS_OUTPUT_FULL != 0) == c.output_buffer.is_empty()
        || (c.output_buffer.is_empty() && c.status != 0)
        || !matches!(c.expecting_data, None | Some(0x60 | 0xd1 | 0xd3 | 0xd4))
        || !matches!(c.kbd_expecting_param, None | Some(0xed | 0xf0 | 0xf3))
        || !(1..=3).contains(&c.scancode_set)
        || !matches!(c.mouse_id, 0 | 3)
        || c.mouse_packet_remaining > 4
        || c.mouse_packet_remaining as usize > c.mouse_buffer.len()
    {
        return Err(Error::Malformed);
    }
    Ok(())
}

fn size([out, kbd, mouse, events]: [usize; 4]) -> Result<usize, Error> {
    if [out, kbd, mouse, events].into_iter().any(|n| n > LIMIT) {
        return Err(Error::TooLarge);
    }
    let total = 2 * out + kbd + mouse + 6 * events;
    if total > LIMIT {
        return Err(Error::TooLarge);
    }
    Ok(total)
}
pub(crate) fn encode(
    c: &Ps2Controller,
    pending: &[Motion],
    g: Generation,
) -> Result<Vec<u8>, Error> {
    const fn option(v: Option<u8>) -> u8 {
        match v {
            Some(b) => b,
            None => 0,
        }
    }
    validate(c)?;
    let lengths = [
        c.output_buffer.len(),
        c.keyboard_buffer.len(),
        c.mouse_buffer.len(),
        pending.len(),
    ];
    let n = size(lengths)?;
    let mut b = Vec::new();
    b.try_reserve_exact(44 + 18 + 16 + n)
        .map_err(|_| Error::Allocation)?;
    b.extend(component_header(MAGIC, VERSION, g));
    b.extend([
        c.status,
        c.command_byte,
        option(c.expecting_data),
        c.mouse_enabled as u8,
        c.keyboard_enabled as u8,
        c.scancode_set,
        c.write_to_mouse as u8,
        option(c.kbd_expecting_param),
        c.reset_requested as u8,
        c.last_read,
        c.irq_needed as u8,
        c.mouse_priority as u8,
        c.mouse_packet_remaining,
        c.mouse_id,
        c.mouse_expecting_sample_rate as u8,
    ]);
    b.extend(c.sample_rate_history);
    for len in lengths {
        b.extend((len as u32).to_le_bytes());
    }
    for &(byte, mouse) in &c.output_buffer {
        b.extend([byte, mouse as u8]);
    }
    b.extend(&c.keyboard_buffer);
    b.extend(&c.mouse_buffer);
    for &(dx, dy, buttons, wheel) in pending {
        b.extend(dx.to_le_bytes());
        b.extend(dy.to_le_bytes());
        b.extend([buttons, wheel as u8]);
    }
    Ok(b)
}

pub(crate) fn decode(frame: &[u8], g: Generation) -> Result<Decoded, Error> {
    let body = crate::checkpoint::component_body(frame, MAGIC, VERSION, g)?;
    let f = body.get(..34).ok_or(Error::Malformed)?;
    let lengths = std::array::from_fn(|i| {
        u32::from_le_bytes(f[18 + 4 * i..22 + 4 * i].try_into().unwrap()) as usize
    });
    let bytes = &body[34..];
    if bytes.len() != size(lengths)? {
        return Err(Error::Malformed);
    }
    let [out, kbd, mouse, events] = lengths;
    let flag = |b: u8| match b {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Error::Malformed),
    };
    let option = |b: u8| (b != 0).then_some(b);
    let mut output_buffer = VecDeque::new();
    output_buffer
        .try_reserve_exact(out)
        .map_err(|_| Error::Allocation)?;
    for item in bytes[..2 * out].chunks_exact(2) {
        output_buffer.push_back((item[0], flag(item[1])?));
    }
    let queue = |s: &[u8]| {
        let mut q = VecDeque::new();
        q.try_reserve_exact(s.len())
            .map_err(|_| Error::Allocation)?;
        q.extend(s);
        Ok(q)
    };
    let bytes = &bytes[2 * out..];
    let controller = Ps2Controller {
        output_buffer,
        status: f[0],
        command_byte: f[1],
        expecting_data: option(f[2]),
        mouse_enabled: flag(f[3])?,
        keyboard_enabled: flag(f[4])?,
        scancode_set: f[5],
        write_to_mouse: flag(f[6])?,
        kbd_expecting_param: option(f[7]),
        reset_requested: flag(f[8])?,
        last_read: f[9],
        irq_needed: flag(f[10])?,
        mouse_priority: flag(f[11])?,
        mouse_packet_remaining: f[12],
        mouse_id: f[13],
        mouse_expecting_sample_rate: flag(f[14])?,
        sample_rate_history: f[15..18].try_into().unwrap(),
        keyboard_buffer: queue(&bytes[..kbd])?,
        mouse_buffer: queue(&bytes[kbd..kbd + mouse])?,
    };
    validate(&controller)?;
    let mut pending = Vec::new();
    pending
        .try_reserve_exact(events)
        .map_err(|_| Error::Allocation)?;
    for e in bytes[kbd + mouse..].chunks_exact(6) {
        pending.push((
            i16::from_le_bytes([e[0], e[1]]),
            i16::from_le_bytes([e[2], e[3]]),
            e[4],
            e[5] as i8,
        ));
    }
    Ok(Decoded {
        controller,
        pending,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{checkpoint::Stream, io::IoHandler};
    const G: Generation = Generation {
        stream: Stream {
            id: [8; 16],
            epoch: 2,
        },
        sequence: 1,
    };
    fn aux(c: &mut Ps2Controller, v: u8) {
        c.write(0x64, 1, 0xd4).unwrap();
        c.write(0x60, 1, v.into()).unwrap();
    }
    fn drain(c: &mut Ps2Controller) -> Vec<(u8, u8)> {
        let mut bytes = Vec::new();
        while c.status & 1 != 0 {
            bytes.push((c.status, c.read(0x60, 1).unwrap() as u8));
        }
        bytes
    }
    #[test]
    fn ps2_partial_packet_and_inflight_commands() {
        let mut c = Ps2Controller::new();
        for v in [0xf4, 0xf3, 200, 0xf3, 100, 0xf3] {
            aux(&mut c, v);
        }
        drain(&mut c);
        c.write(0x64, 1, 0xd4).unwrap();
        let mut restored = decode(&encode(&c, &[], G).unwrap(), G).unwrap().controller;
        restored.write(0x60, 1, 80).unwrap();
        assert_eq!(restored.mouse_id, 3);
        drain(&mut restored);
        restored.mouse_move_wheel(-2, 3, 1, -1);
        restored.key_press(42);
        restored.read(0x60, 1).unwrap();
        restored.irq_needed = false;
        let events = [(i16::MIN, i16::MAX, 5, -8), (8, -1, 0, 1)];
        let f = encode(&restored, &events, G).unwrap();
        let mut t = decode(&f, G).unwrap();
        assert_eq!(events.as_slice(), t.pending);
        assert_eq!(encode(&t.controller, &t.pending, G).unwrap(), f);
        let expected = drain(&mut restored);
        assert_eq!(expected, vec![(33, 254), (33, 3), (33, 255), (1, 42)]);
        assert_eq!(drain(&mut t.controller), expected);
        assert_eq!(t.controller.read(0x60, 1).unwrap(), 42);
    }
    #[test]
    fn ps2_preserves_keyboard_parameter_and_mixed_output_sources() {
        let mut c = Ps2Controller::new();
        c.write(0x60, 1, 0xf0).unwrap();
        aux(&mut c, 0xf2);
        let mut t = decode(&encode(&c, &[], G).unwrap(), G).unwrap().controller;
        for controller in [&mut c, &mut t] {
            controller.write(0x60, 1, 3).unwrap();
        }
        assert_eq!(t.scancode_set, 3);
        assert_eq!(drain(&mut c), drain(&mut t));
    }
    #[test]
    fn ps2_invalid_fields_lengths_and_tags() {
        let mut c = Ps2Controller::new();
        c.key_press(9);
        let frame = encode(&c, &[], G).unwrap();
        for n in 0..frame.len() {
            assert!(decode(&frame[..n], G).is_err());
        }
        for i in [0, 8, 12, 28, 36, 44, 46, 47, 49, 51, 56, 57, 65, 79] {
            let mut bad = frame.clone();
            bad[i] ^= 128;
            assert!(decode(&bad, G).is_err(), "{i}");
        }
        let mut extra = frame;
        extra.push(0);
        assert!(decode(&extra, G).is_err());
        assert_eq!(size([1, 0, LIMIT, 0]), Err(Error::TooLarge));
    }
}
