//! Live policy for the standalone resource origin. A lease lasts one HTTP
//! response, even when the proxy reuses a connection for a different player.
use super::*;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::{collections::HashMap, net::IpAddr, time::{SystemTime, UNIX_EPOCH}};

#[derive(Clone)]
pub(super) struct Policy {
    pub group: String,
    pub revision: String,
    pub floor: u32,
    key: [u8; 32],
    // A manual rate never expires. An automatic rate needs a live controller.
    until: Option<u64>,
}

fn hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N*2 || !s.is_ascii() { return None; }
    let mut bytes = [0; N];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i*2..i*2+2],16).ok()?;
    }
    Some(bytes)
}

impl Policy {
    pub fn parse(text: &str) -> Option<Self> {
        // Atomic JSON string written by the private fleet controller.
        let fields = text.trim().strip_prefix('"')?.strip_suffix('"')?.split(' ').collect::<Vec<_>>();
        let (group,revision,floor,secret,until) = match fields[..] {
            ["IEAS1",g,r,f,k] => (g,r,f,k,None),
            ["IEAS2",g,r,f,k,t] if t.bytes().all(|b|b.is_ascii_digit()) =>
                (g,r,f,k,Some(t.parse::<u64>().ok()?)),
            _ => return None,
        };
        hex::<6>(group)?;
        hex::<8>(revision)?;
        let floor: u32 = floor.parse().ok()?;
        if floor!=0 && !(256..=100_000).contains(&floor) { return None; }
        if until.is_some_and(|t| (t==0)!=(floor==0)) { return None; }
        Some(Self { group: group.into(), revision: revision.into(), floor, key: hex(secret)?, until })
    }

    pub(super) fn effective_at(&self, now:u64) -> u32 {
        match self.until {
            Some(t) if t<=now || t-now>60 => 0,
            _ => self.floor,
        }
    }

    fn effective(&self) -> u32 {
        self.effective_at(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs())
    }

    fn verify(&self, text: &str, now: u64) -> Option<[u8;16]> {
        if text.len()>112 {return None}
        let (body, sig)=text.rsplit_once('.')?;
        let (alias, expires)=body.split_once('.')?;
        let ttl=expires.parse::<u64>().ok()?.checked_sub(now)?;
        if !(1..=3600).contains(&ttl) {return None}
        let mut mac=Hmac::<Sha256>::new_from_slice(&self.key).ok()?;
        mac.update(body.as_bytes());
        mac.verify_slice(&hex::<32>(sig)?).ok()?;
        hex(alias)
    }
}

#[derive(Eq, PartialEq, Hash, Clone, Copy)]
pub(super) enum Player { Signed([u8;16]), Anonymous(IpAddr) }

#[derive(Default)]
pub(super) struct Allocation {
    pub policy: Option<Policy>,
    pub players: HashMap<Player, (usize, Arc<Clock>)>,
    pub sent: u64,
    pub idle_since: Option<Instant>,
}

pub(crate) struct Transfer<'a> {
    pub origin: &'a Delivery,
    player: Player,
    pub(super) clock: Arc<Clock>,
}

impl Delivery {
    pub fn begin(&self, req: &EdgeHttpRequest) -> Option<Transfer<'_>> {
        if req.method!="GET" || !req.path.starts_with("/assets/blocks/") {return None}
        let mut w=self.window.lock().unwrap();
        let p=w.allocation.policy.as_ref()?;
        let now=SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        let player=req.header("x-infinite-delivery").and_then(|v|p.verify(v,now)).map(Player::Signed)
            .unwrap_or_else(|| {
                // Only a managed loopback proxy may set the anonymous fallback.
                let ip=req.peer_addr.ip();
                let source=if ip.is_loopback() { req.header("x-infinite-source").and_then(|s|s.parse().ok()) } else { None };
                Player::Anonymous(source.unwrap_or(ip))
            });
        // A new wave after a drained queue may have an entirely different
        // share of the uplink. Probe within the configured global ceiling.
        if let Some(at) = w.allocation.idle_since.take() {
            if at.elapsed() >= OBSERVATION {
                // No block requests for a whole window. Restart as for the
                // first burst, retaining both per-user and global clocks.
                w.stats.target_kbps = self.ceiling;
                w.start = Instant::now();
                w.bytes_at_start = w.stats.sent_bytes;
                w.peak_active = 0;
                w.slow = 0;
                w.healthy = 0;
                w.last_rate = None;
                w.blocked.clear();
            }
        }
        let (n,clock)=w.allocation.players.entry(player).or_default();
        *n+=1;
        Some(Transfer { origin:self, player, clock:clock.clone() })
    }

    pub(super) fn report(&self) -> Response {
        let w=self.window.lock().unwrap();
        let a=&w.allocation;
        let Some(p)=&a.policy else {return Response::not_found()};
        Response::json(200,format!(
            r#"{{"group":"{}","revision":"{}","floor":{},"target":{},"active":{},"anonymous":{},"bytes":{},"totalBytes":{},"ceiling":{},"reductions":{}}}"#,
            p.group,p.revision,p.effective(),w.stats.target_kbps,a.players.len(),
            a.players.keys().filter(|k|matches!(k,Player::Anonymous(_))).count(),a.sent,w.stats.sent_bytes,self.ceiling,w.stats.reductions))
    }
}

impl Transfer<'_> {
    pub(super) fn rate(&self) -> u32 {
        let w=self.origin.window.lock().unwrap();
        let fair=(w.stats.target_kbps / w.allocation.players.len().max(1) as u32).max(1);
        match w.allocation.policy.as_ref().map_or(0,Policy::effective) {
            0=>fair,
            target=>fair.min(target),
        }
    }
    pub async fn grant(&self, limit: usize) -> usize {
        let n=self.clock.grant(limit,0,||self.rate()).await.0;
        self.origin.grant(n).await
    }
    pub fn sent(&self, n:usize, bulk:bool, waited:Duration) {
        self.origin.record(n,waited,bulk.then_some(self.player));
    }
}

impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        let mut w=self.origin.window.lock().unwrap();
        let entry=w.allocation.players.get_mut(&self.player).unwrap();
        entry.0-=1;
        if entry.0==0 { w.allocation.players.remove(&self.player); }
        if w.allocation.players.is_empty() { w.allocation.idle_since = Some(Instant::now()); }
    }
}
