// Pure 2.5D logical geometry, viewport culling, appearance/paperdoll lookup,
// 4-part palette LUT dyeing, connected-component shoreline fallback, and
// ground-drop projection helpers. Texture UVs use physical pixels; all world
// coordinates, occlusion and culling use logical pixels.

export const drawWidth = frame =>
  frame.drawW ?? frame.logicalW ?? frame.w / (frame.pixelScale ?? 1);

export const drawHeight = frame =>
  frame.drawH ?? frame.logicalH ?? frame.h / (frame.pixelScale ?? 1);

// Normalize sprite frames at asset ingestion boundaries rather than per frame.
export function normalizeFrame(frame) {
  for (const key of ['x', 'y', 'w', 'h']) {
    if (
      !Number.isFinite(frame[key]) ||
      frame[key] < 0 ||
      ((key === 'w' || key === 'h') && frame[key] === 0)
    ) {
      throw Error(`Invalid texture rectangle: ${key}`);
    }
  }
  for (const key of ['drawW', 'drawH', 'logicalW', 'logicalH', 'pixelScale']) {
    if (frame[key] != null && (!Number.isFinite(frame[key]) || frame[key] <= 0)) {
      throw Error(`Invalid ${key}`);
    }
  }
  const result = {
    ...frame,
    drawW: drawWidth(frame),
    drawH: drawHeight(frame),
    offX: frame.offX ?? 0,
    offY: frame.offY ?? 0,
  };
  if (![result.offX, result.offY].every(Number.isFinite)) {
    throw Error('Invalid logical offset');
  }
  if (![result.drawW, result.drawH].every(n => Number.isFinite(n) && n > 0)) {
    throw Error('Invalid logical size');
  }
  return result;
}

// Strict half-open overlap: a sprite with >= 1 logical pixel inside the viewport
// stays visible; completely outside sprites are culled.
export function inViewport(x, y, w, h, left, top, right, bottom) {
  return x < right && y < bottom && x + w > left && y + h > top;
}

// Foreground decor fades only when deeper than the actor's foot AND the actor's
// torso column overlaps the decor's logical bounding box.
export function occludesActor(decorDepth, x, y, w, h, foot, torsoHeight = 30) {
  return (
    decorDepth > foot.y &&
    foot.x > x &&
    foot.x < x + w &&
    foot.y - torsoHeight > y &&
    foot.y < y + h
  );
}

// Resolve per-entity clip sets from appearance/species catalogs with safe fallback
// to the default `scene.player` clip table.
export function resolveClipSet(scene, actorInfo = null, appearance = null) {
  if (appearance && scene.appearances) {
    const compositeKey = `${appearance.model}:${appearance.weapon}:${appearance.armor}`;
    if (scene.appearances[compositeKey]) return scene.appearances[compositeKey];
    const weaponKey = `${appearance.model}:${appearance.weapon}`;
    if (scene.appearances[weaponKey]) return scene.appearances[weaponKey];
    if (scene.appearances[appearance.model]) return scene.appearances[appearance.model];
  }
  if (actorInfo && scene.speciesClips && actorInfo.species > 0) {
    if (scene.speciesClips[actorInfo.species]) return scene.speciesClips[actorInfo.species];
  }
  return scene.player;
}

