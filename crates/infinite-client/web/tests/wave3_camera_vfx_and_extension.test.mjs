import test from 'node:test';
import assert from 'node:assert/strict';

import {
  CameraFollow,
  CAMERA_SMOOTH_RATE,
  mapCameraBounds,
  boundedCamera,
  visibleMapViewport,
  minimapPoint,
  minimapCrop,
  minimapClickToWorld,
  projectMinimapMarkers,
  skillFxFrame,
  HitFlashTracker,
  decodeStallHitMask,
  stallPixelHit,
  pickWorldStall,
  WorldInteraction,
} from '../world-interaction.mjs';
import { SmartCastCursor } from '../touch-input.mjs';
import { SpriteView } from '../renderer.mjs';
import { decodePrivateDeltaPayload } from '../battle-client.mjs';

function makeMockWebGL2(width = 800, height = 600) {
  let nextTex = 1;
  const drawCalls = [];
  let lastFloats = null;

  const gl = {
    VERTEX_SHADER: 1,
    FRAGMENT_SHADER: 2,
    COMPILE_STATUS: 3,
    LINK_STATUS: 4,
    ARRAY_BUFFER: 5,
    FLOAT: 6,
    BLEND: 7,
    SRC_ALPHA: 8,
    ONE_MINUS_SRC_ALPHA: 9,
    UNPACK_PREMULTIPLY_ALPHA_WEBGL: 10,
    UNPACK_ALIGNMENT: 11,
    TEXTURE0: 0x84c0,
    TEXTURE_2D: 12,
    TEXTURE_MIN_FILTER: 13,
    TEXTURE_MAG_FILTER: 14,
    NEAREST: 15,
    TEXTURE_WRAP_S: 16,
    TEXTURE_WRAP_T: 17,
    CLAMP_TO_EDGE: 18,
    RGBA: 19,
    R8: 20,
    RED: 21,
    UNSIGNED_BYTE: 22,
    DYNAMIC_DRAW: 23,
    TRIANGLES: 24,
    COLOR_BUFFER_BIT: 25,
    createShader: () => ({}),
    shaderSource() {},
    compileShader() {},
    getShaderParameter: () => true,
    getShaderInfoLog: () => '',
    createProgram: () => ({}),
    attachShader() {},
    linkProgram() {},
    getProgramParameter: () => true,
    getProgramInfoLog: () => '',
    useProgram() {},
    getUniformLocation: () => ({}),
    uniform1i() {},
    uniform4f() {},
    createBuffer: () => ({}),
    bindBuffer() {},
    getAttribLocation: () => 0,
    enableVertexAttribArray() {},
    vertexAttribPointer() {},
    enable() {},
    blendFunc() {},
    pixelStorei() {},
    activeTexture() {},
    createTexture: () => ({ id: nextTex++ }),
    bindTexture() {},
    texParameteri() {},
    texImage2D() {},
    deleteTexture() {},
    viewport() {},
    clearColor() {},
    clear() {},
    bufferData: (_t, data) => {
      lastFloats = new Float32Array(data);
    },
    drawArrays: (_m, _f, count) => {
      drawCalls.push({ count, floats: lastFloats });
    },
  };

  return {
    canvas: {
      clientWidth: width,
      clientHeight: height,
      width,
      height,
      getContext: k => (k === 'webgl2' ? gl : null),
    },
    drawCalls,
  };
}

