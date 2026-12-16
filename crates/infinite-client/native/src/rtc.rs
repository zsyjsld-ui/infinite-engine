use crate::{
    Result, State,
    catalog::hash,
    guard::{RECEIPT_BYTES, UploadWindow},
    policy::{Progress, slower},
};
use infinite_client::asset_pack::{BlockId, FRAME, LABEL, Receiver, SLICE};
use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::oneshot,
    time::{sleep, timeout},
};
use webrtc::{
    api::{APIBuilder, setting_engine::SettingEngine},
    data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState},
    ice_transport::ice_server::RTCIceServer,
    peer_connection::{
        RTCPeerConnection, configuration::RTCConfiguration,
        peer_connection_state::RTCPeerConnectionState,
        sdp::session_description::RTCSessionDescription,
    },
};

pub(crate) struct Peer {
    pub id: String,
    pub dial: bool,
    pub pc: Arc<RTCPeerConnection>,
    pub started: Instant,
    dc: OnceLock<Arc<RTCDataChannel>>,
    sending: AtomicBool,
    fetching: AtomicBool,
    pub failed: AtomicBool,
    pub offered: AtomicU32,
    pub slices: AtomicBool,
    pub receipts: AtomicBool,
    window: Mutex<Option<UploadWindow>>,
    pub stripe: AtomicU32,
    speed: Mutex<Option<(Instant, u32)>>,
    misses: AtomicU32,
    pub report: Mutex<Option<(&'static str, u32)>>,
    incoming: Mutex<Option<Pending>>,
}
#[derive(Debug, PartialEq)]
pub(crate) enum Transfer {
    Verified(Vec<u8>),
    UnverifiedPrefix(Vec<u8>),
}
struct Pending {
    rx: Receiver,
    receipts: bool,
    progress: Instant,
    used: usize,
    done: oneshot::Sender<Option<Transfer>>,
}
impl Peer {
    pub async fn new(
        s: &Arc<State>,
        id: String,
        dial: bool,
        stun: Option<&str>,
    ) -> Result<Arc<Self>> {
        let mut settings = SettingEngine::default();
        settings.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::QueryOnly);
        if s.pin.host_str() == Some("127.0.0.1") {
            settings.set_include_loopback_candidate(true);
        }
        let api = APIBuilder::new().with_setting_engine(settings).build();
        let mut config = RTCConfiguration::default();
        if let Some(url) = stun {
            config.ice_servers.push(RTCIceServer {
                urls: vec![url.to_string()],
                ..Default::default()
            });
        }
        let pc = Arc::new(api.new_peer_connection(config).await?);
        let p = Arc::new(Self {
            id,
            dial,
            pc: pc.clone(),
            started: Instant::now(),
            dc: OnceLock::new(),
            sending: false.into(),
            fetching: false.into(),
            failed: false.into(),
            offered: 0.into(),
            slices: false.into(),
            receipts: false.into(),
            window: Mutex::default(),
            stripe: u32::MAX.into(),
            speed: Mutex::default(),
            misses: 0.into(),
            report: Mutex::default(),
            incoming: Mutex::default(),
        });
        let weak = Arc::downgrade(&p);
        pc.on_peer_connection_state_change(Box::new(move |status| {
            if matches!(
                status,
                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
            ) {
                if let Some(p) = weak.upgrade() {
                    p.fail("fail");
                }
            }
            Box::pin(async {})
        }));
        let weak = Arc::downgrade(&p);
        let state = Arc::downgrade(s);
        pc.on_data_channel(Box::new(move |dc| {
            let peer = weak.upgrade();
            let state = state.upgrade();
            Box::pin(async move {
                if let (Some(peer), Some(state)) = (peer, state) {
                    if !peer.dial && peer.bind(&state, dc.clone()) {
                        return;
                    }
                    peer.fail("fail");
                }
                let _ = dc.close().await;
            })
        }));
        if dial {
            let dc = pc.create_data_channel(LABEL, None).await?;
            if !p.bind(s, dc) {
                return Err("invalid RTC channel".into());
            }
        }
        Ok(p)
    }

