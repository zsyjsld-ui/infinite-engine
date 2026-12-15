import { indexScene } from './scene-geometry.mjs';

// Split cold placements into independent pages. Keep non-round-trippable
// numbers as structured clones, including -0 and overflowed JSON numbers.
function pages(items,text,transfers) {
  const size=256, chunks=[], encoder=new TextEncoder();
  let exact=true;
  function check(key,value) {
    if (typeof value==='number' && (!Number.isFinite(value) || Object.is(value,-0))) exact=false;
    return value;
  }
  const inspect=/-0|[0-9][eE]|[0-9]{20}/.test(text) ? check : undefined;
  for (let i=0;i<items.length;i+=size) {
    exact=true;
    const part=items.slice(i,i+size);
    const json=JSON.stringify(part,inspect);
    if (exact) {
      const bytes=encoder.encode(json);
      transfers.push(bytes.buffer);
      chunks.push(bytes);
    } else chunks.push(part);
  }
  return {size,length:items.length,chunks};
}

self.onmessage=({data:{bytes,strict}})=>{
  try {
    const text=new TextDecoder('utf-8',{fatal:strict}).decode(bytes);
    const scene=JSON.parse(text);
    const transfers=[];
    const index=indexScene(scene,transfers);
    if (index.decor?.cells.length) {
      index.pages=pages(scene.decor,text,transfers);
      scene.decor=[];
    }
    postMessage({scene,index},transfers);
  } catch (error) {
    postMessage({error:String(error.message),syntax:error instanceof SyntaxError});
  }
};
