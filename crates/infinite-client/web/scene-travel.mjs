// A hint can only prepare presentation data. Only the authoritative redirect
// consumes it. Never open an application module, connection or WASM map here.
import { BLOCK } from './asset-format.mjs';
import { foregroundBusy } from './resource-budget.mjs';

const valid = id => Number.isInteger(id) && id >= 0 && id <= 0xffffffff;

function canRetain(view, connection = globalThis.navigator?.connection) {
  return !view?.hidden && (!view?.contextLost || !!view.worldRenderer) && !globalThis.document?.hidden &&
    !connection?.saveData && !/2g/.test(connection?.effectiveType) &&
    !view?.health?.networkBusy && !view?.resourcePressure && view?.tuning !== 'assets' && view?.tuning !== 'memory' &&
    !((view?.textureBytes ?? view?.cache?.textureBytes) > view?.cache?.maxBytes);
}

export function canPredict(view, connection) {
  return canRetain(view,connection) && !foregroundBusy(view);
}

// Only skip automatic work for small local scenes with no arrival assets.
// Even tiny remote scenes may still cost multiple network round trips.
export function estimateTravel(id,boot,release) {
  if (id===boot.mapId) {
    if (!boot.player?.idle?.texture && !boot.groundImages?.length && !boot.visualChunks?.length && !boot.tileIds?.length &&
        !Object.getOwnPropertyDescriptor(boot,'decor')?.get && !boot.decor?.length) return 0;
    return undefined;
  }
  if (!release) return undefined;
  const base='/maps/'+id;
  const json=base+'/scene.json';
  try { return release.sizeOf(release.scenePath?.(json) ?? json)+release.sizeOf(base+'/map.bin'); }
  catch { return undefined; } // Optional entries can be absent from the pin.
}

// Travel towards a portal trigger or the closest point on a map seam.
// Coordinates are logical pixels in both projections.
function distance(target, point) {
  const area = target.trigger ?? target;
  const {x,y,w=0,h=0} = area;
  if (![x,y,w,h].every(Number.isFinite) || w < 0 || h < 0) return Infinity;
  return Math.hypot(Math.max(x-point.x,0,point.x-x-w),Math.max(y-point.y,0,point.y-y-h));
}

const decoding=new WeakSet();

// Only decode a complete, verified single-block PNG with a bounded IHDR.
// Other formats and larger files keep the ordinary first-block warmup.
function smallPng(data,limit) {
  if (data.byteLength<33) return false;
  const header=new DataView(data);
  if (header.getUint32(0)!==0x89504e47 || header.getUint32(4)!==0x0d0a1a0a ||
      header.getUint32(8)!==13 || header.getUint32(12)!==0x49484452) return false;
  const width=header.getUint32(16), height=header.getUint32(20);
  return width>0 && height>0 && width<=2048 && height<=2048 && width*height*4<=limit;
}

async function decodeArrival(view,incoming,path,release,task) {
  const {signal}=incoming;
  const data=await release.read(path,{signal,background:true,task});
  const limit=Math.min(1024*1024,view.cache.maxBytes/32,view.cache.maxUploadBytesPerFrame);
  if (!smallPng(data,limit)) return;
  await task.wait(signal);
  if (task.promoted || signal?.aborted || view.incoming!==incoming || !canPredict(view)) return;
  // createImageBitmap cannot be interrupted. Do not overlap a replacement
  // decode, and close a late bitmap even if the same geometry is hinted again.
  decoding.add(view);
  try {
    const start=performance.now();
    const pending=createImageBitmap(new Blob([data]));
    task.charge(performance.now()-start);
    const bitmap=await pending;
    if (signal?.aborted || view.incoming!==incoming || bitmap.width*bitmap.height*4>limit)
      bitmap.close();
    else incoming.image={path,bitmap};
  } finally { decoding.delete(view); }
}