    pub fn ready(&self) -> bool {
        !self.failed.load(Relaxed)
            && self
                .dc
                .get()
                .is_some_and(|d| d.ready_state() == RTCDataChannelState::Open)
    }
    pub fn fail(&self, reason: &'static str) {
        if self.failed.swap(true, Relaxed) {
            return;
        }
        if let Some(req) = self.incoming.lock().unwrap().take() {
            let prefix = req
                .rx
                .into_unverified_prefix()
                .map(Transfer::UnverifiedPrefix);
            let _ = req.done.send(prefix);
        }
        *self.report.lock().unwrap() = Some((reason, 0));
        let pc = self.pc.clone();
        tokio::spawn(async move {
            let _ = pc.close().await;
        });
    }
    fn bind(self: &Arc<Self>, s: &Arc<State>, dc: Arc<RTCDataChannel>) -> bool {
        if dc.label() != LABEL
            || !dc.ordered()
            || dc.max_packet_lifetime().is_some()
            || dc.max_retransmits().is_some()
            || self.dc.set(dc.clone()).is_err()
        {
            return false;
        }
        let weak = Arc::downgrade(self);
        dc.on_open(Box::new(move || {
            Box::pin(async move {
                if let Some(p) = weak.upgrade() {
                    *p.report.lock().unwrap() = Some(("ready", 0));
                }
            })
        }));
        let weak = Arc::downgrade(self);
        dc.on_close(Box::new(move || {
            if let Some(p) = weak.upgrade() {
                p.fail("fail")
            }
            Box::pin(async {})
        }));
        let weak = Arc::downgrade(self);
        let state = Arc::downgrade(s);
        dc.on_message(Box::new(move |msg| {
            let peer = weak.upgrade();
            let state = state.upgrade();
            Box::pin(async move {
                let (Some(p), Some(s)) = (peer, state) else {
                    return;
                };
                if !p.ready() {
                    return;
                }
                if msg.is_string && msg.data.starts_with(b"rcv ") {
                    let n = &msg.data[4..];
                    let total = if n.len() <= 9
                        && n.first() != Some(&b'0')
                        && n.iter().all(u8::is_ascii_digit)
                    {
                        std::str::from_utf8(n)
                            .ok()
                            .and_then(|value| value.parse().ok())
                    } else {
                        None
                    };
                    let valid = total.is_some_and(|bytes| {
                        p.window
                            .lock()
                            .unwrap()
                            .as_mut()
                            .is_some_and(|window| window.acknowledge(bytes, Instant::now()))
                    });
                    if !valid {
                        p.fail("fail");
                    }
                    return;
                }
                let receipts = msg.data.starts_with(b"get3 ");
                let small = receipts || msg.data.starts_with(b"get2 ");
                if msg.is_string && (small || msg.data.starts_with(b"get ")) {
                    let key = std::str::from_utf8(&msg.data[if small { 5 } else { 4 }..])
                        .ok()
                        .and_then(|id| hash(id).ok());
                    let Some(key) = key else {
                        return p.fail("fail");
                    };
                    if p.sending.swap(true, Relaxed) {
                        return p.fail("fail");
                    }
                    *p.window.lock().unwrap() = receipts.then(UploadWindow::new);
                    tokio::spawn(async move {
                        if !matches!(
                            timeout(Duration::from_secs(6), p.send(&s, key, small)).await,
                            Ok(Ok(()))
                        ) {
                            p.fail("drop")
                        }
                        p.sending.store(false, Relaxed);
                    });
                } else {
                    match p.accept(msg.is_string, &msg.data) {
                        Err(()) => p.fail("fail"),
                        Ok(None) => (),
                        Ok(Some(bytes)) => {
                            let Some(dc) = p.dc.get() else {
                                return p.fail("fail");
                            };
                            if !matches!(
                                timeout(
                                    Duration::from_millis(500),
                                    dc.send_text(format!("rcv {bytes}"))
                                )
                                .await,
                                Ok(Ok(_))
                            ) {
                                p.fail("drop");
                            }
                        }
                    }
                }
            })
        }));
        true
    }
    fn accept(&self, text: bool, data: &[u8]) -> std::result::Result<Option<usize>, ()> {
        let mut incoming = self.incoming.lock().unwrap();
        let req = incoming.as_mut().ok_or(())?;
        let result = if text {
            if data != b"miss" || req.used != 0 {
                return Err(());
            }
            None
        } else {
            req.used += data.len();
            req.progress = Instant::now();
            match req.rx.push(data) {
                Ok(Some(v)) => Some(Transfer::Verified(v)),
                Ok(None) => {
                    return Ok((req.receipts && req.used.is_multiple_of(RECEIPT_BYTES))
                        .then_some(req.used));
                }
                Err(_) => return Err(()),
            }
        };
        let req = incoming.take().unwrap();
        let _ = req.done.send(result);
        Ok(None)
    }

