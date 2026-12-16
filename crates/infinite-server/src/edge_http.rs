//! Single-Port HTTP/1.1 + WebSocket Upgrade Multiplexer for `UnifiedEdgeHost`.
//!
//! Enables a single TCP listener port to simultaneously serve:
//! - RFC 6455 binary WebSocket game sessions (`ISG1` + `ITB2` + `NB01` + `IB01` + `NC01`), and
//! - Standard HTTP/1.1 `GET / POST / HEAD / OPTIONS / PUT / DELETE` requests (`index.html`,
//!   `/engine/*.mjs`, `/client.wasm`, `/maps/<id>/{scene.json,map.bin}`, `/gamedata/*`,
//!   zero-copy streaming `/realm-assets/*` with HTTP `Range` support, and `/api/*` + `/session` JSON endpoints).

use std::{
    future::Future,
    io::SeekFrom,
    net::SocketAddr,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
    net::TcpStream,
    sync::watch,
    time::timeout,
};

pub const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
pub const DEFAULT_MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;
const HTTP_IDLE_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_IO_STEP_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_KEEPALIVE_REQUESTS_PER_CONN: usize = 64;
const FILE_STREAM_CHUNK_BYTES: usize = 32 * 1024;

pub type BoxHttpFuture<'a> = Pin<Box<dyn Future<Output = EdgeHttpResponse> + Send + 'a>>;

/// Custom HTTP/1.1 request handler mounted alongside WebSocket game sessions on `UnifiedEdgeHost`.
pub trait EdgeHttpHandler: Send + Sync + 'static {
    fn handle<'a>(&'a self, req: EdgeHttpRequest) -> BoxHttpFuture<'a>;
}

struct SyncFnHttpHandler<F>(F);

impl<F> EdgeHttpHandler for SyncFnHttpHandler<F>
where
    F: Fn(EdgeHttpRequest) -> EdgeHttpResponse + Send + Sync + 'static,
{
    fn handle<'a>(&'a self, req: EdgeHttpRequest) -> BoxHttpFuture<'a> {
        let resp = (self.0)(req);
        Box::pin(async move { resp })
    }
}

struct AsyncFnHttpHandler<F>(F);

impl<F, Fut> EdgeHttpHandler for AsyncFnHttpHandler<F>
where
    F: Fn(EdgeHttpRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = EdgeHttpResponse> + Send + 'static,
{
    fn handle<'a>(&'a self, req: EdgeHttpRequest) -> BoxHttpFuture<'a> {
        Box::pin((self.0)(req))
    }
}

/// Wrap a synchronous closure `Fn(EdgeHttpRequest) -> EdgeHttpResponse` into an `Arc<dyn EdgeHttpHandler>`.
pub fn sync_http_handler<F>(f: F) -> Arc<dyn EdgeHttpHandler>
where
    F: Fn(EdgeHttpRequest) -> EdgeHttpResponse + Send + Sync + 'static,
{
    Arc::new(SyncFnHttpHandler(f))
}

