//! Optional, packet-local compression for regular IS / IC / IP record sequences.
//! Two previous records predict a constant byte or a monotonically changing
//! field. Only verified, byte-exact runs are emitted. No cross-frame history.
use super::{BundleError, SliceReader};

pub(super) const FLAG: u8 = 0x80;
const MIN: usize = 128;
const MAX: usize = 16 * 1024;
const MAX_STRIDE: usize = 32;
const MIN_RUN: usize = 8;
const PREFIX: u16 = 1 << 15;

pub(super) fn eligible(frame: &[u8]) -> bool {
    let header = match frame.get(..2) {
        Some(b"IS") => 20,
        Some(b"IC" | b"IP") => 40,
        _ => return false,
    };
    (MIN..=MAX).contains(&frame.len().saturating_sub(header))
}

// Frequent byte values in position steps and in variable-length records.
// Codes are read low bit first. Every other value has a literal escape.
const SYMBOLS: [[u8; 5]; 2] = [[0, 1, 4, 2, 3], [0, 192, 195, 1, 3]];
const CODES: [(u32, u32); 5] = [(0, 1), (1, 3), (5, 4), (13, 5), (29, 5)];
const fn table(symbols: [u8; 5]) -> [(u32, u32); 256] {
    let mut result = [(0, 0); 256];
    let mut i = 0;
    while i < 256 {
        result[i] = (3 | ((i as u32) << 2), 10);
        i += 1;
    }
    i = 0;
    while i < symbols.len() {
        result[symbols[i] as usize] = CODES[i];
        i += 1;
    }
    result
}
static TABLES: [[(u32, u32); 256]; 2] = [table(SYMBOLS[0]), table(SYMBOLS[1])];

fn encode_prefix(out: &mut Vec<u8>, body: &[u8], motion: bool) {
    let codes = &TABLES[usize::from(motion)];
    let (mut buffer, mut bits) = (0u32, 0);
    for &byte in body {
        let (code, len) = codes[byte as usize];
        buffer |= code << bits;
        bits += len;
        if bits >= 16 {
            out.extend_from_slice(&(buffer as u16).to_le_bytes());
            buffer >>= 16;
            bits -= 16;
        }
    }
    if bits > 0 { out.push(buffer as u8); }
    if bits > 8 { out.push((buffer >> 8) as u8); }
}

fn decode_prefix(src: &[u8], out: &mut Vec<u8>, raw: usize, motion: bool) -> Result<(), BundleError> {
    let symbols = SYMBOLS[usize::from(motion)];
    let (mut buffer, mut bits, mut at) = (0u32, 0, 0);
    while out.len() < raw {
        while bits < 10 && at < src.len() {
            buffer |= u32::from(src[at]) << bits;
            bits += 8;
            at += 1;
        }
        let (byte, len) = if buffer & 1 == 0 { (symbols[0], 1) }
            else if buffer & 3 == 3 { ((buffer >> 2) as u8, 10) }
            else if buffer & 7 == 1 { (symbols[1], 3) }
            else if buffer & 15 == 5 { (symbols[2], 4) }
            else { (symbols[3 + ((buffer >> 4) & 1) as usize], 5) };
        if bits < len { return Err(BundleError::Malformed); }
        buffer >>= len;
        bits -= len;
        out.push(byte);
    }
    if at != src.len() || bits >= 8 || buffer != 0 { return Err(BundleError::Malformed); }
    Ok(())
}

#[inline]
fn predict(bytes: &[u8], at: usize, stride: usize) -> u8 {
    bytes[at - stride].wrapping_mul(2).wrapping_sub(bytes[at - 2 * stride])
}

fn literals(out: &mut Vec<u8>, bytes: &[u8]) {
    for chunk in bytes.chunks(128) {
        out.push((chunk.len() - 1) as u8);
        out.extend_from_slice(chunk);
    }
}

