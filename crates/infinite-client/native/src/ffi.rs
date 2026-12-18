use crate::{Client, Sample};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};

type Registry = Mutex<HashMap<u64, Arc<Client>>>;
fn clients() -> &'static Registry {
    static ALL: OnceLock<Registry> = OnceLock::new();
    ALL.get_or_init(Registry::default)
}
pub(crate) fn get(id: u64) -> Option<Arc<Client>> {
    clients().lock().ok()?.get(&id).cloned()
}
pub(crate) fn open(json: &[u8]) -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let Ok(opts) = serde_json::from_slice(json) else {
        return 0;
    };
    let Ok(c) = Client::open(opts) else { return 0 };
    let id = NEXT.fetch_add(1, Relaxed);
    clients().lock().unwrap().insert(id, Arc::new(c));
    id
}

/// # Safety
/// Pass initialized UTF-8 bytes for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ie_assets_open(data: *const u8, len: usize) -> u64 {
    if data.is_null() || !(1..=32768).contains(&len) {
        return 0;
    }
    open(unsafe { std::slice::from_raw_parts(data, len) })
}
#[unsafe(no_mangle)]
pub extern "C" fn ie_assets_consent(id: u64, receive: u32, share: u32) {
    if let Some(c) = get(id) {
        c.consent(receive == 1, share == 1)
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn ie_assets_sample(
    id: u64,
    flags: u32,
    rtt: u32,
    jitter: u32,
    frame: u32,
    queue: u32,
) {
    if let Some(c) = get(id) {
        c.update(Sample {
            foreground: flags & 1 != 0,
            connected: flags & 2 != 0,
            metered: flags & 4 != 0,
            combat: flags & 8 != 0,
            stalled: flags & 16 != 0,
            rtt_ms: rtt,
            jitter_ms: jitter,
            frame_ms: frame,
            queued_bytes: queue,
        })
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn ie_assets_map_loaded(id: u64, ms: u32) {
    if let Some(c) = get(id) {
        c.map_loaded(ms)
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn ie_assets_close(id: u64) {
    let removed = clients().lock().unwrap().remove(&id);
    if let Some(c) = removed {
        c.stop();
    }
}

/// # Safety
/// name must point to len initialized bytes. A non-null destination must
/// have capacity writable bytes and may not overlap name.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ie_assets_read(
    id: u64,
    name: *const u8,
    len: usize,
    dest: *mut u8,
    capacity: usize,
) -> i64 {
    if name.is_null() || !(1..=1024).contains(&len) {
        return -1;
    }
    let Some(c) = get(id) else { return -1 };
    let Ok(path) = std::str::from_utf8(unsafe { std::slice::from_raw_parts(name, len) }) else {
        return -1;
    };
    let Some(size) = c.size(path) else { return -1 };
    if dest.is_null() {
        return size as i64;
    }
    if size > capacity {
        return -1;
    }
    let Ok(data) = c.read(path) else { return -1 };
    if data.len() != size {
        return -1;
    }
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), dest, data.len()) };
    size as i64
}

/// # Safety
/// A non-null destination must have capacity writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ie_assets_status(id: u64, dest: *mut u8, capacity: usize) -> i64 {
    let Some(c) = get(id) else { return -1 };
    let Ok(data) = serde_json::to_vec(&c.status()) else {
        return -1;
    };
    if !dest.is_null() {
        if capacity < data.len() {
            return -1;
        }
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), dest, data.len()) };
    }
    data.len() as i64
}

/// # Safety
/// The caller supplies len valid path bytes and a disjoint destination
/// writable for count bytes. No caller memory is retained.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ie_assets_read_range(
    id: u64,
    name: *const u8,
    len: usize,
    offset: usize,
    dest: *mut u8,
    count: usize,
) -> i64 {
    if name.is_null() || !(1..=1024).contains(&len) || dest.is_null() {
        return -1;
    }
    let Some(c) = get(id) else { return -1 };
    let Ok(path) = std::str::from_utf8(unsafe { std::slice::from_raw_parts(name, len) }) else {
        return -1;
    };
    let Ok(data) = c.read_range(path, offset, count) else {
        return -1;
    };
    if data.len() != count {
        return -1;
    }
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), dest, count) };
    count as i64
}

/// The callback must copy the borrowed bytes synchronously. The library
/// never dereferences the opaque context or retains the callback.
#[unsafe(no_mangle)]
pub extern "C" fn ie_assets_incidents(
    id: u64,
    receive: Option<extern "C" fn(*const u8, usize, *mut std::ffi::c_void)>,
    context: *mut std::ffi::c_void,
) -> i32 {
    let (Some(c), Some(receive)) = (get(id), receive) else { return 0 };
    let data = c.incident_bundle();
    receive(data.as_ptr(), data.len(), context);
    1
}
