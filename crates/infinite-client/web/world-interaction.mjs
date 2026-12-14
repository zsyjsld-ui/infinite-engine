// Generic 2.5D World Camera, Minimap Projection, Skill VFX Timing, Hit-Flash,
// Stall Signboard Hit-Mask, and Zero-Intrusion `ClientExtension` / `WorldInteraction` API.
// Pure open-source client framework primitives — zero closed-source business rules.

import { finish } from './staging.mjs';
import { actorDistanceSquared, inputPoint } from './ground-view.mjs';
import { drawWidth, drawHeight, pickGroundDrop } from './sprite-geometry.mjs';

export const CAMERA_SMOOTH_RATE = 14;
export const CAMERA_TELEPORT_PX = 320;
const CAMERA_EPSILON = 0.0001;

export const HIT_FLASH_DURATION_MS = 200;
export const HIT_FLASH_INTERVAL_MS = 500;
export const HIT_FLASH_LOW_OPACITY = 77 / 255;

export const DEFAULT_STALL_FRAME_GEOMETRY = Object.freeze([
  Object.freeze({ w: 105, h: 65, offX: -49, offY: -29 }),
  Object.freeze({ w: 108, h: 60, offX: -53, offY: -27 }),
  Object.freeze({ w: 105, h: 65, offX: -51, offY: -30 }),
  Object.freeze({ w: 109, h: 59, offX: -60, offY: -26 }),
]);

// Visible map viewport above optional bottom HUD dock inset.
// Canonical signature: `visibleMapViewport(width, height, bottomInset = 0)`
// Also accepts object form: `visibleMapViewport({ width, height }, { bottomInsetPx })`.
export function visibleMapViewport(width, height, bottomInset = 0) {
  if (width && typeof width === 'object') {
    const opts = height && typeof height === 'object' ? height : null;
    bottomInset =
      opts?.bottomInsetPx ??
      opts?.bottomInset ??
      (typeof height === 'number' ? height : width.bottomInsetPx ?? width.bottomInset ?? 0);
    height = width.height;
    width = width.width;
  }
  if (
    ![width, height, bottomInset].every(Number.isFinite) ||
    width <= 0 ||
    height <= 0 ||
    bottomInset < 0
  ) {
    throw new RangeError('Invalid visible map viewport');
  }
  const inset = Math.min(bottomInset, Math.max(0, height - 1));
  return { width, height: height - inset, bottom: inset };
}

// Compute inscribed opaque ground rectangle stripping diamond tile sawtooth black borders,
// while preserving full bounds for `wholemap` background scenes.
export function mapCameraBounds(scene) {
  return finish(cameraBoundsSteps(scene));
}

