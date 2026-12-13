//! Lossless ITB2 v2 record coding. History is local to one subframe.
//! Reject unknown layouts on encode so the caller can use v1 or raw bytes.
//! This only rebuilds bytes. The channel decoder still validates semantics.
use super::{BundleError, SliceReader, put_var_u32};
use BundleError::Malformed;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
pub(super) enum Layout {
    Combat(usize, usize),
    Components(usize),
}

pub(super) fn layout(tag: u8, version: u8, counts: &[u8]) -> Option<Layout> {
    let a = u16::from_le_bytes([counts[0], counts[1]]) as usize;
    let b = u16::from_le_bytes([counts[2], counts[3]]) as usize;
    match (tag, version) {
        (2 | 3, 3 | 6..=9) => Some(Layout::Combat(a, b)),
        (4, 2) if b == 0 => Some(Layout::Components(a)),
        _ => None,
    }
}

type Result<T> = std::result::Result<T, BundleError>;

impl SliceReader<'_> {
    // Never shorten a noncanonical field during a byte-exact rewrite.
    fn number(&mut self) -> Result<u32> {
        let start = self.at;
        let n = self.var_u32()?;
        if self.at > start + 1 && self.b[self.at - 1] == 0 { return Err(Malformed); }
        Ok(n)
    }

    fn transfer(&mut self, out: &mut Vec<u8>) -> Result<()> {
        let start = self.at;
        self.var_u64()?;
        out.extend_from_slice(&self.b[start..self.at]);
        Ok(())
    }
}

// Values 128..254 often take two bytes on the original wire. Keep the
// entire u32 range with an escape, including the marker itself.
fn short(out: &mut Vec<u8>, n: u32) {
    if n < 255 { out.push(n as u8); }
    else { out.push(255); put_var_u32(out, n); }
}

fn read_short(r: &mut SliceReader<'_>) -> Result<u32> {
    match r.byte()? {
        255 => r.number(),
        n => Ok(n.into()),
    }
}

// A batched start with the same event time (tag 4) carries exactly these
// five fields. A reference replaces its bytes, never the event itself.
#[derive(Default)]
struct Windups {
    index: u32,
    len: usize,
    rows: [[u32; 5]; 32],
}

impl Windups {
    fn advance(&mut self, delta: u32) -> Result<()> {
        self.index = self.index.checked_add(delta).ok_or(Malformed)?;
        Ok(())
    }

    fn remember(&mut self, gen_a: u32, target: u32, gen_b: u32, duration: u32) {
        if self.len < self.rows.len() {
            self.rows[self.len] = [self.index, gen_a, target, gen_b, duration];
            self.len += 1;
        }
    }
}

fn state(r: &mut SliceReader<'_>, out: &mut Vec<u8>, starts: &mut Windups) -> Result<()> {
    let delta = r.number()?;
    starts.advance(delta)?;
    let generation = r.number()?;
    let mask = r.byte()?;
    if !matches!(mask, 1 | 4 | 5) { return Err(Malformed); }
    // Low nibble: small index delta on generation zero, or explicit key.
    // Bits 4..6: HP present, windup cleared or set. Bit 7: common age.
    let at = out.len();
    let key = if generation == 0 && delta < 16 { delta as u8 } else { 0 };
    out.push(key | ((mask & 1) << 4));
    if key == 0 {
        put_var_u32(out, delta);
        put_var_u32(out, generation);
    }
    if mask & 1 != 0 { r.transfer(out)?; }
    if mask & 4 != 0 {
        match r.byte()? {
            0 => out[at] |= 32,
            1 => {
                out[at] |= 64;
                let index = r.number()?;
                let gen_b = r.number()?;
                if gen_b == 0 && index < 255 {
                    out.push(index as u8);
                } else {
                    out.push(255);
                    put_var_u32(out, index);
                    put_var_u32(out, gen_b);
                }
                let age = r.number()?;
                if age == 50 { out[at] |= 128; } else { put_var_u32(out, age); }
                let duration = r.number()?;
                short(out, duration);
                starts.remember(generation, index, gen_b, duration);
            }
            _ => return Err(Malformed),
        }
    }
    Ok(())
}

