import test from 'node:test';
import assert from 'node:assert/strict';
import {
  drawWidth,
  drawHeight,
  normalizeFrame,
  inViewport,
  occludesActor,
  resolveClipSet,
  decodeAppearances,
  decodeGroundDrops,
  pickGroundDrop,
} from '../sprite-geometry.mjs';
import { BoundedTextureCache } from '../texture-cache.mjs';
import { SpriteView, defineSpriteViewV1 } from '../renderer.mjs';

function makeMockCanvas(clientWidth = 800, clientHeight = 600) {
  const deleted = [];
  let nextTexId = 1;
  const drawLog = [];
  let boundTexture = null;
  let lastVerts = null;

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
    TEXTURE_2D: 0x0de1,
    TEXTURE_MIN_FILTER: 0x2801,
    TEXTURE_MAG_FILTER: 0x2800,
    NEAREST: 0x2600,
    TEXTURE_WRAP_S: 0x2802,
    TEXTURE_WRAP_T: 0x2803,
    CLAMP_TO_EDGE: 0x812f,
    RGBA: 0x1908,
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
    createTexture: () => ({ id: nextTexId++ }),
    bindTexture: (_t, tex) => {
      boundTexture = tex;
    },
    texParameteri: () => {},
    texImage2D: () => {},
    deleteTexture: tex => {
      deleted.push(tex.id);
    },
    viewport: () => {},
    clearColor: () => {},
    clear: () => {},
    bufferData: (_t, data) => {
      lastVerts = new Float32Array(data);
    },
    drawArrays: (_m, _first, count) => {
      drawLog.push({ texId: boundTexture?.id ?? null, vertices: count, data: lastVerts });
    },
  };

  return {
    canvas: {
      clientWidth,
      clientHeight,
      width: clientWidth,
      height: clientHeight,
      getContext: kind => (kind === 'webgl2' ? gl : null),
    },
    deleted,
    drawLog,
  };
}

test('1x and 2x HD frames preserve physical UVs while matching logical geometry', () => {
  const f1x = normalizeFrame({ x: 16, y: 32, w: 48, h: 64, offX: -24, offY: -56, texture: '/p1.png' });
  const f2x = normalizeFrame({
    x: 32,
    y: 64,
    w: 96,
    h: 128,
    pixelScale: 2,
    offX: -24,
    offY: -56,
    texture: '/p2.png',
  });
  assert.equal(drawWidth(f1x), 48);
  assert.equal(drawHeight(f1x), 64);
  assert.equal(drawWidth(f2x), 48);
  assert.equal(drawHeight(f2x), 64);
  assert.equal(f2x.w, 96);
  assert.equal(f2x.h, 128);
});

test('viewport culling preserves 1px edge overlap and occlusion ignores side-standing actors', () => {
  assert.equal(inViewport(99, 100, 50, 50, 100, 100, 300, 300), true); // 49px inside
  assert.equal(inViewport(51, 100, 50, 50, 100, 100, 300, 300), true); // 1px overlap on left edge
  assert.equal(inViewport(50, 100, 50, 50, 100, 100, 300, 300), false); // 0px overlap -> culled
  assert.equal(inViewport(300, 100, 50, 50, 100, 100, 300, 300), false); // 0px overlap on right

  // Actor standing behind obelisk (decorDepth 500 > foot.y 480) inside logical X [200, 260]: fade!
  assert.equal(occludesActor(500, 200, 380, 60, 130, { x: 230, y: 480 }), true);
  // Actor standing beside obelisk (foot.x 265 > 260, even if 2x physical width were 120): NO false fade!
  assert.equal(occludesActor(500, 200, 380, 60, 130, { x: 265, y: 480 }), false);
  // Actor standing in front of obelisk (decorDepth 500 < foot.y 510): NO fade!
  assert.equal(occludesActor(500, 200, 380, 60, 130, { x: 230, y: 510 }), false);
});