/// Wrap an asynchronous closure `Fn(EdgeHttpRequest) -> Future<Output = EdgeHttpResponse>` into an `Arc<dyn EdgeHttpHandler>`.
pub fn async_http_handler<F, Fut>(f: F) -> Arc<dyn EdgeHttpHandler>
where
    F: Fn(EdgeHttpRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = EdgeHttpResponse> + Send + 'static,
{
    Arc::new(AsyncFnHttpHandler(f))
}

/// Parsed inbound HTTP/1.1 request delivered to `EdgeHttpHandler`.
#[derive(Clone, Debug)]
pub struct EdgeHttpRequest {
    pub peer_addr: SocketAddr,
    pub method: String,
    pub raw_target: String,
    pub path: String,
    pub query: Option<String>,
    pub version: String,
    /// Header `(lowercase_name, trimmed_value)` pairs in wire order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl EdgeHttpRequest {
    /// Case-insensitive lookup of the first matching HTTP header value.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Extract `Authorization: Bearer <token>` if present.
    pub fn bearer_token(&self) -> Option<&str> {
        let auth = self.header("authorization")?.trim();
        let rest = auth.get(7..)?;
        auth.get(..7)?
            .eq_ignore_ascii_case("bearer ")
            .then_some(rest.trim())
            .filter(|s| !s.is_empty())
    }

    /// Lookup a named cookie from the `Cookie` header.
    pub fn cookie(&self, cookie_name: &str) -> Option<&str> {
        let raw = self.header("cookie")?;
        for part in raw.split(';') {
            let Some((k, v)) = part.trim().split_once('=') else {
                continue;
            };
            if k.trim() == cookie_name {
                return Some(v.trim());
            }
        }
        None
    }

    /// Percent-decoded lookup of a query string parameter (e.g. `?mapId=1&char=Hero`).
    pub fn query_param(&self, key: &str) -> Option<String> {
        let q = self.query.as_deref()?;
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
            if percent_decode_utf8(raw_k, true).as_deref() == Some(key) {
                return percent_decode_utf8(raw_v, true);
            }
        }
        None
    }

    pub fn body_utf8(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.body)
    }
}

/// Outbound HTTP response payload supporting in-memory buffers, `Arc<[u8]>` zero-copy slices,
/// and bounded `32 KiB`-chunked disk file streaming (`EdgeHttpBody::File`).
#[derive(Clone, Debug)]
pub enum EdgeHttpBody {
    Empty,
    Bytes(Vec<u8>),
    SharedBytes(Arc<[u8]>),
    File {
        path: PathBuf,
        offset: u64,
        len: u64,
    },
}

impl EdgeHttpBody {
    pub fn content_length(&self) -> u64 {
        match self {
            Self::Empty => 0,
            Self::Bytes(b) => b.len() as u64,
            Self::SharedBytes(b) => b.len() as u64,
            Self::File { len, .. } => *len,
        }
    }
}

/// Outbound HTTP/1.1 response returned by `EdgeHttpHandler`.
#[derive(Clone, Debug)]
pub struct EdgeHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: EdgeHttpBody,
}