test('CameraFollow RATE=14 frame-rate independence + teleport snap, and inscribed diamond map black-border clamping', () => {
  assert.equal(CAMERA_SMOOTH_RATE, 14);

  // 1. Frame-rate independence: two 120Hz steps === one 60Hz step on stationary target!
  const cam60 = new CameraFollow();
  const cam120 = new CameraFollow();
  cam60.update({ x: 100, y: 100 }, 0);
  cam120.update({ x: 100, y: 100 }, 0);

  const p60 = cam60.update({ x: 200, y: 150 }, 1 / 60);
  cam120.update({ x: 200, y: 150 }, 1 / 120);
  const p120 = cam120.update({ x: 200, y: 150 }, 1 / 120);
  assert.ok(Math.abs(p60.x - p120.x) < 1e-12);
  assert.ok(Math.abs(p60.y - p120.y) < 1e-12);

  // Teleport (> 320px jump) snaps immediately without camera sweep lag!
  const snapped = cam60.update({ x: 900, y: 800 }, 1 / 60);
  assert.deepEqual(snapped, { x: 900, y: 800 });

  // 2. Inscribed diamond bounds strip half-tile sawtooth edges `(24, 12)` on 48x24 staggered tiles
  const diamondScene = {
    gridWidth: 20,
    gridHeight: 40,
    tileIds: new Array(800).fill(0),
    tiles: { 0: { x: 0, y: 0, w: 48, h: 24, texture: 'raw:tile' } },
    navigation: { columnWidth: 48, rowHeight: 12, blocked: new Array(800).fill(0) },
  };
  const bounds = mapCameraBounds(diamondScene);
  assert.equal(bounds.left, 0); // raw left -24 + insetX 24 === 0!
  assert.equal(bounds.top, 0); // raw top -12 + insetY 12 === 0!
  assert.ok(bounds.right > 900 && bounds.bottom > 450);

  // Wholemap background scene preserves exact decor bounds without diamond inset
  const wholeScene = {
    gridWidth: 8,
    gridHeight: 8,
    tileIds: [],
    tiles: {},
    decorAssets: { bg: [{ x: 0, y: 0, w: 1024, h: 768, offX: 0, offY: 0, texture: 'raw:bg' }] },
    decor: [{ tag: 'wholemap', asset: 'bg', x: 0, y: 0, depth: -100000 }],
    navigation: { columnWidth: 48, rowHeight: 12, blocked: new Array(64).fill(0) },
  };
  assert.deepEqual(mapCameraBounds(wholeScene), { left: 0, top: 0, right: 1024, bottom: 768 });

  // 3. boundedCamera clamps near corners & accounts for bottom HUD dock inset (`bottomInset = 96`)
  const vp = visibleMapViewport(800, 600, 96);
  assert.deepEqual(vp, { width: 800, height: 504, bottom: 96 });
  assert.deepEqual(visibleMapViewport({ width: 800, height: 600 }, { bottomInsetPx: 96 }), vp);
  const clamped = boundedCamera({ x: 10, y: 10 }, { left: 0, top: 0, right: 1600, bottom: 1200 }, 800, 600, 1.0, 96);
  const clampedAlias = boundedCamera(
    { x: 10, y: 10 },
    { width: 800, height: 600 },
    { left: 0, top: 0, right: 1600, bottom: 1200 },
    1.0,
    { bottomInsetPx: 96 },
  );
  assert.deepEqual(clampedAlias, clamped);
  assert.equal(clamped.clampedX, true);
  assert.equal(clamped.clampedY, true);
  assert.equal(clamped.point.x, 400); // left(0) + width/2(400) -> 0px black border on left!
  assert.equal(clamped.point.y, 300); // top(0) + fullHeight/2(300) -> 0px black border on top!
});

