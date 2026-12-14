import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { createHash } from 'node:crypto';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  buildFourPartPaletteLut,
  resolvePaperdollLayers,
  selectConnectedShorelineGoal,
} from '../sprite-geometry.mjs';
import { BoundedTextureCache } from '../texture-cache.mjs';
import { SoundScheduler } from '../audio.mjs';
import { crowdScene } from '../../examples/crowd-view.mjs';
import { WorldInteraction } from '../world-interaction.mjs';
import { SmartCastCursor } from '../touch-input.mjs';
import { viewMove } from '../ground-view.mjs';
import { SpriteView } from '../renderer.mjs';
import { NativeBattleClient } from '../battle-client.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const wasmPath = path.resolve(
  __dirname,
  '../../../../target/wasm32-unknown-unknown/release/infinite_client.wasm',
);

function makeWebGL2Mock(width = 1280, height = 720) {
  let nextTexId = 1;
  const drawLog = [];
  const texFormats = [];
  let activeUnit = 0;
  const boundByUnit = new Map();

  const gl = {
    VERTEX_SHADER: 0x8b31,
    FRAGMENT_SHADER: 0x8b30,
    COMPILE_STATUS: 0x8b81,
    LINK_STATUS: 0x8b82,
    ARRAY_BUFFER: 0x8892,
    FLOAT: 0x1406,
    BLEND: 0x0be2,
    SRC_ALPHA: 0x0302,
    ONE_MINUS_SRC_ALPHA: 0x0303,
    UNPACK_PREMULTIPLY_ALPHA_WEBGL: 0x9240,
    UNPACK_ALIGNMENT: 0x0cf5,
    TEXTURE0: 0x84c0,
    TEXTURE_2D: 0x0de1,
    TEXTURE_MIN_FILTER: 0x2801,
    TEXTURE_MAG_FILTER: 0x2800,
    NEAREST: 0x2600,
    TEXTURE_WRAP_S: 0x2802,
    TEXTURE_WRAP_T: 0x2803,
    CLAMP_TO_EDGE: 0x812f,
    RGBA: 0x1908,
    R8: 0x8229,
    RED: 0x1903,
    UNSIGNED_BYTE: 0x1401,
    DYNAMIC_DRAW: 0x88e8,
    TRIANGLES: 0x0004,
    COLOR_BUFFER_BIT: 0x4000,
    createShader: () => ({}),
    shaderSource: () => {},
    compileShader: () => {},
    getShaderParameter: () => true,
    getShaderInfoLog: () => '',
    createProgram: () => ({}),
    attachShader: () => {},
    linkProgram: () => {},
    getProgramParameter: () => true,
    getProgramInfoLog: () => '',
    useProgram: () => {},
    getUniformLocation: (_p, name) => ({ name }),
    uniform1i: () => {},
    uniform4f: () => {},
    createBuffer: () => ({}),
    bindBuffer: () => {},
    getAttribLocation: () => 0,
    enableVertexAttribArray: () => {},
    vertexAttribPointer: () => {},
    enable: () => {},
    blendFunc: () => {},
    pixelStorei: () => {},
    activeTexture: u => {
      activeUnit = u - 0x84c0;
    },
    createTexture: () => ({ id: nextTexId++ }),
    bindTexture: (_t, tex) => {
      boundByUnit.set(activeUnit, tex);
    },
    texParameteri: () => {},
    texImage2D: (_t, _lvl, internalFormat, w, h) => {
      texFormats.push({ internalFormat, w, h });
    },
    deleteTexture: () => {},
    viewport: () => {},
    clearColor: () => {},
    clear: () => {},
    bufferData: () => {},
    drawArrays: (_mode, _first, count) => {
      drawLog.push({
        unit0: boundByUnit.get(0)?.id ?? null,
        unit1: boundByUnit.get(1)?.id ?? null,
        vertices: count,
      });
    },
  };

  return {
    canvas: {
      clientWidth: width,
      clientHeight: height,
      width,
      height,
      getContext: kind => (kind === 'webgl2' ? gl : null),
    },
    gl,
    drawLog,
    texFormats,
  };
}