impl EdgeHttpResponse {
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: EdgeHttpBody::Empty,
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let name = name.into();
        let value = value.into();
        if let Some((_, existing)) = self
            .headers
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(&name))
        {
            *existing = value;
        } else {
            self.headers.push((name, value));
        }
        self
    }

    pub fn bytes(status: u16, content_type: &str, bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), content_type.into())],
            body: EdgeHttpBody::Bytes(bytes.into()),
        }
    }

    pub fn shared_bytes(status: u16, content_type: &str, bytes: Arc<[u8]>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), content_type.into())],
            body: EdgeHttpBody::SharedBytes(bytes),
        }
    }

    pub fn json(status: u16, json_body: impl Into<String>) -> Self {
        Self::bytes(
            status,
            "application/json; charset=utf-8",
            json_body.into().into_bytes(),
        )
        .with_header("Cache-Control", "no-store")
    }

    pub fn html(status: u16, html_body: impl Into<String>) -> Self {
        Self::bytes(
            status,
            "text/html; charset=utf-8",
            html_body.into().into_bytes(),
        )
    }

    pub fn text(status: u16, text_body: impl Into<String>) -> Self {
        Self::bytes(
            status,
            "text/plain; charset=utf-8",
            text_body.into().into_bytes(),
        )
    }

    pub fn not_found() -> Self {
        Self::json(404, r#"{"error":"not_found"}"#)
    }

    pub fn bad_request(reason: &str) -> Self {
        Self::json(400, format!("{{\"error\":{}}}", json_quote(reason)))
    }

    pub fn unauthorized(reason: &str) -> Self {
        Self::json(401, format!("{{\"error\":{}}}", json_quote(reason)))
    }

    pub fn forbidden(reason: &str) -> Self {
        Self::json(403, format!("{{\"error\":{}}}", json_quote(reason)))
    }

    /// Safely resolve `rel_url_path` inside `root_dir` (blocking `..`, `\`, drive prefixes, and NULs)
    /// and construct a zero-copy streaming `EdgeHttpBody::File` response with automatic MIME detection
    /// and HTTP `Range: bytes=start-end` (`206 Partial Content`) support.
    pub fn serve_static_file_for_request(
        req: &EdgeHttpRequest,
        root_dir: &Path,
        rel_url_path: &str,
        cache_control: Option<&str>,
    ) -> Self {
        let Some(clean_rel) = sanitize_relative_url_path(rel_url_path) else {
            return Self::forbidden("invalid static path");
        };
        let mut target = root_dir.join(&clean_rel);
        let meta = match std::fs::metadata(&target) {
            Ok(m) if m.is_dir() => {
                target = target.join("index.html");
                match std::fs::metadata(&target) {
                    Ok(m2) if m2.is_file() => m2,
                    _ => return Self::not_found(),
                }
            }
            Ok(m) if m.is_file() => m,
            _ => return Self::not_found(),
        };

        let total_len = meta.len();
        let mime = guess_mime_type(&target);
        let mut base_headers = vec![
            ("Content-Type".to_string(), mime.to_string()),
            ("Accept-Ranges".to_string(), "bytes".to_string()),
        ];
        if let Some(cc) = cache_control {
            base_headers.push(("Cache-Control".to_string(), cc.to_string()));
        }

        if let Some(range_hdr) = req.header("range") {
            if let Some((start, end_incl)) = parse_single_byte_range(range_hdr, total_len) {
                let slice_len = end_incl - start + 1;
                base_headers.push((
                    "Content-Range".to_string(),
                    format!("bytes {start}-{end_incl}/{total_len}"),
                ));
                return Self {
                    status: 206,
                    headers: base_headers,
                    body: EdgeHttpBody::File {
                        path: target,
                        offset: start,
                        len: slice_len,
                    },
                };
            } else if total_len > 0 {
                base_headers.push((
                    "Content-Range".to_string(),
                    format!("bytes */{total_len}"),
                ));
                return Self {
                    status: 416,
                    headers: base_headers,
                    body: EdgeHttpBody::Empty,
                };
            }
        }

        Self {
            status: 200,
            headers: base_headers,
            body: EdgeHttpBody::File {
                path: target,
                offset: 0,
                len: total_len,
            },
        }
    }
}

/// Guess the HTTP `Content-Type` header from a file path extension.
pub fn guess_mime_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("mjs" | "js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("glb") => "model/gltf-binary",
        Some("gltf") => "model/gltf+json",
        Some("ktx2") => "image/ktx2",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("ogg") => "audio/ogg",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("txt" | "md") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

pub(crate) fn sanitize_relative_url_path(raw: &str) -> Option<PathBuf> {
    let decoded = percent_decode_utf8(raw, false)?;
    if decoded.contains('\0') || decoded.contains('\\') {
        return None;
    }
    let trimmed = decoded.trim_start_matches('/');
    if trimmed.is_empty() {
        return Some(PathBuf::from("index.html"));
    }
    let rel = Path::new(trimmed);
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str()?;
                if s.is_empty() || s.contains(':') {
                    return None;
                }
                clean.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if clean.as_os_str().is_empty() {
        clean.push("index.html");
    }
    Some(clean)
}

fn percent_decode_utf8(input: &str, plus_as_space: bool) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hi = hex_nibble(*bytes.get(i + 1)?)?;
                let lo = hex_nibble(*bytes.get(i + 2)?)?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_single_byte_range(header_val: &str, total_len: u64) -> Option<(u64, u64)> {
    if total_len == 0 {
        return None;
    }
    let spec = header_val.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total_len.saturating_sub(suffix);
        Some((start, total_len - 1))
    } else {
        let start: u64 = start_s.parse().ok()?;
        if start >= total_len {
            return None;
        }
        let end = if end_s.is_empty() {
            total_len - 1
        } else {
            end_s.parse::<u64>().ok()?.min(total_len - 1)
        };
        if start > end {
            return None;
        }
        Some((start, end))
    }
}

