//! Optional, packet-local compression for regular IS / IC / IP record sequences.
//! Two previous records predict a constant byte or a monotonically changing
//! field. Only verified, byte-exact runs are emitted. No cross-frame history.
use super::{BundleError, PackingPlan, RecordPacking, SliceReader, dense};

pub(super) const FLAG: u8 = 0x80;
const MIN: usize = 128;
const DENSE_MIN: usize = 64;
const MAX: usize = 16 * 1024;
const MAX_STRIDE: usize = 32;
const MIN_RUN: usize = 8;
const PREFIX: u16 = 1 << 15;
// The encoded length is strictly smaller than MAX (2^14), so v1 never
// sets bit 14. Only v2 peers can opt in to this additional representation.
const DENSE: u16 = 1 << 14;

pub(super) fn eligible(frame: &[u8], mode: RecordPacking) -> bool {
    let header = match frame.get(..2) {
        Some(b"IS") => 20,
        Some(b"IC" | b"IP") => 40,
        _ => return false,
    };
    let min = if mode == RecordPacking::V2 && header == 40 { DENSE_MIN } else { MIN };
    (min..=MAX).contains(&frame.len().saturating_sub(header))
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

// Try the v1 stride predictor first. Return the start of the literal tail.
fn strides(out: &mut Vec<u8>, body: &[u8], reduced: bool) -> usize {
    let (mut literal, mut i) = (0, 2);
    // Bound the cost of searching noisy data for record strides.
    // Keep early runs on highly regular snapshots. With no match, short
    // searches examine 36 candidate strides instead of 512 on a long body.
    let search = if reduced { 24 } else { 96 };
    while i + MIN_RUN <= body.len() && i - literal < search {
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
    literal
}

// Cache a bounded set of small v2 combat bodies on this encoding thread. A
// stream's ID, sequence, tick, reset flag and ACK history are encoded by
// the caller every time. No hash matches, private deltas or cross-frame
// dictionary references are used on the wire.
#[derive(Default)]
struct CombatBody {
    counts: (usize,usize),
    reduced: bool,
    source: Vec<u8>,
    encoded: Vec<u8>,
}
// Independent cohorts interleave on a worker. Check the actual layout
// and every byte even when two cohorts have the same counts and length.
#[derive(Default)]
struct CombatBodies {
    slots: [CombatBody; 8],
    next: usize,
}
impl CombatBodies {
    fn lookup(&mut self, counts:(usize,usize), body:&[u8])->(&mut CombatBody,bool) {
        if let Some(i)=self.slots.iter().position(|m|m.counts==counts && m.source==body) {
            return (&mut self.slots[i],true);
        }
        let i=self.next;
        self.next=(self.next+1)%self.slots.len();
        (&mut self.slots[i],false)
    }
}
thread_local! {
    static COMBAT: std::cell::RefCell<CombatBodies> = std::cell::RefCell::default();
}

pub(super) fn append(
    out: &mut Vec<u8>, tag: usize, body: &[u8], plan: PackingPlan, layout: Option<dense::Layout>,
) -> usize {
    if let (RecordPacking::V2,Some(dense::Layout::Combat(a,b)))=(plan.version,layout) {
        if (DENSE_MIN..=4096).contains(&body.len()) {
            return COMBAT.with_borrow_mut(|cache| {
                let (memo,matched)=cache.lookup((a,b),body);
                if matched && memo.reduced == plan.reduced {
                    if memo.encoded.is_empty() {
                        out.extend_from_slice(body);
                        return 0;
                    }
                    out[tag]|=FLAG;
                    out.extend_from_slice(&memo.encoded);
                    return body.len()-memo.encoded.len();
                }
                let at=out.len();
                let saved=append_uncached(out,tag,body,plan,layout);
                memo.counts=(a,b);
                memo.reduced=plan.reduced;
                memo.source.clear();
                memo.source.extend_from_slice(body);
                memo.encoded.clear();
                if saved!=0 {memo.encoded.extend_from_slice(&out[at..]);}
                saved
            });
        }
    }
    append_uncached(out,tag,body,plan,layout)
}

fn append_uncached(
    out: &mut Vec<u8>, tag: usize, body: &[u8], plan: PackingPlan, layout: Option<dense::Layout>,
) -> usize {
    let packing = plan.version;
    let candidate = layout.filter(|_| packing == RecordPacking::V2);
    let min = if candidate.is_some() { DENSE_MIN } else { MIN };
    if packing == RecordPacking::Off || !(min..=MAX).contains(&body.len()) {
        out.extend_from_slice(body);
        return 0;
    }
    let start = out.len();
    out.extend_from_slice(&[0, 0]);
    let tail = if body.len() >= MIN { strides(out, body, plan.reduced) } else { 0 };
    let mut mode = 0;
    if out.len() - start + body.len() - tail > body.len() / 2 {
        out.truncate(start + 2);
        // Cost the prefix representation without emitting a second copy.
        // A short body was raw in v1, so only compare against raw there.
        let better = candidate.is_some_and(|layout| {
            if dense::encode(layout, body, out).is_err() { return false; }
            if body.len() < MIN { return true; }
            let bits: u32 = body.iter().map(|&b| TABLES[0][b as usize].1).sum();
            out.len() - start - 2 < bits.div_ceil(8) as usize
        });
        if better {
            mode = DENSE;
        } else {
            out.truncate(start + 2);
            if body.len() >= MIN {
                encode_prefix(out, body, out[tag] == 1);
                mode = PREFIX;
            } else {
                out.truncate(start);
                out.extend_from_slice(body);
                return 0;
            }
        }
    } else {
        literals(out, &body[tail..]);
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
    input: &mut SliceReader<'b>, raw: usize, raw_tag: u8, layout: Option<dense::Layout>, scratch: &'a mut Vec<u8>,
    budget: &mut usize,
) -> Result<&'a [u8], BundleError> {
    if raw_tag & FLAG == 0 { return input.take(raw); }
    let code = u16::from_le_bytes(input.take(2)?.try_into().unwrap());
    let encoded = usize::from(code & !(PREFIX | DENSE));
    let min = if code & DENSE != 0 { DENSE_MIN } else { MIN };
    if !(min..=MAX).contains(&raw) || encoded + 2 >= raw {
        return Err(BundleError::Malformed);
    }
    *budget = budget.checked_sub(raw - encoded - 2).ok_or(BundleError::PayloadTooLarge)?;
    let mut src = SliceReader { b: input.take(encoded)?, at: 0 };
    scratch.clear();
    scratch.reserve(raw);
    if code & DENSE != 0 {
        if code & PREFIX != 0 { return Err(BundleError::Malformed); }
        dense::decode(layout.ok_or(BundleError::Malformed)?, src.b, scratch, raw)?;
        return Ok(scratch);
    }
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
                    for version in [RecordPacking::V1, RecordPacking::V2] {
                        let plan = PackingPlan { version, reduced: true };
                        let mut out = Vec::new();
                        if let Some(saved) = crate::bundle::pack_single_into(&original, &mut out, plan) {
                            assert!(out.len() < original.len());
                            assert!(saved <= original.len());
                            assert_eq!(frames(&out).unwrap(), [original.clone()]);
                        }
                    }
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
    fn dense_flag_needs_the_matching_layout_and_a_bounded_expansion() {
        let body: Vec<u8> = (0..32).flat_map(|i| [i, 0, 2, i, 0]).collect();
        let layout = dense::Layout::Components(32);
        let mut packet = vec![4, 0, 0];
        dense::encode(layout, &body, &mut packet).unwrap();
        let n = packet.len() - 3;
        packet[1..3].copy_from_slice(&(DENSE | n as u16).to_le_bytes());
        let decode = |data: &[u8], shape, raw, mut budget| {
            let mut input = SliceReader { b: data, at: 1 };
            let mut out = vec![];
            let bytes = read(&mut input, raw, FLAG | 4, shape, &mut out, &mut budget)?;
            Ok::<_, BundleError>((bytes.to_vec(), budget))
        };
        let raw = body.len();
        let expansion = raw - n - 2;
        assert_eq!(decode(&packet, Some(layout), raw, expansion), Ok((body, 0)));
        assert_eq!(decode(&packet, Some(layout), raw, expansion - 1), Err(BundleError::PayloadTooLarge));
        assert!(decode(&packet, None, raw, expansion).is_err());
        for bad in [DENSE_MIN - 1, MAX + 1] {
            assert!(decode(&packet, Some(layout), bad, MAX_BUNDLE_TOTAL_BYTES).is_err());
        }
        packet[2] |= 0x80;
        assert!(decode(&packet, Some(layout), raw, expansion).is_err());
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
            assert!(read(&mut r, MIN, FLAG | 2, None, &mut vec![], &mut budget).is_err());
        }
        let mut budget = 1;
        let mut r = SliceReader { b: &[2, 0, 0, 0], at: 0 };
        assert_eq!(read(&mut r, MIN, FLAG | 1, None, &mut vec![], &mut budget), Err(BundleError::PayloadTooLarge));
        assert!(decode_prefix(&[128], &mut Vec::new(), 1, false).is_err());
        assert!(decode_prefix(&[0, 0], &mut Vec::new(), 1, true).is_err());
    }
}

#[cfg(test)]
mod shared_body_tests {
    use super::*;
    #[test]
    fn combat_reuse_is_byte_exact_for_different_headers_views_and_layouts() {
        let mut bytes=vec![0u8;512];
        let mut hit=false;
        for turn in 0..8 {
            if turn==3 {bytes[45]=11;}
            let packing=if turn==7 {RecordPacking::V1} else {RecordPacking::V2};
            let layout=Some(dense::Layout::Combat(usize::from(turn>4),0));
            let mut reference=vec![2+turn%2,turn];
            let mut result=reference.clone();
            let saved=append_uncached(&mut reference,0,&bytes,packing.into(),layout);
            let actual=append(&mut result,0,&bytes,packing.into(),layout);
            assert_eq!((result,actual),(reference,saved));
            hit |= turn==1 && actual>0;
        }
        assert!(hit);
    }
}

#[test]
fn interleaved_combat_views_require_exact_keys_and_evict_old_rows() {
    let mut cache=CombatBodies::default();
    for n in 0..8 {
        let bytes=[n;128];
        let (slot,found)=cache.lookup((1,2),&bytes);
        assert!(!found);
        slot.counts=(1,2);
        slot.source.extend_from_slice(&bytes);
    }
    for n in (0..8).rev() {assert!(cache.lookup((1,2),&[n;128]).1);}
    let mut changed=[7;128];
    changed[50]=0;
    let (slot,found)=cache.lookup((1,2),&changed);
    assert!(!found);
    slot.source.copy_from_slice(&changed);
    assert!(!cache.lookup((1,2),&[0;128]).1);
    assert!(!cache.lookup((2,1),&[7;128]).1);
}