test('WebGL2 8-bit indexed LUT + actor-rgba + 4-part paperdoll + 120-monster crowd batches into < 10 draw calls with static ground cache', () => {
  const { canvas, gl, drawLog, texFormats } = makeWebGL2Mock(1280, 720);

  // Build 4-part dyed 256x2 RGBA Palette LUT (row 0 = crimson warrior, row 1 = azure mage)
  const baseLut = new Uint8Array(1024);
  for (let i = 1; i < 256; i++) {
    baseLut[i * 4] = 200;
    baseLut[i * 4 + 1] = 200;
    baseLut[i * 4 + 2] = 200;
    baseLut[i * 4 + 3] = 255;
  }
  const crimsonLut = buildFourPartPaletteLut(baseLut, [
    { startIndex: 16, endIndex: 63, r: 1.25, g: 0.35, b: 0.35 }, // hair/helm
    { startIndex: 64, endIndex: 143, r: 1.15, g: 0.45, b: 0.25 }, // armor
  ]);
  const azureLut = buildFourPartPaletteLut(baseLut, [
    { startIndex: 16, endIndex: 63, r: 0.4, g: 0.85, b: 1.25 },
    { startIndex: 64, endIndex: 143, r: 0.35, g: 0.65, b: 1.25 },
  ]);
  assert.equal(crimsonLut[3], 0, 'index 0 remains transparent key');
  assert.ok(crimsonLut[16 * 4] > azureLut[16 * 4]);

  const twoRowLut = new Uint8Array(2048);
  twoRowLut.set(crimsonLut, 0);
  twoRowLut.set(azureLut, 1024);

  const makeClip = tex => ({
    texture: tex,
    frameMs: 120,
    framesPerDirection: 1,
    directionAngles: [0],
    frames: [{ x: 0, y: 0, w: 32, h: 48, pixelScale: 1, offX: -16, offY: -44 }],
  });

  const indexedSheet = new Uint8Array(64 * 64).fill(32);
  // Also test realm-assets `indexed-v1` semantic GL_RGBA8 (R=idx, G=RLE alpha, B=kind 1|2|3, A=255)
  const semanticWeaponSheet = new Uint8Array(64 * 64 * 4);
  for (let i = 0; i < 64 * 64; i++) {
    semanticWeaponSheet[i * 4] = 80; // palette index 80
    semanticWeaponSheet[i * 4 + 1] = 200; // RLE alpha
    semanticWeaponSheet[i * 4 + 2] = (i % 4); // kinds 0 (transparent), 1 (LUT), 2 (RLE alpha), 3 (ALE shadow)
    semanticWeaponSheet[i * 4 + 3] = 255;
  }
  const monsterRgba = new Uint8Array(64 * 64 * 4).fill(220);
  const groundRgba = new Uint8Array(64 * 64 * 4).fill(140);

  const scene = {
    mode: 'battle',
    spawn: { x: 400, y: 360 },
    gridWidth: 16,
    gridHeight: 16,
    tileIds: new Array(256).fill(0),
    tiles: { 0: { x: 0, y: 0, w: 64, h: 32, pixelScale: 1, texture: 'raw:ground' } },
    decorAssets: {},
    decor: [],
    palettes: {
      'realm-hero': { bytes: twoRowLut, rows: 2 },
    },
    rawTextures: {
      'raw:ground': { bytes: groundRgba, width: 64, height: 64, format: 'actor-rgba', pinned: true },
      'raw:monster': { bytes: monsterRgba, width: 64, height: 64, format: 'actor-rgba', pinned: true },
      'idx:hero-body': { bytes: indexedSheet, width: 64, height: 64, format: 'indexed8', pinned: true },
      'idx:hero-weapon': { bytes: semanticWeaponSheet, width: 64, height: 64, format: 'indexed-v1', pinned: true },
    },
    player: {
      idle: makeClip('raw:monster'),
      walk: makeClip('raw:monster'),
      attack: makeClip('raw:monster'),
      dead: makeClip('raw:monster'),
    },
    paperdoll: {
      paletteId: 'realm-hero',
      bodies: { 1: { idle: makeClip('idx:hero-body'), walk: makeClip('idx:hero-body') } },
      weapons: { 785: { idle: makeClip('idx:hero-weapon'), walk: makeClip('idx:hero-weapon') } },
    },
    speciesClips: {
      10: {
        idle: makeClip('raw:monster'),
        walk: makeClip('raw:monster'),
        attack: makeClip('raw:monster'),
        dead: makeClip('raw:monster'),
      },
    },
    navigation: { columnWidth: 48, rowHeight: 24, blocked: new Array(256).fill(0) },
  };

  const view = new SpriteView(canvas, scene);
  assert.ok(texFormats.some(t => t.internalFormat === gl.R8), 'indexed8 sheet uploaded as GL_R8');
  assert.ok(texFormats.some(t => t.w === 256 && t.h === 2), '256x2 RGBA Palette LUT uploaded');

  // Populate 120 monsters + 30 3-color shields + 120 HP bars + floating damage labels + projectiles!
  const remotes = [];
  const actors = new Map([['1:1', { kind: 'player' }]]);
  const appearances = new Map([['1:1', { model: 1, weapon: 785, armor: 0, palette: 1, style: 0 }]]);
  const shields = new Map();
  const bars = [];
  const labels = [];

  for (let i = 0; i < 120; i++) {
    const id = `${i + 10}:1`;
    const x = 180 + (i % 15) * 32;
    const y = 180 + Math.floor(i / 15) * 26;
    remotes.push({ id, x, y, motion: { moving: false, from: { x, y }, to: { x, y } } });
    actors.set(id, { kind: 'npc', species: 10 });
    if (i < 30) shields.set(id, i % 3); // 0=absorb, 1=mana, 2=reflect
    bars.push({ entityId: id, x, y: y - 42, widthPx: 40, heightPx: 4, ratio: 0.75, shieldRatio: i < 30 ? 0.5 : 0 });
    if (i < 20) {
      labels.push({ entityId: id, text: `−${10 + i}`, x, y: y - 54, r: 1, g: 0.85, b: 0.4, alpha: 1 });
    }
  }

  const worldOverlay = {
    selectedTargetId: '10:1',
    shields,
    flights: [
      { entity: '900:1', x: 350, y: 300, blast: false, radius: 8, variant: 1 },
      { entity: '901:1', x: 420, y: 320, blast: true, radius: 36, variant: 0 },
    ],
    bars,
    labels,
  };

  drawLog.length = 0;
  view.draw({ x: 400, y: 360 }, 1000, {
    owner: '1:1',
    remotes,
    actors,
    appearances,
    worldOverlay,
  });

  // 120 monsters + 120 shadows + 30 shields + selection ring + 120 HP bars + 20 floating damages + ground tiles + 2-layer LUT hero:
  // MUST stay strictly < 10 draw calls!
  assert.ok(view.drawCalls > 0 && view.drawCalls < 10, `expected < 10 draw calls, got ${view.drawCalls}`);
  assert.ok(view.groundCache !== null, 'static ground tile geometry cached on first stationary frame');

  // Second stationary frame reuses groundCache seamlessly and still stays < 10 draw calls!
  drawLog.length = 0;
  view.draw({ x: 400, y: 360 }, 1016, {
    owner: '1:1',
    remotes,
    actors,
    appearances,
    worldOverlay,
  });
  assert.ok(view.drawCalls > 0 && view.drawCalls < 10);

  // Verify resolvePaperdollLayers short-circuits specialized `${model}:${id}` over fallback `id` (never emitting duplicate layers!)
  const specWeaponClip = { idle: makeClip('idx:hero-weapon'), walk: makeClip('idx:hero-weapon'), specialized: true };
  const fallbackWeaponClip = { idle: makeClip('idx:hero-weapon'), walk: makeClip('idx:hero-weapon'), specialized: false };
  const specScene = {
    paperdoll: {
      paletteId: 'realm-hero',
      bodies: { 1: { idle: makeClip('idx:hero-body') } },
      hair: { '1:5': { idle: makeClip('idx:hero-body'), tag: 'spec-hair' }, 5: { idle: makeClip('idx:hero-body'), tag: 'fb-hair' } },
      armors: { '1:301': { idle: makeClip('idx:hero-body'), tag: 'spec-armor' }, 301: { idle: makeClip('idx:hero-body'), tag: 'fb-armor' } },
      weapons: { '1:785': specWeaponClip, 785: fallbackWeaponClip },
    },
  };
  const resolvedLayers = resolvePaperdollLayers(specScene, null, {
    model: 1,
    style: 5,
    armor: 301,
    weapon: 785,
    palette: 0,
  });
  assert.equal(resolvedLayers.length, 4, 'body + 1 hair + 1 armor + 1 weapon (no duplicate fallback layers)');
  assert.equal(resolvedLayers[3].clipSet, specWeaponClip, 'prefers model-specialized weapon clipSet');

  // Verify CJK label shelf full-page reset flushes buffered vertices BEFORE overwriting (2, 2) via texSubImage2D!
  const cjkSequence = [];
  gl.texSubImage2D = (_t, _lvl, x, y) => {
    cjkSequence.push(`sub:${x},${y}`);
  };
  const origDrawArrays = gl.drawArrays;
  gl.drawArrays = (m, f, count) => {
    cjkSequence.push(`flush:${count}`);
    origDrawArrays(m, f, count);
  };
  view.labelSurface = {
    ctx: {
      font: '',
      lineJoin: '',
      lineWidth: 1,
      strokeStyle: '',
      fillStyle: '',
      textBaseline: '',
      measureText: () => ({ width: 80 }),
      clearRect() {},
      strokeText() {},
      fillText() {},
      getImageData: (_x, _y, w, h) => ({ data: new Uint8Array(w * h * 4) }),
    },
  };
  view.labelTexture = view.upload(new Uint8Array(512 * 512 * 4), 512, 512, 'rgba');
  view.labelEntries.clear();
  view.labelShelfX = 460;
  view.labelShelfY = 500;
  view.labelShelfH = 18;
  view.bound = view.labelTexture;
  // Buffer an un-flushed quad referencing old labelTexture UV, then trigger CJK shelf wrap (`500 + 18 + 2 > 512`)!
  view.quad(view.labelTexture, 350, 350, 40, 18, 0, 0, 0.1, 0.1, 1);
  cjkSequence.length = 0;
  view.draw({ x: 400, y: 360 }, 1032, {
    owner: '1:1',
    remotes: [],
    actors,
    appearances,
    worldOverlay: {
      selectedTargetId: null,
      shields: new Map(),
      flights: [],
      bars: [],
      labels: [
        { text: '首条中文标签', x: 380, y: 330, alpha: 1 },
        { text: '满页换行中文标签', x: 420, y: 330, alpha: 1 },
      ],
    },
  });
  const resetSubIdx = cjkSequence.indexOf('sub:2,2');
  const flushBeforeReset = cjkSequence.findIndex((ev, idx) => idx < resetSubIdx && ev.startsWith('flush:'));
  assert.ok(resetSubIdx > 0 && flushBeforeReset >= 0, `expected flush before sub:2,2, got ${cjkSequence.join(' -> ')}`);
});

