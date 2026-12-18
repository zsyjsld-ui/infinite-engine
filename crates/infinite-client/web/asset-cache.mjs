// All keys are content digests. Check bytes after every read, including
// hits in persistent storage. Keep eviction metadata separate from blobs.
const MiB = 1024 * 1024;
const MAX_ENTRIES = 4096;
const STORAGE_TIMEOUT_MS = 2000;
class StorageTimeout extends Error {}

// An optional browser cache must not hold the manifest or a verified block
// indefinitely if the storage process never completes a request.
function bounded(operation, cancel) {
  let timer;
  const deadline = new Promise((_, reject) => {
    timer = setTimeout(() => {
      reject(new StorageTimeout('Asset storage timeout'));
      try { cancel?.(); } catch { /* Transaction may already be complete. */ }
    }, STORAGE_TIMEOUT_MS);
  });
  return Promise.race([operation, deadline]).finally(() => clearTimeout(timer));
}

function openDatabase() {
  return new Promise((resolve, reject) => {
    const request = globalThis.indexedDB.open('infinite-public-assets-v1', 1);
    let expired = false;
    const timeout = setTimeout(() => { expired = true; reject(Error('Asset storage timeout')); }, STORAGE_TIMEOUT_MS);
    request.onupgradeneeded = () => {
      request.result.createObjectStore('bytes');
      request.result.createObjectStore('meta').createIndex('used', 'used');
    };
    request.onerror = () => { clearTimeout(timeout); reject(request.error); };
    request.onsuccess = () => {
      clearTimeout(timeout);
      const db = request.result;
      if (expired) { db.close(); return; }
      db.onversionchange = () => db.close();
      resolve(db);
    };
  });
}

// A single read-write transaction keeps the byte limit valid across tabs.
// The totals record has no "used" key, so it cannot enter the LRU index.
function access(db, key, limit, data, protectedKeys) {
  const tx = db.transaction(['bytes','meta'], 'readwrite');
  return bounded(new Promise((resolve, reject) => {
    const meta = tx.objectStore('meta'), bytes = tx.objectStore('bytes');
    const old = meta.get(key);
    let result;
    tx.oncomplete = () => resolve(result);
    tx.onabort = () => reject(tx.error);
    if (!data) {
      const read = bytes.get(key);
      read.onsuccess = () => {
        result = read.result;
        if (old.result) meta.put({...old.result, used:Date.now()}, key);
      };
      return;
    }
    const state = meta.get(0);
    state.onsuccess = () => {
      const total = state.result ?? {size:0, count:0};
      if (old.result) {
        total.size -= old.result.size;
        total.count--;
        meta.delete(key);
      }
      const commit = () => {
        bytes.put(data, key);
        meta.put({size:data.byteLength, used:Date.now()}, key);
        meta.put({size:total.size + data.byteLength, count:total.count + 1}, 0);
      };
      const fits = () => total.size + data.byteLength <= limit && total.count < MAX_ENTRIES;
      if (fits()) return commit();
      const oldest = meta.index('used').openCursor();
      oldest.onsuccess = () => {
        const row = oldest.result;
        if (!row) { tx.abort(); return; }
        if (protectedKeys.has(row.primaryKey)) { row.continue(); return; }
        total.size -= row.value.size;
        total.count--;
        bytes.delete(row.primaryKey);
        row.delete();
        if (fits()) commit();
        else row.continue();
      };
    };
  }), () => tx.abort());
}

export class AssetCache {
  constructor(limit = 128 * MiB) {
    if (!Number.isSafeInteger(limit) || limit < 0) throw RangeError('Invalid cache limit');
    this.limit = limit;
    this.memory = new Map();
    this.protectedKeys = new Set();
    this.bytes = 0;
    this.persistent = false;
    this.ready = limit ? this.#start() : Promise.resolve();
  }

  async #start() {
    try {
      const {quota} = await bounded(globalThis.navigator?.storage?.estimate?.()) ?? {};
      if (quota > 0) this.limit = Math.min(this.limit, Math.floor(quota / 8));
    } catch { /* No estimate is required. */ }
    try {
      this.db = await openDatabase();
      this.persistent = true;
    } catch { /* Storage may be disabled. */ }
  }

  // Keep this page's startup set ahead of speculative content when it
  // fits comfortably. Storage eviction by another page remains possible.
  protect(keys, size) {
    this.protectedKeys = size <= Math.min(this.limit, 16 * MiB) / 2
      ? new Set(keys) : new Set();
  }

  #failed(error) {
    this.persistent = false;
    // Quota errors can leave usable entries. Only abandon a hung database.
    if (error instanceof StorageTimeout && this.db) {
      const db = this.db;
      this.db = null;
      try { db.close(); } catch { /* Already closing. */ }
    }
  }

  async get(key) {
    await this.ready;
    if (this.memory.has(key)) {
      const hit = this.memory.get(key);
      this.memory.delete(key);
      this.memory.set(key, hit);
      return hit;
    }
    if (this.db) {
      try { return await access(this.db, key, this.limit); }
      catch (error) { this.#failed(error); }
    }
  }

  async put(key, data) {
    await this.ready;
    if (this.memory.has(key)) {
      this.bytes -= this.memory.get(key).byteLength;
      this.memory.delete(key);
    }
    if (data.byteLength > this.limit) return;
    if (this.db && this.persistent) {
      try { await access(this.db, key, this.limit, data, this.protectedKeys); return; }
      catch (error) { this.#failed(error); }
    }
    // Quota exhaustion must not prevent reads of older persistent entries.
    const budget = Math.min(this.limit, 16 * MiB);
    if (data.byteLength > budget) return;
    while (this.bytes + data.byteLength > budget || this.memory.size >= MAX_ENTRIES) {
      let oldest;
      for (const item of this.memory.keys()) {
        if (!this.protectedKeys.has(item)) { oldest = item; break; }
      }
      if (oldest === undefined) return;
      this.bytes -= this.memory.get(oldest).byteLength;
      this.memory.delete(oldest);
    }
    this.memory.set(key, data);
    this.bytes += data.byteLength;
  }
}