export function* cameraBoundsSteps(scene) {
  if (scene?.cameraBounds) {
    const b = scene.cameraBounds;
    if (
      [b.left, b.top, b.right, b.bottom].every(Number.isFinite) &&
      b.right > b.left &&
      b.bottom > b.top
    ) {
      return { left: b.left, top: b.top, right: b.right, bottom: b.bottom };
    }
  }
  const cw = scene?.navigation?.columnWidth ?? 48;
  const rh = scene?.navigation?.rowHeight ?? 12;
  const halfCw = cw / 2;
  let left = Infinity;
  let top = Infinity;
  let right = -Infinity;
  let bottom = -Infinity;
  let insetX = 0;
  let insetY = 0;

  const tileIds = scene?.tileIds ?? [];
  const tiles = scene?.tiles ?? null;
  const gridWidth = scene?.gridWidth | 0;
  if (tiles && gridWidth > 0 && tileIds.length > 0) {
    for (let i = 0; i < tileIds.length; i++) {
      if ((i & 255) === 255) yield;
      const id = tileIds[i];
      const f = tiles[id] ?? tiles[String(id)];
      if (!f) continue;
      const fw = drawWidth(f);
      const fh = drawHeight(f);
      const gy = Math.floor(i / gridWidth);
      const gx = i % gridWidth;
      const x = gx * cw + (gy % 2) * halfCw - halfCw;
      const y = gy * rh - rh;
      left = Math.min(left, x);
      top = Math.min(top, y);
      right = Math.max(right, x + fw);
      bottom = Math.max(bottom, y + fh);
      if (Math.abs(fw - cw) < 1e-3 && Math.abs(fh - rh * 2) < 1e-3) {
        insetX = halfCw;
        insetY = rh;
      }
    }
  }

  if (!Number.isFinite(left) && Array.isArray(scene?.decor)) {
    let n = 0;
    for (const d of scene.decor) {
      if (++n % 256 === 0) yield;
      if (d.tag !== 'wholemap') continue;
      const f = scene.decorAssets?.[d.asset]?.[d.frameIndex ?? 0];
      if (!f) continue;
      const fw = drawWidth(f);
      const fh = drawHeight(f);
      const x = d.x + (f.offX ?? 0);
      const y = d.y + (f.offY ?? 0);
      left = Math.min(left, x);
      top = Math.min(top, y);
      right = Math.max(right, x + fw);
      bottom = Math.max(bottom, y + fh);
    }
  }

  if (Number.isFinite(left) && right - left > 2 * insetX && bottom - top > 2 * insetY) {
    return {
      left: left + insetX,
      top: top + insetY,
      right: right - insetX,
      bottom: bottom - insetY,
    };
  }
  if (Number.isFinite(left) && right > left && bottom > top) {
    return { left, top, right, bottom };
  }
  const fallbackW = scene?.width ?? Math.max(cw, (scene?.gridWidth ?? 16) * cw);
  const fallbackH = scene?.height ?? Math.max(rh * 2, (scene?.gridHeight ?? 16) * rh);
  return {
    left: 0,
    top: 0,
    right: Math.max(1, fallbackW - cw),
    bottom: Math.max(1, fallbackH - rh),
  };
}

// Clamp camera center & minimum cover zoom so diamond black borders never enter the visible viewport.
// Canonical signature: `boundedCamera(target, bounds, width, fullHeight, requestedScale, bottomInset = 0)`
// Also accepts object form: `boundedCamera(target, { width, height, bottom? }, bounds, baseZoom, { bottomInsetPx? })`.
export function boundedCamera(
  target,
  bounds,
  width,
  fullHeight,
  requestedScale,
  bottomInset = 0,
) {
  if (
    bounds &&
    typeof bounds === 'object' &&
    Number.isFinite(bounds.width) &&
    Number.isFinite(bounds.height) &&
    width &&
    typeof width === 'object' &&
    Number.isFinite(width.right)
  ) {
    const viewObj = bounds;
    const realBounds = width;
    const zoom = Number.isFinite(fullHeight) ? fullHeight : 1;
    const inset =
      (requestedScale && typeof requestedScale === 'object'
        ? requestedScale.bottomInsetPx ?? requestedScale.bottomInset
        : requestedScale) ??
      viewObj.bottomInsetPx ??
      viewObj.bottomInset ??
      0;
    return boundedCamera(target, realBounds, viewObj.width, viewObj.height, zoom, inset);
  }
  const viewport = visibleMapViewport(width, fullHeight, bottomInset);
  if (
    ![
      target?.x,
      target?.y,
      bounds?.left,
      bounds?.top,
      bounds?.right,
      bounds?.bottom,
      requestedScale,
    ].every(Number.isFinite) ||
    bounds.right <= bounds.left ||
    bounds.bottom <= bounds.top ||
    requestedScale <= 0
  ) {
    throw new RangeError('Invalid camera viewport or bounds');
  }
  const spanW = bounds.right - bounds.left;
  const spanH = bounds.bottom - bounds.top;
  const scale = Math.max(requestedScale, width / spanW, viewport.height / spanH);
  const halfWidth = width / (2 * scale);
  const halfHeight = fullHeight / (2 * scale);
  const x = Math.max(bounds.left + halfWidth, Math.min(bounds.right - halfWidth, target.x));
  const y = Math.max(
    bounds.top + halfHeight,
    Math.min(bounds.bottom - (fullHeight / 2 - viewport.bottom) / scale, target.y),
  );
  return {
    point: { x, y },
    scale,
    clampedX: Math.abs(x - target.x) > 1e-9,
    clampedY: Math.abs(y - target.y) > 1e-9,
    coverZoom: scale > requestedScale + 1e-9,
  };
}

