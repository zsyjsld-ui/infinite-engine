// Bounded staged resource loader with retry/backoff for required boot artifacts
// and non-blocking graceful degradation for optional presentation assets.

import { decodeCompiled, SCENE_TYPE } from './scene-binary.mjs';
import { canIndexScene, decodeScene } from './scene-decode.mjs';

export class StagedResourceLoader {
  constructor({
    fetcher = globalThis.fetch?.bind(globalThis),
    sleep = ms => new Promise(resolve => setTimeout(resolve, ms)),
    maxRetries = 2,
    baseBackoffMs = 250,
    concurrency = 4,
    onProgress = null,
    assetPin = null,
    assetCache = undefined,
    delivery = null,
  } = {}) {
    if (typeof fetcher !== 'function') {
      throw Error('StagedResourceLoader requires a fetch implementation');
    }
    this.fetcher = fetcher;
    this.sleep = sleep;
    this.maxRetries = Math.max(0, maxRetries | 0);
    this.baseBackoffMs = Math.max(0, baseBackoffMs | 0);
    this.concurrency = Math.max(1, concurrency | 0);
    this.onProgress = onProgress;
    this.assetPin = assetPin;
    this.assetCache = assetCache;
    this.delivery = delivery;

    this.phase = 'idle';
    this.loadedBytes = 0;
    this.retries = 0;
    this.degradedOptional = [];
    this.completedItems = 0;
    this.totalItems = 0;
  }

