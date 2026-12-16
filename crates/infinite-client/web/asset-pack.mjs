import { BLOCK } from './asset-format.mjs';

export const MAGIC='IEPACK1\n', MAX_BLOCKS=65536, RECORD=36;

// Only immutable content. A block also used by an executable is never served.
export function publicBlocks(files) {
  const allowed=new Map(), denied=new Set();
  for (const [path,file] of Object.entries(files)) {
    const media=/\.(?:json|isc1|bin|glb|gltf|ktx2|png|jpe?g|webp|avif|ogg|m4a|aac|wav|mp3|opus|woff2)$/i.test(path);
    file.blocks.forEach((id,i)=>{
      const size=Math.min(BLOCK,file.size-i*BLOCK);
      if (!media || allowed.has(id) && allowed.get(id)!==size) denied.add(id);
      else allowed.set(id,size);
    });
  }
  for (const id of denied) allowed.delete(id);
  return allowed;
}

// Read the index once and keep the original File. The caller verifies the
// digest against its pinned release before returning, persisting or sharing.
export async function mountPack(file,allowed) {
  const bad=()=>{throw Error('资源包目录不完整或格式错误')};
  if (!Number.isSafeInteger(file?.size) || file.size<12) bad();
  const header=await file.slice(0,12).arrayBuffer();
  if (new TextDecoder().decode(header.slice(0,8))!==MAGIC) bad();
  const count=new DataView(header).getUint32(8,true);
  let start=12+RECORD*count;
  if (!count || count>MAX_BLOCKS || start>file.size) bad();
  const raw=await file.slice(12,start).arrayBuffer();
  const index=new DataView(raw),entries=new Map(),seen=new Set();
  let bytes=0;
  for (let n=0;n<count;n++) {
    const at=n*RECORD, size=index.getUint32(at+32,true);
    const id=Array.from(new Uint8Array(raw,at,32),v=>v.toString(16).padStart(2,'0')).join('');
    if (!size || size>BLOCK || start+size>file.size || seen.has(id)) bad();
    seen.add(id);
    if (allowed.get(id)===size) {
      entries.set(id,{start,size});
      bytes+=size;
    }
    start+=size;
  }
  if (start!==file.size) bad();
  if (!entries.size) throw Error('当前版本没有可复用的资源');
  return {count:entries.size,bytes,async read(id) {
    const entry=entries.get(id);
    if (!entry) return null;
    const {start,size}=entry;
    return new Uint8Array(await file.slice(start,start+size).arrayBuffer());
  }};
}
