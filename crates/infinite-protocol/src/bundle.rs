//! `ITB1` Server-to-Client Tick Frame Coalescing & `IACK` Client-to-Server Combined ACK (`Bandwidth 2.0`).
//!
//! Eliminates per-tick duplicate `28-Byte ISG1` cryptographic envelopes, WebSocket framing, and
//! `40-Byte` TCP/IPv4 segment headers when `IS` (motion), `IC` (combat), `IP` (components), and
//! `NB01` (`Owner`) fire on the same simulation tick.
//! Pure byte codecs — WASM-clean, `#![forbid(unsafe_code)]`, bounded scratch space on unpack.

mod dense;
mod packed;

/// Highest encoding explicitly supported by the receiving connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecordPacking {
    #[default]
    Off,
    V1,
    V2,
}

impl From<bool> for RecordPacking {
    fn from(enabled: bool) -> Self {
        if enabled { Self::V1 } else { Self::Off }
    }
}

/// Local encoder effort, independent of the negotiated wire version.
/// Reduced effort limits predictor searches but retains byte-exact fallbacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackingPlan {
    pub version: RecordPacking,
    pub reduced: bool,
}

impl From<RecordPacking> for PackingPlan {
    fn from(version: RecordPacking) -> Self { Self { version, reduced: false } }
}

impl From<bool> for PackingPlan {
    fn from(enabled: bool) -> Self { RecordPacking::from(enabled).into() }
}

pub const BUNDLE_MAGIC: [u8; 4] = *b"ITB1";
pub const BUNDLE_V2_MAGIC: [u8; 4] = *b"ITB2";
pub const COMBINED_ACK_MAGIC: [u8; 4] = *b"IACK";
pub const PRIVATE_DELTA_MAGIC: [u8; 4] = *b"IB01";
pub const PRIVATE_ACK_MAGIC: [u8; 4] = *b"BA\x01\x00";
pub const PRIVATE_DELTA_HEADER_BYTES: usize = 32;
pub const MAX_PRIVATE_DELTA_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_PRIVATE_DELTA_FRAME_BYTES: usize =
    PRIVATE_DELTA_HEADER_BYTES + MAX_PRIVATE_DELTA_PAYLOAD_BYTES;
pub const PRIVATE_FLAG_SNAPSHOT: u8 = 0x01;

pub const MAX_BUNDLE_SUBFRAMES: usize = 16;
pub const MAX_BUNDLE_TOTAL_BYTES: usize = 256 * 1024;

#[inline]
pub fn is_coalesced_bundle(bytes: &[u8]) -> bool {
    bytes.starts_with(&BUNDLE_MAGIC) || bytes.starts_with(&BUNDLE_V2_MAGIC)
}

pub const ACK_MASK_MOTION_IA: u8 = 0x01;
pub const ACK_MASK_COMBAT_CA: u8 = 0x02;
pub const ACK_MASK_COMPONENT_IQ: u8 = 0x04;
pub const ACK_MASK_OWNER_NB01: u8 = 0x08;
pub const ACK_MASK_PRIVATE_IB01: u8 = 0x10;

/// Standalone edge capability, never ORed into a data ACK. Old multi-room
/// workers ignore the unknown mask without losing a channel acknowledgement.
pub const PACKED_ACK_PREFIX: &[u8; 5] = b"IACK\x20";

pub fn packed_records_ack(epoch: u64, stream: u64) -> Option<[u8; 22]> {
    if epoch == 0 || stream == 0 { return None; }
    let mut ack = [0; 22];
    ack[..5].copy_from_slice(PACKED_ACK_PREFIX);
    ack[5] = 1; // ITB2 packed records v1
    ack[6..14].copy_from_slice(&epoch.to_le_bytes());
    ack[14..].copy_from_slice(&stream.to_le_bytes());
    Some(ack)
}