  #report(detail = {}) {
    this.onProgress?.({
      phase: this.phase,
      completedItems: this.completedItems,
      totalItems: this.totalItems,
      loadedBytes: this.loadedBytes,
      retries: this.retries,
      degradedCount: this.degradedOptional.length,
      ...detail,
    });
  }

  async #openRelease() {
    if (this.assetPin === null) return;
    this.opening ??= import('./asset-release.mjs').then(({AssetRelease}) =>
      AssetRelease.open(this.assetPin, {
        fetcher:this.fetcher, cache:this.assetCache, concurrency:this.concurrency, delivery:this.delivery,
        maxRetries:this.maxRetries, baseBackoffMs:this.baseBackoffMs, sleep:this.sleep,
      }));
    try { this.release = await this.opening; }
    catch (error) { this.opening = null; throw error; }
  }

  async fetchWithRetry(url, responseKind = 'arrayBuffer', required = true, allowMissing = false, {signal,lightLoad} = {}) {
    let attempt = 0;
    let negotiate=responseKind==='scene' && !!globalThis.crypto?.subtle;
    while (true) {
      try {
        signal?.throwIfAborted();
        if (this.assetPin !== null) {
          // Retry the failed block only. A missing versioned map cannot
          // silently fall back to the legacy boot scene or origin.
          if (!this.release) await this.#openRelease();
          if (responseKind==='scene') {
            const path=this.release.scenePath?.(url);
            if (path?.endsWith('.isc1')) {
              try {
                const bytes=await this.release.read(path,{signal});
                this.loadedBytes+=bytes.byteLength;
                return await decodeCompiled(bytes,{signal});
              } catch {
                // Never consult an unpinned origin for recovery.
                signal?.throwIfAborted();
              }
            }
          }
          const buffer = await this.release.read(url,{signal});
          this.loadedBytes += buffer.byteLength;
          if (responseKind === 'scene') return await decodeScene(buffer,{signal,lightLoad});
          return responseKind === 'json'
            ? JSON.parse(new TextDecoder('utf-8',{fatal:true}).decode(buffer)) : buffer;
        }
        const options={cache:'no-store',signal};
        if (responseKind==='scene') options.headers={Accept:negotiate ? SCENE_TYPE+', application/json;q=0.9' : 'application/json'};
        const res = await this.fetcher(url, options);
        if (!res.ok) throw Object.assign(Error(`${url} HTTP ${res.status}`), {status:res.status});
        if (responseKind==='scene' && res.headers?.get?.('content-type')?.split(';')[0].trim().toLowerCase()===SCENE_TYPE) {
          if (!negotiate) throw Error('Expected JSON scene');
          try {
            const bytes=await res.arrayBuffer();
            this.loadedBytes+=bytes.byteLength;
            return await decodeCompiled(bytes,{signal});
          } catch {
            signal?.throwIfAborted();
            negotiate=false;
            continue;
          }
        }
        const size=Number(res.headers?.get?.('content-length'));
        const textFastPath=lightLoad && res.text && size>0 && size<=5*1024*1024 && !res.headers.get('content-encoding');
        if (responseKind === 'scene' && res.arrayBuffer && !textFastPath) {
          const bytes=await res.arrayBuffer();
          this.loadedBytes+=bytes.byteLength;
          return await decodeScene(bytes,{signal,strict:false,lightLoad});
        }
        if (responseKind === 'json' || responseKind === 'scene') {
          const text = await res.text();
          signal?.throwIfAborted();
          this.loadedBytes += text.length;
          const scene=JSON.parse(text);
          return responseKind==='scene' ? {scene} : scene;
        }
        const buf = await res.arrayBuffer();
        this.loadedBytes += buf.byteLength;
        return buf;
      } catch (err) {
        signal?.throwIfAborted();
        if (this.assetPin === null && allowMissing && err.status === 404) return null;
        if (this.assetPin === null && attempt < this.maxRetries) {
          attempt++;
          this.retries++;
          this.#report({ retryingUrl: url, attempt });
          if (this.baseBackoffMs > 0) {
            await this.sleep(this.baseBackoffMs * 2 ** (attempt - 1));
          }
          continue;
        }
        if (!required) {
          this.degradedOptional.push({ url, message: err?.message ?? String(err) });
          this.#report({ degradedUrl: url });
          return null;
        }
        this.phase = 'failed';
        this.#report({ failedUrl: url, error: err?.message ?? String(err) });
        throw err;
      }
    }
  }

  async loadBootBundle({
    sceneUrl = '/scene.json',
    mapUrl = '/map.bin',
    wasmUrl = '/client.wasm',
    onScene,
  } = {}) {
    this.phase = 'boot';
    this.completedItems = 0;
    this.totalItems = 3;
    this.#report();

    // Start independent required reads together. As soon as the scene
    // arrives, build its index while the other artifacts are in flight.
    const [{scene,geometry}, mapBuffer, wasmBuffer] = await Promise.all([
      this.fetchWithRetry(sceneUrl, 'scene', true).then(async ({scene,geometry}) => {
        this.completedItems++;
        this.#report({ step: 'scene' });
        return {scene,geometry:await onScene?.(scene,geometry)};
      }),
      this.fetchWithRetry(mapUrl, 'arrayBuffer', true).then(v => {
        this.completedItems++;
        this.#report({ step: 'map' });
        return v;
      }),
      this.fetchWithRetry(wasmUrl, 'arrayBuffer', true).then(v => {
        this.completedItems++;
        this.#report({ step: 'wasm' });
        return v;
      }),
    ]);

    this.phase = 'ready';
    this.#report();
    return onScene ? {scene,mapBuffer,wasmBuffer,geometry} : {scene,mapBuffer,wasmBuffer};
  }

  // Only immutable, pinned resources may be reused without revalidation.
  // Keep preview failures out of boot progress and retry counters.
  async previewMapBundle(mapId, {signal,compact=false,onScene,cacheOnly,task} = {}) {
    const release=this.release;
    if (!release || !Number.isInteger(mapId) || mapId<0 || mapId>0xffffffff) return null;
    const base='/maps/'+mapId;
    const json=base+'/scene.json', map=base+'/map.bin';
    const path=release.scenePath?.(json) ?? json, compiled=path!==json;
    const sceneBytes=release.sizeOf(path), mapBytes=release.sizeOf(map);
    const budget=(compact?1:4)*1024*1024;
    const workerOnly=!compiled && sceneBytes>512*1024;
    if ((!compiled && compact && sceneBytes>128*1024) || (workerOnly && !canIndexScene()) || sceneBytes+mapBytes>budget) {
      // Avoid speculative multi-megabyte JSON parsing on the render thread.
      cacheOnly?.();
      const used=await release.warmPrefix(path,budget,{signal,task});
      if (used===sceneBytes) await release.warmPrefix(map,budget-used,{signal,task});
      return null;
    }
    const options={signal,background:true,task};
    const data=await release.read(path,options);
    if (task) await task.wait(signal);
    signal?.throwIfAborted();
    // Only verified, already local bytes qualify for extra CPU time on
    // a redirect. Do not extend the deadline of any network request.
    const decoding=compiled ? decodeCompiled(data,{signal,task,metaBudget:(compact ? 128 : 512)*1024})
      : decodeScene(data,{signal,task,workerOnly});
    if ((compiled || workerOnly) && task) task.indexing=decoding;
    let decoded;
    try { decoded=await decoding; }
    finally { if (task?.indexing===decoding) task.indexing=null; }
    if (!decoded) {
      cacheOnly?.();
      await release.warmPrefix(map,budget-sceneBytes,{signal,task});
      return null;
    }
    const {scene}=decoded;
    if (!scene || scene.mapId!=null && scene.mapId!==mapId) return null;
    const [mapBuffer,geometry]=await Promise.all([release.read(map,options),onScene?.(scene,decoded.geometry)]);
    signal?.throwIfAborted();
    return {scene,mapBuffer,geometry};
  }

  async loadMapBundle(mapId, allowLegacyScene = false, onScene, {signal,lightLoad} = {}) {
    if (!Number.isInteger(mapId) || mapId < 0 || mapId > 0xffffffff) throw Error('无效的地图编号');
    const base = '/maps/' + mapId;
    const decoded = await this.fetchWithRetry(base + '/scene.json', 'scene', true, allowLegacyScene,{signal,lightLoad});
    if (decoded === null && allowLegacyScene) return null;
    const {scene}=decoded;
    if (scene.mapId != null && scene.mapId !== mapId) throw Error('目标场景地图编号不符');
    const [mapBuffer,geometry] = await Promise.all([
      this.fetchWithRetry(base + '/map.bin','arrayBuffer',true,false,{signal}), onScene?.(scene,decoded.geometry),
    ]);
    return onScene ? {scene,mapBuffer,geometry} : {scene,mapBuffer};
  }

  async preloadOptionalUrls(urls = []) {
    const unique = [...new Set(urls.filter(Boolean))];
    if (!unique.length) return [];
    this.phase = 'preload';
    this.completedItems = 0;
    this.totalItems = unique.length;
    this.#report();

    const results = new Array(unique.length).fill(null);
    let cursor = 0;
    const worker = async () => {
      while (cursor < unique.length) {
        const index = cursor++;
        results[index] = await this.fetchWithRetry(unique[index], 'arrayBuffer', false);
        this.completedItems++;
        this.#report();
      }
    };
    await Promise.all(
      Array.from({ length: Math.min(this.concurrency, unique.length) }, () => worker()),
    );
    this.phase = 'ready';
    this.#report();
    return results;
  }

  snapshot() {
    return {
      phase: this.phase,
      loadedBytes: this.loadedBytes,
      retries: this.retries,
      degradedOptional: [...this.degradedOptional],
      assets: this.release?.snapshot() ?? null,
    };
  }
}