pub(crate) fn json_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

/// Non-destructively peek the initial HTTP header on `stream` (`0` bytes consumed from socket)
/// and return `Ok(true)` iff the client is requesting an RFC 6455 `Upgrade: websocket` handshake.
pub(crate) async fn peek_is_websocket_upgrade(
    stream: &TcpStream,
    stop: &mut watch::Receiver<bool>,
) -> Result<bool, &'static str> {
    let mut peek_buf = vec![0u8; MAX_HTTP_HEADER_BYTES];
    let inspect = async {
        let mut last_len = 0usize;
        loop {
            match stream.peek(&mut peek_buf).await {
                Ok(0) => return Err("peek eof"),
                Ok(n) => {
                    let slice = &peek_buf[..n];
                    if let Some(end) = find_header_end(slice) {
                        return Ok(headers_contain_websocket_upgrade(&slice[..end]));
                    }
                    if n == peek_buf.len() {
                        return Ok(headers_contain_websocket_upgrade(slice));
                    }
                    // `peek` does not drain kernel socket bytes; if no new bytes arrived since
                    // the previous iteration, sleep briefly instead of busy-spinning a CPU core!
                    if n == last_len {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    } else {
                        last_len = n;
                        tokio::task::yield_now().await;
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(_) => return Err("peek io"),
            }
        }
    };

    tokio::select! {
        biased;
        _ = stop.wait_for(|s| *s) => Err("shutting down"),
        res = timeout(HTTP_IO_STEP_TIMEOUT, inspect) => {
            res.map_err(|_| "peek timeout")?
        }
    }
}

fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = s.split_first() {
        if first.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = s.split_last() {
        if last.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    s
}

fn headers_contain_websocket_upgrade(header_bytes: &[u8]) -> bool {
    for raw_line in header_bytes.split(|&b| b == b'\n').skip(1) {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let Some(colon_pos) = line.iter().position(|&b| b == b':') else {
            continue;
        };
        let name = trim_ascii(&line[..colon_pos]);
        if !name.eq_ignore_ascii_case(b"upgrade") {
            continue;
        }
        let val = &line[colon_pos + 1..];
        if val
            .split(|&b| b == b',')
            .any(|tok| trim_ascii(tok).eq_ignore_ascii_case(b"websocket"))
        {
            return true;
        }
    }
    false
}

async fn read_more(
    stream: &TcpStream,
    buf: &mut Vec<u8>,
    max_cap: usize,
    wait_limit: Duration,
    stop: &mut watch::Receiver<bool>,
) -> Result<usize, &'static str> {
    let step = async {
        loop {
            stream.readable().await.map_err(|_| "http read wait")?;
            let mut tmp = [0u8; 8192];
            let limit = tmp.len().min(max_cap.saturating_sub(buf.len()));
            if limit == 0 {
                return Err("http buffer limit");
            }
            match stream.try_read(&mut tmp[..limit]) {
                Ok(0) => return Ok(0),
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    return Ok(n);
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(_) => return Err("http read io"),
            }
        }
    };

    tokio::select! {
        biased;
        _ = stop.wait_for(|s| *s) => Err("shutting down"),
        res = timeout(wait_limit, step) => res.map_err(|_| "http read timeout")?,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Traffic<'a> {
    // The management listener selects only low-priority responses.
    Management(fn(&EdgeHttpResponse) -> bool),
    Game(&'a crate::machine::Meter, &'a std::sync::atomic::AtomicU64),
    Assets(&'a crate::resources::Delivery),
    Download(&'a crate::resources::Transfer<'a>),
}

impl Traffic<'_> {
    async fn grant(self, limit: usize) -> usize {
        match self {
            Self::Assets(link) => link.grant(limit).await,
            Self::Download(t) => t.grant(limit).await,
            Self::Management(_) => crate::machine::process().grant_bulk(limit).await,
            Self::Game(meter, _) => meter.machine.grant_bulk(limit).await,
        }
    }

    fn sent(self, n: usize, bulk: bool, waited: Duration) {
        use std::sync::atomic::Ordering::Relaxed;
        match self {
            Self::Management(_) => {}
            Self::Assets(link) => link.sent(n, waited),
            Self::Download(t) => t.sent(n, bulk, waited),
            Self::Game(meter, total) => {
                if bulk { meter.files.fetch_add(n as u64, Relaxed); }
                total.fetch_add(n as u64, Relaxed);
            }
        }
    }
}

async fn write_all_bytes(
    stream: &TcpStream,
    bytes: &[u8],
    traffic: Traffic<'_>, bulk: bool,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), &'static str> {
    let mut off = 0usize;
    let mut through = if bulk { 0 } else { bytes.len() };
    while off < bytes.len() {
        if off == through {
            let grant = traffic.grant((bytes.len() - off).min(FILE_STREAM_CHUNK_BYTES));
            through += tokio::select! {
                _ = stop.wait_for(|s| *s) => return Err("shutting down"),
                n = timeout(HTTP_IO_STEP_TIMEOUT, grant) => n.map_err(|_| "bulk link busy")?,
            };
        }
        let at = std::time::Instant::now();
        let step = async {
            loop {
                stream.writable().await.map_err(|_| "http write wait")?;
                match stream.try_write(&bytes[off..through]) {
                    Ok(0) => return Err("http write zero"),
                    Ok(n) => return Ok(n),
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                    Err(_) => return Err("http write io"),
                }
            }
        };
        let n = tokio::select! {
            biased;
            _ = stop.wait_for(|s| *s) => return Err("shutting down"),
            res = timeout(HTTP_IO_STEP_TIMEOUT, step) => res.map_err(|_| "http write timeout")??,
        };
        traffic.sent(n, bulk, at.elapsed());
        off += n;
    }
    Ok(())
}

enum ParseError {
    EofClean,
    HeaderTooLarge,
    BodyTooLarge,
    Malformed,
}

async fn read_one_http_request(
    stream: &TcpStream,
    peer_addr: SocketAddr,
    buf: &mut Vec<u8>,
    max_body_bytes: usize,
    first_wait: Duration,
    stop: &mut watch::Receiver<bool>,
) -> Result<(EdgeHttpRequest, bool), ParseError> {
    let hdr_end = loop {
        if let Some(end) = find_header_end(buf) {
            if end > MAX_HTTP_HEADER_BYTES {
                return Err(ParseError::HeaderTooLarge);
            }
            break end;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(ParseError::HeaderTooLarge);
        }
        let wait = if buf.is_empty() {
            first_wait
        } else {
            HTTP_IO_STEP_TIMEOUT
        };
        match read_more(stream, buf, MAX_HTTP_HEADER_BYTES + 4096, wait, stop).await {
            Ok(0) if buf.is_empty() => return Err(ParseError::EofClean),
            Ok(0) => return Err(ParseError::Malformed),
            Ok(_) => {}
            Err(_) if buf.is_empty() => return Err(ParseError::EofClean),
            Err(_) => return Err(ParseError::Malformed),
        }
    };

    let header_str = std::str::from_utf8(&buf[..hdr_end - 4]).map_err(|_| ParseError::Malformed)?;
    let mut lines = header_str.split("\r\n");
    let req_line = lines.next().ok_or(ParseError::Malformed)?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().ok_or(ParseError::Malformed)?.to_ascii_uppercase();
    let raw_target = parts.next().ok_or(ParseError::Malformed)?.to_string();
    let version = parts.next().ok_or(ParseError::Malformed)?.to_ascii_uppercase();
    if parts.next().is_some() || (version != "HTTP/1.1" && version != "HTTP/1.0") {
        return Err(ParseError::Malformed);
    }

    let (raw_path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q.to_string())),
        None => (raw_target.as_str(), None),
    };
    let path = percent_decode_utf8(raw_path, false).unwrap_or_else(|| raw_path.to_string());

    let mut headers = Vec::with_capacity(12);
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut conn_close = false;
    let mut conn_keepalive = false;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (k, v) = line.split_once(':').ok_or(ParseError::Malformed)?;
        let key_lower = k.trim().to_ascii_lowercase();
        let val_trim = v.trim().to_string();
        if key_lower == "content-length" {
            let parsed = val_trim.parse::<usize>().map_err(|_| ParseError::Malformed)?;
            if content_length.replace(parsed).is_some_and(|prev| prev != parsed) {
                return Err(ParseError::Malformed);
            }
        } else if key_lower == "transfer-encoding" {
            if val_trim
                .split(',')
                .any(|t| t.trim().eq_ignore_ascii_case("chunked"))
            {
                is_chunked = true;
            }
        } else if key_lower == "connection" {
            for tok in val_trim.split(',') {
                let t = tok.trim();
                if t.eq_ignore_ascii_case("close") {
                    conn_close = true;
                } else if t.eq_ignore_ascii_case("keep-alive") {
                    conn_keepalive = true;
                }
            }
        }
        headers.push((key_lower, val_trim));
    }

    buf.drain(..hdr_end);

    let body = if is_chunked {
        read_chunked_body(stream, buf, max_body_bytes, stop).await?
    } else if let Some(len) = content_length {
        if len > max_body_bytes {
            return Err(ParseError::BodyTooLarge);
        }
        while buf.len() < len {
            match read_more(stream, buf, len + 4096, HTTP_IO_STEP_TIMEOUT, stop).await {
                Ok(0) | Err(_) => return Err(ParseError::Malformed),
                Ok(_) => {}
            }
        }
        buf.drain(..len).collect()
    } else {
        Vec::new()
    };

    let keep_alive = if conn_close {
        false
    } else if version == "HTTP/1.1" {
        true
    } else {
        conn_keepalive
    };

    Ok((
        EdgeHttpRequest {
            peer_addr,
            method,
            raw_target,
            path,
            query,
            version,
            headers,
            body,
        },
        keep_alive,
    ))
}