pub(super) fn append(out: &mut Vec<u8>, tag: usize, body: &[u8], enabled: bool) -> usize {
    if !enabled || !(MIN..=MAX).contains(&body.len()) {
        out.extend_from_slice(body);
        return 0;
    }
    let start = out.len();
    out.extend_from_slice(&[0, 0]);
    let (mut literal, mut i) = (0, 2);
    // Bound the cost of searching noisy data for record strides.
    while i + MIN_RUN <= body.len() && i - literal < 96 {
        let mut matched = false;
        for stride in 1..=MAX_STRIDE.min(i / 2) {
            if body[i] != predict(body, i, stride) { continue; }
            let mut len = 1;
            while len < (body.len() - i).min(MIN_RUN + 127)
                && body[i + len] == predict(body, i + len, stride)
            {
                len += 1;
            }
            if len < MIN_RUN { continue; }
            literals(out, &body[literal..i]);
            out.push(FLAG | (len - MIN_RUN) as u8);
            out.push(stride as u8);
            i += len;
            literal = i;
            matched = true;
            break;
        }
        if !matched { i += 4; }
    }
    let mut mode = 0;
    if out.len() - start + body.len() - literal > body.len() / 2 {
        out.truncate(start + 2);
        encode_prefix(out, body, out[tag] == 1);
        mode = PREFIX;
    } else {
        literals(out, &body[literal..]);
    }
    let written = out.len() - start;
    if written < body.len() {
        out[tag] |= FLAG;
        out[start..start + 2].copy_from_slice(&(mode | (written - 2) as u16).to_le_bytes());
        body.len() - written
    } else {
        out.truncate(start);
        out.extend_from_slice(body);
        0
    }
}

