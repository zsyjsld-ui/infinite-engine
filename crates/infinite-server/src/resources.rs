//! A public asset origin with its own listener, connection slots and clock.
//! Serve only a trusted read-only release directory, behind TLS.
use crate::{EdgeHttpHandler, EdgeHttpRequest, EdgeHttpResponse as Response, async_http_handler,
    edge_http::{self, Traffic}, machine::Clock};
use std::{collections::HashSet, io, net::SocketAddr, path::{Path, PathBuf}, sync::{Arc, Mutex},
    time::{Duration, Instant}};
use tokio::{net::TcpSocket, sync::watch, task::{JoinHandle, JoinSet}};

mod allocation;
pub(crate) use allocation::Transfer;
const PREFIX: &str = "/assets/";
// A hundred changing scenes can have two origin reads each. Leave room
// for manifests, resumed requests and the controller without an unbounded queue.
const MAX_CONNECTIONS: usize = 256;
const OBSERVATION: Duration = Duration::from_millis(500);

/// Install a redirect only for anonymous public asset reads. Other routes,
/// including /session, stay on the game host. Never forward query strings.
pub fn offload(origin: &str, fallback: Option<Arc<dyn EdgeHttpHandler>>)
    -> io::Result<Arc<dyn EdgeHttpHandler>>
{
    use tokio_tungstenite::tungstenite::http::Uri;
    let invalid = || io::Error::other("expected HTTPS asset origin without credentials or path");
    let uri: Uri = origin.parse().map_err(|_| invalid())?;
    let host = uri.host().ok_or_else(invalid)?;
    let local = matches!(host, "127.0.0.1" | "[::1]");
    if !(uri.scheme_str() == Some("https") || local && uri.scheme_str() == Some("http"))
        || host.is_empty() || uri.path() != "/" || uri.query().is_some()
        || origin.contains(['@','#','\\','%']) || origin.ends_with("//") {
        return Err(invalid());
    }
    let base: Arc<str> = origin.trim_end_matches('/').into();
    Ok(async_http_handler(move |req| {
        let (base, fallback) = (base.clone(), fallback.clone());
        async move {
            if !req.path.starts_with(PREFIX) {
                return match fallback {
                    Some(handler) => handler.handle(req).await,
                    None => Response::not_found(),
                };
            }
            if !matches!(req.method.as_str(), "GET" | "HEAD") { return Response::new(405); }
            if req.header("authorization").is_some() || !req.body.is_empty() {
                return Response::bad_request("public_assets_only");
            }
            let Some(name) = name(&req) else { return Response::not_found(); };
            Response::new(307)
                .with_header("Location", format!("{base}{PREFIX}{name}"))
                .with_header("Referrer-Policy", "no-referrer")
                .with_header("Cache-Control", "no-store")
        }
    }))
}

// The HTTP parser has decoded the path once. Reject ambiguous components
// before generating ASCII for Location and the existing static file helper.
fn name(req: &EdgeHttpRequest) -> Option<String> {
    let path = req.path.strip_prefix(PREFIX)?;
    if path.contains(['%', ':', '\\', '#', '?']) || path.chars().any(char::is_control)
        || path.split('/').any(|part| part.is_empty() || part.starts_with('.') || part.ends_with([' ', '.'])) {
        return None;
    }
    let mut out = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"._-/~".contains(&byte) {
            out.push(byte as char);
        } else {
            use std::fmt::Write;
            write!(&mut out, "%{byte:02X}").ok()?;
        }
    }
    Some(out)
}

fn file(root: &Path, req: &EdgeHttpRequest, name: &str) -> Response {
    let Some(relative) = edge_http::sanitize_relative_url_path(name) else { return Response::not_found(); };
    let path = root.join(relative);
    // Check the final file, not just its parent. Never auto-serve indexes.
    if !path.is_file() || !path.canonicalize().is_ok_and(|p| p.starts_with(root)) {
        return Response::not_found();
    }
    Response::serve_static_file_for_request(req, root, name, Some("public, max-age=300"))
}

