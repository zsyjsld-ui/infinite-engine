import { createHash } from 'node:crypto';
import fs from 'node:fs';
import { pathToFileURL } from 'node:url';
import { CELL } from '../web/scene-grid.mjs';
import { indexScene } from '../web/scene-geometry.mjs';
import { MAGIC, MAX_ITEMS, MAX_META, TYPES, align, littleEndian } from '../web/scene-binary.mjs';

export const eligibleSize=n=>n>=64*1024 && n<=32*1024*1024;

function exact(key,value) {
  if (typeof value==='number' && (!Number.isFinite(value) || Object.is(value,-0))) throw Error('Lossy metadata');
  return value;
}

function numeric(items,key) {
  let min=0, max=0, integral=true;
  for (const item of items) {
    const n=item[key];
    if (!Number.isFinite(n)) throw Error('Invalid coordinate');
    integral &&= Number.isInteger(n) && !Object.is(n,-0);
    min=Math.min(min,n);
    max=Math.max(max,n);
  }
  const T=!integral ? Float64Array : min>=0 && max<256 ? Uint8Array : min>=0 && max<65536 ? Uint16Array :
    min>=-2147483648 && max<=2147483647 ? Int32Array : Float64Array;
  return T.from(items,item=>item[key]);
}

function sortedGrid({cells,ids,shared},count,append) {
  const order=Array.from({length:cells.length/3},(_,i)=>i*3);
  order.sort((a,b)=>cells[a+1]-cells[b+1] || cells[a]-cells[b]);
  const sorted=new Float64Array(cells.length);
  const values=count<=65536 ? new Uint16Array(ids.length) : new Uint32Array(ids.length);
  values.set(ids.subarray(0,shared));
  let offset=shared, pos=0;
  for (const i of order) {
    const bucket=ids.subarray(i ? cells[i-1] : shared,cells[i+2]);
    values.set(bucket,offset);
    offset+=bucket.length;
    sorted[pos++]=cells[i];
    sorted[pos++]=cells[i+1];
    sorted[pos++]=offset;
  }
  return {shared,cells:append(sorted),ids:append(values)};
}

// JSON remains the authoritative representation. Decline unsupported scenes
// instead of silently pruning host fields or changing their value/identity.
export function compileScene(source) {
  if (!littleEndian || !eligibleSize(source.byteLength)) return null;
  try {
    const scene=JSON.parse(new TextDecoder('utf-8',{fatal:true}).decode(source));
    const items=scene.decor;
    if (!Array.isArray(items) || items.length<1024 || items.length>MAX_ITEMS ||
        scene.spatialIndex===false || !scene.decorAssets) return null;
    const depth=items.every(item=>Number.isFinite(item.depth));
    const keys=[], templates=[], lookup=new Map();
    for (const item of items) {
      if (Array.isArray(item) || Object.values(item).some(v=>v!==null && typeof v==='object') ||
          !Array.isArray(scene.decorAssets[item.asset])) return null;
      const template={...item,x:0,y:0};
      if (depth) template.depth=0;
      const key=JSON.stringify(template,exact);
      if (!lookup.has(key)) {
        if (templates.length>=4096) return null;
        lookup.set(key,templates.length);
        templates.push(template);
      }
      keys.push(lookup.get(key));
    }
    const arrays=[];
    function append(view) {
      arrays.push(view);
      return [TYPES.indexOf(view.constructor),view.length];
    }
    const columns={
      keys:append(templates.length<=256 ? Uint8Array.from(keys) : Uint16Array.from(keys)),
      x:append(numeric(items,'x')),y:append(numeric(items,'y')),
    };
    if (depth) columns.depth=items.every(item=>Object.is(item.depth,item.y)) ? 'y' : append(numeric(items,'depth'));
    const {cameraBounds,ground,chunks,decor}=indexScene(scene,[]);
    if (!decor?.cells.length) return null;
    const grids={
      ground:sortedGrid(ground,scene.groundImages?.length ?? 0,append),
      chunks:sortedGrid(chunks,scene.visualChunks?.length ?? 0,append),
      decor:sortedGrid(decor,items.length,append),
    };
    const extents=[];
    for (const [asset,frames] of Object.entries(scene.decorAssets)) {
      if (!Array.isArray(frames)) continue;
      if (decor.envelopes.has(frames)) extents.push([asset,-1,decor.envelopes.get(frames)]);
      frames.forEach((frame,i)=>{
        if (decor.envelopes.has(frame)) extents.push([asset,i,decor.envelopes.get(frame)]);
      });
    }
    if (extents.length!==decor.envelopes.size) return null;
    scene.decor=[];
    const meta=Buffer.from(JSON.stringify({scene,cell:CELL,cameraBounds,templates,length:items.length,
      columns,grids,extents},exact));
    if (meta.length>MAX_META) return null;
    let length=8+meta.length;
    const offsets=arrays.map(view=>{
      const start=align(length,view.BYTES_PER_ELEMENT);
      length=start+view.byteLength;
      return start;
    });
    if (length+32>=source.byteLength) return null;
    const out=Buffer.alloc(length+32);
    out.writeUInt32LE(MAGIC);
    out.writeUInt32LE(meta.length,4);
    out.set(meta,8);
    arrays.forEach((view,i)=>out.set(new Uint8Array(view.buffer,view.byteOffset,view.byteLength),offsets[i]));
    out.set(createHash('sha256').update(out.subarray(0,length)).digest(),length);
    return out;
  } catch {
    // Invalid JSON and unusual host data retain their original loader semantics.
    return null;
  }
}

if (process.argv[1] && import.meta.url===pathToFileURL(process.argv[1]).href) {
  const [input,output]=process.argv.slice(2);
  if (!input || !output || process.argv.length!==4) throw Error('Usage: compile-scene.mjs SCENE_JSON NEW_ISC1');
  const bytes=eligibleSize(fs.statSync(input).size) && compileScene(fs.readFileSync(input));
  if (!bytes) throw Error('No smaller compatible binary scene. Keep serving JSON.');
  fs.writeFileSync(output,bytes,{flag:'wx'});
}
