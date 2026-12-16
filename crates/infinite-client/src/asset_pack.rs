//! Native installer and WebRTC adapter for the same public blocks as the web
//! client. Callers must supply the allowed IDs and lengths from a pinned
//! manifest, never from a peer. The host owns signaling, consent and pacing.
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom};

pub type BlockId = [u8; 32];
pub const BLOCK: usize = 512 * 1024;
pub const FRAME: usize = 16 * 1024;
/// Smaller frames are requested only from peers advertising support.
pub const SLICE: usize = 2 * 1024;
pub const LABEL: &str = "ie-blocks-1";

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid public asset block")
}

pub struct Pack<R> {
    reader: R,
    entries: HashMap<BlockId, (u64, usize)>,
}

impl<R: Read + Seek> Pack<R> {
    pub fn open(mut reader: R, allowed: &HashMap<BlockId, usize>) -> io::Result<Self> {
        let length = reader.seek(SeekFrom::End(0))?;
        reader.seek(SeekFrom::Start(0))?;
        let mut header = [0; 12];
        reader.read_exact(&mut header)?;
        let count = u32::from_le_bytes(header[8..].try_into().unwrap());
        let mut offset = 12 + u64::from(count) * 36;
        if &header[..8] != b"IEPACK1\n" || !(1..=65536).contains(&count) || offset > length {
            return Err(invalid());
        }
        let mut entries = HashMap::new();
        let mut seen = HashSet::new();
        for _ in 0..count {
            let mut id = [0; 32];
            let mut size = [0; 4];
            reader.read_exact(&mut id)?;
            reader.read_exact(&mut size)?;
            let size = u32::from_le_bytes(size) as usize;
            if !(1..=BLOCK).contains(&size) || !seen.insert(id) {
                return Err(invalid());
            }
            if allowed.get(&id) == Some(&size) {
                entries.insert(id, (offset, size));
            }
            offset += size as u64;
        }
        if offset != length || entries.is_empty() {
            return Err(invalid());
        }
        Ok(Self { reader, entries })
    }

    /// A missing or invalid block can be fetched separately. This method
    /// never initiates a network operation in response to another player.
    pub fn read(&mut self, id: &BlockId) -> io::Result<Option<Vec<u8>>> {
        let Some(&(offset, size)) = self.entries.get(id) else { return Ok(None) };
        self.reader.seek(SeekFrom::Start(offset))?;
        let mut bytes = vec![0; size];
        self.reader.read_exact(&mut bytes)?;
        if Sha256::digest(&bytes)[..] != id[..] {
            return Err(invalid());
        }
        Ok(Some(bytes))
    }

    /// Reply with the verified bytes split into FRAME-sized binary messages
    /// or send the text "miss". Only one request per direction may be active.
    pub fn serve(&mut self, request: &str) -> io::Result<Option<Vec<u8>>> {
        let value = request.strip_prefix("get ").or_else(|| request.strip_prefix("get2 ")).or_else(|| request.strip_prefix("get3 ")).ok_or_else(invalid)?;
        if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        let mut key = [0; 32];
        for (i, b) in key.iter_mut().enumerate() {
            *b = u8::from_str_radix(&value[i*2..i*2+2], 16).map_err(|_| invalid())?;
        }
        self.read(&key)
    }
}

/// One inbound response on an ordered reliable data channel. Discard the
/// receiver and close the channel on invalid data or timeout.
pub struct Receiver {
    id: BlockId,
    size: usize,
    frame: usize,
    bytes: Vec<u8>,
}

impl Receiver {
    pub fn new(id: BlockId, size: usize) -> io::Result<Self> {
        if !(1..=BLOCK).contains(&size) { return Err(invalid()); }
        Ok(Self { id, size, frame: FRAME, bytes: Vec::with_capacity(size) })
    }

    pub fn sliced(id: BlockId, size: usize) -> io::Result<Self> {
        let mut receiver = Self::new(id, size)?;
        receiver.frame = SLICE;
        Ok(receiver)
    }