// `RATE = 14` frame-rate-independent exponential low-pass camera follower (`-Math.expm1(-dt * 14)`).
// Teleports (`> 320px` target jump) snap immediately without camera sweep blur.
export class CameraFollow {
  constructor({ rate = CAMERA_SMOOTH_RATE, teleportPx = CAMERA_TELEPORT_PX } = {}) {
    this.rate = rate;
    this.teleportPx = teleportPx;
    this.initialized = false;
    this.x = 0;
    this.y = 0;
    this.targetX = 0;
    this.targetY = 0;
  }

  reset() {
    this.initialized = false;
  }

  update(target, dtSeconds) {
    if (!Number.isFinite(target?.x) || !Number.isFinite(target?.y)) {
      throw new RangeError('Camera target must be finite');
    }
    const teleport =
      this.initialized &&
      Math.hypot(target.x - this.targetX, target.y - this.targetY) > this.teleportPx;
    if (!this.initialized || teleport) {
      this.x = target.x;
      this.y = target.y;
      this.initialized = true;
    } else {
      const dt = Number.isFinite(dtSeconds) && dtSeconds > 0 ? Math.min(1, dtSeconds) : 0;
      const alpha = -Math.expm1(-dt * this.rate);
      this.x += (target.x - this.x) * alpha;
      this.y += (target.y - this.y) * alpha;
      if (Math.hypot(target.x - this.x, target.y - this.y) < CAMERA_EPSILON) {
        this.x = target.x;
        this.y = target.y;
      }
    }
    this.targetX = target.x;
    this.targetY = target.y;
    return { x: this.x, y: this.y };
  }
}

export function cameraScreenToWorld(point, camera, width, height, scale) {
  return {
    x: (point.x - width / 2) / scale + camera.x,
    y: (point.y - height / 2) / scale + camera.y,
  };
}

// Minimap & Navimap bidirectional coordinate projection helpers.
export function minimapPoint(point, mapSize, imageSize) {
  return {
    x: Math.max(0, Math.min(1, point.x / Math.max(1, mapSize.width))) * imageSize.width,
    y: Math.max(0, Math.min(1, point.y / Math.max(1, mapSize.height))) * imageSize.height,
  };
}

export function minimapCrop(centerPx, imageSize, viewSize) {
  return {
    x: Math.max(0, Math.min(Math.max(0, imageSize.width - viewSize.width), centerPx.x - viewSize.width / 2)),
    y: Math.max(0, Math.min(Math.max(0, imageSize.height - viewSize.height), centerPx.y - viewSize.height / 2)),
  };
}

export function minimapClickToWorld(localPx, cropOriginPx, mapSize, imageSize) {
  const ix = Math.max(0, Math.min(imageSize.width, localPx.x + cropOriginPx.x));
  const iy = Math.max(0, Math.min(imageSize.height, localPx.y + cropOriginPx.y));
  return {
    x: (ix / Math.max(1, imageSize.width)) * mapSize.width,
    y: (iy / Math.max(1, imageSize.height)) * mapSize.height,
  };
}

export function projectMinimapMarkers({
  selfPos,
  mapSize,
  imageSize,
  viewSize = { width: 109, height: 81.5 },
  actors = [],
  portals = [],
  drops = [],
}) {
  const center = minimapPoint(selfPos, mapSize, imageSize);
  const crop = minimapCrop(center, imageSize, viewSize);
  const toLocal = pt => {
    const px = minimapPoint(pt, mapSize, imageSize);
    return { x: px.x - crop.x, y: px.y - crop.y };
  };
  const inBox = p => p.x >= 0 && p.y >= 0 && p.x <= viewSize.width && p.y <= viewSize.height;
  return {
    crop,
    self: toLocal(selfPos),
    portals: portals.map(p => ({ ...p, ...toLocal(p) })).filter(inBox),
    drops: drops.map(d => ({ ...d, ...toLocal(d) })).filter(inBox),
    actors: actors.map(a => ({ ...a, ...toLocal(a) })).filter(inBox),
  };
}