// Begin visible block reads while the required map payload is still in
// flight. The target scene cannot displace the current view's GPU textures.
export function primeArrival(view,geometry,{signal,landing,release,task}={}) {
  signal?.throwIfAborted();
  const keepWorldRenderer=view.worldRenderer?.reuseAcrossMaps===true;
  if ((!release && !keepWorldRenderer) || geometry.scene.prefetchAhead===false || !canPredict(view)) return;
  const compact=view.cache.maxBytes<=64*1024*1024;
  const plan=view.primeScene(geometry,{signal,landing,compact,keepWorldRenderer,task});
  if (!release) return;
  void (async()=>{
    let left=compact ? 1 : 3;
    const incoming=view.incoming;
    const decode=task && !view.worldRenderer && view.cacheOptions?.readAsset &&
      !view.cacheOptions.fetchBitmap && typeof createImageBitmap==='function';
    for (const path of plan.paths) {
      if (signal?.aborted || view.incoming!==incoming || !canPredict(view)) break;
      if (geometry.scene.rawTextures?.[path]) continue;
      try {
        if (task) await task.wait(signal);
        if (view.incoming!==incoming || !canPredict(view)) break;
        if (decode && !task.promoted && !decoding.has(view) && !incoming.image && !view.cache.textures.has(path) &&
            release.sizeOf(path)<=BLOCK) {
          await decodeArrival(view,incoming,path,release,task);
        } else await release.warm(path,{signal});
      } catch { /* optional */ }
      if (!--left) break;
    }
  })();
}

export class SceneTravel {
  constructor(prepare,{budget,estimate}={}) {
    this.prepare = prepare;
    this.budget = budget;
    this.estimate = estimate;
    this.costs = new Map();
    this.next = this.retry = 0;
    this.stats = {started:0, hits:0, joined:0, cancelled:0, failed:0, skipped:0};
  }

  cancel() {
    const job = this.job;
    if (!job) return;
    this.job = null;
    clearTimeout(job.timer);
    job.controller.abort();
    this.stats.cancelled++;
  }

  reset() {
    this.cancel();
    this.previous = null;
    this.next = this.retry = 0;
  }

  hint(mapId, landing, {source, explicit=true, now=performance.now()} = {}) {
    if (!valid(mapId)) return false;
    if (this.job?.mapId === mapId) {
      if (explicit) {
        this.job.explicit = true;
        this.job.source = source;
      }
      return true;
    }
    if (!explicit && (this.job?.explicit || now < this.retry)) return false;
    this.cancel();
    const controller = new AbortController();
    const task=this.budget?.preview();
    const job = this.job = {mapId,controller,source,explicit,task};
    job.timer = setTimeout(()=>{ if (this.job===job) this.cancel(); },10000);
    job.timer.unref?.();
    this.stats.started++;
    this.retry = now+1500;
    job.result = Promise.resolve().then(async()=>{
      if (task) await task.wait(controller.signal);
      controller.signal.throwIfAborted();
      return this.prepare(mapId, {signal:controller.signal, landing,task,
        cacheOnly:()=>{ job.cacheOnly=true; }});
    }).then(value=>{
      controller.signal.throwIfAborted();
      if (!value) {
        this.stats.skipped++;
        if (this.job===job) this.cancel();
        return null;
      }
      job.value = value;
      job.ready = true;
      return value;
    }).catch(()=>{
      if (!controller.signal.aborted) {
        this.stats.failed++;
        if (this.job===job) this.cancel();
      }
      return null;
    });
    return true;
  }