async fn read_chunked_body(
    stream: &TcpStream,
    buf: &mut Vec<u8>,
    max_body_bytes: usize,
    stop: &mut watch::Receiver<bool>,
) -> Result<Vec<u8>, ParseError> {
    let mut out = Vec::new();
    loop {
        let line_end = loop {
            if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
                break pos;
            }
            if buf.len() > 256 {
                return Err(ParseError::Malformed);
            }
            match read_more(stream, buf, 4096, HTTP_IO_STEP_TIMEOUT, stop).await {
                Ok(0) | Err(_) => return Err(ParseError::Malformed),
                Ok(_) => {}
            }
        };
        let size_str = std::str::from_utf8(&buf[..line_end])
            .map_err(|_| ParseError::Malformed)?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_len = usize::from_str_radix(size_str, 16).map_err(|_| ParseError::Malformed)?;
        buf.drain(..line_end + 2);

        if chunk_len == 0 {
            while buf.len() < 2 {
                match read_more(stream, buf, 4096, HTTP_IO_STEP_TIMEOUT, stop).await {
                    Ok(0) | Err(_) => return Err(ParseError::Malformed),
                    Ok(_) => {}
                }
            }
            if &buf[..2] != b"\r\n" {
                return Err(ParseError::Malformed);
            }
            buf.drain(..2);
            return Ok(out);
        }

        if out.len().saturating_add(chunk_len) > max_body_bytes {
            return Err(ParseError::BodyTooLarge);
        }
        while buf.len() < chunk_len + 2 {
            match read_more(stream, buf, chunk_len + 4096, HTTP_IO_STEP_TIMEOUT, stop).await {
                Ok(0) | Err(_) => return Err(ParseError::Malformed),
                Ok(_) => {}
            }
        }
        if &buf[chunk_len..chunk_len + 2] != b"\r\n" {
            return Err(ParseError::Malformed);
        }
        out.extend_from_slice(&buf[..chunk_len]);
        buf.drain(..chunk_len + 2);
    }
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        307 => "Temporary Redirect",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Response",
    }
}

