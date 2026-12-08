//! AV1 sequence header parser. It reads the coded picture size.
//!
//! An AV1 encoder may code a larger picture than the caller asked for
//! (hardware alignment). The sequence header holds the real size.

/// Reads bits, most significant bit first.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let v = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(u32::from(v))
    }

    fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u64;
        for _ in 0..n {
            v = (v << 1) | u64::from(self.bit()?);
        }
        u32::try_from(v).ok()
    }

    fn skip(&mut self, n: u32) -> Option<()> {
        self.u(n).map(|_| ())
    }

    /// Variable length code (`uvlc` in the AV1 specification).
    fn uvlc(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros >= 32 {
                return Some(u32::MAX);
            }
        }
        Some(self.u(zeros)? + ((1u64 << zeros) - 1) as u32)
    }
}

/// Read a LEB128 number. Returns the value and the byte count.
fn leb128(data: &[u8]) -> Option<(usize, usize)> {
    let mut v = 0usize;
    for (i, b) in data.iter().take(8).enumerate() {
        v |= usize::from(b & 0x7f) << (i * 7);
        if b & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

/// Coded `(width, height)` from the first sequence header OBU in `data`.
///
/// `data` is either an `av1C` box payload (extradata) or a packet of
/// OBUs with size fields. Returns `None` when there is no header.
pub fn coded_size(data: &[u8]) -> Option<(u32, u32)> {
    // `av1C` starts with marker 1 and version 1. A raw OBU never has
    // the top bit set, so the two forms do not clash.
    let mut rest = match data.first() {
        Some(0x81) if data.len() >= 4 => &data[4..],
        _ => data,
    };
    while let Some(&h) = rest.first() {
        let kind = (h >> 3) & 0xf;
        let ext = usize::from((h >> 2) & 1);
        let sized = (h >> 1) & 1 == 1;
        let mut at = 1 + ext;
        let len = if sized {
            let (n, used) = leb128(rest.get(at..)?)?;
            at += used;
            n
        } else {
            rest.len().checked_sub(at)?
        };
        let payload = rest.get(at..at.checked_add(len)?)?;
        if kind == 1 {
            return parse_sequence_header(payload);
        }
        rest = &rest[at + len..];
    }
    None
}

fn parse_sequence_header(payload: &[u8]) -> Option<(u32, u32)> {
    let mut r = Bits {
        data: payload,
        pos: 0,
    };
    r.skip(3)?; // seq_profile
    r.skip(1)?; // still_picture
    let reduced = r.bit()? == 1;
    if reduced {
        r.skip(5)?; // seq_level_idx[0]
    } else {
        let timing = r.bit()? == 1;
        let mut decoder_model = false;
        let mut delay_bits = 0;
        if timing {
            r.skip(32)?; // num_units_in_display_tick
            r.skip(32)?; // time_scale
            if r.bit()? == 1 {
                r.uvlc()?; // num_ticks_per_picture_minus_1
            }
            decoder_model = r.bit()? == 1;
            if decoder_model {
                delay_bits = r.u(5)? + 1; // buffer_delay_length_minus_1
                r.skip(32)?; // num_units_in_decoding_tick
                r.skip(5)?; // buffer_removal_time_length_minus_1
                r.skip(5)?; // frame_presentation_time_length_minus_1
            }
        }
        let display_delay = r.bit()? == 1;
        let points = r.u(5)? + 1;
        for _ in 0..points {
            r.skip(12)?; // operating_point_idc
            if r.u(5)? > 7 {
                r.skip(1)?; // seq_tier
            }
            if decoder_model && r.bit()? == 1 {
                r.skip(delay_bits)?; // decoder_buffer_delay
                r.skip(delay_bits)?; // encoder_buffer_delay
                r.skip(1)?; // low_delay_mode_flag
            }
            if display_delay && r.bit()? == 1 {
                r.skip(4)?; // initial_display_delay_minus_1
            }
        }
    }
    let wbits = r.u(4)? + 1;
    let hbits = r.u(4)? + 1;
    let w = r.u(wbits)? + 1;
    let h = r.u(hbits)? + 1;
    Some((w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Header of a reduced still picture, 1920x1088, built by hand:
    /// profile 0, still 1, reduced 1, level 5 bits, 11 and 11 size bits.
    fn reduced_header() -> Vec<u8> {
        let mut bits = String::new();
        bits += "000"; // seq_profile
        bits += "1"; // still_picture
        bits += "1"; // reduced_still_picture_header
        bits += "00000"; // seq_level_idx
        bits += "1010"; // frame_width_bits_minus_1 = 10
        bits += "1010"; // frame_height_bits_minus_1 = 10
        bits += &format!("{:011b}", 1919);
        bits += &format!("{:011b}", 1087);
        while !bits.len().is_multiple_of(8) {
            bits.push('0');
        }
        let body: Vec<u8> = bits
            .as_bytes()
            .chunks(8)
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 2).unwrap())
            .collect();
        // OBU header: type 1, has_size 1.
        let mut obu = vec![0x0a, body.len() as u8];
        obu.extend(body);
        obu
    }

    #[test]
    fn reads_a_hand_built_header() {
        let obu = reduced_header();
        assert_eq!(coded_size(&obu), Some((1920, 1088)));
        // Same OBU behind a 4-byte `av1C` header.
        let mut c = vec![0x81, 0, 0, 0];
        c.extend(&obu);
        assert_eq!(coded_size(&c), Some((1920, 1088)));
        // A temporal delimiter OBU in front is skipped.
        let mut t = vec![0x12, 0x00];
        t.extend(&obu);
        assert_eq!(coded_size(&t), Some((1920, 1088)));
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(coded_size(&[]), None);
        assert_eq!(coded_size(&[0x0a, 0x40]), None);
        assert_eq!(coded_size(&[0x12, 0x00]), None);
    }
}