/// Advertise v2 support, including the original v1 modes.
pub fn packed_records_v2_ack(epoch: u64, stream: u64) -> Option<[u8; 22]> {
    let mut ack = packed_records_ack(epoch, stream)?;
    ack[5] = 2;
    Some(ack)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BundleError {
    EmptyBundle,
    TooManySubframes,
    PayloadTooLarge,
    Malformed,
}

#[inline]
fn put_var_u32(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn put_var_u64(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

struct SliceReader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> SliceReader<'a> {
    fn byte(&mut self) -> Result<u8, BundleError> {
        let v = *self.b.get(self.at).ok_or(BundleError::Malformed)?;
        self.at += 1;
        Ok(v)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], BundleError> {
        let s = self
            .b
            .get(self.at..self.at + n)
            .ok_or(BundleError::Malformed)?;
        self.at += n;
        Ok(s)
    }

    fn var_u64(&mut self) -> Result<u64, BundleError> {
        let mut out = 0u64;
        let mut shift = 0u32;
        for _ in 0..10 {
            let b = self.byte()?;
            if shift == 63 && b > 1 {
                return Err(BundleError::Malformed);
            }
            out |= u64::from(b & 0x7F) << shift;
            if b & 0x80 == 0 {
                return Ok(out);
            }
            shift += 7;
        }
        Err(BundleError::Malformed)
    }

    fn var_u32(&mut self) -> Result<u32, BundleError> {
        u32::try_from(self.var_u64()?).map_err(|_| BundleError::Malformed)
    }
}

#[inline]
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

#[inline]
fn detect_stream_subframe(s: &[u8]) -> Option<u64> {
    if s.len() >= 22 && &s[..3] == b"IS\x03" {
        return Some(u64_at(s, 4));
    }
    if s.len() >= 40 && &s[..2] == b"IC" && (1..=9).contains(&s[2]) && u64_at(s, 20) <= u64_at(s, 12) {
        return Some(u64_at(s, 4));
    }
    if s.len() >= 40 && &s[..2] == b"IP" && (1..=2).contains(&s[2]) && u64_at(s, 20) <= u64_at(s, 12) {
        return Some(u64_at(s, 4));
    }
    if s.len() >= PRIVATE_DELTA_HEADER_BYTES
        && s.len() <= MAX_PRIVATE_DELTA_FRAME_BYTES
        && &s[..4] == &PRIVATE_DELTA_MAGIC
        && s[6..8] == [0, 0]
        && u64_at(s, 8) != 0
        && u64_at(s, 16) != 0
        && u64_at(s, 24) != 0
    {
        return Some(u64_at(s, 16));
    }
    None
}

fn encode_itb2<S: AsRef<[u8]>>(subframes: &[S], pack: RecordPacking) -> Result<Vec<u8>, BundleError> {
    let mut shared_stream: Option<u64> = None;
    let mut total_est = 8usize;
    for s in subframes {
        let slice = s.as_ref();
        if slice.is_empty() || is_coalesced_bundle(slice) {
            return Err(BundleError::Malformed);
        }
        if shared_stream.is_none() {
            shared_stream = detect_stream_subframe(slice);
        }
        total_est = total_est
            .checked_add(4 + slice.len())
            .ok_or(BundleError::PayloadTooLarge)?;
    }
    if total_est > MAX_BUNDLE_TOTAL_BYTES {
        return Err(BundleError::PayloadTooLarge);
    }

    let mut out = Vec::with_capacity(total_est);
    out.extend_from_slice(&BUNDLE_V2_MAGIC);
    let hdr_flags = (subframes.len() as u8) | if shared_stream.is_some() { 0x80 } else { 0 };
    out.push(hdr_flags);
    if let Some(stream_id) = shared_stream {
        put_var_u64(&mut out, stream_id);
    }

    for s in subframes {
        append_subframe(&mut out, shared_stream, s.as_ref(), pack.into());
    }
    Ok(out)
}

// Return the byte savings so rewrites can check the expanded bundle limit.
fn append_subframe(out: &mut Vec<u8>, shared_stream: Option<u64>, f: &[u8], pack: PackingPlan) -> usize {
    let tag = out.len();
    if f.len() >= 22 && &f[..3] == b"IS\x03" && Some(u64_at(f, 4)) == shared_stream {
        out.push(1);
        out.push(f[3]);
        put_var_u64(out, u64_at(f, 12));
        let rest = &f[20..];
        put_var_u32(out, rest.len() as u32);
        return packed::append(out, tag, rest, pack, None);
    } else if f.len() >= 40
        && &f[..2] == b"IC"
        && (1..=9).contains(&f[2])
        && Some(u64_at(f, 4)) == shared_stream
        && u64_at(f, 20) <= u64_at(f, 12)
    {
        let seq = u64_at(f, 12);
        let base = u64_at(f, 20);
        let tick = u64_at(f, 28);
        let div50 = tick % 50 == 0;
        out.push(if div50 { 2 } else { 3 });
        out.extend_from_slice(&f[2..4]);
        put_var_u64(out, seq);
        put_var_u64(out, seq - base);
        put_var_u64(out, if div50 { tick / 50 } else { tick });
        out.extend_from_slice(&f[36..40]);
        let body = &f[40..];
        put_var_u32(out, body.len() as u32);
        return packed::append(out, tag, body, pack, dense::layout(out[tag], f[2], &f[36..40]));
    } else if f.len() >= 40
        && &f[..2] == b"IP"
        && (1..=2).contains(&f[2])
        && Some(u64_at(f, 4)) == shared_stream
        && u64_at(f, 20) <= u64_at(f, 12)
    {
        let seq = u64_at(f, 12);
        let base = u64_at(f, 20);
        let tick = u64_at(f, 28);
        out.push(4);
        out.extend_from_slice(&f[2..4]);
        put_var_u64(out, seq);
        put_var_u64(out, seq - base);
        put_var_u64(out, tick);
        out.extend_from_slice(&f[36..40]);
        let body = &f[40..];
        put_var_u32(out, body.len() as u32);
        return packed::append(out, tag, body, pack, dense::layout(out[tag], f[2], &f[36..40]));
    } else if f.len() >= PRIVATE_DELTA_HEADER_BYTES
        && f.len() <= MAX_PRIVATE_DELTA_FRAME_BYTES
        && &f[..4] == &PRIVATE_DELTA_MAGIC
        && f[6..8] == [0, 0]
        && u64_at(f, 8) != 0
        && Some(u64_at(f, 16)) == shared_stream
        && u64_at(f, 24) != 0
    {
        out.push(5);
        out.extend_from_slice(&f[4..6]);
        put_var_u64(out, u64_at(f, 8));
        put_var_u64(out, u64_at(f, 24));
        let body = &f[PRIVATE_DELTA_HEADER_BYTES..];
        put_var_u32(out, body.len() as u32);
        out.extend_from_slice(body);
    } else {
        out.push(0);
        put_var_u32(out, f.len() as u32);
        out.extend_from_slice(f);
    }
    0
}

/// Stream each transformed frame into caller-owned storage. ITB2 already carries
/// the shared stream in its header; legacy ITB1 uses a preliminary scan.
pub fn rewrite_bundle_into<E, F>(bytes: &[u8], out: &mut Vec<u8>, transform: F) -> Result<(), E>
where
    E: From<BundleError>,
    F: for<'a> FnMut(&'a [u8]) -> Result<std::borrow::Cow<'a, [u8]>, E>,
{
    rewrite_bundle_for_peer_into(bytes, out, false, transform).map(|_| ())
}

/// Pack after the edge transform in the same pass. Returns body bytes saved
/// by this edge only, excluding records already packed by the worker.
pub fn rewrite_bundle_for_peer_into<E, F>(
    bytes: &[u8], out: &mut Vec<u8>, allow_packing: bool, transform: F,
) -> Result<usize, E>
where
    E: From<BundleError>,
    F: for<'a> FnMut(&'a [u8]) -> Result<std::borrow::Cow<'a, [u8]>, E>,
{
    rewrite_bundle_with_packing_into(bytes, out, allow_packing.into(), transform)
}

/// Like `rewrite_bundle_for_peer_into`, with an explicit negotiated version.
pub fn rewrite_bundle_with_packing_into<E, F>(
    bytes: &[u8], out: &mut Vec<u8>, packing: RecordPacking, transform: F,
) -> Result<usize, E>
where
    E: From<BundleError>,
    F: for<'a> FnMut(&'a [u8]) -> Result<std::borrow::Cow<'a, [u8]>, E>,
{
    rewrite_bundle_with_plan_into(bytes, out, packing.into(), transform)
}