test('BoundedTextureCache enforces per-frame GPU upload byte budget + exponential backoff, and SoundScheduler isolates music/own/others tracks', async () => {
  // 1. Per-frame upload byte budget (`maxUploadBytesPerFrame = 20 KiB`, each 64x64 RGBA = 16 KiB -> 1 upload per frame!)
  let uploadedCount = 0;
  let attempts = 0;
  const cache = new BoundedTextureCache({
    maxBytes: 4 * 1024 * 1024,
    maxUploadBytesPerFrame: 20 * 1024,
    uploadTexture: bmp => {
      uploadedCount++;
      return { texture: { id: uploadedCount }, width: bmp.width, height: bmp.height, bytes: bmp.width * bmp.height * 4 };
    },
    deleteTexture: () => {},
    fetchBitmap: async url => {
      if (url === '/flaky.png') {
        attempts++;
        throw new Error('503');
      }
      return { width: 64, height: 64, close() {} };
    },
  });

  cache.beginFrame(1);
  cache.request('/sheet-a.png', true);
  cache.request('/sheet-b.png', false);
  cache.request('/flaky.png', false);
  await new Promise(r => setImmediate(r));
  await new Promise(r => setImmediate(r));

  // Frame 1 uploaded `/sheet-a.png` (16 KiB) and deferred `/sheet-b.png` (16+16 = 32 > 20 KiB)!
  assert.equal(uploadedCount, 1);
  assert.ok(cache.deferredUploads >= 1);
  assert.equal(cache.textures.get('/flaky.png')?.retryAtFrame, 1 + 120);

  // Frame 2 flushes deferred `/sheet-b.png` automatically!
  cache.beginFrame(2);
  assert.equal(uploadedCount, 2);
  assert.ok(cache.request('/sheet-b.png', false) !== null);

  // Frame 125 retries `/flaky.png` -> 2nd failure doubles backoff to 240 frames (`125 + 240 = 365`)!
  cache.beginFrame(125);
  cache.request('/flaky.png', false);
  await new Promise(r => setImmediate(r));
  await new Promise(r => setImmediate(r));
  assert.equal(attempts, 2);
  assert.equal(cache.textures.get('/flaky.png')?.retryAtFrame, 125 + 240);

  // 2. SoundScheduler 3-track mixer (`music / own / others`), URL deduplication, and `'others'` cap isolation
  let fetches = 0;
  const gains = [];
  const startedSources = [];
  const sound = new SoundScheduler({
    maxPolyphony: 6,
    maxOthersPolyphony: 2,
    soundManifest: {
      slashA: '/sfx/shared-slash.ogg',
      slashB: '/sfx/shared-slash.ogg',
      bgmTown: '/bgm/square.ogg',
    },
    fetchArrayBuffer: async () => {
      fetches++;
      return new Uint8Array(128).buffer;
    },
    createContext: () => ({
      state: 'running',
      currentTime: 0,
      destination: {},
      resume: async () => {},
      suspend: async () => {},
      createGain: () => {
        const g = {
          gain: { value: 1, setValueAtTime() {}, exponentialRampToValueAtTime() {} },
          connect() {},
        };
        gains.push(g);
        return g;
      },
      createOscillator: () => ({
        type: 'sine',
        frequency: { setValueAtTime() {}, exponentialRampToValueAtTime() {} },
        connect() {},
        start() {},
        stop() {},
      }),
      createBufferSource: () => {
        const src = {
          buffer: null,
          loop: false,
          connect() {},
          start() {
            startedSources.push(src);
          },
          stop() {},
        };
        return src;
      },
      decodeAudioData: async raw => ({ duration: 1, bytes: raw.byteLength }),
    }),
  });

  sound.unlock();
  await sound.preload(['slashA', 'slashB']);
  assert.equal(fetches, 1, 'two cues sharing one URL only fetch & decode once');

  assert.equal(await sound.playMusic('bgmTown'), true);
  assert.equal(sound.snapshot().trackActiveVoices.music, 1);

  // Flood `others` track (maxOthersPolyphony = 2): 3rd `others` voice drops, while `own` track STILL plays!
  assert.equal(sound.play('hit', 100, { track: 'others' }), true);
  assert.equal(sound.play('cast', 100, { track: 'others' }), true);
  assert.equal(sound.play('heal', 100, { track: 'others' }), false);
  assert.equal(sound.metrics.trackDrops, 1);
  assert.equal(sound.play('hit', 100, { track: 'own' }), true, 'own track is never starved by others');

  sound.setTrackMuted('others', true);
  assert.equal(sound.play('pickup', 500, { track: 'others' }), false);
});

