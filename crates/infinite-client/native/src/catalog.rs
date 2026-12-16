use crate::{Client, Result};
use infinite_client::asset_pack::{BLOCK, BlockId, Pack};
use reqwest::{Response, Url};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    sync::Mutex,
};

pub(crate) fn hash(id: &str) -> Result<BlockId> {
    if id.len() != 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err("bad digest".into());
    }
    let mut out = [0; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&id[2 * i..2 * i + 2], 16)?;
    }
    Ok(out)
}

pub(crate) async fn bounded(response: Response, limit: usize) -> Result<Vec<u8>> {
    if response.status() != 200 {
        return Err("asset service unavailable".into());
    }
    body(response, limit).await
}

async fn body(mut response: Response, limit: usize) -> Result<Vec<u8>> {
    if response.content_length().is_some_and(|n| n > limit as u64) {
        return Err("asset service unavailable".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() + chunk.len() > limit {
            return Err("response too large".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[derive(Deserialize)]
struct Manifest {
    format: u8,
    files: HashMap<String, Entry>,
}
#[derive(Deserialize)]
pub(crate) struct Entry {
    pub size: usize,
    pub blocks: Vec<String>,
}
pub(crate) struct Catalog {
    pub files: HashMap<String, Entry>,
    pub allowed: HashMap<BlockId, usize>,
    pack: Mutex<Option<Pack<File>>>,
    cache: Mutex<VecDeque<(BlockId, Vec<u8>)>>,
    pending: Mutex<HashMap<BlockId, usize>>,
}

fn media(path: &str) -> bool {
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "json"
            | "isc1"
            | "bin"
            | "glb"
            | "gltf"
            | "ktx2"
            | "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "avif"
            | "ogg"
            | "m4a"
            | "aac"
            | "wav"
            | "mp3"
            | "opus"
            | "woff2"
    )
}

impl Catalog {
    pub fn open(raw: &[u8], version: &str, pack: Option<&str>) -> Result<Self> {
        if raw.len() > 4 * 1024 * 1024 || Sha256::digest(raw)[..] != hash(version)? {
            return Err("manifest mismatch".into());
        }
        let Manifest { format, mut files } = serde_json::from_slice(raw)?;
        if format != 1
            || files.len() > 16384
            || ["/scene.json", "/map.bin", "/client.wasm"]
                .iter()
                .any(|key| files.get(*key).is_none_or(|e| e.size == 0))
        {
            return Err("invalid manifest".into());
        }
        let mut allowed = HashMap::new();
        let mut denied = HashSet::new();
        for (path, entry) in &files {
            if !path.starts_with('/')
                || path.len() > 1024
                || path.contains(['\\', ':', '?', '#', '%'])
                || path.chars().any(char::is_control)
                || path[1..]
                    .split('/')
                    .any(|s| s.is_empty() || s.starts_with('.') || s.ends_with([' ', '.']))
                || entry.size > 256 * 1024 * 1024
                || entry.blocks.len() != entry.size.div_ceil(BLOCK)
            {
                return Err("invalid asset entry".into());
            }
            let public = media(path);
            for (i, id) in entry.blocks.iter().enumerate() {
                let key = hash(id)?;
                let size = (entry.size - i * BLOCK).min(BLOCK);
                if !public || allowed.insert(key, size).is_some_and(|n| n != size) {
                    denied.insert(key);
                }
            }
        }
        allowed.retain(|k, _| !denied.contains(k));
        files.retain(|path, _| media(path));
        // A missing pack must not prevent a new release from loading.
        let pack = pack
            .and_then(|p| File::open(p).ok())
            .and_then(|f| Pack::open(f, &allowed).ok());
        Ok(Self {
            files,
            allowed,
            pack: Mutex::new(pack),
            cache: Mutex::new(VecDeque::new()),
            pending: Mutex::default(),
        })
    }

    pub fn local(&self, id: &BlockId) -> Option<Vec<u8>> {
        if !self.allowed.contains_key(id) {
            return None;
        }
        if let Some((_, bytes)) = self.cache.lock().ok()?.iter().find(|(k, _)| k == id) {
            return Some(bytes.clone());
        }
        self.pack.lock().ok()?.as_mut()?.read(id).ok()?
    }

    pub fn has_pack(&self) -> bool {
        self.pack.try_lock().is_ok_and(|pack| pack.is_some())
    }

    pub fn downloading(&self, id: &BlockId) -> bool {
        self.pending.lock().unwrap().contains_key(id)
    }
    fn mark(&self, id: BlockId) -> InFlight<'_> {
        *self.pending.lock().unwrap().entry(id).or_default() += 1;
        InFlight(self, id)
    }

    pub fn store(&self, id: BlockId, bytes: &[u8]) {
        if self.allowed.get(&id) != Some(&bytes.len()) {
            return;
        }
        let mut cache = self.cache.lock().unwrap();
        if cache.iter().any(|(k, _)| k == &id) {
            return;
        }
        if cache.len() == 32 {
            cache.pop_front();
        }
        cache.push_back((id, bytes.to_vec()));
    }
}

pub(crate) fn endpoint(raw: &str) -> Result<Url> {
    let u = Url::parse(raw)?;
    let local = matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if (u.scheme() != "https" && !(local && u.scheme() == "http"))
        || u.query().is_some()
        || u.fragment().is_some()
        || !u.username().is_empty()
        || u.password().is_some()
    {
        return Err("use a trusted https endpoint".into());
    }
    Ok(u)
}

struct InFlight<'a>(&'a Catalog, BlockId);
impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let mut map = self.0.pending.lock().unwrap();
        let count = map.get_mut(&self.1).unwrap();
        *count -= 1;
        if *count == 0 {
            map.remove(&self.1);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Route {
    Normal,
    Peer,
    Origin,
}

impl Client {
    pub(crate) async fn load(&self, path: &str, offset: usize, len: usize) -> Result<Vec<u8>> {
        let e = self
            .inner
            .catalog
            .files
            .get(path)
            .ok_or("unknown media path")?;
        let end = offset
            .checked_add(len)
            .filter(|end| *end <= e.size)
            .ok_or("range outside asset")?;
        let mut out = Vec::new();
        out.try_reserve_exact(len)?;
        let mut i = offset / BLOCK;
        while i * BLOCK < end && out.len() < len {
            if self.inner.stopped.load(Relaxed) {
                return Err("closed".into());
            }
            // Rotate only complete, distinct public blocks in this requested
            // range. The other side of the pair starts on the opposite parity.
            let count = (end / BLOCK).saturating_sub(i).min(16) & !1;
            if count >= 2 && i * BLOCK >= offset {
                let lane = self.inner.stripe();
                // A newcomer can begin its first read before ICE completes.
                // Vary just the first two full blocks locally. Never hold the
                // player's read waiting for signaling or download extra data.
                let opening = lane.is_none()
                    && i == 0
                    && self.inner.rate() >= 768
                    && self.inner.stats.origin.get() == 0
                    && !self.inner.catalog.has_pack()
                    && !self.inner.peers.lock().unwrap().iter().any(|p| p.ready());
                if lane.is_some() || opening {
                    let count = if opening { 2 } else { count };
                    let ids = &e.blocks[i..i + count];
                    if ids.iter().collect::<HashSet<_>>().len() == count
                        && ids.iter().all(|id| {
                            hash(id).is_ok_and(|key| {
                                self.inner.catalog.allowed.get(&key) == Some(&BLOCK)
                            })
                        })
                    {
                        let start = out.len();
                        out.resize(start + count * BLOCK, 0);
                        self.read_stripe(e, i, lane, &mut out[start..]).await?;
                        i += count;
                        continue;
                    }
                }
            }
            let pair = (i + 1) * BLOCK < end
                && self
                    .inner
                    .peers
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|p| p.ready() && p.offered.load(Relaxed) > 0)
                    .count()
                    >= 2;
            let (first, second) = if pair {
                let (a, b) = tokio::join!(
                    self.block(e, i, Route::Normal),
                    self.block(e, i + 1, Route::Normal)
                );
                (a?, Some(b?))
            } else {
                (self.block(e, i, Route::Normal).await?, None)
            };
            for data in std::iter::once(first).chain(second) {
                let start = offset.saturating_sub(i * BLOCK);
                let stop = (end - i * BLOCK).min(data.len());
                out.extend_from_slice(&data[start..stop]);
                i += 1;
            }
        }
        Ok(out)
    }

    // The output slice covers only complete blocks. Write to the original
    // offsets regardless of the pairing order, including for range reads.
    async fn read_stripe(
        &self,
        entry: &Entry,
        base: usize,
        assigned: Option<usize>,
        out: &mut [u8],
    ) -> Result<()> {
        let lane = assigned.unwrap_or_else(|| {
            use std::hash::{BuildHasher, RandomState};
            RandomState::new().hash_one(base) as usize & 1
        });
        let count = out.len() / BLOCK;
        let index = |pos: usize| ((lane & !1) + (pos ^ (lane & 1))) % count;
        let read = |pos, route| self.block(entry, base + index(pos), route);
        let mut put = |pos, data: Vec<u8>| {
            let at = index(pos) * BLOCK;
            out[at..at + BLOCK].copy_from_slice(&data);
        };
        let before = self.inner.stats.origin.get();
        put(
            0,
            read(
                0,
                if assigned.is_some() {
                    Route::Peer
                } else {
                    Route::Origin
                },
            )
            .await?,
        );
        let cold = self.inner.stats.origin.get() > before;
        for pos in (1..count).step_by(2) {
            // Don't split a fast connection into two slower streams and
            // then mistake those samples for congestion.
            if cold && self.inner.fast_origin() {
                for j in pos..(pos + 2).min(count) {
                    put(j, read(j, Route::Origin).await?);
                }
                continue;
            }
            let paired = self
                .inner
                .stripe()
                .is_some_and(|id| assigned.is_none_or(|expected| id == expected));
            let next = read(pos, if paired { Route::Peer } else { Route::Normal });
            if pos + 1 < count {
                let route = if paired && cold {
                    Route::Origin
                } else {
                    Route::Normal
                };
                let (a, b) = tokio::join!(next, read(pos + 1, route));
                put(pos, a?);
                put(pos + 1, b?);
            } else {
                put(pos, next.await?);
            }
        }
        Ok(())
    }

    async fn block(&self, entry: &Entry, i: usize, route: Route) -> Result<Vec<u8>> {
        if self.inner.stopped.load(Relaxed) {
            return Err("closed".into());
        }
        let name = &entry.blocks[i];
        let id = hash(name)?;
        let expected = (entry.size - i * BLOCK).min(BLOCK);
        let s = &self.inner;
        let source = s.catalog.clone();
        if let Some(data) = tokio::task::spawn_blocking(move || source.local(&id)).await? {
            s.stats.local.add(data.len());
            return Ok(data);
        }
        let public = s.catalog.allowed.get(&id) == Some(&expected);
        let peer = if public && route != Route::Origin {
            s.receive(id, expected, route == Route::Peer).await
        } else {
            None
        };
        if s.stopped.load(Relaxed) {
            return Err("closed".into());
        }
        use crate::rtc::Transfer;
        let _marker;
        let data = match peer {
            Some(Transfer::Verified(bytes)) => {
                s.stats.peer.add(bytes.len());
                bytes
            }
            other => {
                _marker = (route != Route::Normal).then(|| s.catalog.mark(id));
                let url = s
                    .pin
                    .join(&format!("/assets/blocks/{}/{}.bin", &name[..2], name))?;
                let mut request = s.http.get(url);
                if let Some(ticket) = s.ticket.lock().unwrap().clone() {
                    request = request.header("X-Infinite-Delivery", ticket);
                }
                if let Some(Transfer::UnverifiedPrefix(bytes)) = other {
                    if let Some(repair) = request.try_clone() {
                        let at = Instant::now();
                        if let Ok((data, used)) = repair_block(repair, bytes, expected, id).await {
                            s.origin.lock().unwrap().sample(
                                expected - used,
                                at.elapsed(),
                                Instant::now(),
                            );
                            s.stats.resumed.add(used);
                            s.stats.peer.add(used);
                            s.stats.origin.add(expected - used);
                            s.catalog.store(id, &data);
                            return Ok(data);
                        }
                    }
                }
                if s.stopped.load(Relaxed) {
                    return Err("closed".into());
                }
                let at = Instant::now();
                let result: Result<Vec<u8>> = async {
                    let data = bounded(request.send().await?, expected).await?;
                    if data.len() != expected || Sha256::digest(&data)[..] != id {
                        return Err("origin hash mismatch".into());
                    }
                    Ok(data)
                }
                .await;
                if public {
                    let mut rate = s.origin.lock().unwrap();
                    if result.is_ok() {
                        rate.sample(expected, at.elapsed(), Instant::now());
                    } else {
                        rate.failed(Instant::now());
                    }
                }
                let data = result?;
                s.stats.origin.add(data.len());
                data
            }
        };
        s.catalog.store(id, &data);
        Ok(data)
    }
}

// A server may ignore Range and send a complete 200. An inconsistent range
// or an untrusted prefix never reaches the cache. Retry once without Range.
pub(super) async fn repair_block(
    request: reqwest::RequestBuilder,
    mut prefix: Vec<u8>,
    size: usize,
    id: BlockId,
) -> Result<(Vec<u8>, usize)> {
    let offset = prefix.len();
    if offset == 0 || offset >= size {
        return Err("invalid prefix".into());
    }
    let response = request
        .header("Range", format!("bytes={offset}-"))
        .send()
        .await?;
    let used = match response.status().as_u16() {
        200 => {
            prefix.clear();
            0
        }
        206 if response
            .headers()
            .get("Content-Range")
            .and_then(|v| v.to_str().ok())
            == Some(&format!("bytes {offset}-{}/{size}", size - 1)) =>
        {
            offset
        }
        _ => return Err("unexpected block range".into()),
    };
    prefix.extend(body(response, size - used).await?);
    if prefix.len() != size || Sha256::digest(&prefix)[..] != id {
        return Err("repaired hash mismatch".into());
    }
    Ok((prefix, used))
}