    /// Only after mutual receipt negotiation. The host sends ordered
    /// progress for each complete 8 KiB interval before the final slice.
    pub fn request_with_receipts(&self) -> String {
        self.request().replacen("get2 ", "get3 ", 1)
    }
    pub fn request(&self) -> String {
        use std::fmt::Write;
        let mut line = String::from(if self.frame == SLICE { "get2 " } else { "get " });
        for byte in self.id { write!(&mut line, "{byte:02x}").unwrap(); }
        line
    }

    /// Quarantined bytes for HTTP range repair only. Never use or share
    /// these bytes until the reassembled block passes its full digest check.
    pub fn into_unverified_prefix(self) -> Option<Vec<u8>> {
        (self.bytes.len() >= SLICE && self.bytes.len() < self.size).then_some(self.bytes)
    }

    pub fn push(&mut self, frame: &[u8]) -> io::Result<Option<Vec<u8>>> {
        if self.size == 0 || frame.len() != (self.size-self.bytes.len()).min(self.frame) {
            return Err(invalid());
        }
        self.bytes.extend_from_slice(frame);
        if self.bytes.len() != self.size { return Ok(None); }
        self.size = 0;
        if Sha256::digest(&self.bytes)[..] != self.id[..] { return Err(invalid()); }
        Ok(Some(std::mem::take(&mut self.bytes)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn sliced_transfer_has_a_fixed_frame_size_and_only_incomplete_prefixes_are_repairable() {
        let bytes = vec![9; SLICE + 13];
        let id = Sha256::digest(&bytes).into();
        let make = || Receiver::sliced(id, bytes.len()).unwrap();
        let mut rx = make();
        assert!(rx.request().starts_with("get2 "));
        assert!(rx.request_with_receipts().starts_with("get3 "));
        assert!(rx.push(&bytes[0..1]).is_err());
        assert!(rx.push(&bytes[..SLICE]).unwrap().is_none());
        assert_eq!(rx.into_unverified_prefix().unwrap(), bytes[..SLICE]);
        let mut rx = make();
        rx.push(&bytes[..SLICE]).unwrap();
        assert!(rx.push(&[0; 13]).is_err());
        assert!(rx.into_unverified_prefix().is_none());
        assert!(Receiver::new(id, bytes.len()).unwrap().push(&bytes[..SLICE]).is_err());
    }

    #[test]
    fn only_allowlisted_content_can_cross_the_channel() {
        let data = vec![7; FRAME+19];
        let size = data.len();
        let id: BlockId = Sha256::digest(&data).into();
        let mut file = b"IEPACK1\n".to_vec();
        file.extend(1u32.to_le_bytes());
        file.extend(id);
        file.extend((size as u32).to_le_bytes());
        file.extend(&data);
        let allow = HashMap::from([(id, size)]);
        assert!(Pack::open(Cursor::new(&file),&HashMap::new()).is_err());
        let mut pack = Pack::open(Cursor::new(&file),&allow).unwrap();
        let mut rx = Receiver::new(id,size).unwrap();
        let bytes = pack.serve(&rx.request()).unwrap().unwrap();
        assert_eq!(rx.request_with_receipts(),rx.request());
        let measured = Receiver::sliced(id,size).unwrap().request_with_receipts();
        assert_eq!(pack.serve(&measured).unwrap().unwrap(),bytes);
        assert!(pack.serve("get /local/file").is_err());
        assert!(pack.read(&[0;32]).unwrap().is_none());
        let mut frames = bytes.chunks(FRAME);
        assert!(rx.push(frames.next().unwrap()).unwrap().is_none());
        assert_eq!(rx.push(frames.next().unwrap()).unwrap(),Some(data));
        assert!(rx.push(&[]).is_err());
        *file.last_mut().unwrap() ^= 1;
        assert!(Pack::open(Cursor::new(file),&allow).unwrap().read(&id).is_err());
        assert!(Receiver::new(id,1).unwrap().push(&[1]).is_err());
        assert!(Receiver::new(id,1).unwrap().push(&[1,2]).is_err());
    }
}
