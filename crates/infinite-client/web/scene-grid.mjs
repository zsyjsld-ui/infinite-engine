import { finish, stage } from './staging.mjs';

// Spatial index for stable scene placements. Preserve source order so equal
// depths and overlapping translucent ground sheets compose exactly as before.
export const CELL = 512;
const cell = n => Math.floor(n / CELL);
const paged=new WeakMap();

// A return to an editable boot map rebuilds its geometry. Drain any
// remaining pages under the caller's budget before that full traversal.
export function* expandDecor(scene) {
  const grid=paged.get(scene);
  if (!grid) return;
  for (let i=0;grid.pages && i<grid.pages.chunks.length;i++) {
    grid.page(i);
    yield;
  }
}

export class SceneGrid {
  constructor(items, bounds, enabled = true) {
    this.items = items;
    this.rows = new Map();
    this.shared = [];
    this.last = [];
    if (enabled) finish(this.build(bounds));
  }

  *build(bounds) {
    const items = this.items;
    if (items.length < 48) return;
    for (let i = 0; i < items.length; i++) {
      if ((i & 127) === 127) yield;
      this.add(i,bounds(items[i]));
    }
  }

  // Index conservative bounds without retaining a box for every object.
  add(i,box) {
    if (!box || box.dynamic) {
      this.shared.push(i);
      return;
    }
    const x0 = cell(box.x), x1 = cell(box.x + box.w);
    const y0 = cell(box.y), y1 = cell(box.y + box.h);
    if (!Number.isSafeInteger(x0) || !Number.isSafeInteger(x1) ||
        !Number.isSafeInteger(y0) || !Number.isSafeInteger(y1) || x1 < x0 || y1 < y0 ||
        (x1-x0+1)*(y1-y0+1) > 64) {
      this.shared.push(i);
      return;
    }
    if (x0===x1 && y0===y1 && this.lastX===x0 && this.lastY===y0) {
      this.lastBucket.push(i);
      return;
    }
    for (let y = y0; y <= y1; y++) {
      let row = this.rows.get(y);
      if (!row) this.rows.set(y, row = new Map());
      for (let x = x0; x <= x1; x++) {
        let bucket = row.get(x);
        if (!bucket) row.set(x, bucket = []);
        bucket.push(i);
        this.lastX=x;
        this.lastY=y;
        this.lastBucket=bucket;
      }
    }
  }

  // Indexed lookups unpack only pages touched by the view. An explicit
  // full-list read by the host still returns a normal writable array with
  // the exact same object identities as previously resolved entries.
  attachPages(scene,pages) {
    this.pages=pages;
    paged.set(scene,this);
    let expanded;
    const all=()=>{
      if (!expanded) {
        expanded=[];
        for (let i=0;i<pages.chunks.length;i++) expanded.push(...this.page(i));
        paged.delete(scene);
        pages.chunks.length=0;
        this.pages=null;
      }
      return expanded;
    };
    for (const [target,key] of [[scene,'decor'],[this,'items']]) {
      const set=value=>{
        if (target===scene) paged.delete(scene);
        Object.defineProperty(target,key,{value,writable:true,enumerable:true,configurable:true});
      };
      Object.defineProperty(target,key,{enumerable:true,configurable:true,set,get(){
        const list=all();
        if (Object.getOwnPropertyDescriptor(target,key)?.configurable) set(list);
        return list;
      }});
    }
  }

  page(i) {
    const chunks=this.pages.chunks;
    if (chunks[i] === undefined && this.pages.read) chunks[i]=this.pages.read(i);
    if (chunks[i] instanceof Uint8Array) {
      const decoder=this.pages.decoder ??= new TextDecoder();
      chunks[i]=JSON.parse(decoder.decode(chunks[i]));
    }
    return chunks[i];
  }

  get count() { return this.pages?.length ?? this.items.length; }

  at(i) {
    const size=this.pages?.size;
    const item=size ? this.page(Math.floor(i/size))[i%size] : this.items[i];
    return this.resolve ? this.resolve(item) : item;
  }

  all() {
    if (!this.resolve) return this.items;
    return this.expanded ??= this.items.map(this.resolve);
  }

  get indexed() { return this.rows.size>0 || !!this.packed?.cells.length; }

  // Published cells are sorted by (y,x) and point into one shared id buffer.
  // No per-cell maps or views need to be built on arrival.
  packedBucket(x,y) {
    const {cells,ids,shared}=this.packed;
    let lo=0, hi=cells.length/3;
    while (lo<hi) {
      const mid=(lo+hi)>>>1, i=mid*3;
      const cy=cells[i+1], cx=cells[i];
      if (cy===y && cx===x) return ids.subarray(i ? cells[i-1] : shared,cells[i+2]);
      if (cy<y || (cy===y && cx<x)) lo=mid+1;
      else hi=mid;
    }
  }