test('selectConnectedShorelineGoal snaps deep-lake (>32 cells) and unreachable-island clicks to nearest reachable shoreline', () => {
  const W = 64;
  const H = 64;
  const blocked = new Uint8Array(W * H).fill(0);

  // Carve a 44x44 impassable lake [10..53, 10..53] (> 32 cell local radius!) with an unreachable island at (32, 32)!
  for (let y = 10; y <= 53; y++) {
    for (let x = 10; x <= 53; x++) {
      blocked[y * W + x] = 1;
    }
  }
  blocked[32 * W + 32] = 0; // Unreachable island right in the middle of the lake!

  const scene = {
    gridWidth: W,
    gridHeight: H,
    navigation: {
      columnWidth: 48,
      rowHeight: null,
      geometryEpoch: 1n,
      blocked,
    },
  };

  const cellUnits = 48 * 16; // 768 units per cell
  const startUnits = { x: 5 * cellUnits + 384, y: 32 * cellUnits + 384 }; // West shore (col=5, row=32)
  const lakeCenterUnits = { x: 32 * cellUnits + 384, y: 32 * cellUnits + 384 }; // Unreachable island / deep lake center!

  const snapped = selectConnectedShorelineGoal(scene, startUnits, lakeCenterUnits);
  assert.ok(snapped !== null);
  const snappedCol = Math.floor(snapped.x / cellUnits);
  const snappedRow = Math.floor(snapped.y / cellUnits);
  // Nearest reachable shoreline cell from (32, 32) on the outer mainland has distance 23 cells (col=9, row=32 -> tie-broken deterministically)!
  assert.equal(blocked[snappedRow * W + snappedCol], 0, 'snapped goal must be walkable');
  assert.ok(
    !(snappedCol >= 10 && snappedCol <= 53 && snappedRow >= 10 && snappedRow <= 53),
    'must NOT snap onto unreachable island inside lake',
  );
  // Lake [10..53, 10..53] center is 31.5: from (32, 32), East/South shore (col=54 or row=54) is 22 cells away (< 23 cells to West/North shore 9),
  // and row-major tie-breaking between (col=54,row=32 -> cell 2102) and (col=32,row=54 -> cell 3488) selects (col=54, row=32)!
  assert.equal(snappedRow, 32);
  assert.equal(snappedCol, 54);
});