// Resolve multi-layer paperdoll clip sets (`body -> hair -> armor -> weapon -> wing`)
// so all layers share the actor's foot depth (`y`) and batch deterministically by layer order.
export function resolvePaperdollLayers(scene, actorInfo = null, appearance = null) {
  if (!appearance || !scene?.paperdoll) return null;
  const pd = scene.paperdoll;
  const layers = [];
  const pushLayer = (catalog, id, paletteId = null, paletteRow = 0, tint = null) => {
    if (!catalog || id == null) return false;
    const clipSet = catalog[id];
    if (!clipSet) return false;
    layers.push({ clipSet, paletteId, paletteRow, tint });
    return true;
  };
  pushLayer(
    pd.bodies,
    appearance.model,
    appearance.bodyPaletteId ?? pd.paletteId ?? null,
    appearance.palette ?? 0,
  );
  if (appearance.style > 0) {
    pushLayer(
      pd.hair,
      `${appearance.model}:${appearance.style}`,
      appearance.hairPaletteId ?? pd.paletteId ?? null,
      appearance.palette ?? 0,
    ) ||
      pushLayer(
        pd.hair,
        appearance.style,
        appearance.hairPaletteId ?? pd.paletteId ?? null,
        appearance.palette ?? 0,
      );
  }
  if (appearance.armor > 0) {
    pushLayer(
      pd.armors,
      `${appearance.model}:${appearance.armor}`,
      appearance.armorPaletteId ?? pd.paletteId ?? null,
      appearance.palette ?? 0,
    ) ||
      pushLayer(
        pd.armors,
        appearance.armor,
        appearance.armorPaletteId ?? pd.paletteId ?? null,
        appearance.palette ?? 0,
      );
  }
  if (appearance.weapon > 0) {
    pushLayer(
      pd.weapons,
      `${appearance.model}:${appearance.weapon}`,
      appearance.weaponPaletteId ?? pd.paletteId ?? null,
      appearance.palette ?? 0,
    ) ||
      pushLayer(
        pd.weapons,
        appearance.weapon,
        appearance.weaponPaletteId ?? pd.paletteId ?? null,
        appearance.palette ?? 0,
      );
  }
  if (appearance.wing > 0) {
    pushLayer(
      pd.wings,
      `${appearance.model}:${appearance.wing}`,
      pd.paletteId ?? null,
      appearance.palette ?? 0,
    ) || pushLayer(pd.wings, appearance.wing, pd.paletteId ?? null, appearance.palette ?? 0);
  }
  return layers.length > 0 ? layers : null;
}

// Compose a `256×1` RGBA (`1024B`) palette LUT for 4-part dyeing (`hair`, `head`, `body`, `weapon` index ranges).
// Preserves transparent entries (`alpha === 0`, e.g. index 0 or realm-assets index 255) untouched.
export function buildFourPartPaletteLut(baseRgba1024, regions = []) {
  if (!(baseRgba1024 instanceof Uint8Array) || baseRgba1024.length !== 1024) {
    throw Error('Base palette LUT must be 1024-byte (256x1 RGBA) Uint8Array');
  }
  const out = new Uint8Array(baseRgba1024);
  for (const reg of regions) {
    if (!reg) continue;
    const start = Math.max(0, reg.startIndex | 0);
    const end = Math.min(255, reg.endIndex | 0);
    if (end < start) continue;
    if (reg.lut instanceof Uint8Array) {
      const count = Math.min(end - start + 1, Math.floor(reg.lut.length / 4));
      out.set(reg.lut.subarray(0, count * 4), start * 4);
      continue;
    }
    const rMul = Number.isFinite(reg.r) ? reg.r : 1;
    const gMul = Number.isFinite(reg.g) ? reg.g : 1;
    const bMul = Number.isFinite(reg.b) ? reg.b : 1;
    for (let idx = start; idx <= end; idx++) {
      const o = idx * 4;
      if (out[o + 3] === 0) continue; // Never opaque-tint a transparent color-key slot
      out[o] = Math.max(0, Math.min(255, Math.round(out[o] * rMul)));
      out[o + 1] = Math.max(0, Math.min(255, Math.round(out[o + 1] * gMul)));
      out[o + 2] = Math.max(0, Math.min(255, Math.round(out[o + 2] * bMul)));
    }
  }
  return out;
}

const u64FromPair = (low, high) => BigInt(low >>> 0) + (BigInt(high >>> 0) << 32n);

// Decode `ComponentKind::Appearance = 1` rows from WASM `battle_components()`.
export function decodeAppearances(rows) {
  const out = new Map();
  for (const r of rows ?? []) {
    if (r.kind !== 1 || r.instance !== 0) continue;
    const w = r.words;
    const wing = (w[5] ?? 0) & 0xffff;
    out.set(r.entity, {
      model: w[0] >>> 0,
      weapon: w[1] >>> 0,
      armor: w[2] >>> 0,
      palette: w[3] & 0xffff,
      style: w[4] & 0xffff,
      ...(wing ? { wing } : {}),
    });
  }
  return out;
}

