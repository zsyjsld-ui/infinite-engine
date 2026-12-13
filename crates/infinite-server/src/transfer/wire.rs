//! Bounded one-request/one-reply frames. The authenticated header includes
//! direction, link and length. Nonces change on each attempt. The delivery
//! digest covers the stable plaintext, including the original transaction.
use super::*;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::{Aead, Payload}};
use sha2::{Digest,Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};

const DATA: [u8;4] = *b"ITD1";
const REPLY: [u8;4] = *b"ITA1";
const HEADER: usize = 26;
const PREFIX: usize = 72; // source, target, sequence, fingerprint or digest
const TAG: usize = 16;

fn digest(link: u64, bytes: &[u8]) -> [u8;32] {
    Sha256::new().chain_update(DATA).chain_update(link.to_le_bytes()).chain_update(bytes).finalize().into()
}

fn seal(link: &Link, kind: [u8;4], data: &[u8]) -> Result<Vec<u8>,Error> {
    let mut frame = Vec::with_capacity(HEADER+data.len()+TAG);
    frame.extend(kind);
    frame.extend(link.id.to_le_bytes());
    frame.extend(((data.len()+TAG) as u16).to_le_bytes());
    let mut nonce = [0u8;12];
    getrandom::fill(&mut nonce).map_err(|_| Error::Unavailable)?;
    frame.extend(nonce);
    let cipher = Aes256Gcm::new((&link.key).into());
    let bytes = cipher.encrypt(Nonce::from_slice(&nonce), Payload { msg:data, aad:&frame })
        .map_err(|_| Error::Authentication)?;
    frame.extend(bytes);
    Ok(frame)
}

pub(super) struct Frame {
    header: [u8;HEADER],
    bytes: Vec<u8>,
}

impl Frame {
    pub async fn read(input: &mut (impl AsyncRead + Unpin)) -> Result<Self,Error> {
        let mut header = [0;HEADER];
        input.read_exact(&mut header).await.map_err(|_| Error::Unavailable)?;
        let size = usize::from(u16::from_le_bytes([header[12],header[13]]));
        if !(PREFIX+1+TAG..=PREFIX+MAX_BODY+TAG).contains(&size) { return Err(Error::Authentication); }
        let mut bytes = vec![0;size];
        input.read_exact(&mut bytes).await.map_err(|_| Error::Unavailable)?;
        Ok(Self { header,bytes })
    }

    pub fn id(&self) -> u64 { u64::from_le_bytes(self.header[4..12].try_into().unwrap()) }

    fn open(&self, link: &Link, kind: [u8;4]) -> Result<Vec<u8>,Error> {
        if self.header[..4] != kind || self.id() != link.id { return Err(Error::Authentication); }
        let cipher = Aes256Gcm::new((&link.key).into());
        cipher.decrypt(Nonce::from_slice(&self.header[14..]), Payload { msg:&self.bytes, aad:&self.header })
            .map_err(|_| Error::Authentication)
    }

    pub fn delivery(&self, local: History, link: &Link) -> Result<(Delivery,[u8;32]),Error> {
        let plain = self.open(link, DATA)?;
        let sequence = u64::from_le_bytes(plain[32..40].try_into().unwrap());
        if plain[..16] != link.remote || plain[16..32] != local || sequence == 0 {
            return Err(Error::Authentication);
        }
        let delivery = Delivery { source:link.remote, operation:Operation { stream:link.id, sequence },
            body:plain[PREFIX..].into() };
        Ok((delivery,digest(link.id,&plain)))
    }
}

pub(super) struct Message {
    plain: Vec<u8>,
    pub digest: [u8;32],
    pub sequence: u64,
}

impl Message {
    pub fn new(local: History, link: &Link, sent: &Receipt) -> Result<Self,Error> {
        if sent.result.len() <= 16 || !sent.result.starts_with(&link.remote) {
            return Err(Error::InconsistentHistory);
        }
        let sequence = sent.operation.sequence;
        let mut plain = local.to_vec();
        plain.extend(link.remote);
        plain.extend(sequence.to_le_bytes());
        plain.extend(sent.fingerprint);
        plain.extend_from_slice(&sent.result[16..]);
        Ok(Self { digest:digest(link.id,&plain),sequence,plain })
    }

    pub fn encode(&self, link: &Link) -> Result<Vec<u8>,Error> { seal(link,DATA,&self.plain) }

    pub fn verify(&self, link: &Link, reply: Frame) -> Result<u64,Error> {
        let plain = reply.open(link, REPLY)?;
        if plain.len() != PREFIX+8 || plain[..40] != self.plain[..40] || plain[40..PREFIX] != self.digest {
            return Err(Error::Authentication);
        }
        let revision = u64::from_le_bytes(plain[PREFIX..].try_into().unwrap());
        // Zero is an authenticated refusal, never a committed revision.
        if revision == 0 { return Err(Error::Rejected); }
        Ok(revision)
    }
}

pub(super) fn reply(local: History, link: &Link, sequence: u64, digest: [u8;32], revision: u64)
    -> Result<Vec<u8>,Error>
{
    let mut plain = link.remote.to_vec();
    plain.extend(local);
    plain.extend(sequence.to_le_bytes());
    plain.extend(digest);
    plain.extend(revision.to_le_bytes());
    seal(link,REPLY,&plain)
}