test('WASM Wave 2 bridge: 40B NB01 extended cast/charge, variable NA01(kind=3) with target EntityId, and IB01 private delta + IACK 0x10', async () => {
  const { instance } = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const mapBuf = Buffer.alloc(32 + 8);
  mapBuf.write('IMAP', 0);
  mapBuf.writeUInt16LE(1, 4);
  mapBuf.writeUInt16LE(3, 6);
  mapBuf.writeUInt32LE(8, 8);
  mapBuf.writeUInt32LE(8, 12);
  mapBuf.writeUInt32LE(768, 16);
  mapBuf.writeUInt32LE(192, 20);

  const client = new NativeBattleClient(instance, mapBuf);

  const welcome = Buffer.alloc(96 + 8);
  welcome.write('NB01');
  welcome[4] = 128;
  welcome.writeBigUInt64LE(7n, 8); // epoch = 7
  welcome.writeBigUInt64LE(1n, 16);
  welcome.writeBigUInt64LE(1n, 24);
  welcome.writeUInt32LE(50, 32);
  welcome.writeUInt32LE(16, 36);
  createHash('sha256').update(mapBuf).digest().copy(welcome, 40);
  welcome.writeBigUInt64LE(55n, 72); // stream_id = 55
  welcome.writeUInt32LE(1, 80);
  welcome.writeUInt32LE(1, 84);
  welcome.writeUInt32LE(1, 88); // 1 target
  welcome.writeUInt32LE(9, 96);
  welcome.writeUInt32LE(2, 100);
  assert.equal(client.receive(welcome, 1000).result, 1);

  const inner = Buffer.alloc(116);
  inner.write('NM04', 0);
  inner[4] = 129;
  inner.writeBigUInt64LE(7n, 8);
  inner.writeBigUInt64LE(1n, 16);
  inner.writeUInt32LE(768, 48);
  inner.writeUInt32LE(192, 52);
  inner.writeUInt16LE(3200, 56);
  inner.writeBigUInt64LE(50_000n, 76);
  inner.writeUInt32LE(100, 112);
  const owner = Buffer.alloc(48 + 116);
  owner.write('NB01', 0);
  owner[4] = 129;
  owner.writeUInt32LE(116, 44);
  inner.copy(owner, 48);
  assert.equal(client.receive(owner, 50_000).result, 2);

  const sent = [];
  const sock = {
    readyState: 1,
    bufferedAmount: 0,
    send: p => sent.push(new Uint8Array(p)),
    close() {},
  };

  // 1. Extended 40B NB01 CastPoint / CastDirection / CastEntity / Charge(start -> fire)
  assert.equal(client.castPoint(sock, 301, 1200, 900, 60_000, 1), true);
  assert.equal(client.castDirection(sock, 302, 23169, -23169, 65_000, 0), true);
  assert.equal(client.castEntity(sock, 303, { index: 9, generation: 2 }, 70_000, 2), true);
  assert.equal(client.chargeSkill(sock, 304, 'start', 1500, 900, 75_000), true);
  assert.equal(client.chargeSkill(sock, 304, 'fire', 1600, 900, 80_000), true);
  assert.equal(sent.length, 5);
  assert.ok(sent.every(p => p.byteLength === 40 && String.fromCharCode(...p.subarray(0, 4)) === 'NB01'));
  assert.deepEqual(sent.map(p => p[24]), [9, 10, 11, 12, 14]);

  // 2. Variable-length NA01 (kind = 3) with wire target EntityId ('9:2') + custom payload
  sent.length = 0;
  const offerBytes = new TextEncoder().encode('stall:buy:slot=3');
  const len = client.sendVariableApplication(sock, 88, offerBytes, 90_000, {
    target: '9:2',
    flags: 0x02,
  });
  assert.equal(len, 32 + 8 + offerBytes.byteLength);
  assert.equal(sent[0][4], 3, 'NA01 variable frame kind === 3');
  assert.equal(sent[0][26], 1, 'has_target === 1');

  // 3. Standalone IB01 PrivateDeltaFrame -> result 16 + 20B `BA\x01\x00` standalone ACK
  const ibPayload = Uint8Array.of(0xde, 0xad, 0xbe, 0xef);
  const ib1 = Buffer.alloc(32 + ibPayload.length);
  ib1.write('IB01', 0);
  ib1[4] = 4; // channel = 4 (inventory delta)
  ib1[5] = 1; // snapshot flag
  ib1.writeBigUInt64LE(7n, 8); // epoch = 7
  ib1.writeBigUInt64LE(55n, 16); // stream_id = 55
  ib1.writeBigUInt64LE(1n, 24); // seq = 1
  ib1.set(ibPayload, 32);

  const r1 = client.receive(ib1, 100_000);
  assert.equal(r1.result, 16);
  assert.equal(r1.privateDelta.channel, 4);
  assert.equal(r1.privateDelta.snapshot, true);
  assert.equal(r1.privateDelta.sequence, 1n);
  assert.deepEqual([...r1.privateDelta.payload], [0xde, 0xad, 0xbe, 0xef]);
  assert.equal(r1.ack?.byteLength, 20);
  assert.equal(String.fromCharCode(r1.ack[0], r1.ack[1]), 'BA');

  // 4. ITB2 bundle carrying IB01 seq=2 -> folds ACK_MASK_PRIVATE_IB01 (0x10) into single IACK!
  const ib2 = Buffer.from(ib1);
  ib2[5] = 0; // incremental delta
  ib2.writeBigUInt64LE(2n, 24); // seq = 2
  const bundle = Buffer.concat([
    Buffer.from('ITB2'),
    Buffer.from([1, 0, ib2.length]),
    ib2,
  ]);
  const r2 = client.receive(bundle, 110_000);
  assert.equal(r2.updates[0].result, 16);
  assert.equal(r2.updates[0].privateDelta.sequence, 2n);
  assert.equal(String.fromCharCode(...r2.ack.subarray(0, 4)), 'IACK');
  assert.notEqual(r2.ack[4] & 0x10, 0, 'IACK bitmask must set ACK_MASK_PRIVATE_IB01 (0x10)');
});

