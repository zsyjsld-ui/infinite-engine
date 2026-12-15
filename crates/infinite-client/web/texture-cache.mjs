// Bounded GPU texture admission, priority loading, active-clip pinning,
// per-frame GPU upload byte budgeting, raw/indexed texture registration,
// and exponential backoff retry on transient CDN/network failures.

const DEFAULT_MAX_TEXTURE_BYTES = 192 * 1024 * 1024;
const DEFAULT_MAX_UPLOAD_BYTES_PER_FRAME = 8 * 1024 * 1024;
const MIN_BUDGET_BYTES = 256 * 1024;
const BASE_RETRY_FRAMES = 120;
const MAX_RETRY_FRAMES = 3600;

export class BoundedTextureCache {
  constructor({
    uploadTexture,
    uploadRows = null,
    deleteTexture,
    fetchBitmap = null,
    readAsset = null,
    onUpload = null,
    maxBytes = DEFAULT_MAX_TEXTURE_BYTES,
    targetBytes = null,
    maxUploadBytesPerFrame = DEFAULT_MAX_UPLOAD_BYTES_PER_FRAME,
    maxConcurrent = 4,
  }) {
    if (typeof uploadTexture !== 'function' || typeof deleteTexture !== 'function') {
      throw Error('Texture cache requires uploadTexture and deleteTexture callbacks');
    }
    this.uploadTexture = uploadTexture;
    this.uploadRows = uploadRows;
    this.deleteTexture = deleteTexture;
    this.onUpload = onUpload;
    this.maxConcurrent = Math.max(1, maxConcurrent | 0);
    this.setBudget(maxBytes, targetBytes);
    this.setUploadBudget(maxUploadBytesPerFrame);

    this.fetchBitmap =
      fetchBitmap ??
      (async (url, signal) => {
        const started = this.onUpload ? performance.now() : 0;
        let blob;
        if (readAsset) {
          blob = new Blob([await readAsset(url, {signal})]);
        } else {
          const response = await fetch(url, {signal});
          if (!response.ok) throw new Error(`图片 HTTP ${response.status}`);
          blob = await response.blob();
        }
        signal?.throwIfAborted();
        const resourceBytes = blob.size;
        const bitmap = await createImageBitmap(blob);
        this.onUpload?.({
          type: 'resource',
          durationMs: performance.now() - started,
          bytes: resourceBytes,
        });
        return bitmap;
      });

    this.textures = new Map();
    this.highQueue = [];
    this.normalQueue = [];
    this.highReadyUploads = [];
    this.normalReadyUploads = [];
    this.pinned = new Set();
    this.frame = 0;
    this.gpuBusy = false;
    this.frameUploadedBytes = this.frameUploadMs = this.frameTransfers = 0;
    this.readyRevision = 0;
    this.loading = 0;
    this.inFlight = new Set();
    this.retired = 0;
    this.readyBytes = 0;
    this.textureBytes = 0;
    this.partialBytes = this.surfaceBytes = 0;
    this.paused = false;
    this.evictions = 0;
    this.evictedBytes = 0;
    this.deferredUploads = 0;
    this.failures = [];
  }

  setBudget(maxBytes, targetBytes = null) {
    const clampedMax = Math.max(MIN_BUDGET_BYTES, Math.floor(maxBytes));
    const clampedTarget =
      targetBytes != null
        ? Math.min(clampedMax, Math.max(MIN_BUDGET_BYTES >> 1, Math.floor(targetBytes)))
        : Math.floor((clampedMax * 5) / 6);
    this.maxBytes = clampedMax;
    this.targetBytes = clampedTarget;
  }

  setUploadBudget(maxUploadBytesPerFrame) {
    this.maxUploadBytesPerFrame = Math.max(
      4096,
      Math.floor(Number(maxUploadBytesPerFrame) || DEFAULT_MAX_UPLOAD_BYTES_PER_FRAME),
    );
  }

  // texStorage2D reserves the whole image on the first stripe. The
  // decoded source and its GPU allocation can be live at the same time.
  get residentBytes() {
    return this.textureBytes + this.partialBytes + this.surfaceBytes;
  }

  get queuedCount() {
    return this.highQueue.length + this.normalQueue.length +
      this.highReadyUploads.length + this.normalReadyUploads.length;
  }

  get queue() {
    const out = [];
    if (this.highQueue.length) out.push(...this.highQueue);
    if (this.normalQueue.length) out.push(...this.normalQueue);
    if (this.highReadyUploads.length) out.push(...this.highReadyUploads.map(r => r.item));
    if (this.normalReadyUploads.length) out.push(...this.normalReadyUploads.map(r => r.item));
    return out;
  }

