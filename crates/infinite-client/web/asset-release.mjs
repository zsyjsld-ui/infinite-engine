import { BOOT, BLOCK, MAX_MANIFEST, MAX_FILE, assetKey, blockPath, validateManifest } from './asset-format.mjs';
import { AssetCache } from './asset-cache.mjs';
import { mountPack, publicBlocks } from './asset-pack.mjs';

const wait = ms => new Promise(resolve => setTimeout(resolve, ms));

async function digest(bytes) {
  const hash = await globalThis.crypto.subtle.digest('SHA-256', bytes);
  return Array.from(new Uint8Array(hash), n => n.toString(16).padStart(2,'0')).join('');
}

// Also limit decoded bytes for chunked responses and content encodings.
async function download(fetcher, url, limit, signal, ticket, progress, prefix) {
  const offset=prefix?.byteLength??0;
  const headers={};
  if (ticket) headers['X-Infinite-Delivery']=ticket;
  if (offset) headers.Range='bytes='+offset+'-';
  const response = await fetcher(url, {
    signal, cache:'no-store', credentials:'omit', referrerPolicy:'no-referrer',
    ...(ticket || offset ? {headers,redirect:'error'} : {}),
  });
  const resume=offset && response.status===206 &&
    response.headers.get('Content-Range')==='bytes '+offset+'-'+(limit-1)+'/'+limit;
  if ((!resume && response.status !== 200) || !response.body) {
    await response.body?.cancel();
    throw Error('资源请求失败 HTTP ' + response.status);
  }
  const reader = response.body.getReader();
  const parts = resume ? [prefix] : [];
  let total = resume ? offset : 0;
  for (;;) {
    const {done, value} = await reader.read();
    if (done) break;
    progress?.();
    total += value.byteLength;
    if (total > limit) {
      await reader.cancel();
      throw Error('资源超出预定长度');
    }
    parts.push(value);
  }
  const data = new Uint8Array(total);
  let at = 0;
  for (const part of parts) { data.set(part, at); at += part.byteLength; }
  return {data, used:resume?offset:0};
}