// Skill VFX clip frame selector honoring `frameMs`, `loop`, and `transparent` sentinel frames.
// Canonical signature: `skillFxFrame(visual, clip, nowMs)` (also accepts `(clip, visual, nowMs)`).
export function skillFxFrame(visual, clip, nowMs) {
  if (Array.isArray(visual?.frames) && !Array.isArray(clip?.frames)) {
    const tmp = visual;
    visual = clip;
    clip = tmp;
  }
  if (
    !visual ||
    !clip ||
    !Number.isFinite(nowMs) ||
    !Number.isFinite(visual.startedAt) ||
    nowMs < visual.startedAt ||
    !Number.isFinite(clip.frameMs) ||
    clip.frameMs <= 0 ||
    !clip.frames?.length
  ) {
    return null;
  }
  const n = Math.floor((nowMs - visual.startedAt) / clip.frameMs);
  if (!clip.loop && n >= clip.frames.length) return null;
  const frame = clip.frames[n % clip.frames.length];
  if (!frame || frame.transparent) return null;
  if (frame.texture === undefined && clip.texture && Object.isExtensible(frame)) {
    frame.texture = clip.texture;
  }
  return frame;
}

const sineInOut = t => (1 - Math.cos(Math.PI * t)) / 2;

// Bounded 200ms hit-flash / 500ms cooldown tracker producing both additive white `flash` (`0..1`)
// and classic opacity pulse (`opacity`) per actor without per-frame allocations.
export class HitFlashTracker {
  constructor({
    durationMs = HIT_FLASH_DURATION_MS,
    intervalMs = HIT_FLASH_INTERVAL_MS,
  } = {}) {
    this.durationMs = durationMs;
    this.intervalMs = intervalMs;
    this.flashes = new Map();
  }

  trigger(actorId, nowMs, baseOpacity = 1) {
    if (!actorId || !Number.isFinite(nowMs)) return false;
    const prev = this.flashes.get(actorId);
    if (prev && nowMs < prev.at + this.intervalMs) return false;
    this.flashes.set(actorId, { at: nowMs, base: baseOpacity });
    return true;
  }

  sample(actorId, nowMs) {
    const entry = this.flashes.get(actorId);
    if (!entry || nowMs < entry.at) return null;
    const age = nowMs - entry.at;
    if (age >= this.intervalMs) {
      this.flashes.delete(actorId);
      return null;
    }
    if (age >= this.durationMs) {
      return { flash: 0, opacity: entry.base };
    }
    const half = this.durationMs / 2;
    const pulse = age < half ? sineInOut(age / half) : 1 - sineInOut((age - half) / half);
    const opacity =
      age < half
        ? entry.base + (HIT_FLASH_LOW_OPACITY - entry.base) * sineInOut(age / half)
        : HIT_FLASH_LOW_OPACITY + (entry.base - HIT_FLASH_LOW_OPACITY) * sineInOut((age - half) / half);
    return { flash: pulse * 0.88, opacity };
  }

  prune(nowMs) {
    for (const [id, entry] of this.flashes) {
      if (nowMs >= entry.at + this.intervalMs) this.flashes.delete(id);
    }
  }

  clear() {
    this.flashes.clear();
  }
}

// Stall direction & pixel-accurate hit-mask helpers (`stall.ale` 4-direction frames + signboard box).
export function normalizeStallDirection(direction) {
  const n = Number(direction);
  return ((Number.isFinite(n) ? Math.round(n) % 4 + 4 : 0)) % 4;
}

export function decodeStallHitMask(frame) {
  const mask = frame?.hitMask;
  if (!mask || typeof mask.bits !== 'string') return null;
  const count = Math.ceil((frame.w * frame.h) / 8);
  const raw = atob(mask.bits);
  if (raw.length !== count) return null;
  const bits = new Uint8Array(count);
  for (let i = 0; i < count; i++) bits[i] = raw.charCodeAt(i);
  return bits;
}