    async fn send(&self, s: &State, id: BlockId, small: bool) -> Result<()> {
        let dc = self.dc.get().ok_or("not connected")?;
        let catalog = s.catalog.clone();
        let data = if s.rate() > 0 && catalog.allowed.contains_key(&id) {
            // A slightly faster partner may ask while the local origin read
            // is finishing. Do not initiate reads or await another peer here.
            let until = Instant::now() + Duration::from_millis(140);
            while catalog.downloading(&id) && Instant::now() < until && s.rate() > 0 && self.ready()
            {
                sleep(Duration::from_millis(10)).await;
            }
            if s.rate() == 0 || !self.ready() {
                return Err("upload suspended".into());
            }
            tokio::task::spawn_blocking(move || catalog.local(&id)).await?
        } else {
            None
        };
        let Some(data) = data else {
            dc.send_text("miss").await?;
            return Ok(());
        };
        let frame = if small { SLICE } else { FRAME };
        let mut offset = 0;
        while offset < data.len() {
            let rate = s.rate();
            // Some desktop timers wake only every 16 ms. Allow up to two
            // slices per wake on a healthy link after the initial probe.
            let burst = if small && rate > 1024 && offset >= 48 * 1024 {
                2 * frame
            } else {
                frame
            };
            let chunk = &data[offset..(offset + burst).min(data.len())];
            if rate == 0 || !self.ready() {
                return Err("upload suspended".into());
            }
            let until = Instant::now() + Duration::from_millis(500);
            let rate_hint = loop {
                let hint = self
                    .window
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|w| (w.permits(chunk.len()), w.limit));
                match hint {
                    None => break None,
                    Some((true, limit)) => break Some(limit),
                    _ if !self.ready() || s.rate() == 0 || Instant::now() >= until => {
                        return Err("missing peer progress".into());
                    }
                    _ => sleep(Duration::from_millis(4)).await,
                }
            };
            let due = s.pacer.lock().unwrap().reserve(
                Instant::now(),
                chunk.len(),
                rate.min(rate_hint.unwrap_or(rate)),
                small && rate_hint.is_none(),
            );
            let mut waited_on_channel = false;
            loop {
                if !self.ready() || s.rate() == 0 {
                    return Err("upload suspended".into());
                }
                // Native SCTP counts unacknowledged bytes. Waiting for zero here
                // serializes every message behind a full peer round trip.
                let window = if burst > frame { 2 * FRAME } else { FRAME };
                let wake = Instant::now();
                if wake >= due {
                    if dc.buffered_amount().await + chunk.len() <= window {
                        if !waited_on_channel {
                            if let Some(w) = self.window.lock().unwrap().as_mut() {
                                w.woke(due, wake);
                            }
                        }
                        break;
                    }
                    waited_on_channel = true;
                }
                if Instant::now() > due + Duration::from_millis(500) {
                    return Err("congested channel".into());
                }
                let left = due.saturating_duration_since(Instant::now());
                sleep(if left.is_zero() {
                    Duration::from_millis(2)
                } else {
                    left.min(Duration::from_millis(16))
                })
                .await;
            }
            for part in chunk.chunks(frame) {
                if s.rate() == 0 || !self.ready() {
                    return Err("upload suspended".into());
                }
                if let Some(w) = self.window.lock().unwrap().as_mut() {
                    w.record(part.len(), Instant::now());
                }
                dc.send(&part.to_vec().into()).await?;
                s.guard.lock().unwrap().sent(Instant::now());
                s.stats.sent.add(part.len());
                offset += part.len();
            }
        }
        Ok(())
    }
    pub async fn description(&self, offer: Option<String>) -> Result<String> {
        let desc = if let Some(raw) = offer {
            self.pc
                .set_remote_description(RTCSessionDescription::offer(raw)?)
                .await?;
            self.pc.create_answer(None).await?
        } else {
            self.pc.create_offer(None).await?
        };
        let mut gather = self.pc.gathering_complete_promise().await;
        self.pc.set_local_description(desc).await?;
        let _ = timeout(Duration::from_millis(1500), gather.recv()).await;
        let sdp = self.pc.local_description().await.ok_or("missing SDP")?.sdp;
        if sdp.len() > 8192 {
            return Err("oversized SDP".into());
        }
        Ok(sdp)
    }

    fn measured(&self) -> u32 {
        self.speed
            .lock()
            .unwrap()
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(30))
            .map_or(0, |(_, kbps)| kbps)
    }
    fn estimate(&self) -> u32 {
        let speed = self.measured();
        self.offered
            .load(Relaxed)
            .min(if speed == 0 { 8192 } else { speed })
            / (1 + self.misses.load(Relaxed))
    }

    async fn fetch(
        &self,
        s: &State,
        id: BlockId,
        size: usize,
        ms: u64,
        reference: u32,
    ) -> Result<Option<Transfer>> {
        let dc = self.dc.get().ok_or("closed")?;
        let small = self.slices.load(Relaxed);
        // Keep selection and the no-progress watchdog strict. Allow only
        // negotiated senders a bounded startup margin on high floors.
        let ms = if small && s.floor.load(Relaxed) > 1024 {
            (ms + (size as u64 / 256).min(600)).min(6000)
        } else {
            ms
        };
        let rx = if small {
            Receiver::sliced(id, size)?
        } else {
            Receiver::new(id, size)?
        };
        let receipts = small && self.receipts.load(Relaxed);
        let request = if receipts {
            rx.request_with_receipts()
        } else {
            rx.request()
        };
        let (done, mut response) = oneshot::channel();
        let at = Instant::now();
        *self.incoming.lock().unwrap() = Some(Pending {
            rx,
            receipts,
            progress: at,
            done,
            used: 0,
        });
        timeout(Duration::from_millis(500), dc.send_text(request)).await??;
        let mut progress = Progress::new(at);
        let value = loop {
            tokio::select! {
                v=&mut response=>break v?,
                _=sleep(Duration::from_millis(50))=>{
                    let active=s.active();
                    let (stalled,exit)=self.incoming.lock().unwrap().as_ref().map_or((false,false),|r|{
                        let now=Instant::now();
                        (now.duration_since(r.progress)>=Duration::from_millis(600),
                         r.used<size && progress.check(now,r.progress,r.used,size,reference))
                    });
                    if !active || exit || stalled || at.elapsed()>=Duration::from_millis(ms) {
                        if exit && active { s.stats.early_exits.add(1); }
                        self.fail(if exit || !active {"drop"} else {"fail"});
                        // The link can have closed just before we installed
                        // the pending request. Never wait on a stale sender.
                        break response.try_recv().unwrap_or(None)
                    }
                }
            }
        };
        if matches!(value, Some(Transfer::UnverifiedPrefix(_))) {
            return Ok(value);
        }
        if value.is_some() {
            self.misses.store(0, Relaxed);
            if size >= FRAME {
                let speed =
                    (size as u128 * 8 / at.elapsed().as_millis().max(1)).clamp(1, 8192) as u32;
                let old = self.measured();
                let speed = if old == 0 { speed } else { (old + speed) / 2 };
                *self.speed.lock().unwrap() = Some((Instant::now(), speed));
                *self.report.lock().unwrap() = Some(("ok", speed));
            }
        } else if self.misses.fetch_add(1, Relaxed) >= 2 {
            self.fail("drop");
        }
        Ok(value)
    }
}

