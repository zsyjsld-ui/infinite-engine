import test from 'node:test';
import assert from 'node:assert/strict';
import { SoundScheduler } from '../audio.mjs';
import { StagedResourceLoader } from '../resource-loader.mjs';
import { PointerGestureController, classifyViewport } from '../touch-input.mjs';

function makeMockAudioContext() {
  const oscRuns = [];
  const bufRuns = [];
  let state = 'suspended';
  const ctx = {
    get state() {
      return state;
    },
    currentTime: 0,
    destination: {},
    resume: async () => {
      state = 'running';
    },
    suspend: async () => {
      state = 'suspended';
    },
    createGain: () => ({
      gain: {
        value: 1,
        setValueAtTime() {},
        exponentialRampToValueAtTime() {},
      },
      connect() {},
    }),
    createOscillator: () => {
      const node = {
        type: 'sine',
        frequency: {
          setValueAtTime() {},
          exponentialRampToValueAtTime() {},
        },
        connect() {},
        start() {
          oscRuns.push(node);
        },
        stop() {},
        onended: null,
      };
      return node;
    },
    createBufferSource: () => {
      const node = {
        buffer: null,
        connect() {},
        start() {
          bufRuns.push(node);
        },
        onended: null,
      };
      return node;
    },
    decodeAudioData: async raw => ({ duration: 0.1, bytes: raw.byteLength }),
  };
  return { ctx, oscRuns, bufRuns };
}

test('SoundScheduler enforces unlock, AoE burst throttling, polyphony cap and hidden-tab suspension', async () => {
  const { ctx, oscRuns, bufRuns } = makeMockAudioContext();
  const sound = new SoundScheduler({
    createContext: () => ctx,
    fetchArrayBuffer: async () => new Uint8Array(256).buffer,
    soundManifest: { coin: '/sfx/coin.ogg' },
    maxPolyphony: 3,
  });

  // Before unlock: drops cleanly without creating audio nodes.
  assert.equal(sound.play('hit', 100), false);
  assert.equal(sound.metrics.suspendedDrops, 1);

  assert.equal(sound.unlock(), true);

  // AoE 4 simultaneous hits at t=200ms -> only 1 plays, 3 throttled!
  assert.equal(sound.play('hit', 200), true);
  assert.equal(sound.play('hit', 210), false);
  assert.equal(sound.play('hit', 220), false);
  assert.equal(sound.play('hit', 240), false);
  assert.equal(sound.metrics.throttled, 3);

  // Fill polyphony up to 3 voices (`hit`, `cast`, `heal`), then 4th distinct cue (`pickup`) drops on polyphony!
  assert.equal(sound.play('cast', 250), true);
  assert.equal(sound.play('heal', 250), true);
  assert.equal(sound.play('pickup', 250), false);
  assert.equal(sound.metrics.polyphonyDrops, 1);

  // Release one voice -> next cue succeeds; preload decoded buffer -> plays via BufferSource!
  oscRuns[0].onended();
  await sound.preload(['coin']);
  assert.equal(sound.play('coin', 400), true);
  assert.equal(bufRuns.length, 1);

  // Tab hidden -> suspends context and drops cues without playing.
  sound.setHidden(true);
  oscRuns[1].onended();
  assert.equal(sound.play('ui', 600), false);
});

test('StagedResourceLoader retries transient boot errors and degrades optional assets non-blockingly', async () => {
  let mapAttempts = 0;
  const loader = new StagedResourceLoader({
    maxRetries: 2,
    baseBackoffMs: 1,
    sleep: async () => {},
    fetcher: async url => {
      if (url === '/scene.json') {
        return { ok: true, text: async () => JSON.stringify({ name: 'Demo Arena', mode: 'battle' }) };
      }
      if (url === '/map.bin') {
        mapAttempts++;
        if (mapAttempts < 2) return { ok: false, status: 503 };
        return { ok: true, arrayBuffer: async () => new Uint8Array([1, 2, 3, 4]).buffer };
      }
      if (url === '/client.wasm') {
        return { ok: true, arrayBuffer: async () => new Uint8Array(16).buffer };
      }
      if (url === '/optional-broken.ogg') {
        return { ok: false, status: 404 };
      }
      return { ok: true, arrayBuffer: async () => new Uint8Array(8).buffer };
    },
  });

  const boot = await loader.loadBootBundle();
  assert.equal(boot.scene.name, 'Demo Arena');
  assert.equal(boot.mapBuffer.byteLength, 4);
  assert.equal(loader.retries, 1);

  const optional = await loader.preloadOptionalUrls(['/optional-ok.png', '/optional-broken.ogg']);
  assert.equal(optional[0].byteLength, 8);
  assert.equal(optional[1], null);
  assert.equal(loader.degradedOptional.length, 1);
  assert.equal(loader.phase, 'ready');
});