// Decode `ComponentKind::GroundItem = 4` + `ComponentKind::GroundMembers = 6` rows
// into logical-pixel world coordinates (`1/16` unit -> logical px).
export function decodeGroundDrops(rows) {
  const membersByKey = new Map();
  for (const r of rows ?? []) {
    if (r.kind !== 6) continue;
    const w = r.words;
    if (!w[0]) continue;
    const members = [];
    for (let i = 1; i + 1 < w.length; i += 2) {
      const id = u64FromPair(w[i], w[i + 1]);
      if (id > 0n) members.push(id);
    }
    membersByKey.set(`${r.entity}#${r.instance}`, members);
  }

  const drops = [];
  for (const r of rows ?? []) {
    if (r.kind !== 4) continue;
    const w = r.words;
    const count = w[1] >>> 0;
    if (count === 0) continue;
    const hasOwner = Boolean(w[8]);
    const exclusiveOwner = hasOwner ? u64FromPair(w[9], w[10]) : null;
    const members =
      membersByKey.get(`${r.entity}#${r.instance}`) ??
      membersByKey.get(`${r.entity}#0`) ??
      [];
    drops.push({
      key: `${r.entity}#${r.instance}`,
      entity: r.entity,
      dropId: r.instance >>> 0,
      definition: w[0] >>> 0,
      count,
      logicalUnitsX: w[2] | 0,
      logicalUnitsY: w[3] | 0,
      x: (w[2] | 0) / 16,
      y: (w[3] | 0) / 16,
      height: (w[4] | 0) / 16,
      fromMonster: Boolean(w[5]),
      sourceEntity: `${w[6] >>> 0}:${w[7] >>> 0}`,
      exclusiveOwner,
      exclusiveUntilMs: Number(u64FromPair(w[11], w[12])),
      expiresAtMs: Number(u64FromPair(w[13], w[14])),
      members,
    });
  }
  drops.sort((a, b) => a.y - b.y || a.dropId - b.dropId || a.key.localeCompare(b.key));
  return drops;
}

// Hit-test ground drops in logical world coordinates (closest foot within radius).
export function pickGroundDrop(point, drops, maxRadiusPx = 26) {
  if (!point || !drops?.length) return null;
  const limitSq = maxRadiusPx * maxRadiusPx;
  let best = null;
  let bestDistSq = Infinity;
  for (const drop of drops) {
    const dx = drop.x - point.x;
    const dy = drop.y - 6 - point.y;
    const distSq = dx * dx + dy * dy;
    if (distSq <= limitSq && distSq < bestDistSq) {
      best = drop;
      bestDistSq = distSq;
    }
  }
  return best;
}

const NAV_DIRS = [
  [1, 0],
  [0, 1],
  [-1, 0],
  [0, -1],
  [1, 1],
  [-1, 1],
  [-1, -1],
  [1, -1],
];

function floorDiv(a, b) {
  return Math.floor(a / b);
}

