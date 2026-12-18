//! Native asset delivery for Windows and Android. All blocking methods are
//! intended for worker threads. Sampling and permission changes do no I/O.
#[cfg(target_os = "android")]
mod android;
mod catalog;
mod exchange;
mod ffi;
mod guard;
mod logging;
mod policy;
mod rtc;

use guard::Guard;
pub use guard::Sample;
use reqwest::Url;
use serde::Deserialize;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::runtime::Runtime;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    pub manifest_url: String,
    pub exchange_url: String,
    pub token: String,
    pub pack_path: Option<String>,
    pub stun: Option<String>,
    /// Optional app-private directory supplied by the trusted host.
    pub diagnostics_dir: Option<std::path::PathBuf>,
}

#[derive(Default)]
struct Counter(AtomicU64);
impl Counter {
    fn add(&self, n: usize) {
        self.0.fetch_add(n as u64, Relaxed);
    }
    fn get(&self) -> u64 {
        self.0.load(Relaxed)
    }
}
#[derive(Default)]
struct Stats {
    local: Counter,
    origin: Counter,
    peer: Counter,
    sent: Counter,
    bypassed: Counter,
    early_exits: Counter,
    resumed: Counter,
}

#[derive(Debug, serde::Serialize)]
pub struct Status {
    pub connected: usize,
    pub upload_kbps: u32,
    pub floor_kbps: u32,
    pub sent_bytes: u64,
    pub local_bytes: u64,
    pub peer_bytes: u64,
    pub origin_bytes: u64,
    pub paired: bool,
    pub early_exits: u64,
    pub bypassed: u64,
    pub resumed_bytes: u64,
    pub origin_kbps: u32,
    pub upload_cap_kbps: u32,
}

struct State {
    pin: Url,
    version: String,
    http: reqwest::Client,
    catalog: Arc<catalog::Catalog>,
    guard: Mutex<Guard>,
    stats: Stats,
    origin: Mutex<policy::OriginRate>,
    ticket: Mutex<Option<String>>,
    peers: Mutex<Vec<Arc<rtc::Peer>>>,
    floor: AtomicU32,
    map_ms: AtomicU32,
    pacer: Mutex<guard::Pacer>,
    turn: AtomicU32,
    stopped: AtomicBool,
    wake: tokio::sync::Notify,
}
impl State {
    fn new(
        pin: Url,
        version: String,
        http: reqwest::Client,
        catalog: Arc<catalog::Catalog>,
    ) -> Arc<Self> {
        Arc::new(Self {
            pin,
            version,
            http,
            catalog,
            guard: Mutex::default(),
            stats: Stats::default(),
            origin: Mutex::default(),
            ticket: Mutex::new(None),
            peers: Mutex::default(),
            floor: 0.into(),
            map_ms: 0.into(),
            pacer: Mutex::default(),
            turn: 0.into(),
            stopped: false.into(),
            wake: tokio::sync::Notify::new(),
        })
    }
    fn rate(&self) -> u32 {
        if self.stopped.load(Relaxed) {
            0
        } else {
            self.guard.lock().unwrap().rate(Instant::now())
        }
    }
    fn active(&self) -> bool {
        !self.stopped.load(Relaxed) && self.guard.lock().unwrap().active(Instant::now())
    }
}

pub struct Client {
    inner: Arc<State>,
    runtime: Runtime,
    log: logging::Telemetry,
}
impl Client {
    /// Open only with trusted, application-provided URLs. No sharing by default.
    pub fn open(options: Options) -> Result<Self> {
        let log = logging::Telemetry::new(options.diagnostics_dir.clone());
        let result = Self::open_logged(options, &log);
        if result.is_err() {
            log.events.record("open_failed", &[]);
            log.finish();
        }
        result
    }