fn handler(root: PathBuf, delivery: Arc<Delivery>) -> Arc<dyn EdgeHttpHandler> {
    let root = Arc::new(root);
    async_http_handler(move |req| {
        let root = root.clone();
        let delivery = delivery.clone();
        async move {
            if req.method=="GET" && req.path=="/internal/delivery" && req.peer_addr.ip().is_loopback() {
                return delivery.report();
            }
            let Some(name) = name(&req) else { return Response::not_found(); };
            let block = name.starts_with("blocks/");
            let response = match req.method.as_str() {
                "GET" | "HEAD" => tokio::task::spawn_blocking(move || file(&root, &req, &name))
                    .await.unwrap_or_else(|_| Response::new(503)),
                "OPTIONS" => Response::new(204).with_header("Access-Control-Allow-Methods","GET, HEAD")
                    .with_header("Access-Control-Allow-Headers", "Range, X-Infinite-Delivery"),
                _ => Response::new(405),
            };
            // Do not let a reverse proxy spool a full block before the player
            // can read it. Leave unrelated downloads and manifests alone.
            let response = if block {
                response.with_header("X-Accel-Buffering", "no")
            } else { response };
            response.with_header("Access-Control-Allow-Origin", "*")
                .with_header("Access-Control-Expose-Headers", "Content-Range, Accept-Ranges")
                .with_header("X-Content-Type-Options", "nosniff")
        }
    })
}

#[derive(Debug, Clone, Copy)]
pub struct Stats {
    pub target_kbps: u32,
    pub sent_bytes: u64,
    pub reductions: u64,
}

struct Window {
    stats: Stats,
    start: Instant,
    slow: u32,
    blocked: HashSet<allocation::Player>,
    bytes_at_start: u64,
    last_rate: Option<u32>,
    peak_active: usize,
    last_cut: Option<Instant>,
    healthy: u32,
    allocation: allocation::Allocation,
}

pub(crate) struct Delivery {
    clock: Clock,
    ceiling: u32,
    window: Mutex<Window>,
}

impl Delivery {
    fn new(mbps: u32) -> io::Result<Self> {
        let ceiling = mbps.checked_mul(880).filter(|v| *v > 0)
            .ok_or_else(|| io::Error::other("invalid asset bandwidth"))?;
        Ok(Self { clock: Clock::default(), ceiling, window: Mutex::new(Window {
            stats: Stats { target_kbps: ceiling, sent_bytes: 0, reductions: 0 },
            start: Instant::now(), slow: 0, healthy: 0, allocation: Default::default(),
            blocked: Default::default(), bytes_at_start: 0, last_cut: None, last_rate: None, peak_active: 0,
        }) })
    }

    pub async fn grant(&self, n: usize) -> usize {
        self.clock.grant(n, 0, || self.window.lock().unwrap().stats.target_kbps).await.0
    }

    pub fn sent(&self, n: usize, waited: Duration) {
        self.record(n, waited, None);
    }

    fn record(&self, n: usize, waited: Duration, player: Option<allocation::Player>) {
        let mut w = self.window.lock().unwrap();
        if player.is_some() {
            w.allocation.sent = w.allocation.sent.saturating_add(n as u64);
        }
        w.stats.sent_bytes = w.stats.sent_bytes.saturating_add(n as u64);
        if waited >= Duration::from_millis(80) {
            w.slow = w.slow.saturating_add(1);
            if let Some(key) = player {
                if w.blocked.len() < MAX_CONNECTIONS { w.blocked.insert(key); }
            }
        }
        w.peak_active = w.peak_active.max(w.allocation.players.len());
        let elapsed = w.start.elapsed();
        if elapsed < OBSERVATION { return; }
        let active = w.peak_active;
        let crowd = active >= 8;
        let common = crowd && w.blocked.len() * 4 >= active;
        let target = w.stats.target_kbps;
        let sent = w.stats.sent_bytes - w.bytes_at_start;
        let observed = ((sent as u128 * 8000) / elapsed.as_micros()).min(u32::MAX as u128) as u32;
        let smoothed = w.last_rate.map_or(observed, |prev| prev / 2 + observed / 2);
        // Many blocked accounts are evidence of shared congestion. A single
        // slow recipient with several sockets must not throttle everyone.
        // Allow the old socket queues to drain before counting them again.
        let settled = w.last_cut.is_none_or(|at| at.elapsed() >= Duration::from_millis(850));
        // A managed tail with just one slow downloader must not penalize
        // the next wave. Unmanaged servers retain their socket fallback.
        let small = !crowd && w.slow >= 2 &&
            (w.allocation.policy.is_none() || w.blocked.len() >= 2);
        if (common && settled && smoothed < target) || small {
            let reduced = if common {
                smoothed.saturating_add(smoothed / 10).clamp(target / 3, target - target / 10)
            } else { target - target / 4 };
            w.stats.target_kbps = reduced.max(self.ceiling.min(512));
            w.stats.reductions += 1;
            w.last_cut = Some(Instant::now());
            w.healthy = 0;
        } else if w.slow == 0 || crowd && w.blocked.len() * 10 < active {
            w.healthy = w.healthy.saturating_add(1);
            if crowd && w.healthy >= 2 && observed >= target - target / 4 {
                let step = if w.healthy <= 3 { target / 4 } else { target };
                w.stats.target_kbps = target.saturating_add(step).min(self.ceiling);
            } else if w.healthy >= 3 {
                w.stats.target_kbps = target.saturating_add(target / 8).min(self.ceiling);
            }
        } else { w.healthy = 0; }
        w.start = Instant::now();
        w.bytes_at_start = w.stats.sent_bytes;
        w.last_rate = crowd.then_some(observed);
        w.peak_active = 0;
        w.blocked.clear();
        w.slow = 0;
    }
}