export function stallPixelHit(frame, bits, localX, localY) {
  if (!frame || !bits || !Number.isFinite(localX) || !Number.isFinite(localY)) return false;
  const px = Math.floor(localX - (frame.offX ?? 0));
  const py = Math.floor(localY - (frame.offY ?? 0));
  if (px < 0 || py < 0 || px >= frame.w || py >= frame.h) return false;
  const at = py * frame.w + px;
  return ((bits[at >> 3] ?? 0) & (1 << (at & 7))) !== 0;
}

// Hit-test world stalls (both pixel-mask body AND overhead signboard title box), nearest foot wins.
export function pickWorldStall(point, stalls = []) {
  if (!point || !stalls?.length) return null;
  let picked = null;
  let bestDistSq = Infinity;
  for (const s of stalls) {
    if (!Number.isFinite(s?.x) || !Number.isFinite(s?.y)) continue;
    const dx = point.x - s.x;
    const dy = point.y - s.y;
    const distSq = dx * dx + dy * dy;
    if (distSq >= bestDistSq) continue;

    // 1. Overhead signboard nameplate box `[x - 48 .. x + 48, y - 54 .. y - 32]`
    const signW = s.signWidthPx ?? 96;
    const signHalfW = signW / 2;
    const signTop = s.signOffsetY ?? -52;
    const hitSignboard =
      dx >= -signHalfW && dx <= signHalfW && dy >= signTop - 10 && dy <= signTop + 12;

    // 2. Pixel-accurate `hitMask` or 4-direction frame bounding box
    let hitBody = false;
    if (s.frame && s.hitBits instanceof Uint8Array) {
      hitBody = stallPixelHit(s.frame, s.hitBits, dx, dy);
    } else {
      const dir = normalizeStallDirection(s.direction ?? 0);
      const g = s.frame ?? DEFAULT_STALL_FRAME_GEOMETRY[dir];
      hitBody =
        dx >= g.offX &&
        dx < g.offX + g.w &&
        dy >= g.offY &&
        dy < g.offY + g.h;
    }

    if (hitSignboard || hitBody) {
      bestDistSq = distSq;
      picked = s;
    }
  }
  return picked;
}

// Clean, zero-intrusion `ClientExtension` / `WorldInteraction` host for mounting application
// UI suites (HUD, stalls, chat, NPC dialogs, minimap, party, and trade)
// onto the open-source `SpriteView` + `NativeBattleClient` engine without engine forks.
export class WorldInteraction {
  constructor({
    view = null,
    smartCursor = null,
    getScene = () => view?.scene ?? null,
    getRemotes = () => [],
    getActors = () => new Map(),
    getVitals = () => new Map(),
    getDrops = () => [],
    getStalls = () => [],
  } = {}) {
    this.view = view;
    this.smartCursor = smartCursor;
    this.getScene = getScene;
    this.getRemotes = getRemotes;
    this.getActors = getActors;
    this.getVitals = getVitals;
    this.getDrops = getDrops;
    this.getStalls = getStalls;
    this.extensions = new Set();
    this.lastOverlayStalls = [];
  }

  setView(view) {
    this.view = view;
  }

  // Register a `ClientExtension` plugin; returns an `unregister()` disposer.
  registerExtension(extension) {
    if (!extension || typeof extension !== 'object') return () => {};
    this.extensions.add(extension);
    extension.onInit?.(this);
    return () => {
      if (this.extensions.delete(extension)) {
        if (this.extensions.size === 0) this.lastOverlayStalls = [];
        extension.onDispose?.(this);
      }
    };
  }

  clearExtensions() {
    this.lastOverlayStalls = [];
    for (const ext of [...this.extensions]) {
      this.extensions.delete(ext);
      ext.onDispose?.(this);
    }
  }