    fn open_logged(options: Options, log: &logging::Telemetry) -> Result<Self> {
        let pin = catalog::endpoint(&options.manifest_url)?;
        let exchange = catalog::endpoint(&options.exchange_url)?;
        if exchange.path() != "/session/assets"
            || options.token.is_empty()
            || options.token.len() > 4096
            || !options.token.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err("invalid pairing configuration".into());
        }
        if let Some(stun) = &options.stun {
            if !stun.starts_with("stun:")
                || stun.len() > 255
                || !stun
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b":.-".contains(&b))
            {
                return Err("invalid STUN server".into());
            }
        }
        let version = pin
            .path()
            .strip_prefix("/assets/releases/")
            .and_then(|p| p.strip_suffix(".json"))
            .ok_or("invalid pin")?
            .to_string();
        catalog::hash(&version)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(3)
            .enable_all()
            .build()?;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(120))
            .connect_timeout(Duration::from_secs(6))
            .build()?;
        let raw = runtime.block_on(async {
            catalog::bounded(
                http.get(pin.clone())
                    .timeout(Duration::from_secs(20))
                    .send()
                    .await?,
                4 * 1024 * 1024,
            )
            .await
        })?;
        let catalog = Arc::new(catalog::Catalog::open(
            &raw,
            &version,
            options.pack_path.as_deref(),
        )?);
        let inner = State::new(pin, version, http, catalog);
        runtime.spawn(exchange::run(
            inner.clone(),
            exchange,
            options.token,
            options.stun,
        ));
        log.events.record("open", &[]);
        Ok(Self { inner, runtime, log: log.clone() })
    }

    /// Gameplay and lifecycle calls may be made from the game thread.
    pub fn consent(&self, receive: bool, share: bool) {
        let mut g = self.inner.guard.lock().unwrap();
        g.join = receive;
        g.share = receive && share;
        drop(g);
        self.inner.wake.notify_one();
    }
    pub fn update(&self, sample: Sample) {
        let mut g = self.inner.guard.lock().unwrap();
        let now = Instant::now();
        let before = (g.active(now), g.rate(now));
        g.update(sample, now);
        if before != (g.active(now), g.rate(now)) {
            self.inner.wake.notify_one();
        }
        drop(g);
        self.log.sample(sample, &self.inner, now);
    }
    /// Bounded, credential-free incident JSON. Call from the feedback UI worker.
    pub fn incident_bundle(&self) -> String {
        self.log.events.incident_bundle()
    }
    pub fn diagnostics(&self) -> String {
        self.log.events.snapshot()
    }
    pub fn map_loaded(&self, ms: u32) {
        self.log.events.record("scene", &[("elapsedMs", u64::from(ms.min(600000)))]);
        self.inner.map_ms.store(ms.min(600000), Relaxed);
    }
    pub fn status(&self) -> Status {
        let s = &self.inner;
        let connected = s.peers.lock().unwrap().iter().filter(|p| p.ready()).count();
        Status {
            connected,
            upload_kbps: s.rate(),
            floor_kbps: s.floor.load(Relaxed),
            sent_bytes: s.stats.sent.get(),
            local_bytes: s.stats.local.get(),
            peer_bytes: s.stats.peer.get(),
            origin_bytes: s.stats.origin.get(),
            paired: s.ticket.lock().unwrap().is_some(),
            early_exits: s.stats.early_exits.get(),
            bypassed: s.stats.bypassed.get(),
            resumed_bytes: s.stats.resumed.get(),
            origin_kbps: s.origin.lock().unwrap().measured(Instant::now()),
            upload_cap_kbps: s.guard.lock().unwrap().cap(),
        }
    }
    pub fn size(&self, path: &str) -> Option<usize> {
        self.inner.catalog.files.get(path).map(|e| e.size)
    }
    /// Blocking. May run concurrently on a small number of host I/O workers.
    pub fn read(&self, path: &str) -> Result<Vec<u8>> {
        self.read_range(path, 0, self.size(path).ok_or("unknown media path")?)
    }
    /// Reads a byte range after checking each complete content block.
    pub fn read_range(&self, path: &str, offset: usize, len: usize) -> Result<Vec<u8>> {
        let result = self.runtime.block_on(self.load(path, offset, len));
        if result.is_err() {
            self.log.failure();
        }
        result
    }
    pub fn stop(&self) {
        self.inner.stopped.store(true, Relaxed);
        self.inner.wake.notify_one();
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        self.stop();
        self.log.close(&self.inner);
    }
}

#[cfg(test)]
mod tests;