fn expand_state(r: &mut SliceReader<'_>, out: &mut Vec<u8>, starts: &mut Windups) -> Result<()> {
    let code = r.byte()?;
    let (delta, gen_a) = if code & 15 == 0 {
        (r.number()?, r.number()?)
    } else {
        (u32::from(code & 15), 0)
    };
    starts.advance(delta)?;
    put_var_u32(out, delta);
    put_var_u32(out, gen_a);
    let hp = (code >> 4) & 1;
    let action = (code >> 5) & 3;
    if action == 3 || (action != 2 && code >= 128) || (action == 0 && hp == 0) {
        return Err(Malformed);
    }
    out.push(hp | if action == 0 { 0 } else { 4 });
    if hp != 0 { r.transfer(out)?; }
    if action != 0 { out.push(action - 1); }
    if action == 2 {
        let (target, gen_b) = match r.byte()? {
            255 => (r.number()?, r.number()?),
            n => (u32::from(n), 0),
        };
        put_var_u32(out, target);
        put_var_u32(out, gen_b);
        if code >= 128 { out.push(50); } else { r.transfer(out)?; }
        let duration = read_short(r)?;
        put_var_u32(out, duration);
        starts.remember(gen_a, target, gen_b, duration);
    }
    Ok(())
}

// Keep the event tag and order. A small signed target offset avoids
// repeating two generation fields. Arbitrary pairs retain their full IDs.
fn event(r: &mut SliceReader<'_>, out: &mut Vec<u8>, starts: &Windups) -> Result<()> {
    let tag = r.byte()?;
    if !matches!(tag, 0..=2 | 4..=6) { return Err(Malformed); }
    let at = out.len();
    out.push(tag);
    if tag & 4 == 0 { r.transfer(out)?; }
    let source = r.number()?;
    let gen_a = r.number()?;
    let target = r.number()?;
    let gen_b = r.number()?;
    let value = r.number()?;
    if tag == 4 {
        let fields = [source, gen_a, target, gen_b, value];
        if let Some(i) = starts.rows[..starts.len].iter().position(|row| row == &fields) {
            out[at] = ((i as u8) << 3) | 7;
            return Ok(());
        }
    }
    put_var_u32(out, source);
    let offset = i64::from(target) - i64::from(source);
    if gen_a == 0 && gen_b == 0 && (-15..=15).contains(&offset) {
        out[at] |= ((offset + 16) as u8) << 3;
    } else {
        put_var_u32(out, gen_a);
        put_var_u32(out, target);
        put_var_u32(out, gen_b);
    }
    short(out, value);
    if tag & 3 == 2 { r.transfer(out)?; }
    Ok(())
}

fn expand_event(r: &mut SliceReader<'_>, out: &mut Vec<u8>, starts: &Windups) -> Result<()> {
    let code = r.byte()?;
    if code & 7 == 7 {
        let row = starts.rows[..starts.len].get(usize::from(code >> 3)).ok_or(Malformed)?;
        out.push(4);
        for &v in row { put_var_u32(out, v); }
        return Ok(());
    }
    if code & 3 == 3 { return Err(Malformed); }
    out.push(code & 7);
    if code & 4 == 0 { r.transfer(out)?; }
    let source = r.number()?;
    put_var_u32(out, source);
    if code >> 3 == 0 {
        for _ in 0..3 { r.transfer(out)?; }
    } else {
        let target = source.checked_add_signed(i32::from(code >> 3) - 16).ok_or(Malformed)?;
        out.push(0);
        put_var_u32(out, target);
        out.push(0);
    }
    put_var_u32(out, read_short(r)?);
    if code & 3 == 2 { r.transfer(out)?; }
    Ok(())
}

// IP v2 rows with the same operation often change just a few columns.
// One previous row per operation, plus its last changed-byte mask.
#[derive(Clone, Copy, Default)]
struct Row {
    start: usize,
    len: usize,
    changes: u32,
}