test('PointerGestureController disambiguates primary tap, hold-drag, and cancels walk on 2-finger pinch', () => {
  assert.equal(classifyViewport(390, 844).compact, true);
  assert.equal(classifyViewport(1440, 900).compact, false);

  const log = [];
  let zoom = 1.0;
  let interceptPrimary = true;

  const ctrl = new PointerGestureController({
    minZoom: 0.65,
    maxZoom: 2.5,
    dragIntervalMs: 100,
    onUnlockAudio: () => log.push('unlock'),
    onTapPrimary: (x, y) => {
      if (interceptPrimary) {
        log.push(`tap:${x},${y}`);
        return true;
      }
      return false;
    },
    onDragStep: (x, y) => log.push(`drag:${x},${y}`),
    onReleaseRoute: (x, y) => log.push(`route:${x},${y}`),
    onCancelHold: () => log.push('cancel'),
    onZoom: z => {
      zoom = z;
      log.push(`zoom:${z.toFixed(2)}`);
    },
  });

  // 1. Primary tap (< 10px deadzone) hits ground drop / monster -> does NOT start ground drag or commit route!
  ctrl.pointerDown({ pointerId: 1, pointerType: 'touch', button: 0, clientX: 120, clientY: 160, timeStamp: 10 }, zoom);
  ctrl.pointerUp({ pointerId: 1, timeStamp: 60 });
  assert.deepEqual(log, ['unlock', 'tap:120,160']);

  // 2. Touch moving past 10px deadzone escapes monster crowd into hold-drag, then 2nd finger cancels drag and zooms!
  log.length = 0;
  interceptPrimary = true;
  ctrl.pointerDown({ pointerId: 2, pointerType: 'touch', button: 0, clientX: 100, clientY: 100, timeStamp: 100 }, zoom);
  assert.equal(ctrl.isDragging, false);
  ctrl.pointerMove({ pointerId: 2, clientX: 115, clientY: 100, timeStamp: 110 });
  assert.equal(ctrl.isDragging, true);
  ctrl.pointerDown({ pointerId: 3, pointerType: 'touch', button: 0, clientX: 215, clientY: 100, timeStamp: 120 }, zoom);
  assert.equal(ctrl.isDragging, false);
  // Spread fingers from 100px apart to 200px apart -> 2.0x zoom, zero extra drag/route events!
  ctrl.pointerMove({ pointerId: 3, clientX: 315, clientY: 100, timeStamp: 130 });
  ctrl.tick(300);
  ctrl.pointerUp({ pointerId: 3, timeStamp: 310 });
  ctrl.pointerUp({ pointerId: 2, timeStamp: 320 });
  assert.deepEqual(log, ['unlock', 'drag:115,100', 'unlock', 'cancel', 'zoom:2.00']);
  assert.equal(zoom, 2.0);
});

test('sound manifest changes settle cancelled preloads and ignore old decodes of the same URL', async ()=>{
  const {ctx}=makeMockAudioContext();
  let finish;
  const signals=[];
  const turn=()=>new Promise(resolve=>setImmediate(resolve));
  ctx.decodeAudioData=()=>new Promise(resolve=>{finish=resolve;});
  const sound=new SoundScheduler({createContext:()=>ctx,maxConcurrentLoads:1,
    soundManifest:{a:'/a.ogg',b:'/b.ogg'},
    fetchArrayBuffer:async(url,{signal})=>{signals.push(signal);return new ArrayBuffer(128);}});
  sound.unlock();
  const first=sound.preload(['a','b']),queued=sound.preload(['b']);
  await turn();
  sound.setManifest({a:'/a.ogg',b:'/other.ogg'});
  assert.equal(signals[0].aborted,true);
  assert.deepEqual(await Promise.all([first,queued]),[0,0]);
  sound.setHidden(true);
  const next=sound.preload(['a']);
  finish({length:30,numberOfChannels:1});
  await turn();
  assert.equal(sound.bufferBytes,0);
  assert.equal(signals.length,1);
  assert.equal(sound.loadingUrls.size,1);
  ctx.decodeAudioData=async()=>({length:1024,numberOfChannels:2});
  sound.setHidden(false);
  assert.equal(await next,1);
  assert.equal(sound.bufferBytes,8192);
  assert.equal(signals.length,2);
  assert.equal(sound.loadingUrls.size,0);
});

test('decoded audio budget covers unique PCM, oversized music plays without cache churn',async()=>{
  const {ctx,bufRuns}=makeMockAudioContext();
  let reads=0;
  ctx.decodeAudioData=async()=>({length:10000,numberOfChannels:2});
  const sound=new SoundScheduler({createContext:()=>ctx,maxBufferBytes:65536,
    soundManifest:{hit:'/hit.ogg',song:'/theme.ogg'},
    fetchArrayBuffer:async()=>{reads++;return new ArrayBuffer(256);}});
  sound.unlock();
  assert.equal(await sound.preload(['hit','hit']),0);
  assert.equal(reads,1);
  assert.equal(await sound.playMusic('song'),true);
  assert.equal(bufRuns.length,1);
  assert.equal(sound.urlBuffers.size,0);
  assert.equal(sound.bufferBytes,0);
});