test('100 mixed four-layer actors batch in depth order and cull only fully hidden sets', () => {
  const {canvas} = makeWebGL2Mock(800,500);
  const {scene,options} = crowdScene();
  const view = new SpriteView(canvas,scene);
  assert.equal(view.textures.size,0);
  view.draw(scene.spawn,0,options);
  assert.equal(view.drawnSprites,400);
  assert.equal(view.drawCalls,1);
  assert.equal(view.textures.size,8);
  const last = options.remotes.at(-1);
  last.x = -500;
  view.draw(scene.spawn,16,options);
  assert.equal(view.drawnSprites,396);
  assert.equal(view.culledCount,1);
  last.x = -17; // body outside, other layers still reach the left edge
  view.draw(scene.spawn,32,options);
  assert.equal(view.drawnSprites,400);
  assert.equal(view.drawCalls,1);
});

test('slow frames lower GPU and decode load, retain CSS picks, then recover in steps', () => {
  const {canvas} = makeWebGL2Mock(800,500);
  const {scene,options} = crowdScene(2);
  const view = new SpriteView(canvas,scene,null,{deviceMemory:2});
  assert.equal(view.cache.maxBytes,64*1024*1024);
  assert.equal(view.cache.maxConcurrent,2);
  let now = 0;
  const draw = (dt=40) => view.draw(scene.spawn, now+=dt, options);
  draw();
  const point = view.worldPoint(75,117);
  for (let i=0;i<14;i++) draw();
  draw(2000);
  for (let i=0;i<14;i++) draw();
  assert.equal(view.renderScale,1);
  draw();
  assert.equal(view.renderScale,0.85);
  for (let i=0;i<15;i++) draw();
  assert.deepEqual([canvas.width,canvas.height],[560,350]);
  assert.deepEqual(view.worldPoint(75,117),point);
  assert.equal(view.cache.maxUploadBytesPerFrame,1024*1024);
  assert.equal(view.cache.maxConcurrent,1);
  assert.equal(view.drawnSprites,8);
  for (let i=0;i<250;i++) draw(16);
  assert.equal(view.renderScale,0.85);
  for (let i=0;i<250;i++) draw(16);
  assert.equal(view.renderScale,1);
  assert.equal(view.cache.maxConcurrent,2);
  view.switchScene({...scene,adaptiveQuality:false,maxTextureBytes:1048576});
  for (let i=0;i<35;i++) draw();
  assert.equal(view.cache.maxBytes,1048576);
  assert.equal(view.renderScale,1);
});