fn component(r: &mut SliceReader<'_>, out: &mut Vec<u8>, rows: &mut [Row; 3]) -> Result<()> {
    let start = r.at;
    r.var_u32()?;
    r.var_u32()?;
    r.byte()?;
    r.var_u32()?;
    let op = r.byte()?;
    let row = rows.get_mut(op as usize).ok_or(Malformed)?;
    if op != 0 {
        let fields = r.take(7)?;
        let set = u16::from_le_bytes([fields[1], fields[2]]);
        for _ in 0..set.count_ones() { r.var_u32()?; }
    }
    let data = &r.b[start..r.at];
    let n = data.len();
    if n > 32 { return Err(Malformed); }
    let mut changes = 0u32;
    if n == row.len {
        for (i, &byte) in data.iter().enumerate() {
            changes |= u32::from(byte != r.b[row.start + i]) << i;
        }
    }
    let repeat = changes == row.changes;
    let cost = changes.count_ones() as usize + if repeat { 0 } else { n.div_ceil(8) };
    if n != row.len || cost >= n {
        out.push((op << 6) | (n as u8 - 1));
        out.extend_from_slice(data);
        changes = 0;
    } else {
        out.push((op << 6) | 32 | u8::from(repeat));
        if !repeat { out.extend_from_slice(&changes.to_le_bytes()[..n.div_ceil(8)]); }
        let mut bits = changes;
        while bits != 0 {
            out.push(data[bits.trailing_zeros() as usize]);
            bits &= bits - 1;
        }
    }
    *row = Row { start, len: n, changes };
    Ok(())
}

fn expand_component(r: &mut SliceReader<'_>, out: &mut Vec<u8>, rows: &mut [Row; 3]) -> Result<()> {
    let code = r.byte()?;
    let row = rows.get_mut((code >> 6) as usize).ok_or(Malformed)?;
    let start = out.len();
    match code & 63 {
        n @ 4..=31 => {
            row.len = usize::from(n) + 1;
            row.changes = 0;
            out.extend_from_slice(r.take(row.len)?);
        }
        mode @ 32..=33 if row.len != 0 => {
            if mode == 32 {
                let mut mask = [0; 4];
                let n = row.len.div_ceil(8);
                mask[..n].copy_from_slice(r.take(n)?);
                row.changes = u32::from_le_bytes(mask);
                if row.len < 32 && row.changes >> row.len != 0 { return Err(Malformed); }
            }
            out.extend_from_within(row.start..row.start + row.len);
            let mut bits = row.changes;
            while bits != 0 {
                out[start + bits.trailing_zeros() as usize] = r.byte()?;
                bits &= bits - 1;
            }
        }
        _ => return Err(Malformed),
    }
    row.start = start;
    Ok(())
}

pub(super) fn encode(layout: Layout, body: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let mut r = SliceReader { b: body, at: 0 };
    match layout {
        Layout::Combat(states, events) => {
            let mut starts = Windups::default();
            r.transfer(out)?;
            for _ in 0..states { state(&mut r, out, &mut starts)?; }
            for _ in 0..events { event(&mut r, out, &starts)?; }
        }
        Layout::Components(n) => {
            let mut rows = [Row::default(); 3];
            for _ in 0..n { component(&mut r, out, &mut rows)?; }
        }
    }
    if r.at != body.len() { return Err(Malformed); }
    Ok(())
}

pub(super) fn decode(layout: Layout, body: &[u8], out: &mut Vec<u8>, raw: usize) -> Result<()> {
    let mut r = SliceReader { b: body, at: 0 };
    match layout {
        Layout::Combat(states, events) => {
            let mut starts = Windups::default();
            r.transfer(out)?;
            for _ in 0..states {
                if out.len() >= raw { return Err(Malformed); }
                expand_state(&mut r, out, &mut starts)?;
            }
            for _ in 0..events {
                if out.len() >= raw { return Err(Malformed); }
                expand_event(&mut r, out, &starts)?;
            }
        }
        Layout::Components(n) => {
            let mut rows = [Row::default(); 3];
            for _ in 0..n {
                if out.len() >= raw { return Err(Malformed); }
                expand_component(&mut r, out, &mut rows)?;
            }
        }
    }
    if r.at != body.len() || out.len() != raw { return Err(Malformed); }
    Ok(())
}