test('decodeAppearances, decodeGroundDrops and pickGroundDrop match infinite-core schemas', () => {
  const rows = [
    {
      entity: '2:1',
      kind: 1,
      instance: 0,
      scope: 2,
      words: [10, 785, 301, 2, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    },
    {
      entity: '9:1',
      kind: 4,
      instance: 42,
      scope: 3,
      words: [
        0, // gold
        300, // 300g
        1600, // x = 100px
        3200, // y = 200px
        0,
        1,
        5,
        1,
        1, // has exclusive owner
        7,
        0, // owner = 7n
        30000,
        0,
        180000,
        0,
        0,
      ],
    },
    {
      entity: '9:1',
      kind: 6,
      instance: 42,
      scope: 3,
      words: [1, 7, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    },
  ];

  const apps = decodeAppearances(rows);
  assert.deepEqual(apps.get('2:1'), { model: 10, weapon: 785, armor: 301, palette: 2, style: 5 });

  const drops = decodeGroundDrops(rows);
  assert.equal(drops.length, 1);
  assert.equal(drops[0].dropId, 42);
  assert.equal(drops[0].definition, 0);
  assert.equal(drops[0].count, 300);
  assert.equal(drops[0].x, 100);
  assert.equal(drops[0].y, 200);
  assert.equal(drops[0].exclusiveOwner, 7n);
  assert.deepEqual(drops[0].members, [7n, 8n]);

  assert.equal(pickGroundDrop({ x: 104, y: 196 }, drops)?.dropId, 42);
  assert.equal(pickGroundDrop({ x: 200, y: 200 }, drops), null);
});

test('BoundedTextureCache prioritizes high-priority combat clips and pins active sheets under low VRAM', async () => {
  const loadOrder = [];
  const evictedTexIds = [];
  let texSeq = 1;
  const pendingResolvers = [];

  const cache = new BoundedTextureCache({
    maxBytes: 3 * 1024 * 1024, // 3 MiB tight mobile budget
    targetBytes: 2 * 1024 * 1024, // 2 MiB target after eviction
    maxConcurrent: 1,
    uploadTexture: (_bmp, w, h) => ({ texture: { id: texSeq++ }, width: w, height: h, bytes: w * h * 4 }),
    deleteTexture: tex => evictedTexIds.push(tex.id),
    fetchBitmap: url =>
      new Promise(resolve => {
        loadOrder.push(url);
        pendingResolvers.push(() => resolve({ width: 512, height: 512, close() {} })); // 1 MiB RGBA each
      }),
  });

  // Frame 1: queue 3 normal background tiles; tile1 starts loading immediately (maxConcurrent = 1).
  cache.beginFrame(1);
  cache.request('/tile1.png', false);
  cache.request('/tile2.png', false);
  cache.request('/tile3.png', false);
  // Sudden attack animation requested at high priority -> must jump ahead of tile2 & tile3!
  cache.request('/attack.png', true);

  await new Promise(r => setImmediate(r));
  while (pendingResolvers.length > 0) {
    const step = pendingResolvers.shift();
    step();
    await new Promise(r => setImmediate(r));
  }

  assert.deepEqual(loadOrder, ['/tile1.png', '/attack.png', '/tile2.png', '/tile3.png']);

  // Frame 2: pin `/attack.png` + request `/walk.png` (high priority), pushing total past 3 MiB.
  cache.beginFrame(2);
  cache.pin('/attack.png');
  cache.request('/walk.png', true);
  await new Promise(r => setImmediate(r));
  while (pendingResolvers.length > 0) {
    pendingResolvers.shift()();
    await new Promise(r => setImmediate(r));
  }

  // Background tiles from frame 1 were evicted to bring VRAM <= 2 MiB, while pinned `/attack.png` and `/walk.png` remain resident!
  assert.equal(Boolean(cache.textures.get('/attack.png')?.texture), true);
  assert.equal(Boolean(cache.textures.get('/walk.png')?.texture), true);
  assert.ok(cache.textureBytes <= 2 * 1024 * 1024);
  assert.ok(evictedTexIds.length >= 2);
});

test('SpriteView draws ground drops interleaved by depth, resolves weapon appearances, and roundtrips zoom coords', async () => {
  const { canvas } = makeMockCanvas(800, 600);
  const makeClip = tex => ({
    texture: tex,
    frameMs: 100,
    framesPerDirection: 1,
    directionAngles: [0],
    frames: [{ x: 0, y: 0, w: 64, h: 96, pixelScale: 2, offX: -16, offY: -44 }],
  });
  const scene = {
    mode: 'battle',
    spawn: { x: 200, y: 200 },
    gridWidth: 8,
    gridHeight: 8,
    tileIds: new Array(64).fill(0),
    tiles: { 0: { x: 0, y: 0, w: 96, h: 48, pixelScale: 2, texture: '/tile.png' } },
    decorAssets: { tree: [{ x: 0, y: 0, w: 120, h: 160, pixelScale: 2, offX: -30, offY: -70, texture: '/tree.png' }] },
    decor: [
      { asset: 'tree', x: 200, y: 210, depth: 210 }, // near player -> kept
      { asset: 'tree', x: 3000, y: 3000, depth: 3000 }, // far outside viewport -> culled
    ],
    player: {
      idle: makeClip('/hero-base.png'),
      walk: makeClip('/hero-base.png'),
      attack: makeClip('/hero-base.png'),
      dead: makeClip('/hero-base.png'),
    },
    appearances: {
      '1:785:0': {
        idle: makeClip('/hero-sword.png'),
        walk: makeClip('/hero-sword.png'),
        attack: makeClip('/hero-sword.png'),
        dead: makeClip('/hero-sword.png'),
      },
    },
    navigation: { columnWidth: 48, rowHeight: 12, blocked: new Array(64).fill(0) },
  };

  const view = new SpriteView(canvas, scene, null, {
    fetchBitmap: async () => ({ width: 128, height: 128, close() {} }),
  });
  await new Promise(r => setImmediate(r));

  for (const zoom of [0.5, 1.0, 1.25, 2.0, 4.0]) {
    view.zoom = zoom;
    view.draw(
      { x: 200, y: 200 },
      1000,
      {
        owner: '1:1',
        appearances: new Map([['1:1', { model: 1, weapon: 785, armor: 0, palette: 0, style: 0 }]]),
        groundDrops: [
          { dropId: 1, definition: 0, count: 100, x: 195, y: 190, height: 0, exclusiveOwner: 1n, exclusiveUntilMs: 5000 },
          { dropId: 2, definition: 501, count: 2, x: 205, y: 220, height: 0, exclusiveOwner: null, exclusiveUntilMs: 0 },
        ],
      },
    );
    await new Promise(r => setImmediate(r));
    const screen = view.screenPoint(200, 200);
    const world = view.worldPoint(screen.x, screen.y);
    assert.ok(Math.abs(world.x - 200) < 1e-6);
    assert.ok(Math.abs(world.y - 200) < 1e-6);
  }

  assert.ok(view.textures.has('/hero-sword.png'));
  assert.ok(view.culledCount >= 1); // distant tree at (3000, 3000) culled
  assert.ok(view.drawnSprites >= 3);
});

test('SpriteView renders pre-composited groundImages without small tiles and depth-sorts custom actorSurfaces', async () => {
  const { canvas, deleted } = makeMockCanvas(800, 600);
  const fetchedUrls = [];
  const scene = {
    mode: 'battle',
    spawn: { x: 400, y: 300 },
    width: 2048,
    height: 2048,
    gridWidth: 8,
    gridHeight: 8,
    tileIds: new Array(64).fill(0),
    tiles: { 0: { x: 0, y: 0, w: 48, h: 24, texture: '/legacy-small-tile.png' } },
    groundImages: [
      { texture: '/ground/c_0_0.webp', x: 0, y: 0, w: 1024, h: 1024 },
      { texture: '/ground/c_1_1.webp', x: 1024, y: 1024, w: 1024, h: 1024 }, // offscreen -> culled
    ],
    decorAssets: { pillar: [{ x: 0, y: 0, w: 40, h: 120, offX: -20, offY: -100, texture: '/pillar.png' }] },
    decor: [{ asset: 'pillar', x: 400, y: 310, depth: 310 }],
    navigation: { columnWidth: 48, rowHeight: 12, blocked: new Array(64).fill(0) },
  };

  const view = new SpriteView(canvas, scene, null, {
    fetchBitmap: async url => {
      fetchedUrls.push(url);
      return { width: 1024, height: 1024, close() {} };
    },
  });
  const fakeCanvas = { width: 576, height: 384 };
  const actorSurfaces = new Map([
    ['1:1', { canvas: fakeCanvas, width: 576, height: 384, x: 350, y: 200, w: 100, h: 120, revision: 1, hasShadow: true }],
  ]);

  view.draw({ x: 400, y: 300 }, 1000, { owner: '1:1', actorSurfaces });
  await new Promise(r => setImmediate(r));
  view.draw({ x: 400, y: 300 }, 1016, { owner: '1:1', actorSurfaces });

  assert.ok(fetchedUrls.includes('/ground/c_0_0.webp'), 'visible pre-composited ground sheet should load');
  assert.ok(!fetchedUrls.includes('/ground/c_1_1.webp'), 'offscreen ground sheet should be culled');
  assert.ok(!fetchedUrls.includes('/legacy-small-tile.png'), 'legacy small tiles must be skipped when groundImages exist');
  assert.equal(view.actorSurfaceTextures.size, 1);

  view.switchScene({ ...scene, groundImages: [] });
  assert.equal(view.actorSurfaceTextures.size, 0);
  assert.ok(deleted.length >= 1, 'actor surface WebGL texture should be released on switchScene');
});

test('decoded backlog stops new work but allows a foreground sheet to pass waiting scenery', async () => {
  let fetched=0, closed=0;
  const sent=[];
  const tick=()=>new Promise(resolve=>setImmediate(resolve));
  const cache=new BoundedTextureCache({
    maxConcurrent:1, maxUploadBytesPerFrame:4096, deleteTexture(){},
    fetchBitmap:async url=>{
      fetched++;
      return {url,width:32,height:32,close(){ closed++; }};
    },
    uploadTexture:bitmap=>{
      sent.push(bitmap.url);
      return {texture:{},bytes:4096,width:32,height:32};
    },
  });
  cache.beginFrame(1);
  for(let i=0;i<20;i++) cache.request('tile'+i);
  await tick();
  assert.equal(fetched,3);
  assert.equal(cache.readyBytes,8192);
  cache.request('owner',true);
  await tick();
  assert.equal(fetched,4);
  cache.beginFrame(2,{walk:{texture:'owner'}});
  assert.deepEqual(sent,['tile0','owner']);
  for(let frame=3;frame<=22;frame++) { cache.beginFrame(frame); await tick(); }
  assert.equal(sent.length,21);
  assert.equal(closed,21);
  assert.equal(cache.readyBytes,0);
  assert.equal(cache.queuedCount,0);
});

test('scene cutover closes decoded and late bitmaps even with a reused URL', async () => {
  const tick=()=>new Promise(resolve=>setImmediate(resolve));
  const pending=[], closed=[], sent=[];
  const cache=new BoundedTextureCache({
    maxConcurrent:2, maxUploadBytesPerFrame:4096, deleteTexture(){},
    fetchBitmap:(url,signal)=>new Promise(resolve=>pending.push({url,signal,
      finish:id=>resolve({id,width:32,height:32,close(){closed.push(id);}})})),
    uploadTexture:bitmap=>{
      sent.push(bitmap.id);
      return {texture:{},bytes:4096,width:32,height:32};
    },
  });
  cache.beginFrame(1);
  for (const url of ['a','b','same']) cache.request(url);
  await tick();
  pending[0].finish('resident');
  pending[1].finish('waiting');
  await tick();
  cache.retirePending();
  assert.equal(pending[2].signal.aborted,true);
  assert.deepEqual(closed,['resident','waiting']);
  assert.equal(cache.readyBytes,0);
  cache.beginFrame(2);
  cache.request('same',true);
  await tick();
  pending[3].finish('fresh');
  pending[2].finish('stale');
  await tick();
  assert.deepEqual(sent,['resident','fresh']);
  assert.equal(closed.length,4);
  assert.equal(cache.loading,0);
  assert.equal(cache.failures.length,0);
  assert.equal(cache.textures.size,2);
});

function recoveryView(options={}) {
  const {canvas,drawLog}=makeMockCanvas();
  const target=Object.assign(new EventTarget(),canvas);
  const scene={
    spawn:{x:240,y:150},width:800,height:600,
    navigation:{columnWidth:48,rowHeight:12,blocked:[]},
    rawTextures:{ground:{width:1,height:1,bytes:new Uint8Array(4),pinned:true}},
    palettes:{team:new Uint8Array(1024)},
    groundImages:[{texture:'ground',x:0,y:0,w:800,h:600}],
  };
  const view=new SpriteView(target,scene,null,options);
  const lose=(surface=target)=>surface.dispatchEvent(new Event('webglcontextlost',{cancelable:true}));
  const restore=()=>target.dispatchEvent(new Event('webglcontextrestored'));
  return {view,drawLog,scene,lose,restore};
}

test('sprite recovery rebuilds the active map after a suspended cut and ignores stale decodes', async()=>{
  let events=[],finish,aborted,closed=0;
  const {view,scene,drawLog,lose,restore}=recoveryView({
    onContextLost:v=>events.push(v.contextLost),
    onContextRestored:v=>{
      events.push(v.contextLost);
      v.registerRawTexture('custom',new Uint8Array(4),1,1);
    },
    fetchBitmap:(_,signal)=>new Promise(resolve=>{finish=resolve;aborted=signal;}),
  });
  view.draw(scene.spawn,20);
  const old=[view.program,view.buffer,view.whiteTexture,view.defaultPalette,view.cache.textures.get('ground')];
  assert.ok(old.every(Boolean));
  view.texture('/slow');
  await new Promise(resolve=>setImmediate(resolve));
  const count=drawLog.length;
  assert.equal(lose(),false);
  assert.equal(aborted.aborted,true);
  assert.equal(view.textureBytes,0);
  const next={...scene,spawn:{x:400,y:200},palettes:{newTeam:new Uint8Array(1024)}};
  view.switchScene(next);
  const grid=view.decorGrid;
  view.draw(next.spawn,5020);
  assert.equal(drawLog.length,count);
  assert.equal(view.registerRawTexture('unavailable',new Uint8Array(4),1,1),null);
  assert.equal(view.texture('ground'),null);
  restore();
  restore();
  finish({width:10,height:10,close(){closed++;}});
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(closed,1);
  assert.equal(view.cache.loading,0);
  assert.equal(view.decorGrid,grid);
  assert.equal(view.lastDrawNow,null);
  view.draw(next.spawn,6030);
  assert.ok(drawLog.length>count);
  assert.deepEqual(events,[true,false]);
  assert.ok(view.palettes.has('newTeam') && !view.palettes.has('team'));
  assert.ok(view.cache.textures.get('custom').texture);
  const fresh=[view.program,view.buffer,view.whiteTexture,view.defaultPalette,view.cache.textures.get('ground')];
  assert.ok(fresh.every((value,i)=>value && value!==old[i]));
  assert.equal(view.cache.textures.has('/slow'),false);
  lose();
  restore();
  assert.deepEqual(events,[true,false,true,false]);
});

test('a lost world returns to classic mode and cannot evict a successor',()=>{
  const {view,lose}=recoveryView();
  let errors=0,disposals=0;
  const renderer={canvas:new EventTarget(),render(){},onError(){errors++;},dispose(){disposals++;}};
  view.setWorldRenderer(renderer);
  assert.equal(lose(renderer.canvas),false);
  assert.equal(view.worldRenderer,null);
  assert.equal(view.contextLost,false);
  const next={...renderer,canvas:new EventTarget()};
  view.setWorldRenderer(next);
  assert.equal(lose(renderer.canvas),true);
  assert.equal(view.worldRenderer,next);
  assert.equal(disposals,1);
  assert.equal(errors,1);
});

test('a failed restore leaves drawing suspended and reports the error',()=>{
  const errors=[];
  const {view,lose,restore,scene}=recoveryView({onContextError:e=>errors.push(e)});
  lose();
  view.gl.getProgramParameter=()=>false;
  view.gl.deleteProgram=()=>{};
  restore();
  assert.equal(view.contextLost,true);
  assert.match(errors[0].message,/Shader link failed/);
  view.draw(scene.spawn,1000);
  assert.equal(view.frame,0);
});

function policyScene() {
  return {
    spawn:{x:400,y:300}, width:800, height:600,
    navigation:{columnWidth:32,rowHeight:16,blocked:[]},
    rawTextures:{sheet:{width:2,height:2,bytes:new Uint8Array(16),pinned:true}},
    decorAssets:{tile:[{texture:'sheet',x:0,y:0,w:2,h:2,logicalW:20,logicalH:20}]},
    decor:[{asset:'tile',x:400,y:300,depth:310},{asset:'tile',x:420,y:300,depth:320}],
  };
}

test('v1 ground layers, picking and asynchronous replacements follow the current scene', async () => {
  let finish, previous;
  const scene = policyScene();
  const View = defineSpriteViewV1({
    groundDecor(scene, decor, frames, keys) {
      if (decor.depth !== 310) return;
      keys.set('key', 'variant');
      return {depth:0, decor:{...decor, x:395}};
    },
    loadDecorFrames(map, signal) {
      if (scene === map) {
        previous = signal;
        return new Promise(resolve => { finish = resolve; });
      }
      return () => [{key:{...map.decorAssets.tile[0], offX:5, offY:0}}];
    },
    decorAlpha: () => 0.4,
  });
  const {canvas} = makeMockCanvas();
  const view = new View(canvas, scene);
  assert.equal(view.textureKey('key'), 'variant');
  assert.equal(view.preparedGroundDecor[0].decor.x, 395);
  assert.equal(scene.decor[0].x, 400);
  view.draw(scene.spawn, 10);
  assert.equal(view.sceneryCoversPoint(401,301,0), false);
  assert.equal(view.sceneryCoversPoint(421,301,321), false);
  assert.equal(view.sceneryCoversPoint(421,301,319, () => false), false);
  assert.equal(view.sceneryCoversPoint(421,301,319, (_, f, u, v) => u===0.05 && v===0.05), true);
  const next = policyScene();
  next.decor.shift();
  view.switchScene(next);
  assert.ok(previous.aborted);
  assert.equal(view.textureKey('key'), 'key');
  assert.equal(view.sceneryCoversPoint(421,301,0), false);
  finish(() => [{key:{...scene.decorAssets.tile[0], offX:50, offY:0}}]);
  await new Promise(resolve => setImmediate(resolve));
  view.draw(next.spawn, 40);
  assert.equal(view.sceneryCoversPoint(421,301,0), false);
  assert.equal(view.sceneryCoversPoint(426,301,0), true);
});

test('v1 preserves painter order and scopes effects to one view class', async () => {
  const events = [];
  const View = defineSpriteViewV1({
    effectFragment:'color = vColor;',
    underlayDrops:true,
    dropVisible:drop => drop.visible,
    drawDrop(view, drop, now, stamp) {
      events.push(stamp);
      view.effectQuad(1,2,3,4,0,0,1,1,1,1,1,1);
    },
    collectSorted(opts, bounds, submit) {
      for (const depth of [400,150,400]) submit(depth, events.length, () => events.push(depth));
    },
    drawStall() { events.push('stall'); return false; },
    stallLabel(_, drawn) { assert.equal(drawn, false); return false; },
    afterOverlay() { events.push('end'); },
  });
  const {canvas,drawLog} = makeMockCanvas();
  const scene = policyScene();
  const prepared = await View.prepare(canvas);
  const Other = defineSpriteViewV1();
  assert.throws(() => new Other(canvas,scene,null,{}, {prepared}),/policies/);
  const view = new View(canvas,scene,null,{}, {prepared});
  view.draw(scene.spawn, 20, {serverNowMs:9,groundDrops:[{visible:true},{visible:false}],
    stalls:[{title:'market',x:400,y:300}]});
  assert.deepEqual(events,[9,150,'stall',400,400,'end']);
  assert.ok(drawLog.some(call => call.data[8]===-4));
  const ordinary = new Other(makeMockCanvas().canvas, scene);
  assert.throws(() => ordinary.effectQuad(), /Missing effect/);
  assert.equal(ordinary.preparedGroundDecor.length,0);
});

test('v1 shared atlas uses physical crop coordinates and reports submitted actor surfaces', () => {
  const View = defineSpriteViewV1({
    actorDepth: pos => pos.y+1, actorStyle: () => ({alpha:0.25, flash:0}),
  });
  const {canvas,drawLog} = makeMockCanvas();
  const scene = policyScene();
  const view = new View(canvas, scene, null, {adaptiveQuality:false});
  const atlas = {canvas:{width:64,height:32}, x:16, y:8, revision:1};
  const surface = {x:381,y:281,w:32,h:16,width:16,height:8,atlas,hasShadow:true};
  const texture = view.prewarmActorSurface('a', surface);
  assert.equal(view.prewarmActorSurface('b', surface), texture);
  const entryFrame = {};
  const options = {entryFrame,owner:'a',actorSurfaces:new Map([['a',surface]]),
    resolutionFor:()=>1.5,cameraSmoothing:false,cameraDeltaSeconds:0};
  view.draw(scene.spawn, 1, options);
  assert.deepEqual(entryFrame, {ground:true,owner:true});
  assert.equal(canvas.width,1200);
  const vertices = drawLog.flatMap(call=>Array.from(call.data));
  const at = vertices.findIndex((n,i)=>i%9===0 && n===381);
  assert.ok(at>=0);
  assert.deepEqual([vertices[at+2],vertices[at+3],vertices[at+7],vertices[at+11]], [0.25,0.25,0.25,0.5]);
  atlas.revision++;
  view.draw(scene.spawn, 2, options);
  assert.equal(texture.revision,2);
  canvas.clientWidth=0;
  view.draw(scene.spawn, 3, options);
  assert.deepEqual(entryFrame,{ground:false,owner:false});
});

test('v1 bitmap observation preserves the request signal and cache ownership', async () => {
  const calls = [], seen = [];
  const View = defineSpriteViewV1({
    bitmapLoader: () => async (key, signal) => {
      calls.push({key,signal});
      return {width:1,height:1,close(){}};
    },
  });
  const view = new View(makeMockCanvas().canvas,policyScene(),null,{
    onBitmap(view,key,page,image) { seen.push([key, page===view.cache.textures.get(key),image.width]); },
  });
  view.texture('sample',true);
  await new Promise(resolve=>setImmediate(resolve));
  assert.deepEqual(seen,[['sample',true,1]]);
  const signal = new AbortController().signal;
  const image = await view.decodeTexture('other',signal);
  assert.equal(calls.at(-1).signal,signal);
  assert.equal(seen.length,1);
  image.close();
});
