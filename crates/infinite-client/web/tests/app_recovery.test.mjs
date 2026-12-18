import {test} from 'node:test';
import assert from 'node:assert/strict';
import {registerHooks} from 'node:module';

test('session retries recover without a page reload or another render loop', async t => {
  const dom = new Map(), timers = new Map(), frames = [], sockets = [];
  const el = id => {
    if (!dom.has(id)) {
      const listenersMap = new Map();
      dom.set(id, {
        style: {},
        addEventListener(name, cb) {
          listenersMap.set(name, cb);
        },
        dispatch(name, ev) {
          listenersMap.get(name)?.(ev);
        },
        setPointerCapture() {},
        releasePointerCapture() {},
        click() {},
      });
    }
    return dom.get(id);
  };
  let samples = 0,
    draws = 0,
    lastDrawOptions = null;
  const listeners = new Map(),
    winListeners = new Map();
  // The page and the presentation loop both observe visibility changes.
  const listen = registry => (type, cb) => {
    const prior = registry.get(type);
    registry.set(type, event => {
      prior?.(event);
      cb({type, ...event});
    });
  };
  const packets = [{result: 2}, {updates: [{result: 3}, {result: 8}]}, {result: 4}, {result: 7}];
  const globals = {
    nextDecodedPacket: () => packets.shift(),
    onDraw: opts => {
      draws++;
      lastDrawOptions = opts;
    },
    onSample(){ samples++; return {presentation:{x:0,y:0},predictedPresentation:{x:0,y:0},motion:{moving:false},phase:0}; },
    document: {hidden:true, getElementById:el, addEventListener:listen(listeners), body:{classList:{toggle(){}}}},
    location:{search:''}, addEventListener:listen(winListeners),
    requestAnimationFrame: cb => frames.push(cb),
    setTimeout(cb, delay) { const id = Symbol(); timers.set(id, {cb,delay}); return id; },
    clearTimeout: id => timers.delete(id),
    setInterval: () => 1, clearInterval(){},
    WebSocket: class { constructor(){sockets.push(this);} close(){} },
  };
  let attempts = 0;
  globals.fetch = async () => {
    if (++attempts === 1) throw Error('offline');
    if (attempts === 3) return {ok:false,status:429,headers:new Headers({
      'Retry-After':'4','X-Reconnect-Ms':'3200','X-Reconnect-Queue':'17',
    })};
    return attempts === 2 ? {ok:false,status:503} : {ok:true,json:async()=>({ws:'ws://localhost/',token:''})};
  };
  for (const [key,value] of Object.entries(globals)) {
    const previous = Object.getOwnPropertyDescriptor(globalThis,key);
    Object.defineProperty(globalThis,key,{value,configurable:true,writable:true});
    t.after(()=>{if(previous) Object.defineProperty(globalThis,key,previous); else delete globalThis[key];});
  }
  const modules = {
    './client.mjs': `export { AdaptiveTransport, targetRadius } from '${new URL('../client.mjs', import.meta.url)}';` +
      'export class NativeClient {setDatagramMode(){} disconnect(){} resetMap(){} configureSecurity(){} ready=false; receive(){this.ready=true;return globalThis.nextDecodedPacket()} remotes(){return []} sample(){return globalThis.onSample()}}',
    './renderer.mjs': 'export function prepareScene() {} export class SpriteView {static prepare() {} queue=[];remoteAnimation=new Map();animation={angle:0};switchScene(){} worldPoint(x,y){return {x,y}} screenPoint(x,y){return {x,y}} draw(_p,_n,opts){globalThis.onDraw(opts)}}',
    './audio.mjs': 'export class SoundScheduler {unlock(){} play(){} setHidden(){} snapshot(){}}',
    './resource-loader.mjs': 'export class StagedResourceLoader {snapshot(){} async loadBootBundle(){return {scene:{},wasmBuffer:new Uint8Array([0,97,115,109,1,0,0,0])}}}',
  };
  const hooks=registerHooks({resolve(specifier,ctx,next){
    if(ctx.parentURL?.endsWith('/app.mjs') && Object.hasOwn(modules,specifier))
      return {url:'data:text/javascript,'+encodeURIComponent(modules[specifier]),shortCircuit:true};
    return next(specifier,ctx);
  }});
  t.after(()=>hooks.deregister());
  await import('../app.mjs');
  assert.equal(frames.length,1);
  for (const delay of [1500,3000,4000]) {
    assert.equal(timers.size,2);
    assert.equal([...timers.values()].filter(t=>t.delay===8000).length,1);
    const [id,retry]=[...timers].find(([,t])=>t.delay!==8000);
    assert.ok(retry.delay>=delay && retry.delay<delay*1.5);
    if (delay===4000) {
      assert.match(el('status').textContent,/排队中 17 人/);
      assert.match(el('status').textContent,/秒后自动重试/);
      assert.equal(sockets.length,0);
    }
    timers.delete(id);
    retry.cb();
    await new Promise(resolve=>setImmediate(resolve));
  }
  assert.equal(sockets.length,1);
  assert.equal(timers.size,1);
  const [watchdog,loading]=[...timers][0];
  assert.equal(loading.delay,8000);
  assert.equal(el('loading-incident').hidden,true);
  timers.delete(watchdog);
  loading.cb();
  assert.equal(el('loading-incident').hidden,false);
  el('reconnect').onclick();
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(sockets.length,2);
  const latest=sockets.at(-1);
  for (const fifthByte of [1,2,129,131]) {
    latest.onmessage({data:Uint8Array.of(73,83,71,49,fifthByte).buffer});
  }
  assert.equal(el('loading-incident').hidden,true);
  assert.equal(samples,2,'each message with a decoded authority advance is sampled exactly once');
  assert.equal(frames.length,1);
  document.hidden=false;
  listeners.get("visibilitychange")();
  let extEvents = [];
  const unregisterExt = globalThis.registerInfiniteClientExtension({
    onBuildWorldOverlay: () => ({
      vfx: [{id: 'fx-once', x: 0, y: 0, startedAt: 90}],
      stalls: [{id: 'stall-overlay', x: 100, y: 100, title: 'OverlayStall'}],
      expressions: [{actorId: '1:1', expressionId: 1}],
    }),
    onPrimaryTap: ({hit}) => {
      if (hit?.kind === 'stall') {
        extEvents.push(`tap:${hit.target.id}`);
        return {handled: true};
      }
      return null;
    },
    onSecondaryContext: ({hit}) => {
      if (hit?.kind === 'stall') {
        extEvents.push(`ctx:${hit.target.id}`);
        return true;
      }
      return false;
    },
  });
  frames.shift()(100);
  assert.equal(draws,1);
  // Non-battle draw passes extension overlays via worldOverlay ONLY (never duplicated on options.vfx/stalls/expressions)
  assert.equal(lastDrawOptions.worldOverlay.vfx.length, 1);
  assert.equal(lastDrawOptions.vfx, undefined);
  assert.equal(lastDrawOptions.stalls, undefined);
  assert.equal(lastDrawOptions.expressions, undefined);

  // Canvas primary tap & secondary right-click route through worldInteraction and hit overlay stall!
  el('world').dispatch('pointerdown', {
    target: el('world'),
    currentTarget: el('world'),
    pointerId: 1,
    pointerType: 'mouse',
    button: 0,
    buttons: 1,
    clientX: 100,
    clientY: 48, // overhead signboard of stall at (100, 100)
    timeStamp: 200,
    preventDefault() {},
  });
  winListeners.get('pointerup')({
    target: el('world'),
    currentTarget: el('world'),
    pointerId: 1,
    pointerType: 'mouse',
    button: 0,
    buttons: 0,
    clientX: 100,
    clientY: 48,
    timeStamp: 220,
    preventDefault() {},
  });
  el('world').dispatch('pointerdown', {
    target: el('world'),
    currentTarget: el('world'),
    pointerId: 2,
    pointerType: 'mouse',
    button: 2,
    buttons: 2,
    clientX: 100,
    clientY: 48,
    timeStamp: 250,
    preventDefault() {},
  });
  winListeners.get('pointerup')({
    target: el('world'),
    currentTarget: el('world'),
    pointerId: 2,
    pointerType: 'mouse',
    button: 2,
    buttons: 0,
    clientX: 100,
    clientY: 48,
    timeStamp: 270,
    preventDefault() {},
  });
  assert.deepEqual(extEvents, ['tap:stall-overlay', 'ctx:stall-overlay']);
  unregisterExt();

  const guards = () => [...timers.values()].filter(t=>t.delay===80).length;
  assert.equal(guards(),1);
  winListeners.get('pagehide')();
  assert.equal(guards(),0);
  frames.shift()(300);
  assert.equal(draws,1);
  winListeners.get('pageshow')({persisted:true});
  assert.equal(guards(),1);
  frames.shift()(60300);
  assert.equal(draws,2);
  assert.equal(lastDrawOptions.continuous,false);
  frames.shift()(60316);
  assert.equal(lastDrawOptions.continuous,true);
  // A quiet player still samples prediction on every browser callback.
  // Skipped presentation slots must never create another network session.
  const beforeSamples=samples,beforeDraws=draws;
  for (let i=1;i<=720;i++) frames.shift()(60316+i*1000/60);
  assert.equal(samples-beforeSamples,720);
  assert.ok(draws-beforeDraws<400);
  assert.equal(globalThis.infiniteDiagnostics().framePacing.targetFps,15);
  const idleDraws=draws;
  winListeners.get('pointerdown')({type:'pointerdown'});
  frames.shift()(72317);
  assert.equal(draws,idleDraws+1);
  assert.equal(frames.length,1);
  assert.equal(sockets.length,2);

  assert.equal(el("error").textContent,undefined);
  assert.equal(frames.length,1);
});