  // Aggregate deduplicated stalls from host getter, registered extensions, last frame's overlay, and scene.
  allStalls() {
    const out = [];
    const seenIds = new Set();
    const seenRefs = new Set();
    const pushList = list => {
      if (!Array.isArray(list)) return;
      for (const s of list) {
        if (!s || seenRefs.has(s)) continue;
        const key = s.id ?? s.ownerPlayerId ?? null;
        if (key != null) {
          if (seenIds.has(key)) continue;
          seenIds.add(key);
        }
        seenRefs.add(s);
        out.push(s);
      }
    };
    pushList(this.getStalls?.());
    for (const ext of this.extensions) {
      pushList(ext.getStalls?.(this));
    }
    pushList(this.lastOverlayStalls);
    pushList(this.getScene()?.stalls);
    return out;
  }

  screenToWorld(clientX, clientY) {
    if (!this.view) return { x: clientX, y: clientY, unitsX: Math.round(clientX * 16), unitsY: Math.round(clientY * 16) };
    const pt = inputPoint(this.view, clientX, clientY);
    if (!pt) return null;
    return {
      ...pt,
      unitsX: Math.round(pt.x * 16),
      unitsY: Math.round(pt.y * 16),
    };
  }

  worldToScreen(worldX, worldY) {
    if (!this.view) return { x: worldX, y: worldY };
    return this.view.screenPoint(worldX, worldY);
  }

  // Convert remembered SmartCast cursor into live world coordinates + hovered target entity.
  smartCastTarget(fallbackWorldPoint = null) {
    let world = null;
    if (this.smartCursor && this.view) {
      world = this.smartCursor.project(pt => inputPoint(this.view,pt.x,pt.y));
      if (!world && this.smartCursor.point && this.view.worldRenderer?.intersect) return null;
    }
    if (!world && fallbackWorldPoint) {
      world = { x: fallbackWorldPoint.x, y: fallbackWorldPoint.y };
    }
    if (!world) return null;
    const hit = this.hitTestWorld(world, { includeHostile: true, includePlayers: true });
    return {
      x: world.x,
      y: world.y,
      unitsX: Math.round(world.x * 16),
      unitsY: Math.round(world.y * 16),
      hit,
    };
  }

  // Project live entities, portals & drops onto a minimap box (`109 × 81.5` default).
  projectMinimap(selfWorldPos, imageSize, viewSize = { width: 109, height: 81.5 }) {
    const scene = this.getScene() ?? {};
    const cw = scene.navigation?.columnWidth ?? 48;
    const rh = scene.navigation?.rowHeight ?? 12;
    const mapSize = {
      width: scene.width ?? Math.max(1, (scene.gridWidth ?? 16) * cw),
      height: scene.height ?? Math.max(1, (scene.gridHeight ?? 16) * rh),
    };
    return projectMinimapMarkers({
      selfPos: selfWorldPos,
      mapSize,
      imageSize,
      viewSize,
      actors: this.getRemotes(),
      portals: scene.portals ?? [],
      drops: this.getDrops(),
    });
  }