impl State {
    pub(crate) fn fast_origin(&self) -> bool {
        self.origin.lock().unwrap().measured(Instant::now()) >= 1350
    }

    pub(crate) fn stripe(&self) -> Option<usize> {
        if self.rate() < 768 || self.fast_origin() {
            return None;
        }
        self.peers.lock().unwrap().iter().find_map(|p| {
            let lane = p.stripe.load(Relaxed);
            (lane < 1 << 25 && p.ready() && p.offered.load(Relaxed) >= 768).then_some(lane as usize)
        })
    }

    pub async fn receive(&self, id: BlockId, size: usize, prefer: bool) -> Option<Transfer> {
        let floor = self.floor.load(Relaxed);
        if !self.active()
            || (floor == 0 && size >= 32768 && self.fast_origin())
            || !prefer && floor == 0 && self.turn.fetch_add(1, Relaxed) % 3 == 0
        {
            return None;
        }
        let ms = (500 + 9 * size as u64 / u64::from(if floor == 0 { 1024 } else { floor }))
            .clamp(1000, 6000);
        let started = Instant::now();
        let reference = self.origin.lock().unwrap().reference(floor, started);
        let mut bypassed = false;
        let mut peers = self.peers.lock().unwrap().clone();
        peers.sort_by_key(|p| std::cmp::Reverse(p.estimate()));
        for p in peers {
            let remaining = ms.saturating_sub(started.elapsed().as_millis() as u64);
            if !self.active() || remaining == 0 || !p.ready() || p.offered.load(Relaxed) == 0 {
                continue;
            }
            let offered = p.offered.load(Relaxed);
            let rate = match p.measured() {
                0 => offered,
                k => k.min(offered),
            };
            if u64::from(offered) * remaining < 8 * size as u64 || slower(size, rate, reference) {
                bypassed = true;
                continue;
            }
            if p.fetching.swap(true, Relaxed) {
                continue;
            }
            let result = p.fetch(self, id, size, remaining, reference).await;
            if result.is_err() {
                p.fail("fail")
            }
            p.fetching.store(false, Relaxed);
            if let Ok(Some(bytes)) = result {
                return Some(bytes);
            }
        }
        if bypassed {
            self.stats.bypassed.add(1);
        }
        None
    }
}