  // Broad phase only. Callers still test the exact bounds of the current frame.
  query(left, top, right, bottom, ahead = false, staging) {
    if (!this.indexed) return this.all();
    const x0 = cell(left), x1 = cell(right), y0 = cell(top), y1 = cell(bottom);
    const channel = ahead ? 1 : 0;
    const last = this.last[channel];
    if (last && last.x0 === x0 && last.x1 === x1 && last.y0 === y0 && last.y1 === y1) {
      return last.items;
    }
    if (![x0,x1,y0,y1].every(Number.isSafeInteger) || x1 < x0 || y1 < y0 ||
        (x1-x0+1)*(y1-y0+1) > 4096) return this.all();
    const steps=this.collect(x0,y0,x1,y1,channel);
    return staging ? stage(steps,staging) : finish(steps);
  }

  // Publish the cached view only once the complete ordered set is ready.
  *collect(x0,y0,x1,y1,channel) {
    const ids = new Set(this.shared);
    let visits=0;
    for (let y = y0; y <= y1; y++) {
      const row = this.rows.get(y);
      if (!row && !this.packed) continue;
      for (let x = x0; x <= x1; x++) {
        const bucket = row ? row.get(x) : this.packedBucket(x,y);
        if (bucket) for (const id of bucket) {
          ids.add(id);
          if (++visits%256===0) yield;
        }
      }
    }
    const items = [...ids].sort((a,b) => a-b);
    for (let i=0;i<items.length;i++) {
      items[i]=this.at(items[i]);
      if ((i&63)===63) yield;
    }
    this.last[channel] = {x0,x1,y0,y1,items};
    return items;
  }
}

export function overlaps(box, view) {
  return box && box.x < view.right && box.y < view.bottom &&
    box.x + box.w > view.left && box.y + box.h > view.top;
}

// At most one speculative read. The release reader admits one verified
// content block per call. Demand reads may join an in-flight block.
export class ViewStream {
  constructor(warm) {
    this.warm = warm;
    this.recent = new Map();
    this.next = 0;
    this.started = this.completed = this.failed = 0;
  }

  reset() {
    this.prev = null;
    this.job?.abort();
    this.recent.clear();
    this.next = 0;
  }

  // Logical movement works in both projections, including at the map edge.
  predict(position, now, box, epoch, enabled, connection = globalThis.navigator?.connection) {
    const prev = this.prev;
    this.prev = {x:position.x, y:position.y, now, epoch};
    const dt = now - prev?.now;
    if (!this.warm || !enabled || !prev || epoch !== prev.epoch || !(dt > 0 && dt <= 250) ||
        globalThis.document?.hidden || connection?.saveData || /2g/.test(connection?.effectiveType)) {
      this.job?.abort();
      return null;
    }
    const dx = position.x-prev.x, dy = position.y-prev.y;
    const distance = Math.hypot(dx,dy);
    if (distance > 192 || (this.job && dx*this.job.dx + dy*this.job.dy < 0)) {
      this.job?.abort();
      return null;
    }
    if (this.job || now < this.next || distance < dt*0.012) return null;
    this.next = now + 160;
    const scale = Math.min(384/distance, 850/dt);
    return {left:box.left+Math.min(0,dx*scale), right:box.right+Math.max(0,dx*scale),
      top:box.top+Math.min(0,dy*scale), bottom:box.bottom+Math.max(0,dy*scale), dx, dy};
  }

  start(ahead, path, now) {
    if (!path || !ahead || this.job || this.recent.get(path) > now) return;
    const job = this.job = new AbortController();
    job.dx = ahead.dx;
    job.dy = ahead.dy;
    this.started++;
    this.recent.set(path,now+30000);
    if (this.recent.size > 128) this.recent.delete(this.recent.keys().next().value);
    // Reserve the full block until the reader reports the actual cost.
    this.next = now+4000;
    Promise.resolve().then(() => {
      job.signal.throwIfAborted();
      return this.warm(path, {signal:job.signal});
    }).then(bytes => {
      if (job.signal.aborted) return;
      this.completed++;
      if (Number.isFinite(bytes)) this.next = now + Math.max(160,bytes/131072*1000);
    }).catch(() => {
      if (!job.signal.aborted) this.failed++;
    }).finally(() => { this.job = null; });
  }
}