/// Select encoding effort without adding wire tags or changing the peer's version.
pub fn rewrite_bundle_with_plan_into<E, F>(
    bytes: &[u8], out: &mut Vec<u8>, packing: PackingPlan, mut transform: F,
) -> Result<usize, E>
where
    E: From<BundleError>,
    F: for<'a> FnMut(&'a [u8]) -> Result<std::borrow::Cow<'a, [u8]>, E>,
{
    if !is_coalesced_bundle(bytes) || bytes.len() < 5 { return Err(BundleError::Malformed.into()); }
    let (count, shared) = if bytes.starts_with(&BUNDLE_V2_MAGIC) {
        let mut reader = SliceReader { b: bytes, at: 5 };
        (bytes[4] & 127, if bytes[4] & 128 != 0 { Some(reader.var_u64()?) } else { None })
    } else {
        let mut shared = None;
        visit_coalesced_subframes::<E, _>(bytes, |frame| {
            if shared.is_none() { shared = detect_stream_subframe(frame); }
            Ok(())
        })?;
        (bytes[4], shared)
    };
    out.clear();
    out.extend_from_slice(&BUNDLE_V2_MAGIC);
    out.push(count | if shared.is_some() { 128 } else { 0 });
    if let Some(id) = shared { put_var_u64(out, id); }
    let mut savings = 0;
    let mut additional = 0;
    visit_with_ranges::<E, _>(bytes, |frame, start, _| {
        let frame = transform(frame)?;
        let packed = bytes.starts_with(&BUNDLE_V2_MAGIC) && bytes[start] & packed::FLAG != 0;
        // A worker's pre-packed body still uses the original rewrite path.
        let mode = if packed {
            match packing.version {
                RecordPacking::Off => RecordPacking::V1,
                version => version,
            }.into()
        } else { packing };
        let saved = append_subframe(out, shared, &frame, mode);
        savings += saved;
        if !packed { additional += saved; }
        if out.len() + savings > MAX_BUNDLE_TOTAL_BYTES { return Err(BundleError::PayloadTooLarge.into()); }
        Ok(())
    })?;
    Ok(additional)
}

/// Coalesce 1 or more outbound subframes (`IS`, `IC`, `IP`, `NB01 Owner`, `NA01 Reply`) ready in
/// the same tick wakeup:
/// - Packs multi-channel frames into `ITB2` with lossless shared-stream (`IS\x03`/`IC`/`IP`) header
///   compression so the transport seals ONE `ISG1` envelope and emits ONE WebSocket/TCP packet.
/// - Even for a single frame, applies `ITB2` header compression whenever it strictly shrinks the
///   packet (`IC`/`IP` 40B fixed headers shrink by ~21B); otherwise returns `single` verbatim (`0` bloat).
#[inline]
pub fn has_compressible_stream_header(bytes: &[u8]) -> bool {
    detect_stream_subframe(bytes).is_some()
}

pub fn encode_coalesced_or_single<S: AsRef<[u8]>>(
    subframes: &[S],
) -> Result<Vec<u8>, BundleError> {
    if subframes.is_empty() {
        return Err(BundleError::EmptyBundle);
    }
    if subframes.len() > MAX_BUNDLE_SUBFRAMES {
        return Err(BundleError::TooManySubframes);
    }
    if subframes.len() == 1 {
        let single = subframes[0].as_ref();
        if single.is_empty() || is_coalesced_bundle(single) {
            return Err(BundleError::Malformed);
        }
        if single.len() > MAX_BUNDLE_TOTAL_BYTES {
            return Err(BundleError::PayloadTooLarge);
        }
        if detect_stream_subframe(single).is_some() {
            let compressed = encode_itb2(subframes, RecordPacking::Off)?;
            if compressed.len() < single.len() {
                return Ok(compressed);
            }
        }
        return Ok(single.to_vec());
    }
    encode_itb2(subframes, RecordPacking::Off)
}

/// Worker coalescing can forward one raw record without allocating. At a
/// negotiated edge, let that record use the same headers and codebooks as
/// a multi-frame batch. Never wrap an arbitrary control or private message.
pub fn packable_record(frame: &[u8], version: RecordPacking) -> bool {
    version != RecordPacking::Off && packed::eligible(frame, version) && detect_stream_subframe(frame).is_some()
}

/// Called after per-connection transforms. Use the scratch output only on
/// success. Only body savings count towards the packing meter, not headers.
pub fn pack_single_into(frame: &[u8], out: &mut Vec<u8>, plan: PackingPlan) -> Option<usize> {
    if !packable_record(frame, plan.version) {
        return None;
    }
    let stream = u64_at(frame, 4);
    out.clear();
    out.extend_from_slice(&BUNDLE_V2_MAGIC);
    out.push(0x81);
    put_var_u64(out, stream);
    let saved = append_subframe(out, Some(stream), frame, plan);
    (out.len() < frame.len()).then_some(saved)
}

/// Worker-local owned coalescing helper (`G17`):
/// - Encodes `staged` into one outbound wire packet (`ITB2` or zero-copy single frame);
/// - Returns all intermediate subframe `Vec<u8>` buffers back into `recycle` (up to `max_recycle_len`,
///   each capped at `max_recycle_cap`) on the same Worker thread so allocator blocks never bounce
///   between Worker cores and Tokio I/O socket threads.
pub fn encode_coalesced_or_single_owned(
    staged: &mut Vec<Vec<u8>>,
    recycle: &mut Vec<Vec<u8>>,
    max_recycle_len: usize,
    max_recycle_cap: usize,
) -> Result<Vec<u8>, BundleError> {
    encode_for_peer(staged, recycle, max_recycle_len, max_recycle_cap, false)
}

/// Use packed record runs only for a peer known to support the extension.
pub fn encode_for_peer(
    staged: &mut Vec<Vec<u8>>,
    recycle: &mut Vec<Vec<u8>>,
    max_recycle_len: usize,
    max_recycle_cap: usize,
    pack: bool,
) -> Result<Vec<u8>, BundleError> {
    encode_with_packing(staged, recycle, max_recycle_len, max_recycle_cap, pack.into())
}