test('SpriteView renders world skill VFX (fireball/ice-wave/soul-arrow/star-heal/butterfly/medusa/fireworks), hit-flash, expression bubbles, and stalls in < 10 draw calls', () => {
  const { canvas, drawCalls } = makeMockWebGL2(800, 600);
  const rawHero = new Uint8Array(64 * 64 * 4).fill(200);
  const rawVfx = new Uint8Array(64 * 64 * 4).fill(255);

  const makeClip = tex => ({
    texture: tex,
    frameMs: 100,
    framesPerDirection: 1,
    directionAngles: [0],
    frames: [{ x: 0, y: 0, w: 32, h: 48, offX: -16, offY: -44 }],
  });

  // Verify skillFxFrame skips `transparent: true` sentinels and stops non-looping clips
  const fxClip = {
    texture: 'raw:vfx',
    frameMs: 80,
    loop: false,
    frames: [
      { x: 0, y: 0, w: 32, h: 32, offX: -16, offY: -16 },
      { x: 32, y: 0, w: 32, h: 32, offX: -16, offY: -16, transparent: true },
    ],
  };
  assert.ok(skillFxFrame({ startedAt: 1000 }, fxClip, 1020) !== null);
  assert.ok(skillFxFrame(fxClip, { startedAt: 1000 }, 1020) !== null, 'swapped (clip, visual, nowMs) alias');
  assert.equal(skillFxFrame({ startedAt: 1000 }, fxClip, 1090), null, 'transparent sentinel skipped');
  assert.equal(skillFxFrame({ startedAt: 1000 }, fxClip, 1200), null, 'non-looping finished');

  const scene = {
    mode: 'battle',
    spawn: { x: 400, y: 300 },
    cameraBounds: { left: 0, top: 0, right: 2000, bottom: 1600 },
    gridWidth: 16,
    gridHeight: 16,
    tileIds: new Array(256).fill(0),
    tiles: {},
    decorAssets: {},
    decor: [],
    rawTextures: {
      'raw:hero': { bytes: rawHero, width: 64, height: 64, format: 'actor-rgba', pinned: true },
      'raw:vfx': { bytes: rawVfx, width: 64, height: 64, format: 'actor-rgba', pinned: true },
    },
    vfxClips: {
      soulArrowFlight: {
        texture: 'raw:vfx',
        frameMs: 60,
        loop: true,
        frames: [{ x: 0, y: 0, w: 48, h: 16, offX: -24, offY: -8 }],
      },
    },
    player: {
      idle: makeClip('raw:hero'),
      walk: makeClip('raw:hero'),
      attack: makeClip('raw:hero'),
      dead: makeClip('raw:hero'),
    },
    navigation: { columnWidth: 48, rowHeight: 12, blocked: new Array(256).fill(0) },
  };

  const view = new SpriteView(canvas, scene);

  // Trigger HitFlash on monster `'2:1'` -> 1st trigger succeeds, immediate 2nd trigger within 500ms is throttled!
  assert.equal(view.triggerHitFlash('2:1', 1000), true);
  assert.equal(view.triggerHitFlash('2:1', 1100), false, '500ms hit-flash cooldown enforced');
  const flashMid = view.hitFlashes.sample('2:1', 1080);
  assert.ok(flashMid.flash > 0.5 && flashMid.opacity < 0.8);

  const fireworkCircles = Array.from({ length: 11 }, (_, i) => ({
    x: 0,
    y: i * 4,
    radius: 2,
    color: 0xffd573,
    alpha: 1 - i * 0.08,
  }));

  drawCalls.length = 0;
  view.draw({ x: 400, y: 300 }, 1080, {
    owner: '1:1',
    remotes: [{ id: '2:1', x: 460, y: 310 }],
    stalls: [{ id: 'stall-1', x: 340, y: 290, direction: 1, title: '神匠武器摊' }],
    expressions: [
      { actorId: '1:1', expressionId: 3, label: '#3' },
      { actorId: '2:1', expressionId: 4, frame: makeClip('raw:vfx').frames[0] }, // `frame` foreground-only alias
    ],
    bottomInsetPx: 64,
    vfx: [
      { id: 'fx-ice', kind: 'ice-wave', layer: 'ground', x: 460, y: 310, startedAt: 1000 },
      { id: 'fx-medusa', kind: 'medusa-petrify', layer: 'ground', x: 430, y: 305, startedAt: 1000 },
      { id: 'fx-arrow', clip: 'soulArrowFlight', layer: 'sorted', x: 430, y: 295, rotation: 0.45, startedAt: 1000 },
      { id: 'fx-fire', kind: 'fireball', layer: 'overhead', x: 445, y: 300, startedAt: 1000 },
      { id: 'fx-heal', kind: 'star-heal', layer: 'overhead', x: 400, y: 300, startedAt: 1000 },
      { id: 'fx-bfly', kind: 'butterfly', layer: 'overhead', x: 470, y: 280, startedAt: 1000 },
      { id: 'fx-fw-up', kind: 'firework-flight', layer: 'overhead', x: 380, y: 240, circles: fireworkCircles, startedAt: 1000 },
      { id: 'fx-fw-pop', kind: 'firework-burst', layer: 'overhead', x: 380, y: 200, tint: [1, 0.4, 0.8], startedAt: 1000 },
    ],
  });

  assert.equal(view.drawnVfx, 10, '8 skill/firework VFX + 2 expression bubbles rendered');
  assert.equal(view.drawnLabels, 1, 'stall title signboard auto-rendered without worldOverlay');
  assert.ok(view.drawCalls < 10, `expected < 10 draw calls with full VFX + stalls + hit-flash, got ${view.drawCalls}`);

  // Deduplication check: when worldOverlay.labels already has `'stall-sign'` for `'stall-1'`, drawnLabels stays 1!
  view.draw({ x: 400, y: 300 }, 1096, {
    owner: '1:1',
    stalls: [{ id: 'stall-1', x: 340, y: 290, direction: 1, title: '神匠武器摊' }],
    worldOverlay: {
      labels: [{ kind: 'stall-sign', stallId: 'stall-1', text: '神匠武器摊', x: 340, y: 238, pill: true }],
    },
  });
  assert.equal(view.drawnLabels, 1, 'stall signboard deduplicated when already in worldOverlay.labels');

  // Verify hit-flash encoded `r > 1.0` in vertex buffer for flashed monster `'2:1'`!
  const hasFlashVertex = drawCalls.some(dc => {
    for (let o = 0; o < dc.floats.length; o += 9) {
      if (dc.floats[o + 4] > 1.2) return true;
    }
    return false;
  });
  assert.equal(hasFlashVertex, true, 'hit-flash blends white via vColor.rgb > 1.0 in vertex buffer');
});