// The deployment page pins the manifest before any scene or WASM is read.
// One page keeps the same verified catalog through reconnects and cutovers.
export class AssetRelease {
  static async open(pin, options = {}) {
    const url = new URL(pin, globalThis.location?.href);
    const local = ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname);
    const match = /^\/assets\/releases\/([0-9a-f]{64})\.json$/.exec(url.pathname);
    if (!match || url.search || url.hash || url.username || url.password ||
        !(url.protocol === 'https:' || local && url.protocol === 'http:')) {
      throw Error('无效的资源版本入口');
    }
    if (!globalThis.crypto?.subtle) throw Error('资源校验需要安全上下文');
    const release = new AssetRelease(url, match[1], options);
    const raw = await release.#read(release.version, 0, url.href);
    release.files = validateManifest(JSON.parse(new TextDecoder('utf-8', {fatal:true}).decode(raw)));
    const boot = BOOT.map(key => release.files[release.scenePath(key)]);
    release.cache.protect?.([release.version, ...boot.flatMap(f => f.blocks)],
      boot.reduce((n, f) => n + f.size, raw.byteLength));
    if (release.delivery) {
      release.allowed=publicBlocks(release.files);
      await release.delivery.attach(release);
    }
    return release;
  }

  constructor(url, version, {
    cache = new AssetCache(), fetcher = globalThis.fetch?.bind(globalThis),
    concurrency = 4, maxRetries = 2, baseBackoffMs = 250, sleep = wait, delivery = null,
  }) {
    this.version = version;
    this.delivery=delivery;
    this.base = new URL('../', url);
    this.cache = cache;
    this.fetcher = fetcher;
    this.sleep = sleep;
    this.retries = Math.min(4, Math.max(0, maxRetries | 0));
    this.delay = Math.max(0, baseBackoffMs | 0);
    this.limit = Math.min(8, Math.max(1, concurrency | 0));
    this.counters = {networkBytes:0, cachedBytes:0, hits:0, coalesced:0, retries:0,
      corrupt:0, repaired:0, preloaded:0, preloadFailures:0, packBytes:0, peerBytes:0, peerFailures:0};
    this.pending = new Map();
    this.queue = [];
    this.active = 0;
    this.assembling = 0;
    this.preload = null;
  }

  snapshot() {
    return {version:this.version, persistent:Boolean(this.cache.persistent),
      ...this.counters, active:this.active, queued:this.queue.length};
  }

  async importPack(file) {
    this.allowed??=publicBlocks(this.files);
    const pack=await mountPack(file,this.allowed);
    this.pack=pack;
    return {count:pack.count,bytes:pack.bytes};
  }

  async #packed(id,size,allowed) {
    if (!this.pack || this.allowed.get(id)!==size) return null;
    try {
      const data=await this.pack.read(id);
      if (!data || (allowed && !allowed())) return null;
      if (data.length===size && await digest(data)===id) return data;
      this.counters.corrupt++;
    } catch { /* e.g. OS revoked read access */ }
    return null;
  }

  // Serving another player must never cause a download or a recursive request.
  async share(id,allowed=()=>true) {
    const size=this.allowed?.get(id);
    if (!size || !allowed()) return null;
    // Only await an origin request the local player has already started.
    // Never wait on another peer or trigger an upstream fetch on behalf of one.
    const job=this.pending.get(id);
    if (job?.origin && job.route) {
      const ready=await Promise.race([job.promise.catch(()=>null),wait(140)]);
      if (!allowed()) return null;
      if (ready) return ready;
    }
    const data=await this.cache.get(id);
    if (!allowed()) return null;
    if (data?.byteLength===size && await digest(data)===id) return data;
    return allowed()?this.#packed(id,size,allowed):null;
  }

  async #read(id, size, url, job) {
    const valid = async data => data instanceof Uint8Array &&
      (size ? data.byteLength === size : data.byteLength <= MAX_MANIFEST) &&
      await digest(data) === id;
    const hit = await this.cache.get(id);
    if (await valid(hit)) {
      this.counters.cachedBytes += hit.byteLength;
      this.counters.hits++;
      return hit;
    }
    if (hit) this.counters.corrupt++;
    const publicData=size && this.allowed?.get(id)===size;
    const delivery=publicData && this.delivery;
    if (publicData) {
      const packed=await this.#packed(id,size);
      if (packed) {
        this.counters.packBytes+=size;
        await this.cache.put(id,packed);
        return packed;
      }
    }
    if (job?.background && this.delivery?.onDemand) throw Error('资源尚未导入');
    let prefix;
    if (delivery?.request) {
      let data;
      try { data=await delivery.request(id,size,bytes=>{
        if (bytes instanceof Uint8Array && bytes.length>0 && bytes.length<size) prefix=bytes;
      },job?.route); } catch { this.counters.peerFailures++; }
      if (data) {
        const verified=await valid(data);
        delivery.checked?.(data,verified);
        if (verified) {
          this.counters.peerBytes+=size;
          await this.cache.put(id,data);
          return data;
        }
        this.counters.peerFailures++;
        this.counters.corrupt++;
      }
    }
    if (job) job.origin=true;
    // One optional range repair before the normal full-block retry budget.
    // Never publish an incomplete block, even to another local reader.
    for (let attempt = prefix ? -1 : 0;;attempt++) {
      const controller = new AbortController();
      // A paced transfer can take longer than one ordinary request. Bound
      // silence independently of total duration while bytes keep arriving.
      let timer;
      const progress=()=>{
        clearTimeout(timer);
        timer=setTimeout(()=>controller.abort(),15000);
      };
      progress();
      const deadline=delivery && setTimeout(()=>controller.abort(),120000);
      try {
        const started=performance.now();
        const {data,used} = await download(this.fetcher, url, size || MAX_MANIFEST, controller.signal,
          delivery?.ticket,delivery ? progress : undefined,attempt<0?prefix:undefined);
        const elapsed=performance.now()-started;
        this.counters.networkBytes += data.byteLength-used;
        if (!await valid(data)) {
          this.counters.corrupt++;
          throw Error('资源内容与发布版本不符');
        }
        this.counters.peerBytes+=used;
        if (delivery) {
          delivery.sourceBytes=(delivery.sourceBytes??0)+data.length-used;
          delivery.originResult?.(data.length-used,elapsed,used);
        }
        await this.cache.put(id, data);
        if (hit) this.counters.repaired++;
        return data;
      } catch (error) {
        if (attempt>=0) delivery?.originResult?.(0,0,0);
        if (job?.background || attempt >= this.retries) throw error;
      } finally { clearTimeout(timer); if (deadline) clearTimeout(deadline); }
      this.counters.retries++;
      if (attempt>=0) await this.sleep(this.delay * 2 ** attempt);
    }
  }

  #pump() {
    while (this.active < this.limit && this.queue.length) {
      const index = this.queue.findIndex(item => !item.background);
      const [job] = this.queue.splice(Math.max(0,index), 1);
      this.active++;
      const url = new URL(blockPath(job.id), this.base).href;
      const finish = () => {
        this.pending.delete(job.id);
        this.active--;
        this.#pump();
      };
      this.#read(job.id, job.size, url, job).finally(finish).then(job.resolve, job.reject);
    }
  }

  #block(file, index, background, route) {
    const id = file.blocks[index];
    const size = Math.min(BLOCK, file.size - index * BLOCK);
    let job = this.pending.get(id);
    if (job) {
      if (size !== job.size) throw Error('资源块长度冲突');
      if (!background) job.background = false;
      this.counters.coalesced++;
    } else {
      if (this.pending.size >= 256) throw Error('资源队列已满');
      job = {id, size, background, route};
      job.promise = new Promise((resolve,reject) => Object.assign(job,{resolve,reject}));
      this.pending.set(id,job);
      this.queue.push(job);
      this.#pump();
    }
    return job.promise;
  }

  #file(path) {
    const key = assetKey(path);
    const file = this.files[key];
    if (!file) throw Object.assign(Error('资源版本未收录 ' + key), {status:404});
    return file;
  }

  scenePath(path) {
    const key=assetKey(path);
    if (!key.endsWith('/scene.json') || !this.files[key]) return key;
    const compiled=key.slice(0,-4)+'isc1';
    return this.files[compiled]?.size ? compiled : key;
  }

  sizeOf(path) { return this.#file(path).size; }

  async read(path, {signal, background=false, task} = {}) {
    signal?.throwIfAborted();
    const file = this.#file(path);
    if (file.size + this.assembling > MAX_FILE) throw Error('资源组装内存不足');
    const out = new Uint8Array(file.size);
    this.assembling += file.size;
    let cursor = 0, seeded = -1, stopped = false, failure;
    // Seed different blocks on each side, then overlap the partner's block
    // with the next origin read. No barrier across accounts or map loads.
    const striped = async () => {
      if (background || this.limit<2 || !this.delivery?.stripe) return;
      while (cursor+1<file.blocks.length) {
        const lane=this.delivery.stripe();
        if (lane==null) break;
        const count=Math.min(16,Math.floor(file.size/BLOCK)-cursor)&~1;
        if (!count) break;
        const ids=file.blocks.slice(cursor,cursor+count);
        if (new Set(ids).size!==count || !ids.every(id=>this.allowed?.get(id)===BLOCK)) break;
        const read=async(pos,route)=>{
          signal?.throwIfAborted();
          const index=cursor+((lane&~1)+(pos^(lane&1)))%count;
          const bytes=await this.#block(file,index,false,route);
          signal?.throwIfAborted();
          out.set(bytes,index*BLOCK);
        };
        const before=this.counters.networkBytes;
        await read(0,'probe');
        // Resume normal parallel loading immediately on a fast origin or
        // after a change of partner, without fetching the seed twice.
        if (this.delivery.stripe()!==lane) {
          seeded=cursor+lane%count;
          break;
        }
        const cold=this.counters.networkBytes>before;
        for (let i=1;i<count;i+=2) {
          const active=this.delivery.stripe()===lane;
          const reads=[read(i,active?'peer':undefined)];
          if (i+1<count) reads.push(read(i+1,active && cold?'origin':undefined));
          // Finish both jobs before releasing the assembly memory budget.
          const results=await Promise.allSettled(reads);
          const error=results.find(r=>r.status==='rejected');
          if (error) throw error.reason;
        }
        cursor+=count;
      }
    };
    const worker = async () => {
      try {
        while (!stopped && cursor < file.blocks.length) {
          const index = cursor++;
          if (index===seeded) continue;
          if (background && task) await task.wait(signal);
          signal?.throwIfAborted();
          const optional=background && !task?.promoted;
          if (optional && (this.active>=this.limit-1 || this.queue.length || globalThis.document?.hidden))
            throw Error('Background asset slot unavailable');
          const bytes = await this.#block(file,index,optional);
          signal?.throwIfAborted();
          out.set(bytes, index * BLOCK);
        }
      } catch (error) { stopped = true; failure ??= error; }
    };
    try {
      await striped();
      await Promise.all(Array.from({length:Math.min(background ? 1 : this.limit, file.blocks.length-cursor)}, worker));
      if (stopped) throw failure;
      return out.buffer;
    } finally { this.assembling -= file.size; }
  }

  // Speculation never allocates a whole file. Leave room for current demand.
  async warm(path, {signal} = {}) {
    signal?.throwIfAborted();
    if (this.active >= this.limit-1 || this.queue.length || globalThis.document?.hidden) return 0;
    const file = this.#file(path);
    if (!file.blocks.length) return 0;
    const bytes = await this.#block(file,0,true);
    signal?.throwIfAborted();
    return bytes.byteLength;
  }

  // Warm a bounded prefix of a large map without allocating its decoded
  // representation. Never queue behind current demand or consume its last slot.
  async warmPrefix(path, budget, {signal,task} = {}) {
    const file = this.#file(path);
    let loaded = 0;
    for (let i=0;i<file.blocks.length;i++) {
      if (task) await task.wait(signal);
      signal?.throwIfAborted();
      if (this.active>=this.limit-1 || this.queue.length || globalThis.document?.hidden) break;
      const size = Math.min(BLOCK,file.size-i*BLOCK);
      if (loaded+size>budget) break;
      await this.#block(file,i,true);
      loaded += size;
    }
    signal?.throwIfAborted();
    return loaded;
  }

  // Warm at most one block at a time. Never assemble an optional model.
  // A new scene retires pending work after the current shared block.
  cancelPrefetch() {
    this.preload?.abort();
  }
  async prefetch(paths = [], connection = globalThis.navigator?.connection, budget) {
    this.cancelPrefetch();
    const {signal}=this.preload=new AbortController();
    const task=budget?.preview();
    if (!Array.isArray(paths) || connection?.saveData || /2g/.test(connection?.effectiveType)) return;
    let remaining = 8 * 1024 * 1024;
    for (const path of new Set(paths.slice(0,32))) {
      try {
        // Match scene hints to the representation a map request will use.
        const file = this.#file(this.scenePath(path));
        if (file.size > remaining) continue;
        remaining -= file.size;
        for (let i = 0; i < file.blocks.length; i++) {
          if (task) await task.wait(signal);
          if (signal.aborted || globalThis.document?.hidden) return;
          await this.#block(file, i, true);
        }
        this.counters.preloaded++;
      } catch {
        if (signal.aborted) return;
        this.counters.preloadFailures++;
      }
    }
  }
}