/// Owned coalescing for a known packing version. A v2 peer can also read v1.
pub fn encode_with_packing(
    staged: &mut Vec<Vec<u8>>,
    recycle: &mut Vec<Vec<u8>>,
    max_recycle_len: usize,
    max_recycle_cap: usize,
    pack: RecordPacking,
) -> Result<Vec<u8>, BundleError> {
    #[inline]
    fn recycle_one(
        mut buf: Vec<u8>,
        recycle: &mut Vec<Vec<u8>>,
        max_len: usize,
        max_cap: usize,
    ) {
        if recycle.len() < max_len && buf.capacity() > 0 && buf.capacity() <= max_cap {
            buf.clear();
            recycle.push(buf);
        }
    }

    if staged.is_empty() {
        return Err(BundleError::EmptyBundle);
    }
    if staged.len() > MAX_BUNDLE_SUBFRAMES {
        for buf in staged.drain(..) {
            recycle_one(buf, recycle, max_recycle_len, max_recycle_cap);
        }
        return Err(BundleError::TooManySubframes);
    }
    if staged.len() == 1 {
        let single = &staged[0];
        if single.is_empty() || is_coalesced_bundle(single) {
            let bad = staged.pop().unwrap();
            recycle_one(bad, recycle, max_recycle_len, max_recycle_cap);
            return Err(BundleError::Malformed);
        }
        if single.len() > MAX_BUNDLE_TOTAL_BYTES {
            let bad = staged.pop().unwrap();
            recycle_one(bad, recycle, max_recycle_len, max_recycle_cap);
            return Err(BundleError::PayloadTooLarge);
        }
        if pack != RecordPacking::Off && packed::eligible(single, pack) && detect_stream_subframe(single).is_some() {
            let encoded = encode_itb2(staged, pack)?;
            if encoded.len() < single.len() {
                recycle_one(staged.pop().unwrap(), recycle, max_recycle_len, max_recycle_cap);
                return Ok(encoded);
            }
        }
        // Single-frame fastpath: move the owned frame directly over `mpsc` with ZERO second
        // allocation or copy on the Worker thread (I/O socket loop handles optional header shrink).
        let buf = staged.pop().unwrap();
        if buf.capacity() > buf.len().saturating_add(512) {
            let exact = buf.clone();
            recycle_one(buf, recycle, max_recycle_len, max_recycle_cap);
            return Ok(exact);
        }
        return Ok(buf);
    }
    let res = encode_itb2(staged, pack);
    for buf in staged.drain(..) {
        recycle_one(buf, recycle, max_recycle_len, max_recycle_cap);
    }
    res
}

/// Stack-fastpath visitor over either a single unbundled frame or all subframes inside an `ITB1`/`ITB2` bundle.
pub fn visit_coalesced_subframes<E, F>(bytes: &[u8], mut visitor: F) -> Result<(), E>
where
    E: From<BundleError>,
    F: FnMut(&[u8]) -> Result<(), E>,
{
    visit_with_ranges(bytes, |frame, _, _| visitor(frame))
}

/// Split an outbound packet without flattening or re-encoding compressed
/// subframes. Both outputs preserve order within their channel. If the
/// caller rejects the datagram length, keep the original packet intact.
pub fn split_for_datagram(
    bytes: Vec<u8>,
    mut eligible: impl FnMut(&[u8]) -> bool,
    allow: impl FnOnce(usize) -> bool,
) -> Result<SplitFrames, BundleError> {
    let mut ranges = [(0, 0, false); MAX_BUNDLE_SUBFRAMES];
    let mut count = 0;
    let mut counts = [0usize; 2];
    let mut sizes = [0usize; 2];
    visit_with_ranges::<BundleError, _>(&bytes, |frame, start, end| {
        let selected = eligible(frame);
        let index = usize::from(selected);
        ranges[count] = (start, end, selected);
        count += 1;
        counts[index] += 1;
        sizes[index] += end - start;
        Ok(())
    })?;
    let hdr = ranges[0].0;
    // ITB1 singletons are sent bare. Its length prefix makes this
    // conservative size estimate a few bytes larger than the final frame.
    if counts[1] == 0 || !allow(hdr + sizes[1]) {
        return Ok(SplitFrames { reliable: Some(bytes), datagram: None });
    }
    if counts[0] == 0 {
        return Ok(SplitFrames { reliable: None, datagram: Some(bytes) });
    }

    let legacy = bytes.starts_with(&BUNDLE_MAGIC);
    let build = |selected: bool| -> Result<Vec<u8>, BundleError> {
        let index = usize::from(selected);
        let mut out = Vec::with_capacity(hdr + sizes[index]);
        out.extend_from_slice(&bytes[..hdr]);
        out[4] = (out[4] & 0x80) | counts[index] as u8;
        for &(start, end, route) in &ranges[..count] {
            if route != selected { continue; }
            if legacy && counts[index] == 1 {
                let mut reader = SliceReader { b: &bytes, at: start };
                reader.var_u32()?;
                out.clear();
                out.extend_from_slice(&bytes[reader.at..end]);
            } else {
                out.extend_from_slice(&bytes[start..end]);
            }
        }
        Ok(out)
    };
    Ok(SplitFrames { reliable: Some(build(false)?), datagram: Some(build(true)?) })
}

#[derive(Debug, PartialEq, Eq)]
pub struct SplitFrames {
    pub reliable: Option<Vec<u8>>,
    pub datagram: Option<Vec<u8>>,
}