/// Run one listener per shared uplink. The nominal Mbps is an upper bound,
/// not a guaranteed allocation. Termination cancels outstanding downloads.
pub struct ResourceServer {
    addr: SocketAddr,
    delivery: Arc<Delivery>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl ResourceServer {
    pub async fn start(bind: SocketAddr, root: impl AsRef<Path>, mbps: u32) -> io::Result<Self> {
        let dir = tokio::fs::canonicalize(root).await?;
        if dir.parent().is_none() || !tokio::fs::metadata(&dir).await?.is_dir() {
            return Err(io::Error::other("expected a dedicated public asset directory"));
        }
        let delivery = Arc::new(Delivery::new(mbps)?);
        let budget = delivery.clone();
        // A smaller OS accept queue can delay a simultaneous second request
        // until TCP retries even when plenty of worker slots are available.
        let socket = if bind.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
        #[cfg(unix)]
        socket.set_reuseaddr(true)?;
        socket.bind(bind)?;
        let server = socket.listen(MAX_CONNECTIONS as u32)?;
        let addr = server.local_addr()?;
        let handler = handler(dir, delivery.clone());
        let (stop, mut signal) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut jobs = JoinSet::new();
            loop {
                tokio::select! {
                    _ = signal.changed() => break,
                    _ = jobs.join_next(), if !jobs.is_empty() => {}
                    connection = server.accept(), if jobs.len() < MAX_CONNECTIONS => {
                        let Ok((socket, peer)) = connection else {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        };
                        // Keep short blocks from hiding a stalled consumer in a large
                        // kernel buffer. Best effort on platforms with fixed buffers.
                        let _ = socket2::SockRef::from(&socket).set_send_buffer_size(32 * 1024);
                        let (link, serve, shutdown) = (budget.clone(), handler.clone(), signal.clone());
                        jobs.spawn(async move {
                            edge_http::serve_http_connection(socket,peer,serve,0,shutdown,Traffic::Assets(&link)).await;
                        });
                    }
                }
            }
            jobs.shutdown().await;
        });
        Ok(Self { addr, delivery, stop, task: Some(task) })
    }

    /// Reload only a complete private record. A malformed update never
    /// replaces the last known policy or resets active player clocks.
    pub async fn reload_delivery(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let path=path.as_ref();
        if tokio::fs::metadata(path).await?.len()>256 {
            return Err(io::Error::other("oversized delivery settings"));
        }
        let text=tokio::fs::read_to_string(path).await?;
        let policy=allocation::Policy::parse(&text).ok_or_else(||io::Error::other("invalid delivery settings"))?;
        let mut w=self.delivery.window.lock().unwrap();
        if w.allocation.policy.as_ref().is_some_and(|previous| previous.group!=policy.group) {
            return Err(io::Error::other("resource group changed"));
        }
        w.allocation.policy=Some(policy);
        Ok(())
    }

    pub fn local_addr(&self) -> SocketAddr { self.addr }
    pub fn stats(&self) -> Stats { self.delivery.window.lock().unwrap().stats }
    pub async fn shutdown(mut self) {
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() { let _ = task.await; }
    }
}

impl Drop for ResourceServer {
    fn drop(&mut self) { self.stop.send_replace(true); }
}

#[cfg(test)]
mod tests;
