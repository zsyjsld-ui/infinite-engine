import { stage, finish } from './staging.mjs';
import { drawWidth, drawHeight } from './sprite-geometry.mjs';
import { cameraBoundsSteps } from './world-interaction.mjs';
import { SceneGrid, expandDecor } from './scene-grid.mjs';

function* prepareDecor(scene, grid, saved, capture) {
  // Resolve frame metadata and allocate persistent draw records only when
  // a cell is queried. The index still covers every pose and dynamic item.
  const lazy = !!saved || (scene.spatialIndex !== false && scene.decor?.length >= 1024);
  const scratch = {};
  const resolved = new WeakMap();
  function entry(decor, frames, first, isStatic, extent) {
    return {
      box:{x:decor.x+extent.x,y:decor.y+extent.y,w:extent.w,h:extent.h,dynamic:decor.dynamic},
      decor, frames, isStatic, staticFrame:isStatic ? first : null,
      staticW:isStatic ? drawWidth(first) : 0, staticH:isStatic ? drawHeight(first) : 0,
    };
  }
  const assets = scene?.decorAssets;
  if (!assets) return;
  // A worker's map and its keys cross together with decorAssets. Identity
  // survives the structured clone even when two assets share a frame.
  const envelopes = saved?.envelopes ?? (capture && lazy ? new Map() : new WeakMap());
  if (capture && lazy) capture.envelopes=envelopes;
  if (lazy) grid.resolve = decor => {
    let item = resolved.get(decor);
    if (item) return item;
    const frames = assets[decor.asset];
    const first = frames[decor.frameIndex ?? 0];
    const fixed = decor.frameIndex != null || !(decor.frameMs > 0 && frames.length > 1);
    item = entry(decor,frames,first,fixed,envelopes.get(fixed ? first : frames));
    resolved.set(decor,item);
    return item;
  };
  if (saved) {
    if (!grid.pages) grid.items = scene.decor;
    return;
  }
  let n = 0;
  for (const decor of scene.decor ?? []) {
    if (++n % 128 === 0) yield;
    const frames = assets[decor.asset];
    if (!frames?.length) continue;
    const isStatic = decor.frameIndex != null || !(decor.frameMs > 0 && frames.length > 1);
    const first = frames[decor.frameIndex ?? 0];
    if (!first) continue;
    // An animated object can reach across a cell even if its idle frame cannot.
    const key = isStatic ? first : frames;
    let extent = envelopes.get(key);
    if (!extent) {
      let x = Infinity, y = Infinity, right = -Infinity, bottom = -Infinity;
      let count = 0;
      for (const f of isStatic ? [first] : frames) {
        if (++count % 128 === 0) yield;
        const fx = f.offX ?? 0, fy = f.offY ?? 0;
        x = Math.min(x,fx);
        y = Math.min(y,fy);
        right = Math.max(right,fx+drawWidth(f));
        bottom = Math.max(bottom,fy+drawHeight(f));
      }
      extent = {x,y,w:right-x,h:bottom-y};
      envelopes.set(key,extent);
    }
    if (lazy) {
      scratch.x = decor.x+extent.x;
      scratch.y = decor.y+extent.y;
      scratch.w = extent.w;
      scratch.h = extent.h;
      scratch.dynamic = decor.dynamic;
      grid.add(grid.items.length,scratch);
      grid.items.push(decor);
    } else grid.items.push(entry(decor,frames,first,isStatic,extent));
  }
  if (!lazy && scene.spatialIndex !== false) yield* grid.build(e => e.box);
}

function* prepareBounds(scene) {
  if (scene?.clampCameraBounds === false) {
    return null;
  }
  const hasExplicit = Boolean(scene?.cameraBounds || scene?.clampCamera);
  const hasTiles = scene?.tiles && Object.keys(scene.tiles).length > 0 && (scene?.tileIds?.length ?? 0) > 0;
  const hasGroundImages = Array.isArray(scene?.groundImages) && scene.groundImages.length > 0;
  let hasWholeMap = false;
  if (!hasExplicit && !hasTiles && !hasGroundImages && Array.isArray(scene?.decor)) {
    let n = 0;
    for (const d of scene.decor) {
      if (++n % 256 === 0) yield;
      if (d.tag === 'wholemap') { hasWholeMap = true; break; }
    }
  }
  return hasExplicit || hasWholeMap || hasGroundImages || (hasTiles && scene?.clampCamera !== false)
    ? yield* cameraBoundsSteps(scene)
    : null;
}

export function* sceneSteps(scene, saved, capture) {
  if (!saved) yield* expandDecor(scene);
  const cameraBounds = saved ? saved.cameraBounds : yield* prepareBounds(scene);
  const decorGrid = new SceneGrid([], null, false);
  const groundGrid = new SceneGrid(scene.groundImages ?? [], null, false);
  const chunkGrid = new SceneGrid(scene.visualChunks ?? [], null, false);
  if (saved) {
    yield* unpack(groundGrid,saved.ground);
    yield* unpack(chunkGrid,saved.chunks);
    if (saved.decor) yield* unpack(decorGrid,saved.decor);
    if (saved.pages) decorGrid.attachPages(scene,saved.pages);
  } else if (scene.spatialIndex !== false) {
    yield* groundGrid.build(s => s);
    yield* chunkGrid.build(s => s);
  }
  yield* prepareDecor(scene, decorGrid, saved?.decor, capture);
  return {scene, cameraBounds, get preparedDecor(){ return decorGrid.all(); }, decorGrid, groundGrid, chunkGrid};
}

// The host must keep static placements unchanged until the handoff.
export function prepareScene(scene, options) {
  return stage(sceneSteps(scene), options);
}

// Each cell stores x, y and an exclusive end offset. Coordinates may
// exceed i32. Only source indices are restricted to array index range.
function* unpack(grid,packed) {
  const {cells,ids,shared}=packed;
  grid.shared=ids.subarray(0,shared);
  if (packed.direct) {
    grid.packed=packed;
    return;
  }
  let start=shared;
  for (let i=0;i<cells.length;i+=3) {
    const x=cells[i], y=cells[i+1], end=cells[i+2];
    let row=grid.rows.get(y);
    if (!row) grid.rows.set(y,row=new Map());
    row.set(x,ids.subarray(start,end));
    start=end;
    if (i%384===381) yield;
  }
}

// Transfer two buffers per grid instead of cloning thousands of buckets.
function pack({rows,shared},transfers) {
  let count=0, length=shared.length;
  for (const row of rows.values()) {
    count+=row.size;
    for (const bucket of row.values()) length+=bucket.length;
  }
  const cells=new Float64Array(count*3), ids=new Uint32Array(length);
  transfers.push(cells.buffer,ids.buffer);
  ids.set(shared);
  let pos=shared.length, i=0;
  for (const [y,row] of rows) for (const [x,bucket] of row) {
    ids.set(bucket,pos);
    pos+=bucket.length;
    cells[i++]=x;
    cells[i++]=y;
    cells[i++]=pos;
  }
  return {cells,ids,shared:shared.length};
}

export function indexScene(scene, transfers) {
  const capture={};
  const {cameraBounds,groundGrid,chunkGrid,decorGrid}=finish(sceneSteps(scene,null,capture));
  // If some placements had missing assets the compacted grid uses
  // different indices. Rebuild only that layer with the normal rules.
  const decor=decorGrid.resolve && decorGrid.items.length===scene.decor.length
    ? {...pack(decorGrid,transfers),envelopes:capture.envelopes} : null;
  return {cameraBounds,ground:pack(groundGrid,transfers),chunks:pack(chunkGrid,transfers),decor};
}
