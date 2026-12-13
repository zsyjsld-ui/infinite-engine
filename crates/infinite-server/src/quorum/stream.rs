//! A large authenticated transfer is a sequence of bounded AEAD records.
//! Only a final, separate commit request can hand a staged upload to the
//! voter. Neither a progress acknowledgement nor a resume cursor is a vote.
use super::*;
use tokio::{net::TcpStream, time::Instant};
mod flow;
mod client;
mod server;
pub(super) use flow::Flow;
pub(super) use client::{pull, push};
pub(super) use server::{serve, Station};

pub(super) const PULL: u8 = 10;
pub(super) const PUSH: u8 = 11;
const BEGIN: u8 = 5;
const FRAME: usize = 32 * 1024;
const WINDOW: usize = 128 * 1024;
const IDLE: Duration = Duration::from_secs(10);
const ATTEMPTS: u32 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Descriptor {
    kind: u8,
    size: usize,
    hash: [u8; 32],
}

impl Descriptor {
    fn parse(raw: &[u8]) -> Result<Self, Error> {
        if raw.len() != 37 { return Err(Error::Transport); }
        let size = u32::from_le_bytes(raw[1..5].try_into().unwrap()) as usize;
        if !(WINDOW..=replica::IMAGE_LIMIT).contains(&size) { return Err(Error::Transport); }
        Ok(Self { kind: raw[0], size, hash: raw[5..].try_into().unwrap() })
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = vec![self.kind];
        bytes.extend((self.size as u32).to_le_bytes());
        bytes.extend(self.hash);
        bytes
    }

    fn new(kind: u8, bytes: &[u8]) -> Self {
        Self { kind, size: bytes.len(), hash: Sha256::digest(bytes).into() }
    }
}

struct Receiver {
    desc: Descriptor,
    bytes: Vec<u8>,
    hash: Sha256,
}

impl Receiver {
    fn new(desc: Descriptor) -> Self {
        Self { desc, bytes: Vec::with_capacity(desc.size), hash: Sha256::new() }
    }

    fn complete(&self) -> bool {
        self.bytes.len() == self.desc.size && self.hash.clone().finalize()[..] == self.desc.hash
    }
}

struct Channel {
    socket: TcpStream,
    key: [u8; 32],
    aad: Vec<u8>,
}

impl Channel {
    // The original challenge and request nonce are unique per connection.
    // Separate domains prevent reflecting an ACK as data or a commit.
    fn context(&self, stage: u8, offset: usize) -> Vec<u8> {
        let mut out = self.aad.clone();
        out.push(stage);
        out.extend((offset as u32).to_le_bytes());
        out
    }

    async fn put(&mut self, stage: u8, pos: usize, bytes: &[u8]) -> Result<(), Error> {
        let aad = self.context(stage, pos);
        let mut frame = Vec::with_capacity(bytes.len() + 16);
        frame.extend_from_slice(bytes);
        timeout(IDLE, wire::write(&mut self.socket, &self.key, &aad, frame))
            .await.map_err(|_| Error::Transport)??;
        Ok(())
    }

    async fn get(&mut self, stage: u8, pos: usize, max: usize) -> Result<Vec<u8>, Error> {
        let aad = self.context(stage, pos);
        let (_, bytes) = wire::read(&mut self.socket, &self.key, &aad, max, IDLE).await?;
        Ok(bytes)
    }

    async fn transmit(&mut self, data: &[u8], mut pos: usize, flow: &Flow, repair: bool)
        -> Result<(), Error>
    {
        while pos < data.len() {
            let start = pos;
            let end = (start + WINDOW).min(data.len());
            let mut wire_wait = Duration::ZERO;
            let mut rate = u32::MAX;
            while pos < end {
                let (n, kbps) = flow.grant(end - pos, repair).await;
                rate = rate.min(kbps);
                let at = Instant::now();
                self.put(b'D', pos, &data[pos..pos+n]).await?;
                wire_wait += at.elapsed();
                pos += n;
            }
            let at = Instant::now();
            self.get(b'A', pos, 0).await?;
            flow.feedback(pos - start, rate, wire_wait + at.elapsed());
        }
        Ok(())
    }

    async fn receive(&mut self, rx: &mut Receiver, current: impl Fn() -> bool) -> Result<(), Error> {
        while rx.bytes.len() < rx.desc.size {
            let end = (rx.bytes.len() + WINDOW).min(rx.desc.size);
            while rx.bytes.len() < end {
                let pos = rx.bytes.len();
                let data = self.get(b'D', pos, FRAME.min(end - pos)).await?;
                if !current() { return Err(Error::NoMajority); }
                rx.hash.update(&data);
                rx.bytes.extend_from_slice(&data);
            }
            if end == rx.desc.size && !rx.complete() { return Err(Error::Transport); }
            self.put(b'A', end, &[]).await?;
        }
        if !rx.complete() { return Err(Error::Transport); }
        Ok(())
    }
}
