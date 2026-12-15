import { CELL } from './scene-grid.mjs';
import { sceneSteps } from './scene-geometry.mjs';
import { stage } from './staging.mjs';

// ISC1: LE magic + metadata byte count, UTF-8 metadata, aligned columns,
// then SHA-256 of everything preceding the digest. No executable payloads.
export const SCENE_TYPE='application/vnd.infinite.scene-v1';
export const MAGIC=0x31435349;
export const MAX_META=2*1024*1024;
export const MAX_ITEMS=262144;
export const TYPES=[Uint8Array,Uint16Array,Uint32Array,Int32Array,Float64Array];
export const align=(offset,width)=>Math.ceil(offset/width)*width;
export const littleEndian=new Uint8Array(new Uint16Array([1]).buffer)[0]===1;

function check(ok) { if (!ok) throw Error('Invalid compiled scene'); }
const natural=n=>Number.isSafeInteger(n) && n>=0;
const scalar=v=>v===null || typeof v==='string' || typeof v==='boolean' || Number.isFinite(v);

// Index columns are unsigned. Check batches in a tight, non-generator
// loop, with a scheduling point between batches for speculative work.
function checkRange(values,start,end,limit) {
  for (let i=start;i<end;i++) if (!(values[i]<limit)) return false;
  return true;
}

function* checkIndices(values,limit) {
  if (limit===2**(values.BYTES_PER_ELEMENT*8)) return;
  for (let i=0;i<values.length;i+=8192) {
    check(checkRange(values,i,Math.min(values.length,i+8192),limit));
    if (i+8192<=values.length) yield;
  }
}

function* readGrid(spec,count,column) {
  const {shared}=spec;
  const cells=column(spec.cells,Float64Array), ids=column(spec.ids,count<=65536 ? Uint16Array : Uint32Array);
  check(natural(shared) && shared<=ids.length && cells.length%3===0);
  let end=shared;
  for (let i=0;i<cells.length;i+=3) {
    const x=cells[i], y=cells[i+1], next=cells[i+2];
    check(Number.isSafeInteger(x) && Number.isSafeInteger(y) && natural(next) && next>end && next<=ids.length);
    check(!i || y>cells[i-2] || (y===cells[i-2] && x>cells[i-3]));
    end=next;
    if (i%3072===3069) yield;
  }
  check(end===ids.length);
  yield* checkIndices(ids,count);
  return {cells,ids,shared,direct:true};
}

function* unpack(buffer,metaLength,limit) {
  const text=new TextDecoder('utf-8',{fatal:true}).decode(new Uint8Array(buffer,8,metaLength));
  const {scene,cell,cameraBounds,templates,length,columns,grids,extents}=JSON.parse(text);
  check(cell===CELL && scene.spatialIndex!==false && Array.isArray(scene.decor) && scene.decor.length===0);
  check(natural(length) && length>=1024 && length<=MAX_ITEMS && Array.isArray(templates) &&
    templates.length>0 && templates.length<=4096 && Array.isArray(extents));
  let cursor=8+metaLength;
  function column([type,n],expected) {
    const T=TYPES[type];
    check(natural(type) && T && (!expected || expected===T) && natural(n));
    cursor=align(cursor,T.BYTES_PER_ELEMENT);
    const start=cursor;
    cursor+=n*T.BYTES_PER_ELEMENT;
    check(cursor<=limit);
    return new T(buffer,start,n);
  }
  const keys=column(columns.keys,templates.length<=256 ? Uint8Array : Uint16Array);
  const xs=column(columns.x), ys=column(columns.y);
  const depths=columns.depth==='y' ? ys : columns.depth && column(columns.depth);
  check(keys.length===length && xs.length===length && ys.length===length && (!depths || depths.length===length));
  const ground=yield* readGrid(grids.ground,scene.groundImages?.length ?? 0,column);
  const chunks=yield* readGrid(grids.chunks,scene.visualChunks?.length ?? 0,column);
  const decor=yield* readGrid(grids.decor,length,column);
  check(cursor===limit && decor.cells.length);
  const envelopes=decor.envelopes=new Map();
  for (const [asset,i,extent] of extents) {
    const frames=scene.decorAssets[asset];
    check(Array.isArray(frames) && (i===-1 || (natural(i) && frames[i])) &&
      [extent.x,extent.y,extent.w,extent.h].every(Number.isFinite));
    envelopes.set(i===-1 ? frames : frames[i],extent);
  }
  for (const t of templates) {
    check(t && !Array.isArray(t) && Object.values(t).every(scalar) && t.x===0 && t.y===0 && (!depths || t.depth===0));
    const frames=scene.decorAssets[t.asset];
    const fixed=t.frameIndex!=null || !(t.frameMs>0 && frames?.length>1);
    check(Array.isArray(frames) && envelopes.has(fixed ? frames[t.frameIndex ?? 0] : frames));
  }
  yield* checkIndices(keys,templates.length);
  // Integer columns are finite by construction. Depth can alias y.
  for (const values of [xs,ys,depths===ys ? null : depths]) {
    if (!(values instanceof Float64Array)) continue;
    for (let i=0;i<length;i++) {
      if (!Number.isFinite(values[i])) check(false);
      if ((i&8191)===8191) yield;
    }
  }
  // Keep cold placements columnar. Host edits to one item never affect
  // another placement sharing its scalar template.
  const size=32;
  const pages={length,size,chunks:new Array(Math.ceil(length/size)),read(page) {
    const out=[], end=Math.min(length,(page+1)*size);
    for (let i=page*size;i<end;i++) {
      const item={...templates[keys[i]],x:xs[i],y:ys[i]};
      if (depths) item.depth=depths[i];
      out.push(item);
    }
    return out;
  }};
  const geometry=yield* sceneSteps(scene,{cameraBounds,ground,chunks,decor,pages});
  geometry.compiled=true;
  return {scene,geometry};
}

export async function decodeCompiled(buffer,{signal,task,metaBudget=MAX_META}={}) {
  signal?.throwIfAborted();
  const limit=buffer.byteLength-32;
  check(littleEndian && limit>=8 && limit<=32*1024*1024);
  const header=new DataView(buffer);
  const n=header.getUint32(4,true);
  check(header.getUint32(0,true)===MAGIC && n<=MAX_META && 8+n<=limit);
  if (n>metaBudget) return null;
  const hash=await crypto.subtle.digest('SHA-256',new Uint8Array(buffer,0,limit));
  signal?.throwIfAborted();
  const trailer=new Uint8Array(buffer,limit);
  check(new Uint8Array(hash).every((byte,i)=>byte===trailer[i]));
  return stage(unpack(buffer,n,limit),{signal,task});
}