test('a world renderer shares the input plane, restores classic on error and retires on cutover', () => {
  const {canvas} = makeWebGL2Mock(800,500);
  const {scene,options} = crowdScene(2);
  const view = new SpriteView(canvas,scene);
  view.draw(scene.spawn,0,options);
  const p = view.screenPoint(210,162);
  let calls=0, disposed=0, error;
  const world = {canvas:{style:{}},camera:{yaw:0,pitch:30},dispose(){ disposed++; },
    render(frame) {
      calls++;
      assert.equal(frame.options,options);
      return {drawCalls:3};
    },onError(e){ error=e; }};
  assert.throws(()=>view.setWorldRenderer({...world,canvas}));
  view.setWorldRenderer(world);
  view.draw(scene.spawn,16,options);
  assert.equal(calls,1);
  assert.equal(view.drawCalls,3);
  assert.deepEqual(view.screenPoint(210,162),p);
  world.camera.yaw = 90;
  view.draw(scene.spawn,32,options);
  const q = view.screenPoint(210,162,4);
  assert.notDeepEqual(q,p);
  const back = view.worldPoint(q.x,q.y,4);
  assert.ok(Math.hypot(back.x-210,back.y-162)<1e-8);
  assert.equal(viewMove(view,1,0).y,-32767);
  world.camera.pitch = 0;
  view.draw(scene.spawn,48,options);
  assert.ok(error instanceof RangeError);
  assert.equal(world.canvas.hidden,true);
  assert.equal(disposed,1);
  assert.equal(view.drawnSprites,8);
  assert.deepEqual(viewMove(view,1,0),{x:1,y:0});
  assert.deepEqual(view.screenPoint(210,162),p);
  view.setWorldRenderer({...world,camera:{}});
  view.switchScene(scene);
  assert.equal(disposed,2);
  assert.equal(view.ground,null);
});

