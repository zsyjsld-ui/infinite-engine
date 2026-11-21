//! `IM\x01` compact varint binary wire codec for dynamic `CollisionMap` cell mutations
//! (`2x2` War3 TD tower builds/sales, destructible siege gates, dynamic bridges).
//! Pure byte codec — WASM-compatible, `#![forbid(unsafe_code)]`, zero sockets or clocks.

pub const MAP_DELTA_MAGIC: [u8; 4] = *b"IM\x01\0";
pub const MAX_MAP_DELTA_CELLS: usize = 16_384;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapCellDelta {
    pub cell_x: u32,
    pub cell_y: u32,
    pub blocked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicMapDeltaWire {
    pub geometry_epoch: u64,
    pub map_width: u32,
    pub changes: Vec<MapCellDelta>,
}

#[inline]
fn put_var_u64(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn read_var_u64(bytes: &[u8], at: &mut usize) -> Result<u64, &'static str> {
    let mut out = 0u64;
    let mut shift = 0u32;
    for _ in 0..10 {
        let b = *bytes.get(*at).ok_or("map delta eof")?;
        *at += 1;
        if shift == 63 && b > 1 {
            return Err("map delta varint overflow");
        }
        out |= u64::from(b & 0x7F) << shift;
        if (b & 0x80) == 0 {
            return Ok(out);
        }
        shift += 7;
    }
    Err("map delta varint")
}

/// Encode a batch of `(cell_x, cell_y, blocked)` flips into a compact `IM\x01` frame.
/// A `2x2` War3 TD tower (`4` cells) on a `32x32` map encodes in **`15` bytes**!
pub fn encode_map_delta(
    geometry_epoch: u64,
    map_width: u32,
    changes: &[(u32, u32, bool)],
) -> Result<Vec<u8>, &'static str> {
    if map_width == 0 || changes.is_empty() || changes.len() > MAX_MAP_DELTA_CELLS {
        return Err("map delta bounds");
    }
    let mut out = Vec::with_capacity(8 + changes.len() * 2);
    out.extend_from_slice(&MAP_DELTA_MAGIC);
    put_var_u64(&mut out, geometry_epoch);
    put_var_u64(&mut out, u64::from(map_width));
    put_var_u64(&mut out, changes.len() as u64);
    for &(cx, cy, blocked) in changes {
        if cx >= map_width {
            return Err("map delta x out of bounds");
        }
        let linear = u64::from(cy)
            .checked_mul(u64::from(map_width))
            .and_then(|r| r.checked_add(u64::from(cx)))
            .ok_or("map delta linear overflow")?;
        let packed = (linear << 1) | u64::from(blocked);
        put_var_u64(&mut out, packed);
    }
    Ok(out)
}

pub fn decode_map_delta(bytes: &[u8]) -> Result<DynamicMapDeltaWire, &'static str> {
    if bytes.len() < 7 || bytes[..4] != MAP_DELTA_MAGIC {
        return Err("map delta header");
    }
    let mut at = 4usize;
    let geometry_epoch = read_var_u64(bytes, &mut at)?;
    let map_width = u32::try_from(read_var_u64(bytes, &mut at)?).map_err(|_| "map delta width")?;
    let count = usize::try_from(read_var_u64(bytes, &mut at)?).map_err(|_| "map delta count")?;
    if map_width == 0 || count == 0 || count > MAX_MAP_DELTA_CELLS {
        return Err("map delta bounds");
    }
    let mut changes = Vec::with_capacity(count);
    for _ in 0..count {
        let packed = read_var_u64(bytes, &mut at)?;
        let blocked = (packed & 1) != 0;
        let linear = packed >> 1;
        let cell_x = (linear % u64::from(map_width)) as u32;
        let cell_y = u32::try_from(linear / u64::from(map_width)).map_err(|_| "map delta y")?;
        changes.push(MapCellDelta {
            cell_x,
            cell_y,
            blocked,
        });
    }
    if at != bytes.len() {
        return Err("map delta trailing");
    }
    Ok(DynamicMapDeltaWire {
        geometry_epoch,
        map_width,
        changes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn war3_2x2_tower_encodes_in_15_bytes_and_roundtrips() {
        let changes = [(6, 6, true), (7, 6, true), (6, 7, true), (7, 7, true)];
        let encoded = encode_map_delta(2, 32, &changes).unwrap();
        assert_eq!(encoded.len(), 15);
        let decoded = decode_map_delta(&encoded).unwrap();
        assert_eq!(decoded.geometry_epoch, 2);
        assert_eq!(decoded.map_width, 32);
        assert_eq!(decoded.changes.len(), 4);
        assert_eq!(
            (decoded.changes[3].cell_x, decoded.changes[3].cell_y, decoded.changes[3].blocked),
            (7, 7, true)
        );
    }
}