async fn write_http_response(
    stream: &TcpStream,
    is_head: bool,
    keep_alive: bool,
    mut resp: EdgeHttpResponse,
    traffic: Traffic<'_>,
    stop: &mut watch::Receiver<bool>,
) -> Result<u64, &'static str> {
    let mut bulk = !is_head && (matches!(resp.body, EdgeHttpBody::File { .. })
        || resp.body.content_length() >= FILE_STREAM_CHUNK_BYTES as u64);
    let mut _slot = None;
    if let Traffic::Management(paced) = traffic {
        bulk = !is_head && paced(&resp);
        if bulk && crate::machine::status().bulk_kbps == 0 {
            resp = EdgeHttpResponse::new(429).with_header("Retry-After", "2")
                .with_header("Cache-Control", "no-store");
            bulk = false;
        }
    }
    if let Traffic::Game(meter, _) = traffic {
        if bulk {
            _slot = meter.machine.files.clone().try_acquire_owned().ok();
            if _slot.is_none() || meter.machine.status().bulk_kbps == 0 {
                resp = EdgeHttpResponse::new(503).with_header("Retry-After", "2")
                    .with_header("Cache-Control", "no-store");
                bulk = false;
            }
        }
    }
    let mut prepared_file: Option<(File, u64)> = None;
    let mut effective_status = resp.status;
    let mut effective_headers = resp.headers;
    let mut body = resp.body;

    if let EdgeHttpBody::File {
        ref path,
        offset,
        len,
    } = body
    {
        let open = async {
            let mut file = File::open(path).await?;
            if offset > 0 { file.seek(SeekFrom::Start(offset)).await?; }
            Ok::<_, std::io::Error>(file)
        };
        match open.await {
            Ok(file) => {
                prepared_file = Some((file, len));
            }
            Err(_) => {
                effective_status = 404;
                effective_headers = vec![(
                    "Content-Type".to_string(),
                    "application/json; charset=utf-8".to_string(),
                )];
                body = EdgeHttpBody::Bytes(br#"{"error":"not_found"}"#.to_vec());
            }
        }
    }

    let content_len = body.content_length();
    let mut head = String::with_capacity(256);
    head.push_str(&format!(
        "HTTP/1.1 {} {}\r\n",
        effective_status,
        status_reason(effective_status)
    ));
    let mut has_content_len = false;
    let mut has_conn = false;
    for (k, v) in &effective_headers {
        if k.eq_ignore_ascii_case("content-length") {
            has_content_len = true;
        } else if k.eq_ignore_ascii_case("connection") {
            has_conn = true;
        }
        if !k.contains('\r') && !k.contains('\n') && !v.contains('\r') && !v.contains('\n') {
            head.push_str(k);
            head.push_str(": ");
            head.push_str(v);
            head.push_str("\r\n");
        }
    }
    if !has_content_len {
        head.push_str(&format!("Content-Length: {content_len}\r\n"));
    }
    if !has_conn {
        head.push_str(if keep_alive {
            "Connection: keep-alive\r\n"
        } else {
            "Connection: close\r\n"
        });
    }
    head.push_str("\r\n");

    write_all_bytes(stream, head.as_bytes(), traffic, false, stop).await?;
    let mut total_written = head.len() as u64;

    if is_head || content_len == 0 {
        return Ok(total_written);
    }

    match body {
        EdgeHttpBody::Empty => {}
        EdgeHttpBody::Bytes(ref b) => {
            write_all_bytes(stream, b, traffic, bulk, stop).await?;
            total_written += b.len() as u64;
        }
        EdgeHttpBody::SharedBytes(ref b) => {
            write_all_bytes(stream, b, traffic, bulk, stop).await?;
            total_written += b.len() as u64;
        }
        EdgeHttpBody::File { .. } => {
            let (mut file, mut rem) = prepared_file.expect("opened file");
            let mut chunk = vec![0u8; FILE_STREAM_CHUNK_BYTES.min(rem as usize).max(1)];
            while rem > 0 {
                let to_read = chunk.len().min(rem as usize);
                let n = file
                    .read(&mut chunk[..to_read]).await
                    .map_err(|_| "http file read io")?;
                if n == 0 {
                    return Err("http file truncated");
                }
                write_all_bytes(stream, &chunk[..n], traffic, bulk, stop).await?;
                rem -= n as u64;
                total_written += n as u64;
            }
        }
    }

    Ok(total_written)
}

