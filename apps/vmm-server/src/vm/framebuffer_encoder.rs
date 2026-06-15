//! Framebuffer → JPEG encoding with delta detection.

use crate::vm::event_handler::FrameBufferData;

/// Encode the framebuffer as JPEG if it changed since the last frame.
/// Returns None if unchanged (skip sending to client).
pub fn encode_frame(
    fb: &FrameBufferData,
    prev_hash: &mut u64,
    quality: u8,
) -> Option<Vec<u8>> {
    if fb.width == 0 || fb.height == 0 || fb.pixels.is_empty() {
        return None;
    }

    // Convert RGBA → RGB (JPEG doesn't support alpha)
    let w = fb.width as usize;
    let h = fb.height as usize;
    let expected = w * h * 4;
    if fb.pixels.len() < expected {
        return None;
    }

    // Delta detection: skip the RGB repack + JPEG encode entirely when the
    // frame is byte-for-byte identical to the last one we sent on this
    // connection. The caller treats None as "no change" (keepalive).
    let hash = frame_hash(fb.width, fb.height, &fb.pixels[..expected]);
    if hash == *prev_hash {
        return None;
    }
    *prev_hash = hash;

    let mut rgb = Vec::with_capacity(w * h * 3);
    for chunk in fb.pixels[..expected].chunks_exact(4) {
        rgb.push(chunk[0]); // R
        rgb.push(chunk[1]); // G
        rgb.push(chunk[2]); // B
    }

    // Encode as JPEG
    let mut buf: Vec<u8> = Vec::with_capacity(w * h / 4);
    {
        let mut cursor = std::io::Cursor::new(&mut buf);
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, quality);
        if encoder.encode(&rgb, fb.width, fb.height, image::ExtendedColorType::Rgb8).is_err() {
            return None;
        }
    }

    Some(buf)
}

/// Reliable, fast change-detection hash over resolution + the FULL pixel
/// buffer (FNV-1a folded 8 bytes at a time). A previous sampled version missed
/// small on-screen changes (cursor/text) and made the display look frozen, so
/// every byte must contribute. In release this is memory-bandwidth bound
/// (~1-2ms for a 1080p frame), cheap next to the JPEG encode it guards.
fn frame_hash(w: u32, h: u32, pixels: &[u8]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut hash = FNV_OFFSET;
    let mut fold = |v: u64, h: &mut u64| {
        *h ^= v;
        *h = h.wrapping_mul(FNV_PRIME);
    };
    // Resolution first, so mode switches are always detected.
    fold(w as u64, &mut hash);
    fold(h as u64, &mut hash);
    fold(pixels.len() as u64, &mut hash);

    let mut chunks = pixels.chunks_exact(8);
    for c in &mut chunks {
        fold(u64::from_le_bytes(c.try_into().unwrap()), &mut hash);
    }
    for &b in chunks.remainder() {
        fold(b as u64, &mut hash);
    }
    hash
}