test('battle WT failure obtains a fresh grant before the WS hello', async t => {
  const timers = new Map(), sockets = [], modes = [], hellos = [];
  const ui = { style: {}, addEventListener() {}, replaceChildren() {}, click() {} };
  let grants = 0, attempts = 0;
  const globals = {
    document: { hidden: false, getElementById: () => ui, addEventListener() {}, body: {} },
    location: { search: '' },
    addEventListener() {},
    requestAnimationFrame() {},
    setInterval() { return 1; },
    clearInterval() {},
    setTimeout(cb, delay) { const id = Symbol(); timers.set(id, {cb, delay}); return id; },
    clearTimeout(id) { timers.delete(id); },
    WebTransport: class {
      constructor() { attempts++; throw new Error('UDP unavailable'); }
    },
    WebSocket: class {
      constructor(url) { this.url = url; sockets.push(this); }
      send(data) { hellos.push([...data]); }
      close() {}
    },
    async fetch() {
      const id = ++grants;
      return { ok: true, json: async () => ({
        ws: 'wss://example.test/' + id, wt: 'https://example.test/wt',
        wtCertHashSha256: btoa('a'.repeat(32)), token: btoa(String.fromCharCode(id)),
      }) };
    },
    recordMode: enabled => modes.push(enabled),
  };
  for (const [name, value] of Object.entries(globals)) {
    const original = Object.getOwnPropertyDescriptor(globalThis, name);
    Object.defineProperty(globalThis, name, {value, configurable: true, writable: true});
    t.after(() => {
      if (original) Object.defineProperty(globalThis, name, original);
      else delete globalThis[name];
    });
  }
  const modules = {
    './battle-client.mjs': `export class NativeBattleClient {
      setDatagramMode(enabled) { globalThis.recordMode(enabled) }
      configureSecurity() {} disconnect() {} hello(token) { return token }
    }`,
    './battle-panel.mjs': 'export class BattlePanel {}',
    './renderer.mjs': 'export function prepareScene() {} export class SpriteView {static prepare() {} }',
    './audio.mjs': 'export class SoundScheduler {}',
    './resource-loader.mjs': `export class StagedResourceLoader {
      async loadBootBundle() {
        return {scene: {mode: 'battle'}, wasmBuffer: new Uint8Array([0,97,115,109,1,0,0,0])};
      }
    }`,
  };
  const hooks = registerHooks({ resolve(specifier, ctx, next) {
    if (ctx.parentURL?.endsWith('/app.mjs?fallback') && Object.hasOwn(modules, specifier)) {
      return {url: 'data:text/javascript,' + encodeURIComponent(modules[specifier]), shortCircuit: true};
    }
    return next(specifier, ctx);
  } });
  t.after(() => hooks.deregister());
  await import('../app.mjs?fallback');
  assert.equal(attempts, 1, ui.textContent);
  assert.equal(sockets.length, 0);
  assert.equal(timers.size, 2, ui.textContent);
  assert.equal([...timers.values()].filter(t=>t.delay===8000).length,1);
  const retry = [...timers.values()].find(t=>t.delay!==8000);
  assert.ok(retry.delay >= 150 && retry.delay < 500);
  retry.cb();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(grants, 2);
  assert.equal(sockets.length, 1);
  assert.equal(sockets[0].url, 'wss://example.test/2');
  sockets[0].onopen();
  assert.deepEqual(modes, [true, false]);
  assert.deepEqual(hellos, [[2]]);
});
