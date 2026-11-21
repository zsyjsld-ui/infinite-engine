//! Immutable application-supplied collision asset. Private game data is not
//! bundled into the service or public repository.
use infinite_core::{CollisionMap,GridPosition};
use sha2::{Digest,Sha256};
use std::num::NonZeroU32;

pub struct MapAsset { pub map:CollisionMap, pub hash:[u8;32] }
impl MapAsset {
    pub fn decode(bytes:&[u8])->Result<Self,&'static str> {
        let mut asset = Self::decode_deferred_navigation(bytes)?;
        asset.map.prepare_navigation();
        Ok(asset)
    }

    /// Decode an `IMAP v1.3` or `IPACKMAP-V1:` collision asset without eagerly prebaking the
    /// `O(W * H * 8)` `navigation_edges` cache (`1 byte/cell`). Uncached pathfinding uses the
    /// exact same collision predicate, allowing 300+ resident dormant map shards to mount in
    /// milliseconds with minimal idle RAM; call `prepare_navigation()` if eager caching is desired.
    pub fn decode_deferred_navigation(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.starts_with(b"IPACKMAP-V1:") { return Self::decode_pack_geometry_inner(bytes, false); }
        if bytes.len()<32||&bytes[..4]!=b"IMAP"||bytes[4..8]!=[1,0,3,0] {return Err("map header");}
        let word=|at|u32::from_le_bytes(bytes[at..at+4].try_into().unwrap());
        let w=word(8);let h=word(12);let cells=u64::from(w)*u64::from(h);
        if cells==0||cells>1_048_576||bytes.len()!=32+(cells as usize+7)/8 {return Err("map length");}
        if cells%8!=0&&bytes[bytes.len()-1]>>(cells%8)!=0 {return Err("map padding");}
        let nz=|v|NonZeroU32::new(v).ok_or("map dimension");
        let mut map=CollisionMap::new_staggered_connected(GridPosition{x:word(24)as i32,y:word(28)as i32},nz(w)?,nz(h)?,nz(word(16))?,nz(word(20))?).map_err(|_|"map geometry")?;
        for i in 0..cells as usize {if bytes[32+i/8]&(1<<(i%8))!=0 {map.set_blocked(i as u32%w,i as u32/w,true).map_err(|_|"map cell")?;}}
        Ok(Self {map,hash:Sha256::digest(bytes).into()})
    }

    pub fn prepare_navigation(&mut self) {
        self.map.prepare_navigation();
    }

    // The canonical pack hash already authenticates this square-grid descriptor.
    fn decode_pack_geometry_inner(bytes: &[u8], prebake_nav: bool) -> Result<Self, &'static str> {
        let payload = &bytes[b"IPACKMAP-V1:".len()..];
        let end = payload.iter().position(|&b| b == 0).ok_or("pack map id")?;
        let data = &payload[end+1..];
        if data.len() < 16 { return Err("pack map header"); }
        let word = |at| u32::from_le_bytes(data[at..at+4].try_into().unwrap());
        let nz = |v| NonZeroU32::new(v).ok_or("pack map dimension");
        let (w,h,cell) = (word(0),word(4),word(8));
        if (data.len() - 16) as u64 != u64::from(word(12)) * 16 { return Err("pack map rectangles"); }
        let mut map = CollisionMap::new(GridPosition::default(), nz(w)?, nz(h)?, nz(cell)?).map_err(|_| "pack map geometry")?;
        for at in (16..data.len()).step_by(16) {
            let (x0,y0,x1,y1) = (word(at),word(at+4),word(at+8),word(at+12));
            if x0 > x1 || y0 > y1 || x1 >= w || y1 >= h { return Err("pack map bounds"); }
            for y in y0..=y1 { for x in x0..=x1 { map.set_blocked(x,y,true).map_err(|_| "pack map cell")?; } }
        }
        if prebake_nav {
            map.prepare_navigation();
        }
        Ok(Self {map, hash: Sha256::digest(bytes).into()})
    }
}