  update(scene, position, now, {epoch,selected,enabled=true,onlyMap,view} = {}) {
    // A foreground request blocks new work. Keep a completed destination
    // within its original TTL so a short queue cannot force a second load.
    const busy = foregroundBusy(view);
    if (!enabled || scene.prefetchAhead===false || (this.previous && this.previous.epoch!==epoch) ||
        (view && !canRetain(view)) || (busy && !this.job?.ready)) {
      this.cancel();
      this.previous=null;
      return;
    }
    if (now<this.next) return;
    this.next=now+100;
    const prev=this.previous;
    this.previous={x:position.x,y:position.y,now,epoch};
    const portals=scene.portals ?? [], edges=scene.streamingEdges ?? [];
    const current=this.job?.source;
    if (current && (current.policyClosed || current.targetMapId!==this.job.mapId ||
        !portals.includes(current) && !edges.includes(current))) this.cancel();
    if (selected && !selected.policyClosed && portals.includes(selected) &&
        selected.targetMapId!==scene.mapId && valid(selected.targetMapId) &&
        (onlyMap==null || selected.targetMapId===onlyMap)) {
      if (busy) {
        if (this.job?.mapId!==selected.targetMapId) this.cancel();
        return;
      }
      if (now>=this.retry || (this.job && this.job.source!==selected))
        this.hint(selected.targetMapId,selected.landing,{source:selected,now});
      return;
    }
    if (!prev || now-prev.now>500 || now<=prev.now) return;
    const step=Math.hypot(position.x-prev.x,position.y-prev.y);
    if (step>256) {this.cancel();return;}
    if (step<1) return;
    if (current && distance(current,position)>distance(current,prev)+1) this.cancel();
    if (busy || this.job?.explicit || now<this.retry || this.budget?.sliceMs===0) return;
    let best, nearest=Infinity;
    for (const list of [portals,edges]) {
      for (let i=0;i<Math.min(list.length,128);i++) {
        const item=list[i];
        if (!item || item.policyClosed || !valid(item.targetMapId) || item.targetMapId===scene.mapId) continue;
        if (onlyMap!=null && item.targetMapId!==onlyMap) continue;
        const d=distance(item,position);
        if (d>640 || d>=nearest || distance(item,prev)-d < step*.55) continue;
        if (this.estimate && !this.costs.has(item.targetMapId)) {
          if (this.costs.size>=256) this.costs.clear();
          this.costs.set(item.targetMapId,this.estimate(item.targetMapId));
        }
        const bytes=this.costs.get(item.targetMapId);
        if (bytes===0) continue; // Cheap, already resident destination.
        const lead=this.budget?.leadMs(bytes) ?? 1600;
        if (d>128+step*lead/(now-prev.now)) continue;
        best=item;
        nearest=d;
      }
    }
    if (best) this.hint(best.targetMapId,best.landing,{source:best,explicit:false,now});
  }

  #validSource(job) {
    return !job.controller.signal.aborted && !job.source?.policyClosed &&
      (job.source?.targetMapId==null || job.source.targetMapId===job.mapId);
  }

  // On an authoritative redirect a frame loop can adopt an already complete
  // scene before submitting another old frame. A miss leaves pending work
  // available to take(), including its cancellation and deadline handling.
  takeReady(mapId,{signal}={}) {
    const job=this.job;
    if (!job?.ready || job.mapId!==mapId || job.cacheOnly || !this.#validSource(job) || signal?.aborted) return null;
    this.previous=null;
    this.job=null;
    clearTimeout(job.timer);
    job.task?.promote();
    this.stats.hits++;
    return job.value;
  }

  // Join a matching load for a bounded period. A slow speculative transfer
  // must not delay a foreground retry, or survive a superseding connection.
  async take(mapId, {signal, waitMs=120, indexMs=waitMs} = {}) {
    const ready=this.takeReady(mapId,{signal});
    if (ready) return ready;
    const job=this.job;
    this.previous=null;
    if (!job || job.mapId!==mapId || !this.#validSource(job)) { this.cancel(); return null; }
    // A prefix-only job has no scene to return. Foreground fetches pick
    // up its verified blocks and promote any in-flight shared request.
    if (job.cacheOnly) { this.cancel(); return null; }
    clearTimeout(job.timer);
    this.job=null;
    if (!signal?.aborted) job.task?.promote();
    let timer, abort;
    try {
      signal?.throwIfAborted();
      const value=await Promise.race([job.result,new Promise(resolve=>{
        abort=()=>resolve(null);
        signal?.addEventListener('abort',abort,{once:true});
        const indexing=job.task?.indexing;
        if (indexing && indexMs>waitMs) {
          // Avoid throwing away a verified scene midway through local
          // indexing. Restore the short deadline before waiting on map.bin.
          timer=setTimeout(abort,indexMs);
          indexing.then(()=>{
            if (timer===null) return;
            clearTimeout(timer);
            timer=setTimeout(abort,waitMs);
          },abort);
        } else timer=setTimeout(abort,waitMs);
      })]);
      signal?.throwIfAborted();
      if (value && this.#validSource(job) && !job.cacheOnly) {
        this.stats.joined++;
        return value;
      }
      return null;
    } finally {
      clearTimeout(timer);
      timer=null;
      if (abort) signal?.removeEventListener('abort',abort);
      if (!job.ready || !this.#validSource(job) || job.cacheOnly || signal?.aborted) job.controller.abort();
    }
  }
}