// Connected-component shoreline fallback for deep lake / giant palace obstacle clicks
// exceeding the 32-cell local radius of WASM `select_goal`.
// Caches connected-component shoreline cells per `geometryEpoch` so repeated clicks are O(shoreline).
export function selectConnectedShorelineGoal(
  scene,
  startUnits,
  targetUnits,
  edgeClearFn = null,
) {
  const nav = scene?.navigation;
  const width = scene?.gridWidth | 0;
  const height = scene?.gridHeight | 0;
  if (!nav?.blocked || width <= 0 || height <= 0 || !startUnits || !targetUnits) {
    return null;
  }

  const originX = Math.round((nav.originX ?? 0) * 16);
  const originY = Math.round((nav.originY ?? 0) * 16);
  const staggered = Number.isFinite(nav.rowHeight) && nav.rowHeight > 0;
  const cellUnits = Math.round((nav.columnWidth ?? nav.cellSizePx ?? 48) * 16);
  const rowUnits = staggered ? Math.round(nav.rowHeight * 16) : cellUnits;
  if (cellUnits <= 0 || rowUnits <= 0) return null;

  const isOpen = (cx, cy) =>
    cx >= 0 && cy >= 0 && cx < width && cy < height && !nav.blocked[cy * width + cx];

  const cellCenterUnits = (cx, cy) => {
    if (staggered) {
      const half = Math.floor(cellUnits / 2);
      return {
        x: originX + cx * cellUnits + (cy & 1) * half,
        y: originY + cy * rowUnits,
      };
    }
    const half = Math.floor(cellUnits / 2);
    return {
      x: originX + cx * cellUnits + half,
      y: originY + cy * cellUnits + half,
    };
  };

  const unitsToCell = pt => {
    const ox = pt.x - originX;
    const oy = pt.y - originY;
    if (staggered) {
      const halfRow = Math.floor(rowUnits / 2);
      const halfCol = Math.floor(cellUnits / 2);
      const gy = floorDiv(oy + halfRow, rowUnits);
      const odd = ((gy % 2) + 2) % 2;
      const gx = floorDiv(ox - odd * halfCol + halfCol, cellUnits);
      return { cx: gx, cy: gy };
    }
    return { cx: floorDiv(ox, cellUnits), cy: floorDiv(oy, cellUnits) };
  };

  const startCell = unitsToCell(startUnits);
  if (!isOpen(startCell.cx, startCell.cy)) return null;
  const startIdx = startCell.cy * width + startCell.cx;

  const epoch = nav.geometryEpoch ?? 0n;
  let cache = nav._shorelineCache;
  if (!cache || cache.epoch !== epoch || cache.total !== width * height) {
    cache = {
      epoch,
      total: width * height,
      labels: new Int32Array(width * height).fill(-1),
      shorelines: new Map(),
    };
    nav._shorelineCache = cache;
  }

  let compLabel = cache.labels[startIdx];
  if (compLabel === -1) {
    compLabel = startIdx;
    cache.labels[startIdx] = compLabel;
    const queue = [startIdx];
    const shoreline = [];
    for (let head = 0; head < queue.length; head++) {
      const cur = queue[head];
      const cx = cur % width;
      const cy = (cur / width) | 0;
      const fromPt = edgeClearFn ? cellCenterUnits(cx, cy) : null;
      let touchesBlocked = false;

      for (let d = 0; d < NAV_DIRS.length; d++) {
        const [dx, dy] = NAV_DIRS[d];
        const nx = cx + dx;
        const ny = cy + dy;
        if (!isOpen(nx, ny)) {
          touchesBlocked = true;
          continue;
        }
        // Prevent corner cutting across blocked orthogonal neighbors on square grids.
        if (!staggered && dx !== 0 && dy !== 0 && (!isOpen(cx + dx, cy) || !isOpen(cx, cy + dy))) {
          touchesBlocked = true;
          continue;
        }
        if (edgeClearFn) {
          const toPt = cellCenterUnits(nx, ny);
          if (!edgeClearFn(fromPt.x, fromPt.y, toPt.x, toPt.y)) {
            touchesBlocked = true;
            continue;
          }
        }
        const nIdx = ny * width + nx;
        if (cache.labels[nIdx] === -1) {
          cache.labels[nIdx] = compLabel;
          queue.push(nIdx);
        }
      }
      if (touchesBlocked) {
        const center = fromPt ?? cellCenterUnits(cx, cy);
        shoreline.push({ cell: cur, x: center.x, y: center.y });
      }
    }
    cache.shorelines.set(compLabel, shoreline);
  }

  const tgtCell = unitsToCell(targetUnits);
  if (
    isOpen(tgtCell.cx, tgtCell.cy) &&
    cache.labels[tgtCell.cy * width + tgtCell.cx] === compLabel
  ) {
    return { x: targetUnits.x, y: targetUnits.y };
  }

  const candidates = cache.shorelines.get(compLabel);
  if (!candidates?.length) return null;

  let best = null;
  let bestDistSq = Infinity;
  let bestCell = Infinity;
  for (let i = 0; i < candidates.length; i++) {
    const c = candidates[i];
    const dx = c.x - targetUnits.x;
    const dy = c.y - targetUnits.y;
    const dSq = dx * dx + dy * dy;
    if (dSq < bestDistSq || (dSq === bestDistSq && c.cell < bestCell)) {
      bestDistSq = dSq;
      bestCell = c.cell;
      best = c;
    }
  }
  return best ? { x: best.x, y: best.y } : null;
}

export {
  CAMERA_SMOOTH_RATE,
  CAMERA_TELEPORT_PX,
  HIT_FLASH_DURATION_MS,
  HIT_FLASH_INTERVAL_MS,
  DEFAULT_STALL_FRAME_GEOMETRY,
  visibleMapViewport,
  mapCameraBounds,
  boundedCamera,
  CameraFollow,
  cameraScreenToWorld,
  minimapPoint,
  minimapCrop,
  minimapClickToWorld,
  projectMinimapMarkers,
  skillFxFrame,
  HitFlashTracker,
  normalizeStallDirection,
  decodeStallHitMask,
  stallPixelHit,
  pickWorldStall,
  WorldInteraction,
} from './world-interaction.mjs';