  beginFrame(frame, ownerClips) {
    // A cutover can re-pin a different owner between two draws. Only the
    // next rendered frame earns another upload allowance.
    if (this.frame !== frame) {
      this.frame = frame;
      this.frameUploadedBytes = this.frameUploadMs = this.frameTransfers = 0;
    }
    this.pinned.clear();
    if (ownerClips) for (const clip of Object.values(ownerClips)) this.pin(clip?.texture);
    this.flushUploads();
    this.pump();
  }

  // View-only demand expires after two missed frames. Explicit loads and
  // pinned clips survive scrolling. Retire by identity before aborting.
  endFrame() {
    if (!this.inFlight.size && !this.queuedCount) return;
    const stale = item => {
      if (this.textures.get(item.url) !== item) return true;
      if (!item.viewOnly || this.frame-item.last < 2 || this.pinned.has(item.url)) return false;
      this.textures.delete(item.url);
      item.controller?.abort();
      this.retired++;
      return true;
    };
    for (const item of this.inFlight) {
      if (!item.uploading && !item.texture && !item.failed) stale(item);
    }
    this.#pruneQueues(stale);
    this.pump();
  }

  #pruneQueues(stale) {
    for (const queue of [this.highQueue,this.normalQueue,this.highReadyUploads,this.normalReadyUploads]) {
      let used = 0;
      for (const entry of queue) {
        if (!stale(entry.item ?? entry)) queue[used++] = entry;
        else if (entry.item) {
          this.#release(entry);
        }
      }
      queue.length = used;
    }
  }

  // Only confirmed next-scene demand can inherit a decode or partial
  // allocation. Keep its original upload cursor and frame accounting.
  retirePending(keep) {
    this.pinned.clear();
    for (const [url,item] of this.textures) {
      if (item.texture) continue;
      if (!item.failed && keep?.(url)) {
        item.last=this.frame;
        item.viewOnly=true;
        continue;
      }
      this.textures.delete(url);
      item.controller?.abort();
    }
    this.#pruneQueues(item=>this.textures.get(item.url)!==item);
  }

  pin(url) {
    if (url) this.pinned.add(url);
  }

  // Register a pre-uploaded raw texture (`actor-rgba` or 8-bit `indexed8`) directly into the bounded cache.
  registerUploaded(url, uploaded, pinned = false, reloadable = false) {
    if (!url || !uploaded?.texture) return null;
    const prev = this.textures.get(url);
    prev?.controller?.abort();
    if (prev?.uploading) this.#cancelUpload(prev);
    if (prev?.texture) {
      this.deleteTexture(prev.texture);
      this.textureBytes = Math.max(0, this.textureBytes - prev.bytes);
    }
    const item = {
      url,
      last: this.frame,
      queued: false,
      uploading: false,
      priority: Boolean(pinned),
      manual: !reloadable,
      failed: false,
      failCount: 0,
      texture: uploaded.texture,
      width: uploaded.width,
      height: uploaded.height,
      bytes: uploaded.bytes,
      indexed: Boolean(uploaded.indexed),
      indexedSemantic: Boolean(uploaded.indexedSemantic),
    };
    this.textures.set(url, item);
    if (pinned) this.pinned.add(url);
    this.textureBytes += uploaded.bytes;
    this.readyRevision++;
    if (this.textureBytes > this.maxBytes) {
      this.evictIfNeeded();
    }
    return item;
  }

  discard(url) {
    const item = this.textures.get(url);
    if (!item) return;
    this.textures.delete(url);
    item.controller?.abort();
    if (item.uploading) this.#cancelUpload(item);
    if (item.texture) {
      this.deleteTexture(item.texture);
      this.textureBytes -= item.bytes;
      this.readyRevision++;
    }
  }

  // Takes ownership of a decoded arrival image, even on a resident hit.
  request(url, highPriority = false, raw = null, viewOnly = false, prepared = null) {
    if (prepared && (this.paused || !url || raw || this.textures.has(url))) {
      prepared.close();
      prepared=null;
    }
    if (!url) return null;
    let item = this.textures.get(url);
    if (this.paused) return item?.texture ? item : null;
    if (highPriority) this.pinned.add(url);
    if (!item) {
      item = {
        url,
        last: this.frame,
        queued: true,
        viewOnly,
        uploading: false,
        priority: Boolean(highPriority),
        failed: false,
        failCount: 0,
      };
      this.textures.set(url, item);
      this.#enqueue(item, raw, prepared);
    } else if (item.failed && !item.queued && !item.uploading && this.frame >= (item.retryAtFrame ?? 0)) {
      item.failed = false;
      item.queued = true;
      item.priority = Boolean(highPriority);
      this.#enqueue(item, raw);
    } else if (highPriority && !item.priority) {
      item.priority = true;
      if (item.queued) {
        const idx = this.normalQueue.indexOf(item);
        if (idx !== -1) {
          this.normalQueue.splice(idx, 1);
          this.highQueue.push(item);
          this.pump();
        }
      } else if (item.uploading) {
        const rIdx = this.normalReadyUploads.findIndex(r => r.item === item);
        if (rIdx !== -1) {
          const [entry] = this.normalReadyUploads.splice(rIdx, 1);
          this.highReadyUploads.push(entry);
        }
      }
    }
    if (!viewOnly) item.viewOnly = false;
    item.last = this.frame;
    return item.texture ? item : null;
  }

  #enqueue(item, raw, prepared) {
    if (!raw && !prepared) {
      (item.priority ? this.highQueue : this.normalQueue).push(item);
      this.pump();
      return;
    }
    // Scene-owned byte arrays need no download or extra decoded allocation.
    // Retain their original format even when reloading after eviction.
    const bitmap=raw ?? prepared;
    const estimatedBytes = bitmap.width * bitmap.height * (raw?.format === 'indexed8' ? 1 : 4);
    item.queued = false;
    item.uploading = true;
    this.readyBytes += estimatedBytes;
    (item.priority ? this.highReadyUploads : this.normalReadyUploads)
      .push({item, bitmap, estimatedBytes, raw:Boolean(raw)});
    // Never delete textures referenced by geometry still awaiting drawArrays.
    this.flushUploads(false);
  }

  #release(entry) {
    this.readyBytes -= entry.estimatedBytes;
    if (entry.reserved) this.partialBytes -= entry.estimatedBytes;
    if (entry.partial) this.deleteTexture(entry.partial);
    entry.bitmap.close?.();
  }

  #cancelUpload(item) {
    for (const queue of [this.highReadyUploads,this.normalReadyUploads]) {
      const i = queue.findIndex(e => e.item === item);
      if (i >= 0) this.#release(queue.splice(i,1)[0]);
    }
  }

  flushUploads(evict = true) {
    if (this.paused) return;
    while (this.highReadyUploads.length > 0 || this.normalReadyUploads.length > 0) {
      const nextQueue = this.highReadyUploads.length > 0 ? this.highReadyUploads : this.normalReadyUploads;
      const candidate = nextQueue[0];
      const {item, bitmap, estimatedBytes} = candidate;
      if (this.textures.get(item.url) !== item) {
        this.#release(nextQueue.shift());
        continue;
      }
      // Budget the aggregate of all flushes, including async decode arrivals.
      // A row (or one indivisible legacy upload) always makes progress.
      // Keep owner and visible landing demand live. Restrict only
      // secondary work while a previous post-cut submission is pending.
      const paced=this.gpuBusy && !item.priority;
      const limit = paced ? Math.min(1024*1024,this.maxUploadBytesPerFrame) : this.maxUploadBytesPerFrame;
      const split = this.uploadRows && (candidate.partial || estimatedBytes > Math.min(limit, 1024*1024));
      const stride = estimatedBytes / bitmap.height;
      const left = limit - this.frameUploadedBytes;
      if (this.frameTransfers >= (paced ? 4 : 24) || this.frameUploadMs >= (paced ? 1 : 3) ||
          (this.frameUploadedBytes && (split ? stride : estimatedBytes) > left)) {
        this.deferredUploads++;
        break;
      }
      const start = performance.now();
      this.frameTransfers++;
      try {
        let uploaded;
        if (split) {
          const y = candidate.y ?? 0;
          const rows = Math.min(bitmap.height-y, Math.max(1, Math.floor(Math.min(left,1024*1024)/stride)));
          uploaded = this.uploadRows(candidate, y, rows);
          candidate.y = y+rows;
          this.frameUploadedBytes += rows*stride;
          if (candidate.y < bitmap.height) {
            if (candidate.partial && !candidate.reserved) {
              candidate.reserved = true;
              this.partialBytes += estimatedBytes;
            }
            continue;
          }
          candidate.partial = null;
        } else {
          uploaded = this.uploadTexture(bitmap, bitmap.width, bitmap.height, candidate.raw);
          this.frameUploadedBytes += uploaded.bytes;
        }
        item.uploading = false;
        item.texture = uploaded.texture;
        item.width = uploaded.width;
        item.height = uploaded.height;
        item.bytes = uploaded.bytes;
        item.indexed = Boolean(uploaded.indexed);
        item.indexedSemantic = Boolean(uploaded.indexedSemantic);
        item.failCount = 0;
        item.last = this.frame;
        this.textureBytes += uploaded.bytes;
        this.readyRevision++;
        if (evict && this.textureBytes > this.maxBytes) {
          this.evictIfNeeded();
        }
      } catch (error) {
        this.#recordFailure(item, error);
      } finally {
        this.frameUploadMs += performance.now() - start;
      }
      this.#release(nextQueue.shift());
    }
  }

  #recordFailure(item, error) {
    item.failed = true;
    item.uploading = false;
    item.failCount = (item.failCount ?? 0) + 1;
    const backoff = Math.min(MAX_RETRY_FRAMES, BASE_RETRY_FRAMES * 2 ** (item.failCount - 1));
    item.retryAtFrame = this.frame + backoff;
    if (this.failures.length >= 128) this.failures.shift();
    this.failures.push({
      url: item.url,
      attempt: item.failCount,
      retryAtFrame: item.retryAtFrame,
      message: error?.message ?? String(error),
    });
  }

  pump() {
    if (this.paused) return;
    // Decode backpressure is separate from the GPU residency budget.
    // Already running jobs may finish. Keep one foreground escape slot
    // when only low-priority decoded images are waiting for upload.
    const limit = Math.min(this.maxBytes / 4, this.maxUploadBytesPerFrame * 2);
    while (this.loading < this.maxConcurrent && (this.highQueue.length || this.normalQueue.length)) {
      if ((this.readyBytes >= limit || this.highReadyUploads.length + this.normalReadyUploads.length >= 32) &&
          !(this.highQueue.length && !this.highReadyUploads.length && this.loading === 0)) break;
      const item = this.highQueue.length > 0 ? this.highQueue.shift() : this.normalQueue.shift();
      if (this.textures.get(item.url) !== item) continue;
      item.queued = false;
      item.controller = new AbortController();
      const {signal} = item.controller;
      this.loading++;
      this.inFlight.add(item);
      Promise.resolve()
        .then(() => {
          signal.throwIfAborted();
          return this.fetchBitmap(item.url,signal);
        })
        .then(bitmap => {
          if (signal.aborted || this.textures.get(item.url) !== item) {
            bitmap.close?.();
            return;
          }
          const estimatedBytes = Math.max(4, (bitmap.width || 1) * (bitmap.height || 1) * 4);
          item.uploading = true;
          this.readyBytes += estimatedBytes;
          const entry = { item, bitmap, estimatedBytes };
          if (item.priority) this.highReadyUploads.push(entry);
          else this.normalReadyUploads.push(entry);
          this.flushUploads();
        })
        .catch(error => {
          if (!signal.aborted && this.textures.get(item.url) === item) this.#recordFailure(item, error);
        })
        .finally(() => {
          item.controller = null;
          this.loading--;
          this.inFlight.delete(item);
          this.pump();
        });
    }
  }

  // Opportunistic reclamation must never cause a visible sheet to be
  // re-uploaded on the next frame, or erase a host's only direct upload.
  trimCold(target, limit = Infinity) {
    if (this.residentBytes <= target) return 0;
    const cold = [];
    for (const item of this.textures.values()) {
      if (item.texture && !item.manual && item.last < this.frame && !this.pinned.has(item.url))
        cold.push(item);
    }
    cold.sort((a,b)=>a.last-b.last || b.bytes-a.bytes);
    let removed = 0;
    for (const item of cold) {
      if (this.residentBytes <= target || removed >= limit) break;
      this.#evict(item);
      removed++;
    }
    return removed;
  }

  #evict(item) {
    this.deleteTexture(item.texture);
    this.textureBytes = Math.max(0, this.textureBytes - item.bytes);
    this.evictions++;
    this.evictedBytes += item.bytes;
    this.textures.delete(item.url);
    this.readyRevision++;
  }

  evictIfNeeded() {
    if (this.textureBytes <= this.maxBytes) return 0;
    const stale = [];
    const currentUnpinned = [];
    for (const [, item] of this.textures) {
      if (!item.texture || this.pinned.has(item.url)) continue;
      if (item.last < this.frame) stale.push(item);
      else currentUnpinned.push(item);
    }
    stale.sort((a, b) => a.last - b.last || b.bytes - a.bytes);
    currentUnpinned.sort((a, b) => b.bytes - a.bytes);

    let count = 0;
    for (const item of stale) {
      if (this.textureBytes <= this.targetBytes) break;
      this.#evict(item);
      count++;
    }
    for (const item of currentUnpinned) {
      if (this.textureBytes <= this.maxBytes) break;
      this.#evict(item);
      count++;
    }
    return count;
  }
}