test('WorldInteraction & ClientExtension zero-intrusion hooks: stall signboard/pixel-mask hit, right-click menu, SmartCast world point, and minimap projection', () => {
  // 1. Stall pixel-accurate hit mask + overhead signboard click
  const w = 8;
  const h = 8;
  const maskBytes = new Uint8Array(8);
  maskBytes[4] = 0b00010000; // pixel (px=4, py=4) opaque!
  const b64 = Buffer.from(maskBytes).toString('base64');
  const frame = { w, h, offX: -4, offY: -4, hitMask: { bits: b64 } };
  const bits = decodeStallHitMask(frame);
  assert.equal(stallPixelHit(frame, bits, 0, 0), true); // (-4 + 4 = 0, -4 + 4 = 0) -> (px=4, py=4) opaque!
  assert.equal(stallPixelHit(frame, bits, -3, -3), false); // transparent pixel ignored!

  const stallObj = { id: 'stall-88', x: 300, y: 300, frame, hitBits: bits, title: '百炼神兵摊' };
  // Clicking overhead signboard at (300, 248) (`dy = -52`) hits stall even outside pixel mask!
  assert.equal(pickWorldStall({ x: 300, y: 248 }, [stallObj])?.id, 'stall-88');

  // 2. Minimap projection & click-to-world roundtrip
  const mapSize = { width: 2000, height: 1500 };
  const imgSize = { width: 200, height: 150 };
  const mm = projectMinimapMarkers({
    selfPos: { x: 1000, y: 750 },
    mapSize,
    imageSize: imgSize,
    viewSize: { width: 100, height: 80 },
    actors: [{ id: '9:1', x: 1100, y: 750 }],
    portals: [{ id: 'p1', x: 900, y: 750 }],
    drops: [{ dropId: 5, x: 1020, y: 760 }],
  });
  assert.deepEqual(mm.self, { x: 50, y: 40 });
  assert.equal(mm.actors.length, 1);
  assert.equal(mm.portals.length, 1);
  assert.equal(mm.drops.length, 1);
  const clickedWorld = minimapClickToWorld(mm.actors[0], mm.crop, mapSize, imgSize);
  assert.ok(Math.abs(clickedWorld.x - 1100) < 1e-6 && Math.abs(clickedWorld.y - 750) < 1e-6);
  void minimapPoint;
  void minimapCrop;

  // 3. Zero-intrusion ClientExtension mounted onto WorldInteraction
  const smartCursor = new SmartCastCursor();
  smartCursor.remember({ x: 460, y: 280 });
  const mockView = {
    worldPoint: (cx, cy) => ({ x: cx, y: cy }),
    screenPoint: (wx, wy) => ({ x: wx, y: wy }),
  };
  const scene = {
    width: 2000,
    height: 1500,
    portals: [{ id: 'gate-east', x: 600, y: 300, hitRadiusPx: 32 }],
    stalls: [stallObj],
  };
  const remotes = [
    { id: '5:1', x: 200, y: 300 }, // Online player
    { id: '9:1', x: 460, y: 300 }, // Hostile monster under SmartCast cursor!
  ];
  const actors = new Map([
    ['5:1', { kind: 'player', online: true }],
    ['9:1', { kind: 'npc', species: 12 }],
  ]);
  const vitals = new Map([
    ['5:1', { health: { current: 100, maximum: 100 } }],
    ['9:1', { health: { current: 80, maximum: 80 } }],
  ]);

  const wi = new WorldInteraction({
    view: mockView,
    smartCursor,
    getScene: () => scene,
    getRemotes: () => remotes,
    getActors: () => actors,
    getVitals: () => vitals,
  });

  const extLog = [];
  const unregister = wi.registerExtension({
    onInit: () => extLog.push('init'),
    onPrimaryTap: ({ hit }) => {
      if (hit) {
        extLog.push(`primary:${hit.kind}:${hit.target.id}`);
        return { handled: true };
      }
      return null;
    },
    onSecondaryContext: ({ hit }) => {
      if (hit?.kind === 'player') {
        extLog.push(`menu:${hit.target.id}`);
        return true;
      }
      return false;
    },
    onPrivateDelta: delta => {
      extLog.push(`ib01:${delta.channel}:${delta.json?.type ?? 'bin'}`);
    },
    onBuildWorldOverlay: () => ({
      expressions: [{ actorId: '5:1', expressionId: 2 }],
      stalls: [{ id: 'stall-dyn', x: 750, y: 300, direction: 0, title: '动态扩展摊' }],
    }),
    onDispose: () => extLog.push('dispose'),
  });

  // IB01 channel 11 UTF-8 JSON payload auto-decoded & routed to extension
  const jsonBytes = new TextEncoder().encode(JSON.stringify({ type: 'world_fx', fx: 'fireball' }));
  const ib01 = new Uint8Array(32 + jsonBytes.byteLength);
  ib01.set([73, 66, 48, 49, 11, 1, 0, 0]);
  new DataView(ib01.buffer).setBigUint64(8, 1n, true);
  new DataView(ib01.buffer).setBigUint64(16, 1n, true);
  new DataView(ib01.buffer).setBigUint64(24, 1n, true);
  ib01.set(jsonBytes, 32);
  const decodedDelta = decodePrivateDeltaPayload(ib01);
  assert.equal(decodedDelta.json?.type, 'world_fx');
  wi.notifyPrivateDelta(decodedDelta);

  // Left-click stall signboard -> `primary:stall:stall-88`
  assert.ok(wi.dispatchPrimary({ x: 300, y: 248 }));
  // Left-click portal -> `primary:portal:gate-east`
  assert.ok(wi.dispatchPrimary({ x: 600, y: 300 }));
  // Right-click player -> `menu:5:1`
  assert.equal(wi.dispatchSecondary({ x: 200, y: 285 }), true);
  // SmartCast target resolves world coords + hovered monster `'9:1'`
  const sc = wi.smartCastTarget();
  assert.equal(sc.unitsX, 460 * 16);
  assert.equal(sc.hit?.kind, 'hostile');
  assert.equal(sc.hit?.target.id, '9:1');

  assert.equal(wi.collectExtensionOverlays(1000).expressions.length, 1);
  // Stall emitted solely via `onBuildWorldOverlay` is now hit-testable via `dispatchPrimary`!
  assert.ok(wi.dispatchPrimary({ x: 750, y: 248 }));
  unregister();
  assert.deepEqual(extLog, [
    'init',
    'ib01:11:world_fx',
    'primary:stall:stall-88',
    'primary:portal:gate-east',
    'menu:5:1',
    'primary:stall:stall-dyn',
    'dispose',
  ]);
});