  // Unified world hit-test across stalls, players, drops, NPCs, portals, and hostile targets.
  hitTestWorld(
    worldPoint,
    { includePlayers = true, includeHostile = true } = {},
  ) {
    if (!worldPoint) return null;
    const scene = this.getScene() ?? {};
    const remotes = this.getRemotes() ?? [];
    const actors = this.getActors() ?? new Map();
    const vitals = this.getVitals() ?? new Map();

    // 1. Stall signboard / stall body
    const stalls = this.allStalls();
    const direct = worldPoint.surface != null && worldPoint.kind === 'actor';
    const stall = !direct && pickWorldStall(worldPoint, stalls);
    if (stall) return { kind: 'stall', target: stall };

    // 2. Online player
    if (includePlayers) {
      let bestPlayer = null;
      let bestDist = 42 * 42;
      for (const r of remotes) {
        const a = actors.get?.(r.id) ?? r.actor;
        if (a?.kind !== 'player' || a.online === false) continue;
        const d = actorDistanceSquared(worldPoint,r);
        if (d < bestDist) {
          bestDist = d;
          bestPlayer = { id: r.id, x: r.x, y: r.y, actor: a };
        }
      }
      if (bestPlayer) return { kind: 'player', target: bestPlayer };
    }

    // 3. Ground drop
    const drop = !direct && pickGroundDrop(worldPoint, this.getDrops() ?? []);
    if (drop) return { kind: 'drop', target: drop };

    // 4. Portal or friendly service NPC
    for (const portal of direct ? [] : scene.portals ?? []) {
      const hitR = portal.hitRadiusPx ?? 36;
      const dx = portal.x - worldPoint.x;
      const dy = portal.y - worldPoint.y;
      if (dx * dx + dy * dy <= hitR * hitR) {
        return { kind: 'portal', target: portal };
      }
    }
    for (const r of remotes) {
      const a = actors.get?.(r.id) ?? r.actor;
      if (a?.kind !== 'npc') continue;
      const v = vitals.get?.(r.id);
      if (v?.health?.current > 0 && !scene.friendlyNpcs?.includes(a.species)) continue;
      if (actorDistanceSquared(worldPoint,r) <= 40 * 40) {
        return { kind: 'npc', target: { id: r.id, x: r.x, y: r.y, species: a.species, actor: a } };
      }
    }

    // 5. Hostile monster / selectable combatant
    if (includeHostile) {
      let bestHostile = null;
      let bestDist = 45 * 45;
      for (const r of remotes) {
        const v = vitals.get?.(r.id);
        if (!v?.health?.current) continue;
        const d = actorDistanceSquared(worldPoint,r);
        if (d < bestDist) {
          bestDist = d;
          bestHostile = { id: r.id, x: r.x, y: r.y, vital: v, actor: actors.get?.(r.id) ?? null };
        }
      }
      if (bestHostile) return { kind: 'hostile', target: bestHostile };
    }

    return null;
  }

  dispatchPrimary(clientPoint, modifiers = {}, world = this.screenToWorld(clientPoint.x, clientPoint.y)) {
    if (!world) return null;
    const hit = this.hitTestWorld(world, {
      includePlayers: !modifiers.ctrlHeld,
      includeHostile: true,
    });
    for (const ext of this.extensions) {
      const res = ext.onPrimaryTap?.({ clientPoint, world, hit, modifiers }, this);
      if (res) return res;
    }
    return null;
  }

  dispatchSecondary(clientPoint, modifiers = {}, world = this.screenToWorld(clientPoint.x, clientPoint.y)) {
    if (!world) return false;
    const hit = this.hitTestWorld(world, { includePlayers: true, includeHostile: true });
    for (const ext of this.extensions) {
      if (ext.onSecondaryContext?.({ clientPoint, world, hit, modifiers }, this) === true) {
        return true;
      }
    }
    return false;
  }

  notifyPrivateDelta(delta) {
    for (const ext of this.extensions) {
      ext.onPrivateDelta?.(delta, this);
    }
  }

  notifyBattleUpdate(update) {
    for (const ext of this.extensions) {
      ext.onBattleUpdate?.(update, this);
    }
  }

  collectExtensionOverlays(nowMs, context = {}) {
    const extra = {
      vfx: [],
      stalls: [],
      expressions: [],
      labels: [],
      bars: [],
    };
    const seenStallIds = new Set();
    const seenStallRefs = new Set();
    const pushStalls = list => {
      if (!Array.isArray(list)) return;
      for (const s of list) {
        if (!s || seenStallRefs.has(s)) continue;
        const sid = s.id ?? s.ownerPlayerId ?? null;
        if (sid != null) {
          if (seenStallIds.has(sid)) continue;
          seenStallIds.add(sid);
        }
        seenStallRefs.add(s);
        extra.stalls.push(s);
      }
    };
    for (const ext of this.extensions) {
      pushStalls(ext.getStalls?.(this));
      const out = ext.onBuildWorldOverlay?.(nowMs, context, this);
      if (!out) continue;
      if (out.vfx?.length) extra.vfx.push(...out.vfx);
      if (out.stalls?.length) pushStalls(out.stalls);
      if (out.expressions?.length) extra.expressions.push(...out.expressions);
      if (out.labels?.length) extra.labels.push(...out.labels);
      if (out.bars?.length) extra.bars.push(...out.bars);
    }
    this.lastOverlayStalls = extra.stalls;
    return extra;
  }
}