pub(super) fn read<'a, 'b: 'a>(
    input: &mut SliceReader<'b>, raw: usize, raw_tag: u8, scratch: &'a mut Vec<u8>,
    budget: &mut usize,
) -> Result<&'a [u8], BundleError> {
    if raw_tag & FLAG == 0 { return input.take(raw); }
    let code = u16::from_le_bytes(input.take(2)?.try_into().unwrap());
    let encoded = usize::from(code & !PREFIX);
    if !(MIN..=MAX).contains(&raw) || encoded + 2 >= raw {
        return Err(BundleError::Malformed);
    }
    *budget = budget.checked_sub(raw - encoded - 2).ok_or(BundleError::PayloadTooLarge)?;
    let mut src = SliceReader { b: input.take(encoded)?, at: 0 };
    scratch.clear();
    scratch.reserve(raw);
    if code & PREFIX != 0 {
        decode_prefix(src.b, scratch, raw, raw_tag == (FLAG | 1))?;
        return Ok(scratch);
    }
    while src.at < encoded {
        let op = src.byte()?;
        if op < FLAG {
            let len = usize::from(op) + 1;
            if len > raw - scratch.len() { return Err(BundleError::Malformed); }
            scratch.extend_from_slice(src.take(len)?);
        } else {
            let len = usize::from(op & !FLAG) + MIN_RUN;
            let stride = usize::from(src.byte()?);
            if !(1..=MAX_STRIDE).contains(&stride) || 2 * stride > scratch.len()
                || len > raw - scratch.len()
            {
                return Err(BundleError::Malformed);
            }
            for _ in 0..len {
                scratch.push(predict(scratch, scratch.len(), stride));
            }
        }
    }
    if scratch.len() != raw { return Err(BundleError::Malformed); }
    Ok(scratch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::{
        encode_for_peer, encode_coalesced_or_single, rewrite_bundle_into, split_for_datagram,
        visit_coalesced_subframes, MAX_BUNDLE_TOTAL_BYTES,
    };

    fn frame(kind: &[u8; 3], body: &[u8]) -> Vec<u8> {
        let mut data = vec![0; if kind.starts_with(b"IS") { 20 } else { 40 }];
        data[..3].copy_from_slice(kind);
        data[4] = 7;
        data[12] = 1;
        data.extend_from_slice(body);
        data
    }

    fn frames(wire: &[u8]) -> Result<Vec<Vec<u8>>, BundleError> {
        let mut result = Vec::new();
        visit_coalesced_subframes::<BundleError, _>(wire, |bytes| {
            result.push(bytes.to_vec());
            Ok(())
        })?;
        Ok(result)
    }

    fn encode(mut data: Vec<Vec<u8>>, enabled: bool) -> Vec<u8> {
        encode_for_peer(&mut data, &mut Vec::new(), 0, 0, enabled).unwrap()
    }

    #[test]
    fn mixed_modes_preserve_order_through_rewriting_and_transport_split() {
        let mut data = vec![
            frame(b"IS\x03", &[9; 420]),
            frame(b"IC\x09", &[3; 167]),
            frame(b"IP\x02", &[1; 2049]),
            b"NB01\x83\0\0\0".to_vec(),
        ];
        data[1][28] = 51;
        let default = encode(data.clone(), false);
        assert_eq!(default, encode_coalesced_or_single(&data).unwrap());
        let packed = encode(data.clone(), true);
        assert!(packed.len() < default.len() / 2);
        assert_eq!(frames(&packed).unwrap(), data);
        let mut rewritten = Vec::new();
        rewrite_bundle_into::<BundleError, _>(&packed, &mut rewritten, |frame| {
            let mut value = frame.to_vec();
            *value.last_mut().unwrap() ^= 1;
            Ok(value.into())
        }).unwrap();
        for f in &mut data { *f.last_mut().unwrap() ^= 1; }
        assert_eq!(frames(&rewritten).unwrap(), data);
        let parts = split_for_datagram(rewritten, |s| s.starts_with(b"IS"), |_| true).unwrap();
        assert_eq!(frames(&parts.datagram.unwrap()).unwrap(), data[..1]);
        assert_eq!(frames(&parts.reliable.unwrap()).unwrap(), data[1..]);
    }

    #[test]
    fn bounded_roundtrip_for_every_byte_value_record_size_and_channel() {
        let mut seed = 71u32;
        for kind in [b"IS\x03", b"IC\x09", b"IP\x02"] {
            for size in [127, 128, 129, 256, 2048, 2050, MAX, MAX + 1] {
                for mask in [0, 3, 255] {
                    let body: Vec<_> = (0..size).map(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        (seed >> 16) as u8 & mask
                    }).collect();
                    let original = frame(kind, &body);
                    let wire = encode(vec![original.clone()], true);
                    assert!(wire.len() <= original.len());
                    assert_eq!(frames(&wire).unwrap(), [original]);
                }
            }
        }
        for motion in [false, true] {
            let data: Vec<_> = (0..=255u8).collect();
            let mut out = Vec::new();
            encode_prefix(&mut out, &data, motion);
            let mut decoded = Vec::new();
            decode_prefix(&out, &mut decoded, data.len(), motion).unwrap();
            assert_eq!(decoded, data);
        }
    }

    #[test]
    fn rejects_bad_lengths_strides_tags_padding_and_over_expansion() {
        let good = encode(vec![frame(b"IC\x09", &[1; 512])], true);
        assert_eq!(good[6], FLAG | 2);
        // The visitor treats inputs without a complete magic as bare frames.
        for end in 4..good.len() { assert!(frames(&good[..end]).is_err()); }
        for tag in [FLAG, FLAG | 5, 255] {
            let mut bad = good.clone();
            bad[6] = tag;
            assert!(frames(&bad).is_err());
        }
        for data in [[2, 0, 0xff, 0], [2, 0, 0xff, 4], [2, 0, 127, 0], [2, 128, 0, 0]] {
            let mut r = SliceReader { b: &data, at: 0 };
            let mut budget = MAX_BUNDLE_TOTAL_BYTES;
            assert!(read(&mut r, MIN, FLAG | 2, &mut vec![], &mut budget).is_err());
        }
        let mut budget = 1;
        let mut r = SliceReader { b: &[2, 0, 0, 0], at: 0 };
        assert_eq!(read(&mut r, MIN, FLAG | 1, &mut vec![], &mut budget), Err(BundleError::PayloadTooLarge));
        assert!(decode_prefix(&[128], &mut Vec::new(), 1, false).is_err());
        assert!(decode_prefix(&[0, 0], &mut Vec::new(), 1, true).is_err());
    }
}
