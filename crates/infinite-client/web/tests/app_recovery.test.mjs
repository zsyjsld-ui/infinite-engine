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
  const packets = [{result: 2}, {updates: [{result: 3}, {result: 8}]}, {result: 4}, {result: 7}];
  const globals = {
    nextDecodedPacket: () => packets.shift(),
    onDraw: opts => {
      draws++;
      lastDrawOptions = opts;
    },
    onSample(){ samples++; return {presentation:{x:0,y:0},predictedPresentation:{x:0,y:0},motion:{moving:false},phase:0}; },
    document: {hidden:true, getElementById:el, addEventListener(name,cb){listeners.set(name,cb);}, body:{classList:{toggle(){}}}},
    location:{search:''}, addEventListener(name,cb){winListeners.set(name,cb);},
    requestAnimationFrame: cb => frames.push(cb),
    setTimeout(cb, delay) { const id = Symbol(); timers.set(id, {cb,delay}); return id; },
    clearTimeout: id => timers.delete(id),
    setInterval: () => 1, clearInterval(){},
    WebSocket: class { constructor(){sockets.push(this);} close(){} },
  };
  let attempts = 0;
  globals.fetch = async () => {
    if (++attempts === 1) throw Error('offline');
    return attempts === 2 ? {ok:false,status:503} : {ok:true,json:async()=>({ws:'ws://localhost/',token:''})};
  };
  for (const [key,value] of Object.entries(globals)) {
    const previous = Object.getOwnPropertyDescriptor(globalThis,key);
    Object.defineProperty(globalThis,key,{value,configurable:true,writable:true});
    t.after(()=>{if(previous) Object.defineProperty(globalThis,key,previous); else delete globalThis[key];});
  }
  const modules = {
    './client.mjs': 'export class NativeClient {disconnect(){} resetMap(){} configureSecurity(){} ready=false; receive(){this.ready=true;return globalThis.nextDecodedPacket()} remotes(){return []} sample(){return globalThis.onSample()}}',
    './renderer.mjs': 'export class SpriteView {queue=[];animation={angle:0};switchScene(){} worldPoint(x,y){return {x,y}} screenPoint(x,y){return {x,y}} draw(_p,_n,opts){globalThis.onDraw(opts)}}',
    './audio.mjs': 'export class SoundScheduler {unlock(){} play(){} setHidden(){}}',
    './resource-loader.mjs': 'export class StagedResourceLoader {async loadBootBundle(){return {scene:{},wasmBuffer:new Uint8Array([0,97,115,109,1,0,0,0])}}}',
  };
  const hooks=registerHooks({resolve(specifier,ctx,next){
    if(ctx.parentURL?.endsWith('/app.mjs') && Object.hasOwn(modules,specifier))
      return {url:'data:text/javascript,'+encodeURIComponent(modules[specifier]),shortCircuit:true};
    return next(specifier,ctx);
  }});
  t.after(()=>hooks.deregister());
  await import('../app.mjs');
  assert.equal(frames.length,1);
  for (const delay of [1500,3000]) {
    assert.equal(timers.size,1);
    const [id,retry]=[...timers][0];
    assert.equal(retry.delay,delay);
    timers.delete(id);
    retry.cb();
    await new Promise(resolve=>setImmediate(resolve));
  }
  assert.equal(sockets.length,1);
  assert.equal(timers.size,0);
  el('reconnect').onclick();
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(sockets.length,2);
  const latest=sockets.at(-1);
  for (const fifthByte of [1,2,129,131]) {
    latest.onmessage({data:Uint8Array.of(73,83,71,49,fifthByte).buffer});
  }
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

  assert.equal(el("error").textContent,undefined);
  assert.equal(frames.length,1);
});