test('unseen raw sheets stay cold and evicted semantic sheets return without URL downloads', () => {
  const {canvas} = makeWebGL2Mock(800,500);
  const {scene} = crowdScene();
  const data = {bytes:new Uint8Array(256*256*4),width:256,height:256,format:'indexed-v1'};
  scene.rawTextures = {first:data,second:data,unused:data};
  const view = new SpriteView(canvas,scene,null,{maxBytes:262144,maxUploadBytesPerFrame:4096});
  const c = view.cache;
  assert.equal(c.textureBytes,0);
  assert.equal(view.texture('first').indexedSemantic,true);
  assert.equal(view.texture('second'),null);
  assert.equal(c.queuedCount,1);
  c.beginFrame(1);
  assert.equal(c.textures.has('first'),false);
  assert.equal(c.textures.has('unused'),false);
  assert.equal(view.texture('first'),null);
  c.beginFrame(2);
  assert.equal(view.texture('first').indexedSemantic,true);
  assert.equal(c.loading,0);
  assert.equal(c.evictions,2);
  assert.equal(c.readyBytes,0);
  view.switchScene({...scene,rawTextures:{}});
  assert.equal(c.textures.size,0);
});

test('3D ray hits reject occlusion, wrong floors and unreplicated actors across tap and smart cast', () => {
  const {canvas} = makeWebGL2Mock(800,500);
  const {scene,options} = crowdScene(3);
  const view = new SpriteView(canvas,scene);
  const first={kind:'actor',id:'p2',distance:830,surface:7};
  let hits=[first];
  view.setWorldRenderer({canvas:{},surface:7,camera:{yaw:52,pitch:38},render(){},intersect:()=>hits});
  view.draw(scene.spawn,0,options);
  const smartCursor=new SmartCastCursor();
  smartCursor.remember({x:400,y:250});
  const world=new WorldInteraction({view,smartCursor,getRemotes:()=>options.remotes,
    getActors:()=>new Map([['p1',{kind:'player'}],['p2',{kind:'player'}]])});
  let picks=0;
  world.registerExtension({onPrimaryTap({hit}) {picks++;return hit?.target?.id;}});
  assert.equal(world.dispatchPrimary(smartCursor.point),'p2');
  assert.equal(world.smartCastTarget().hit.target.id,'p2');
  for(const block of [{kind:'blocker',distance:821}, {...first,surface:6}, {...first,id:'gone'}]) {
    hits=[{...first,distance:840},block];
    assert.equal(world.dispatchPrimary(smartCursor.point),null);
    assert.equal(world.smartCastTarget(scene.spawn),null);
    assert.equal(world.screenToWorld(400,250),null);
  }
  assert.equal(picks,1);
});

test('intrinsic canvas sizing keeps its full input area under sustained pressure', () => {
  const {canvas} = makeWebGL2Mock(800,500);
  Object.defineProperties(canvas,{
    clientWidth:{get(){return this.width;}},
    clientHeight:{get(){return this.height;}},
  });
  const {scene,options}=crowdScene(2);
  const view=new SpriteView(canvas,scene);
  for (let i=0;i<45;i++) view.draw(scene.spawn,i*40,options);
  assert.equal(view.qualityLevel,2);
  assert.equal(view.renderScale,1);
  assert.deepEqual([canvas.width,canvas.height],[800,500]);
});