// The encoded range starts at the tag (ITB2) or length (ITB1), after
// the shared header. Expose ranges only after validating each subframe.
fn visit_with_ranges<E, F>(bytes: &[u8], mut visitor: F) -> Result<(), E>
where
    E: From<BundleError>,
    F: FnMut(&[u8], usize, usize) -> Result<(), E>,
{
    if bytes.is_empty() || bytes.len() > MAX_BUNDLE_TOTAL_BYTES {
        return Err(BundleError::Malformed.into());
    }
    if bytes.starts_with(&BUNDLE_MAGIC) {
        if bytes.len() < 7 {
            return Err(BundleError::Malformed.into());
        }
        let count = bytes[4] as usize;
        if count < 2 || count > MAX_BUNDLE_SUBFRAMES {
            return Err(BundleError::Malformed.into());
        }
        let mut r = SliceReader { b: bytes, at: 5 };
        for _ in 0..count {
            let start = r.at;
            let sub_len = r.var_u32()? as usize;
            if sub_len == 0 {
                return Err(BundleError::Malformed.into());
            }
            let sub = r.take(sub_len)?;
            if is_coalesced_bundle(sub) {
                return Err(BundleError::Malformed.into());
            }
            visitor(sub, start, r.at)?;
        }
        if r.at != bytes.len() {
            return Err(BundleError::Malformed.into());
        }
        return Ok(());
    }

    if bytes.starts_with(&BUNDLE_V2_MAGIC) {
        if bytes.len() < 6 {
            return Err(BundleError::Malformed.into());
        }
        let hdr_flags = bytes[4];
        let count = (hdr_flags & 0x7F) as usize;
        if count == 0 || count > MAX_BUNDLE_SUBFRAMES {
            return Err(BundleError::Malformed.into());
        }
        let mut r = SliceReader { b: bytes, at: 5 };
        let shared_stream = if (hdr_flags & 0x80) != 0 {
            Some(r.var_u64()?)
        } else {
            None
        };
        let mut stack_buf = [0u8; 2048];
        let mut spill_buf: Vec<u8> = Vec::new();
        let mut unpacked = Vec::new();
        let mut remaining = MAX_BUNDLE_TOTAL_BYTES - bytes.len();

        for _ in 0..count {
            let start = r.at;
            let raw_tag = r.byte()?;
            let tag = raw_tag & !packed::FLAG;
            let packed = raw_tag != tag;
            if packed && !(1..=4).contains(&tag) { return Err(BundleError::Malformed.into()); }
            match tag {
                0 => {
                    let sub_len = r.var_u32()? as usize;
                    if sub_len == 0 {
                        return Err(BundleError::Malformed.into());
                    }
                    let sub = r.take(sub_len)?;
                    if is_coalesced_bundle(sub) {
                        return Err(BundleError::Malformed.into());
                    }
                    visitor(sub, start, r.at)?;
                }
                1 => {
                    let stream = shared_stream.ok_or(BundleError::Malformed)?;
                    let flags = r.byte()?;
                    let seq = r.var_u64()?;
                    let rest_len = r.var_u32()? as usize;
                    let total = 20usize.checked_add(rest_len).ok_or(BundleError::Malformed)?;
                    if total < 22 || total > MAX_BUNDLE_TOTAL_BYTES {
                        return Err(BundleError::Malformed.into());
                    }
                    let rest = packed::read(&mut r, rest_len, raw_tag, None, &mut unpacked, &mut remaining)?;
                    if total <= stack_buf.len() {
                        stack_buf[0..3].copy_from_slice(b"IS\x03");
                        stack_buf[3] = flags;
                        stack_buf[4..12].copy_from_slice(&stream.to_le_bytes());
                        stack_buf[12..20].copy_from_slice(&seq.to_le_bytes());
                        stack_buf[20..total].copy_from_slice(rest);
                        visitor(&stack_buf[..total], start, r.at)?;
                    } else {
                        spill_buf.clear();
                        spill_buf.reserve(total);
                        spill_buf.extend_from_slice(b"IS\x03");
                        spill_buf.push(flags);
                        spill_buf.extend_from_slice(&stream.to_le_bytes());
                        spill_buf.extend_from_slice(&seq.to_le_bytes());
                        spill_buf.extend_from_slice(rest);
                        visitor(&spill_buf, start, r.at)?;
                    }
                }
                2..=4 => {
                    let stream = shared_stream.ok_or(BundleError::Malformed)?;
                    let magic_two = if tag == 4 { *b"IP" } else { *b"IC" };
                    let ver_flags = r.take(2)?;
                    let seq = r.var_u64()?;
                    let gap = r.var_u64()?;
                    let base = seq.checked_sub(gap).ok_or(BundleError::Malformed)?;
                    let raw_tick = r.var_u64()?;
                    let tick = if tag == 2 {
                        raw_tick.checked_mul(50).ok_or(BundleError::Malformed)?
                    } else {
                        raw_tick
                    };
                    let counts = r.take(4)?;
                    let body_len = r.var_u32()? as usize;
                    let total = 40usize.checked_add(body_len).ok_or(BundleError::Malformed)?;
                    if total > MAX_BUNDLE_TOTAL_BYTES {
                        return Err(BundleError::Malformed.into());
                    }
                    let layout = dense::layout(tag, ver_flags[0], counts);
                    let body = packed::read(&mut r, body_len, raw_tag, layout, &mut unpacked, &mut remaining)?;
                    if total <= stack_buf.len() {
                        stack_buf[0..2].copy_from_slice(&magic_two);
                        stack_buf[2..4].copy_from_slice(ver_flags);
                        stack_buf[4..12].copy_from_slice(&stream.to_le_bytes());
                        stack_buf[12..20].copy_from_slice(&seq.to_le_bytes());
                        stack_buf[20..28].copy_from_slice(&base.to_le_bytes());
                        stack_buf[28..36].copy_from_slice(&tick.to_le_bytes());
                        stack_buf[36..40].copy_from_slice(counts);
                        stack_buf[40..total].copy_from_slice(body);
                        visitor(&stack_buf[..total], start, r.at)?;
                    } else {
                        spill_buf.clear();
                        spill_buf.reserve(total);
                        spill_buf.extend_from_slice(&magic_two);
                        spill_buf.extend_from_slice(ver_flags);
                        spill_buf.extend_from_slice(&stream.to_le_bytes());
                        spill_buf.extend_from_slice(&seq.to_le_bytes());
                        spill_buf.extend_from_slice(&base.to_le_bytes());
                        spill_buf.extend_from_slice(&tick.to_le_bytes());
                        spill_buf.extend_from_slice(counts);
                        spill_buf.extend_from_slice(body);
                        visitor(&spill_buf, start, r.at)?;
                    }
                }
                5 => {
                    let stream = shared_stream.ok_or(BundleError::Malformed)?;
                    let ch_flags = r.take(2)?;
                    let epoch = r.var_u64()?;
                    let seq = r.var_u64()?;
                    let body_len = r.var_u32()? as usize;
                    if epoch == 0
                        || stream == 0
                        || seq == 0
                        || body_len > MAX_PRIVATE_DELTA_PAYLOAD_BYTES
                    {
                        return Err(BundleError::Malformed.into());
                    }
                    let total = PRIVATE_DELTA_HEADER_BYTES + body_len;
                    let body = r.take(body_len)?;
                    if total <= stack_buf.len() {
                        stack_buf[0..4].copy_from_slice(&PRIVATE_DELTA_MAGIC);
                        stack_buf[4..6].copy_from_slice(ch_flags);
                        stack_buf[6..8].copy_from_slice(&[0, 0]);
                        stack_buf[8..16].copy_from_slice(&epoch.to_le_bytes());
                        stack_buf[16..24].copy_from_slice(&stream.to_le_bytes());
                        stack_buf[24..32].copy_from_slice(&seq.to_le_bytes());
                        stack_buf[32..total].copy_from_slice(body);
                        visitor(&stack_buf[..total], start, r.at)?;
                    } else {
                        spill_buf.clear();
                        spill_buf.reserve(total);
                        spill_buf.extend_from_slice(&PRIVATE_DELTA_MAGIC);
                        spill_buf.extend_from_slice(ch_flags);
                        spill_buf.extend_from_slice(&[0, 0]);
                        spill_buf.extend_from_slice(&epoch.to_le_bytes());
                        spill_buf.extend_from_slice(&stream.to_le_bytes());
                        spill_buf.extend_from_slice(&seq.to_le_bytes());
                        spill_buf.extend_from_slice(body);
                        visitor(&spill_buf, start, r.at)?;
                    }
                }
                _ => return Err(BundleError::Malformed.into()),
            }
        }
        if r.at != bytes.len() {
            return Err(BundleError::Malformed.into());
        }
        return Ok(());
    }

    visitor(bytes, 0, bytes.len())
}

