use crate::{Result, State, catalog::bounded, rtc::Peer};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::{Arc, atomic::Ordering::Relaxed},
    time::Duration,
};
use tokio::time::{sleep, timeout};
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

#[derive(Deserialize)]
struct Partner {
    pair: String,
    dial: bool,
    serves: bool,
    kbps: Option<u32>,
    stripe: Option<u32>,
    #[serde(default)]
    slices: bool,
    #[serde(default)]
    receipts: bool,
}
#[derive(Deserialize)]
struct Signal {
    pair: String,
    #[serde(rename = "type")]
    kind: String,
    sdp: String,
}
#[derive(Deserialize)]
struct Reply {
    session: String,
    ticket: String,
    floor: u32,
    selection: Option<u8>,
    #[serde(default)]
    slices: bool,
    #[serde(default)]
    receipts: bool,
    peers: Vec<Partner>,
    signals: Vec<Signal>,
}

#[derive(Default)]
struct Exchange {
    session: Option<String>,
    selection: bool,
    slices: bool,
    receipts: bool,
    repair: bool,
    out: Vec<Value>,
    peer: u64,
    origin: u64,
}

async fn negotiate(peer: &Peer, msg: &Signal, out: &mut Vec<Value>) -> Result<()> {
    if msg.sdp.len() > 8192 || peer.pc.remote_description().await.is_some() {
        return Err("unexpected SDP".into());
    }
    match (peer.dial, msg.kind.as_str()) {
        (true, "answer") => {
            peer.pc
                .set_remote_description(RTCSessionDescription::answer(msg.sdp.clone())?)
                .await?
        }
        (false, "offer") => {
            let sdp = peer.description(Some(msg.sdp.clone())).await?;
            out.push(json!({"pair":peer.id,"type":"answer","sdp":sdp}));
        }
        _ => return Err("unexpected role".into()),
    }
    Ok(())
}

impl Exchange {
    async fn poll(
        &mut self,
        s: &Arc<State>,
        url: &Url,
        token: &str,
        stun: Option<&str>,
    ) -> Result<()> {
        let mut join = s.active() && !self.repair;
        let budget = s.rate();
        let existing = s.peers.lock().unwrap().clone();
        let mut results = Vec::new();
        for p in &existing {
            if !p.ready() && p.started.elapsed() > Duration::from_secs(15) {
                p.fail("fail");
            }
            if p.failed.load(Relaxed) && !self.selection {
                join = false
            }
            if let Some((kind, rate)) = p.report.lock().unwrap().take() {
                results.push(json!([p.id, kind, rate]));
            }
        }
        let peer = s.stats.peer.get();
        let origin = s.stats.origin.get();
        let map = s.map_ms.swap(0, Relaxed);
        let mut body =
            json!({"version":s.version,"join":join,"share":join && budget>0,"signals":self.out});
        if let Some(session) = &self.session {
            body["session"] = json!(session);
        }
        if self.slices && join {
            body["slices"] = json!(true);
            if self.receipts {
                body["receipts"] = json!(true);
            }
        }
        if self.selection && join {
            body["quality"] = json!({"budget":budget,"results":results});
        }
        if map > 0 || peer != self.peer || origin != self.origin {
            body["report"] = json!([
                (peer - self.peer).min(1 << 30),
                (origin - self.origin).min(1 << 30),
                map
            ]);
        }
        let mut request = s.http.post(url.clone());
        if join {
            let supply = if budget > 0 && s.catalog.has_pack() {
                "pack"
            } else {
                "auto"
            };
            request = request.header("X-Infinite-Supply", supply);
            if origin - self.origin >= 32768 {
                let rate = s.origin.lock().unwrap().measured(std::time::Instant::now());
                if rate > 0 {
                    request = request.header("X-Infinite-Origin-Kbps", rate);
                }
            }
        }
        if join && budget > 0 {
            request = request.header("X-Infinite-Stripes", "1");
        }
        let response = request
            .bearer_auth(token)
            .timeout(Duration::from_millis(2500))
            .json(&body)
            .send()
            .await?;
        if matches!(response.status().as_u16(), 401 | 403) {
            self.session = None;
        }
        let reply: Reply = serde_json::from_slice(&bounded(response, 64 * 1024).await?)?;
        if reply.peers.len() > 2
            || reply.signals.len() > 4
            || reply.session.len() > 64
            || reply.ticket.len() > 112
            || reply.floor > 100000
            || reply
                .peers
                .iter()
                .any(|p| p.pair.len() != 24 || !p.pair.bytes().all(|v| v.is_ascii_hexdigit()))
        {
            return Err("bad pairing reply".into());
        }
        self.session = Some(reply.session);
        self.repair = false;
        *s.ticket.lock().unwrap() = Some(reply.ticket);
        self.selection = reply.selection == Some(1);
        self.slices = reply.slices;
        self.receipts = reply.receipts;
        self.peer = peer;
        self.origin = origin;
        self.out.clear();
        s.floor.store(reply.floor, Relaxed);
        let mut keep = Vec::new();
        if join && s.active() {
            for remote in reply.peers {
                let p = if let Some(link) = existing.iter().find(|p| p.id == remote.pair) {
                    link.clone()
                } else {
                    let p = Peer::new(s, remote.pair, remote.dial, stun).await?;
                    if p.dial {
                        match p.description(None).await {
                            Ok(sdp) => self.out.push(json!({"pair":p.id,"type":"offer","sdp":sdp})),
                            Err(_) => p.fail("fail"),
                        }
                    }
                    p
                };
                p.slices.store(remote.slices, Relaxed);
                p.receipts.store(remote.receipts, Relaxed);
                p.stripe.store(remote.stripe.unwrap_or(u32::MAX), Relaxed);
                p.offered.store(
                    if remote.serves {
                        remote.kbps.unwrap_or(2048).min(8192)
                    } else {
                        0
                    },
                    Relaxed,
                );
                for sig in reply.signals.iter().filter(|m| m.pair == p.id) {
                    if negotiate(&p, sig, &mut self.out).await.is_err() {
                        p.fail("fail")
                    }
                }
                keep.push(p);
            }
        }
        for old in existing {
            if !keep.iter().any(|p| p.id == old.id) {
                old.fail("drop");
            }
        }
        *s.peers.lock().unwrap() = keep;
        Ok(())
    }
}

pub(crate) async fn run(s: Arc<State>, url: Url, token: String, stun: Option<String>) {
    let mut x = Exchange::default();
    while !s.stopped.load(Relaxed) {
        let reply = timeout(
            Duration::from_secs(8),
            x.poll(&s, &url, &token, stun.as_deref()),
        )
        .await;
        let wait = if !matches!(reply, Ok(Ok(()))) {
            *s.ticket.lock().unwrap() = None;
            s.floor.store(0, Relaxed);
            for p in s.peers.lock().unwrap().drain(..) {
                p.fail("drop");
            }
            // Reuse the short-lived session after transient network errors.
            // The original login token may have expired. Clear remote links
            // with one non-participating poll before negotiating again.
            x.repair = x.session.is_some();
            x.selection = false;
            x.slices = false;
            x.receipts = false;
            x.out.clear();
            5000
        } else if !x.out.is_empty() || s.peers.lock().unwrap().iter().any(|p| !p.ready()) {
            550
        } else if s.active() {
            2000
        } else {
            5000
        };
        sleep(Duration::from_millis(400)).await;
        tokio::select! {
            _=s.wake.notified()=>{},
            _=sleep(Duration::from_millis(wait-400))=>{}
        }
    }
}
