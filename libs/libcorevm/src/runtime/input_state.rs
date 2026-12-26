//! Runtime inputs awaiting BSP dispatch. Preserve event order across devices.
use super::InputEvent;
use crate::{
    backend::kvm::register_state::Generation,
    checkpoint::{component_body, component_header, ComponentDataError as Error},
};
const MAGIC: &[u8; 8] = b"CVINPUT\0";
pub const VERSION: u32 = 1;
const MAX_EVENTS: usize = 65536;
const MAX_BYTES: usize = 1024 * 1024;

pub(crate) fn encode(events: &[InputEvent], g: Generation) -> Result<Vec<u8>, Error> {
    use InputEvent::*;
    if events.len() > MAX_EVENTS {
        return Err(Error::TooLarge);
    }
    let mut total = 0usize;
    for event in events {
        let n = match event {
            Ps2KeyPress(_) | Ps2KeyRelease(_) | VirtioKeyPs2(_) => 2,
            Ps2MouseMove { .. } | UsbTabletMove { .. } => 6,
            VirtioTabletMove { .. } => 10,
            SerialInput(data) => 5usize.checked_add(data.len()).ok_or(Error::TooLarge)?,
        };
        total = total.checked_add(n).ok_or(Error::TooLarge)?;
        if total > MAX_BYTES {
            return Err(Error::TooLarge);
        }
    }
    let mut b = Vec::new();
    b.try_reserve_exact(48 + total)
        .map_err(|_| Error::Allocation)?;
    b.extend(component_header(MAGIC, VERSION, g));
    b.extend((events.len() as u32).to_le_bytes());
    for event in events {
        match event {
            Ps2KeyPress(k) => b.extend([1, *k]),
            Ps2KeyRelease(k) => b.extend([2, *k]),
            Ps2MouseMove { dx, dy, buttons } => {
                b.push(3);
                b.extend(dx.to_le_bytes());
                b.extend(dy.to_le_bytes());
                b.push(*buttons);
            }
            UsbTabletMove { x, y, buttons } => {
                b.push(4);
                b.extend(x.to_le_bytes());
                b.extend(y.to_le_bytes());
                b.push(*buttons);
            }
            VirtioKeyPs2(k) => b.extend([5, *k]),
            VirtioTabletMove { x, y, buttons } => {
                b.push(6);
                b.extend(x.to_le_bytes());
                b.extend(y.to_le_bytes());
                b.push(*buttons);
            }
            SerialInput(data) => {
                b.push(7);
                b.extend((data.len() as u32).to_le_bytes());
                b.extend(data);
            }
        }
    }
    Ok(b)
}

pub(crate) fn decode(frame: &[u8], g: Generation) -> Result<Vec<InputEvent>, Error> {
    use InputEvent::*;
    fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], Error> {
        let (head, rest) = bytes.split_first_chunk::<N>().ok_or(Error::Malformed)?;
        *bytes = rest;
        Ok(*head)
    }
    let mut b = component_body(frame, MAGIC, VERSION, g)?;
    let count = u32::from_le_bytes(take(&mut b)?) as usize;
    if count > MAX_EVENTS || b.len() > MAX_BYTES {
        return Err(Error::TooLarge);
    }
    if count > b.len() / 2 {
        return Err(Error::Malformed);
    }
    let mut events = Vec::new();
    events
        .try_reserve_exact(count)
        .map_err(|_| Error::Allocation)?;
    for _ in 0..count {
        let event = match take::<1>(&mut b)?[0] {
            1 => Ps2KeyPress(take::<1>(&mut b)?[0]),
            2 => Ps2KeyRelease(take::<1>(&mut b)?[0]),
            3 => Ps2MouseMove {
                dx: i16::from_le_bytes(take(&mut b)?),
                dy: i16::from_le_bytes(take(&mut b)?),
                buttons: take::<1>(&mut b)?[0],
            },
            4 => UsbTabletMove {
                x: u16::from_le_bytes(take(&mut b)?),
                y: u16::from_le_bytes(take(&mut b)?),
                buttons: take::<1>(&mut b)?[0],
            },
            5 => VirtioKeyPs2(take::<1>(&mut b)?[0]),
            6 => VirtioTabletMove {
                x: u32::from_le_bytes(take(&mut b)?),
                y: u32::from_le_bytes(take(&mut b)?),
                buttons: take::<1>(&mut b)?[0],
            },
            7 => {
                let len = u32::from_le_bytes(take(&mut b)?) as usize;
                let (data, rest) = b.split_at_checked(len).ok_or(Error::Malformed)?;
                let mut serial = Vec::new();
                serial
                    .try_reserve_exact(len)
                    .map_err(|_| Error::Allocation)?;
                serial.extend(data);
                b = rest;
                SerialInput(serial)
            }
            _ => return Err(Error::Malformed),
        };
        events.push(event);
    }
    if !b.is_empty() {
        return Err(Error::Malformed);
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use InputEvent::*;
    const G: Generation = Generation {
        stream: crate::checkpoint::Stream {
            id: [3; 16],
            epoch: 4,
        },
        sequence: 1,
    };
    #[test]
    fn runtime_inputs_preserve_cross_device_order() {
        let events = vec![
            Ps2KeyPress(7),
            SerialInput(vec![0, 255]),
            Ps2MouseMove {
                dx: -32768,
                dy: 32767,
                buttons: 5,
            },
            UsbTabletMove {
                x: 65535,
                y: 3,
                buttons: 4,
            },
            VirtioKeyPs2(50),
            VirtioTabletMove {
                x: 100000,
                y: u32::MAX,
                buttons: 7,
            },
            Ps2KeyRelease(7),
            SerialInput(vec![]),
        ];
        let f = encode(&events, G).unwrap();
        assert_eq!(decode(&f, G).unwrap(), events);
        for n in 0..f.len() {
            assert!(decode(&f[..n], G).is_err());
        }
        for i in [8, 36, 44, 48, 54] {
            let mut bad = f.clone();
            bad[i] ^= 128;
            assert!(decode(&bad, G).is_err());
        }
        let mut extra = f;
        extra.push(0);
        assert!(decode(&extra, G).is_err());
        assert_eq!(
            encode(&[SerialInput(vec![0; MAX_BYTES])], G),
            Err(Error::TooLarge)
        );
        assert_eq!(
            encode(&vec![Ps2KeyPress(1); MAX_EVENTS + 1], G),
            Err(Error::TooLarge)
        );
    }
}