/// Reliable Server-to-Client private business delta / snapshot frame (`b"IB01"`).
/// Carries inventory, bank/coffer, stall, P2P trade, and private/social deltas (`<= 64 KiB` payload)
/// outside the `1,792B` ECS `OwnerProjection` ceiling, coalescing into `ITB2` and acknowledging via
/// `CombinedAck::private_ib01_seq` (`ACK_MASK_PRIVATE_IB01 = 0x10`) or standalone `BA\x01\x00`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrivateDeltaFrame {
    pub epoch: u64,
    pub stream_id: u64,
    pub seq: u64,
    pub channel: u8,
    pub flags: u8,
    pub payload: Vec<u8>,
}

impl PrivateDeltaFrame {
    pub fn new(epoch: u64, stream_id: u64, seq: u64, channel: u8, payload: Vec<u8>) -> Self {
        Self {
            epoch,
            stream_id,
            seq,
            channel,
            flags: 0,
            payload,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, &'static str> {
        encode_private_delta(self)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        decode_private_delta(bytes)
    }

    pub fn acknowledgement(&self) -> [u8; 20] {
        encode_private_ack(self.stream_id, self.seq)
    }
}

pub fn encode_private_delta(frame: &PrivateDeltaFrame) -> Result<Vec<u8>, &'static str> {
    if frame.epoch == 0 || frame.stream_id == 0 || frame.seq == 0 {
        return Err("private delta identity");
    }
    if frame.payload.len() > MAX_PRIVATE_DELTA_PAYLOAD_BYTES {
        return Err("private delta bounds");
    }
    let mut out = Vec::with_capacity(PRIVATE_DELTA_HEADER_BYTES + frame.payload.len());
    out.extend_from_slice(&PRIVATE_DELTA_MAGIC);
    out.push(frame.channel);
    out.push(frame.flags);
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&frame.epoch.to_le_bytes());
    out.extend_from_slice(&frame.stream_id.to_le_bytes());
    out.extend_from_slice(&frame.seq.to_le_bytes());
    out.extend_from_slice(&frame.payload);
    Ok(out)
}

pub fn decode_private_delta(bytes: &[u8]) -> Result<PrivateDeltaFrame, &'static str> {
    if bytes.len() < PRIVATE_DELTA_HEADER_BYTES
        || bytes.len() > MAX_PRIVATE_DELTA_FRAME_BYTES
        || &bytes[..4] != &PRIVATE_DELTA_MAGIC
        || bytes[6..8] != [0, 0]
    {
        return Err("private delta header");
    }
    let epoch = u64_at(bytes, 8);
    let stream_id = u64_at(bytes, 16);
    let seq = u64_at(bytes, 24);
    if epoch == 0 || stream_id == 0 || seq == 0 {
        return Err("private delta identity");
    }
    Ok(PrivateDeltaFrame {
        epoch,
        stream_id,
        seq,
        channel: bytes[4],
        flags: bytes[5],
        payload: bytes[PRIVATE_DELTA_HEADER_BYTES..].to_vec(),
    })
}

pub fn encode_private_ack(stream_id: u64, seq: u64) -> [u8; 20] {
    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&PRIVATE_ACK_MAGIC);
    out[4..12].copy_from_slice(&stream_id.to_le_bytes());
    out[12..20].copy_from_slice(&seq.to_le_bytes());
    out
}

pub fn decode_private_ack(bytes: &[u8]) -> Result<(u64, u64), &'static str> {
    if bytes.len() != 20 || &bytes[0..4] != &PRIVATE_ACK_MAGIC {
        return Err("private delta ack");
    }
    let stream_id = u64_at(bytes, 4);
    let seq = u64_at(bytes, 12);
    if stream_id == 0 || seq == 0 {
        return Err("private delta ack identity");
    }
    Ok((stream_id, seq))
}

/// Compact Client-to-Server multi-channel ACK (`IACK`), replacing up to 5 separate WebSocket/TCP
/// packets (`IA` + `CA` + `IQ` + `NB01` Owner ACK + `IB01` Private ACK) per tick with a single ~10-18 byte frame!
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CombinedAck {
    pub stream_id: u64,
    pub motion_ia_seq: Option<u64>,
    pub combat_ca_seq: Option<u64>,
    pub component_iq_seq: Option<u64>,
    /// `(epoch, tick, received)`
    pub owner_ack: Option<(u64, u64, u64)>,
    pub private_ib01_seq: Option<u64>,
}