pub(crate) async fn serve_http_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    handler: Arc<dyn EdgeHttpHandler>,
    max_body_bytes: usize,
    mut stop: watch::Receiver<bool>,
    traffic: Traffic<'_>,
) -> (u64, u64) {
    let _ = stream.set_nodelay(true);
    let mut buf = Vec::with_capacity(4096);
    let mut rcvd_total = 0u64;
    let mut sent_total = 0u64;

    for req_idx in 0..MAX_KEEPALIVE_REQUESTS_PER_CONN {
        if *stop.borrow() {
            break;
        }
        let first_wait = if req_idx == 0 {
            HTTP_IO_STEP_TIMEOUT
        } else if matches!(traffic, Traffic::Assets(_)) {
            // Idle proxy sockets should not occupy the next scene's slots.
            Duration::from_secs(1)
        } else {
            HTTP_IDLE_KEEPALIVE_TIMEOUT
        };
        let parsed =
            read_one_http_request(&stream, peer_addr, &mut buf, max_body_bytes, first_wait, &mut stop)
                .await;
        match parsed {
            Ok((req, client_keep_alive)) => {
                rcvd_total += (req.raw_target.len() + req.body.len() + 64) as u64;
                let is_head = req.method == "HEAD";
                let keep_alive =
                    client_keep_alive && (req_idx + 1 < MAX_KEEPALIVE_REQUESTS_PER_CONN);
                let transfer = match traffic {
                    Traffic::Assets(link) => link.begin(&req),
                    _ => None,
                };
                let traffic=transfer.as_ref().map_or(traffic,Traffic::Download);
                let resp = handler.handle(req).await;
                let resp_forces_close = resp
                    .headers
                    .iter()
                    .any(|(k, v)| k.eq_ignore_ascii_case("connection") && v.eq_ignore_ascii_case("close"));
                let effective_keep_alive = keep_alive && !resp_forces_close;
                match write_http_response(&stream, is_head, effective_keep_alive, resp, traffic, &mut stop)
                    .await
                {
                    Ok(written) => {
                        sent_total += written;
                        if !effective_keep_alive {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            Err(ParseError::EofClean) => break,
            Err(ParseError::HeaderTooLarge) => {
                let _ = write_http_response(
                    &stream,
                    false,
                    false,
                    EdgeHttpResponse::json(431, r#"{"error":"header_too_large"}"#),
                    traffic, &mut stop,
                )
                .await;
                break;
            }
            Err(ParseError::BodyTooLarge) => {
                let _ = write_http_response(
                    &stream,
                    false,
                    false,
                    EdgeHttpResponse::json(413, r#"{"error":"payload_too_large"}"#),
                    traffic, &mut stop,
                )
                .await;
                break;
            }
            Err(ParseError::Malformed) => {
                let _ = write_http_response(
                    &stream,
                    false,
                    false,
                    EdgeHttpResponse::bad_request("malformed_http_request"),
                    traffic, &mut stop,
                )
                .await;
                break;
            }
        }
    }

    (rcvd_total, sent_total)
}