impl CombinedAck {
    pub fn is_empty(&self) -> bool {
        self.motion_ia_seq.is_none()
            && self.combat_ca_seq.is_none()
            && self.component_iq_seq.is_none()
            && self.owner_ack.is_none()
            && self.private_ib01_seq.is_none()
    }

    pub fn channel_count(&self) -> usize {
        usize::from(self.motion_ia_seq.is_some())
            + usize::from(self.combat_ca_seq.is_some())
            + usize::from(self.component_iq_seq.is_some())
            + usize::from(self.owner_ack.is_some())
            + usize::from(self.private_ib01_seq.is_some())
    }

    pub fn encode(&self) -> Result<Vec<u8>, BundleError> {
        let mut mask = 0u8;
        if self.motion_ia_seq.is_some() {
            mask |= ACK_MASK_MOTION_IA;
        }
        if self.combat_ca_seq.is_some() {
            mask |= ACK_MASK_COMBAT_CA;
        }
        if self.component_iq_seq.is_some() {
            mask |= ACK_MASK_COMPONENT_IQ;
        }
        if self.owner_ack.is_some() {
            mask |= ACK_MASK_OWNER_NB01;
        }
        if self.private_ib01_seq.is_some() {
            mask |= ACK_MASK_PRIVATE_IB01;
        }
        if mask == 0 {
            return Err(BundleError::EmptyBundle);
        }

        let mut out = Vec::with_capacity(28);
        out.extend_from_slice(&COMBINED_ACK_MAGIC);
        out.push(mask);
        if (mask & (0x07 | ACK_MASK_PRIVATE_IB01)) != 0 {
            put_var_u64(&mut out, self.stream_id);
            if let Some(seq) = self.motion_ia_seq {
                put_var_u64(&mut out, seq);
            }
            if let Some(seq) = self.combat_ca_seq {
                put_var_u64(&mut out, seq);
            }
            if let Some(seq) = self.component_iq_seq {
                put_var_u64(&mut out, seq);
            }
        }
        if let Some((epoch, tick, received)) = self.owner_ack {
            put_var_u64(&mut out, epoch);
            put_var_u64(&mut out, tick);
            put_var_u64(&mut out, received);
        }
        if let Some(seq) = self.private_ib01_seq {
            put_var_u64(&mut out, seq);
        }
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, BundleError> {
        if bytes.len() < 6 || !bytes.starts_with(&COMBINED_ACK_MAGIC) {
            return Err(BundleError::Malformed);
        }
        let mask = bytes[4];
        if mask == 0 || (mask & !0x1F) != 0 {
            return Err(BundleError::Malformed);
        }
        let mut r = SliceReader { b: bytes, at: 5 };
        let mut out = Self::default();
        if (mask & (0x07 | ACK_MASK_PRIVATE_IB01)) != 0 {
            out.stream_id = r.var_u64()?;
            if (mask & ACK_MASK_MOTION_IA) != 0 {
                out.motion_ia_seq = Some(r.var_u64()?);
            }
            if (mask & ACK_MASK_COMBAT_CA) != 0 {
                out.combat_ca_seq = Some(r.var_u64()?);
            }
            if (mask & ACK_MASK_COMPONENT_IQ) != 0 {
                out.component_iq_seq = Some(r.var_u64()?);
            }
        }
        if (mask & ACK_MASK_OWNER_NB01) != 0 {
            let epoch = r.var_u64()?;
            let tick = r.var_u64()?;
            let received = r.var_u64()?;
            out.owner_ack = Some((epoch, tick, received));
        }
        if (mask & ACK_MASK_PRIVATE_IB01) != 0 {
            out.private_ib01_seq = Some(r.var_u64()?);
        }
        if r.at != bytes.len() {
            return Err(BundleError::Malformed);
        }
        Ok(out)
    }

    pub fn ia_frame(&self) -> Option<[u8; 20]> {
        let seq = self.motion_ia_seq?;
        let mut f = [0u8; 20];
        f[0..4].copy_from_slice(b"IA\x01\x00");
        f[4..12].copy_from_slice(&self.stream_id.to_le_bytes());
        f[12..20].copy_from_slice(&seq.to_le_bytes());
        Some(f)
    }

    pub fn ca_frame(&self) -> Option<[u8; 20]> {
        let seq = self.combat_ca_seq?;
        let mut f = [0u8; 20];
        f[0..4].copy_from_slice(b"CA\x01\x00");
        f[4..12].copy_from_slice(&self.stream_id.to_le_bytes());
        f[12..20].copy_from_slice(&seq.to_le_bytes());
        Some(f)
    }

    pub fn iq_frame(&self) -> Option<[u8; 20]> {
        let seq = self.component_iq_seq?;
        let mut f = [0u8; 20];
        f[0..4].copy_from_slice(b"IQ\x02\x00");
        f[4..12].copy_from_slice(&self.stream_id.to_le_bytes());
        f[12..20].copy_from_slice(&seq.to_le_bytes());
        Some(f)
    }

    pub fn ib_frame(&self) -> Option<[u8; 20]> {
        let seq = self.private_ib01_seq?;
        Some(encode_private_ack(self.stream_id, seq))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unpack(wire: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        visit_coalesced_subframes::<BundleError, _>(wire, |frame| {
            out.push(frame.to_vec());
            Ok(())
        }).unwrap();
        out
    }

    #[test]
    fn partition_preserves_compressed_headers_and_fallback_order() {
        let motion = |seq: u64| {
            let mut frame = b"IS\x03\x00".to_vec();
            frame.extend_from_slice(&u64::MAX.to_le_bytes());
            frame.extend_from_slice(&seq.to_le_bytes());
            frame.extend_from_slice(&[0, 0]);
            frame
        };
        let private = PrivateDeltaFrame::new(1, u64::MAX, 3, 1, vec![7; 4096]).encode().unwrap();
        let frames = [motion(7), private, motion(8), b"NA01reply".to_vec()];
        let wire = encode_coalesced_or_single(&frames).unwrap();
        let eligible = |f: &[u8]| f.starts_with(b"IS");
        let mut size = 0;
        let parts = split_for_datagram(wire.clone(), eligible, |n| { size = n; true }).unwrap();
        let dgram = parts.datagram.unwrap();
        assert_eq!(size, dgram.len());
        assert_eq!(unpack(&dgram), [frames[0].clone(), frames[2].clone()]);
        assert_eq!(unpack(&parts.reliable.unwrap()), [frames[1].clone(), frames[3].clone()]);

        let ptr = wire.as_ptr();
        let fallback = split_for_datagram(wire, eligible, |_| false).unwrap();
        assert!(fallback.datagram.is_none());
        let original = fallback.reliable.unwrap();
        assert_eq!(original.as_ptr(), ptr);
        assert_eq!(unpack(&original), frames);
        let mut truncated = original;
        truncated.pop();
        assert!(split_for_datagram(truncated, eligible, |_| panic!("invalid packet")).is_err());
    }

    #[test]
    fn legacy_singletons_are_bare_and_uniform_traffic_reuses_the_original_allocation() {
        let mut legacy = b"ITB1\x02".to_vec();
        put_var_u32(&mut legacy, 130);
        legacy.extend_from_slice(&[1; 130]);
        legacy.extend_from_slice(&[2, 2, 3]);
        let parts = split_for_datagram(legacy, |s| s[0] == 1, |_| true).unwrap();
        assert_eq!(parts.reliable.unwrap(), [2, 3]);
        let motion = parts.datagram.unwrap();
        assert_eq!(motion, [1; 130]);
        let ptr = motion.as_ptr();
        let all = split_for_datagram(motion, |_| true, |_| true).unwrap();
        assert!(all.reliable.is_none());
        assert_eq!(all.datagram.as_ref().unwrap().as_ptr(), ptr);
        let single = vec![7];
        let ptr = single.as_ptr();
        let none = split_for_datagram(single, |_| false, |_| panic!("no probe")).unwrap();
        assert_eq!(none.reliable.as_ref().unwrap().as_ptr(), ptr);
    }

    #[test]
    fn itb2_bundle_header_dedup_and_iack_combined_ack_roundtrip_without_bloat() {
        let mut is_v3 = Vec::new();
        is_v3.extend_from_slice(b"IS\x03\x00");
        is_v3.extend_from_slice(&1001u64.to_le_bytes());
        is_v3.extend_from_slice(&12u64.to_le_bytes());
        is_v3.extend_from_slice(&[1, 50, 1, 0xC4, 0xA0, 0x80]); // 26B real IS\x03

        let mut ic_v9 = Vec::new();
        ic_v9.extend_from_slice(b"IC\x09\x02");
        ic_v9.extend_from_slice(&1001u64.to_le_bytes());
        ic_v9.extend_from_slice(&14u64.to_le_bytes());
        ic_v9.extend_from_slice(&13u64.to_le_bytes());
        ic_v9.extend_from_slice(&2500u64.to_le_bytes());
        ic_v9.extend_from_slice(&1u16.to_le_bytes());
        ic_v9.extend_from_slice(&1u16.to_le_bytes());
        ic_v9.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]); // 44B real IC\x09

        let f3 = b"NB01\x83\0\0\0\x60\x05\x00".as_slice();

        // Single non-stream frame passthrough adds 0 bytes:
        assert_eq!(encode_coalesced_or_single(&[f3]).unwrap(), f3);
        // Single IC\x09 frame automatically shrinks via ITB2 header compression:
        let solo_ic = encode_coalesced_or_single(&[ic_v9.as_slice()]).unwrap();
        assert!(solo_ic.len() < ic_v9.len());

        // Multi-frame bundle deduplicates stream_id and shrinks headers while unpacking bit-identically:
        let bundled =
            encode_coalesced_or_single(&[is_v3.as_slice(), ic_v9.as_slice(), f3]).unwrap();
        assert!(is_coalesced_bundle(&bundled));
        assert!(bundled.len() < is_v3.len() + ic_v9.len() + f3.len());
        let mut unpacked = Vec::new();
        visit_coalesced_subframes::<BundleError, _>(&bundled, |sub| {
            unpacked.push(sub.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(unpacked, vec![is_v3.clone(), ic_v9, f3.to_vec()]);

        // CombinedAck packs all 4 legacy channel ACKs into <= 16 bytes (100% backward compatible):
        let cack = CombinedAck {
            stream_id: 1001,
            motion_ia_seq: Some(45),
            combat_ca_seq: Some(12),
            component_iq_seq: Some(8),
            owner_ack: Some((1, 900, 33)),
            private_ib01_seq: None,
        };
        let encoded_ack = cack.encode().unwrap();
        assert!(encoded_ack.len() <= 16);
        assert_eq!(CombinedAck::decode(&encoded_ack).unwrap(), cack);

        // IB01 private delta coalesces with ITB2 shared-stream header compression + ACK_MASK_PRIVATE_IB01:
        let mut priv_frame = PrivateDeltaFrame::new(3, 1001, 27, 2, vec![0x11, 0x22, 0x33, 0x44]);
        priv_frame.flags = PRIVATE_FLAG_SNAPSHOT;
        let ib_raw = priv_frame.encode().unwrap();
        assert_eq!(PrivateDeltaFrame::decode(&ib_raw).unwrap(), priv_frame);
        let bundled_ib = encode_coalesced_or_single(&[is_v3.as_slice(), ib_raw.as_slice()]).unwrap();
        assert!(bundled_ib.len() < is_v3.len() + ib_raw.len());
        let mut unpacked_ib = Vec::new();
        visit_coalesced_subframes::<BundleError, _>(&bundled_ib, |sub| {
            unpacked_ib.push(sub.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(unpacked_ib[1], ib_raw);

        let cack_ib = CombinedAck {
            stream_id: 1001,
            private_ib01_seq: Some(27),
            ..CombinedAck::default()
        };
        let enc_ib_ack = cack_ib.encode().unwrap();
        assert_eq!(enc_ib_ack[4], ACK_MASK_PRIVATE_IB01);
        assert_eq!(CombinedAck::decode(&enc_ib_ack).unwrap(), cack_ib);
        assert_eq!(decode_private_ack(&cack_ib.ib_frame().unwrap()).unwrap(), (1001, 27));
    }
}
