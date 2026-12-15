import test from 'node:test';
import assert from 'node:assert/strict';
import {Worker as NodeWorker} from 'node:worker_threads';
import {SpriteView,prepareScene,arrivalPlan} from '../renderer.mjs';
import {decodeScene} from '../scene-decode.mjs';
import {StagedResourceLoader} from '../resource-loader.mjs';
import {ResourceBudget} from '../resource-budget.mjs';
import {indexScene} from '../scene-geometry.mjs';
import {SceneTravel,estimateTravel} from '../scene-travel.mjs';

const encode=text=>new TextEncoder().encode(text).buffer;
const size=12288;
function fixture() {
  const map={
    mapId:5,spawn:{x:256,y:2048},clampCameraBounds:false,
    decorAssets:{spark:[{w:1,h:1,texture:'small'},{offX:-2048,w:40,h:32,texture:'long'}]},
    decor:Array.from({length:size},(_,i)=>({x:i%128*48,y:Math.floor(i/128)*48,asset:'spark',depth:i})),
    groundImages:[],visualChunks:[],
  };
  map.decor[1].dynamic=true;
  map.decor[2]={asset:'spark',x:2100,y:2048,frameMs:40};
  map.decor[3].frameIndex=1;
  map.decor[4].x=2**45;
  for (let i=0;i<144;i++) {
    const box={x:i*256-1024,y:1920,w:480,h:256};
    map.groundImages.push({...box,texture:'sheet'+i});
    map.visualChunks.push({...box,key:'part'+i});
  }
  return map;
}

function install(t,Worker) {
  const old=Object.getOwnPropertyDescriptor(globalThis,'Worker');
  Object.defineProperty(globalThis,'Worker',{configurable:true,value:Worker});
  t.after(()=>{
    if (old) Object.defineProperty(globalThis,'Worker',old);
    else delete globalThis.Worker;
  });
}

// Exercise the browser module, including transfer lists and structured
// clone identities, in a real isolated thread during the Node suite.
function threads(t) {
  const counts={created:0,terminated:0};
  install(t,class {
    constructor(url,{type}) {
      assert.equal(type,'module');
      counts.created++;
      this.thread=new NodeWorker(`
        const {parentPort,workerData}=require('node:worker_threads');
        globalThis.self=globalThis;
        globalThis.postMessage=(value,transfer)=>parentPort.postMessage(value,transfer);
        import(workerData).then(()=>parentPort.on('message',data=>self.onmessage({data})));
      `,{eval:true,workerData:url.href});
      this.thread.on('message',data=>this.onmessage({data}));
      this.thread.on('error',e=>this.onerror(e));
    }
    postMessage(data,transfer) { this.thread.postMessage(data,transfer); }
    terminate() { counts.terminated++; void this.thread.terminate(); }
  });
  return counts;
}

test('off-thread indexing preserves lazy identities, order, animation reach, shared items and large coordinates',async t=>{
  const counts=threads(t);
  const map=fixture(), bytes=encode(JSON.stringify(map));
  const {scene,geometry:g}=await decodeScene(bytes);
  assert.deepEqual(counts,{created:1,terminated:1});
  assert.ok(bytes.byteLength>512*1024);
  assert.equal(g.scene,scene);
  const original=await prepareScene(map);
  const grid=g.decorGrid;
  assert.equal(grid.count,size);
  assert.equal(estimateTravel(5,scene),undefined);
  await SpriteView.prepareLanding({clientWidth:480,clientHeight:270},g);
  const local=grid.query(64,1940,448,2156);
  assert.equal(local,grid.last[0].items);
  assert.ok(local.some(e=>e.decor.dynamic));
  assert.ok(local.some(e=>e.decor.frameMs===40));
  assert.ok(grid.pages.chunks.some(Array.isArray));
  assert.ok(grid.pages.chunks.some(c=>c instanceof Uint8Array));
  assert.equal(local[0].frames,scene.decorAssets.spark);
  for (const rect of [[64,1940,448,2156],[-3000,-20,0,60],[2**45,0,2**45+2,33]]) {
    for (const key of ['decorGrid','groundGrid','chunkGrid'])
      assert.deepEqual(g[key].query(...rect),original[key].query(...rect));
  }
  for (const camera of [null,{yaw:38,pitch:45}]) {
    const opts={width:960,height:540,camera};
    assert.deepEqual(arrivalPlan(g,opts),arrivalPlan(original,opts));
  }
  assert.equal(local[0].decor,scene.decor[1]);
  assert.equal(grid.items,scene.decor);
  assert.equal(grid.pages,null);
  assert.deepEqual(scene,map);
  assert.equal(g.preparedDecor.length,map.decor.length);
  scene.decor=[map.decor[0]];
  assert.equal((await prepareScene(scene)).decorGrid.count,1);
});

test('cold pages preserve negative zero and overflow, and a boot map can rebuild incrementally',async t=>{
  threads(t);
  const text=JSON.stringify(fixture()).replace('"depth":1,','"depth":-0,').replace('"depth":5}','"depth":1e999}');
  const {scene,geometry}=await decodeScene(encode(text));
  const grid=geometry.decorGrid;
  assert.ok(Object.is(grid.at(1).decor.depth,-0));
  assert.equal(grid.at(5).decor.depth,Infinity);
  const identity=grid.at(12).decor;
  let pauses=0;
  const again=await prepareScene(scene,{budgetMs:0,pause:()=>{pauses++;}});
  assert.ok(pauses>size/256);
  assert.equal(again.decorGrid.at(12).decor,identity);
  assert.equal(scene.decor[12],identity);
});

test('missing frames are compacted by the same rules and camera bounds survive the handoff',async t=>{
  threads(t);
  const map=fixture();
  map.decor[10].asset='missing';
  map.decor[11].frameIndex=12;
  delete map.clampCameraBounds;
  const {geometry:g}=await decodeScene(encode(JSON.stringify(map)));
  const normal=await prepareScene(map);
  assert.deepEqual(g.cameraBounds,normal.cameraBounds);
  assert.equal(g.decorGrid.count,size-2);
  assert.equal(g.decorGrid.at(10).decor.depth,12);
  assert.deepEqual(g.decorGrid.query(0,0,760,640),normal.decorGrid.query(0,0,760,640));
});

test('landing preparation publishes no partial query on cancellation, and changing the viewport recomputes it',async t=>{
  threads(t);
  const {geometry:g}=await decodeScene(encode(JSON.stringify(fixture())));
  const ctrl=new AbortController();
  const grid=g.decorGrid;
  await assert.rejects(grid.query(0,0,1000,2000,false,{
    budgetMs:0,signal:ctrl.signal,pause:()=>ctrl.abort(),
  }),{name:'AbortError'});
  assert.equal(grid.last[0],undefined);
  await SpriteView.prepareLanding({clientWidth:640,clientHeight:360},g);
  const saved=grid.last[0].items;
  assert.notEqual(grid.query(2030,2900,2940,3700),saved);
  assert.equal(grid.count,size);
});

test('worker failure reuses the original response while oversized speculative reads stay cache-only',async t=>{
  let started=0,stopped=0;
  install(t,class {
    constructor(){started++;}
    postMessage(){queueMicrotask(()=>this.onerror({}));}
    terminate(){stopped++;}
  });
  const raw=encode(JSON.stringify(fixture()));
  const fallback=await decodeScene(raw);
  assert.equal(fallback.scene.mapId,5);
  assert.equal(fallback.geometry,undefined);
  const loader=new StagedResourceLoader();
  const calls=[];
  loader.release={sizeOf:p=>p.endsWith('.json')?raw.byteLength:1024,
    read:async p=>{calls.push(p);return raw;},
    warmPrefix:async p=>{calls.push('warm'+p);return 0;}};
  const preview=await loader.previewMapBundle(5,{cacheOnly:()=>calls.push('cached')});
  assert.equal(preview,null);
  assert.deepEqual(calls,['/maps/5/scene.json','cached','warm/maps/5/map.bin']);
  assert.equal(started,2);
  assert.equal(stopped,2);
  assert.ok(raw.byteLength>512*1024);
});

test('aborting a map load terminates the worker exactly once and rejects late results without a retry',async t=>{
  let ready,stopped=0,reads=0;
  const started=new Promise(resolve=>ready=resolve);
  install(t,class {
    postMessage() { ready(this); }
    terminate(){stopped++;}
  });
  const loader=new StagedResourceLoader({fetcher:async()=>{reads++;return new Response(JSON.stringify(fixture()));}});
  const ctrl=new AbortController();
  const loading=loader.loadMapBundle(5,false,()=>assert.fail('late callback'),{signal:ctrl.signal});
  const worker=await started;
  ctrl.abort();
  worker.onmessage({data:{scene:{},index:{}}});
  await assert.rejects(loading,{name:'AbortError'});
  assert.deepEqual([stopped,reads,loader.retries],[1,1,0]);
});

test('the fast path requires sustained headroom and never applies to a speculative load',async t=>{
  const counts=threads(t);
  const budget=new ResourceBudget();
  const good={continuous:true,gap:16,cpu:1,decode:.2,gpu:4};
  for (let i=0;i<11;i++) budget.sample(good);
  assert.equal(budget.lightLoad,false);
  budget.sample(good);
  assert.equal(budget.lightLoad,true);
  const raw=encode(JSON.stringify(fixture()));
  assert.equal((await decodeScene(raw,{lightLoad:budget.lightLoad})).geometry,undefined);
  assert.equal(counts.created,0);
  const g=await decodeScene(raw,{workerOnly:true,lightLoad:true});
  assert.equal(g.geometry.scene,g.scene);
  budget.sample({...good,decode:3});
  assert.equal(budget.lightLoad,false);
  budget.reset();
  assert.equal(budget.lightLoad,false);
  assert.equal((await decodeScene(encode('{"mapId":1}'))).scene.mapId,1);
  assert.equal(counts.created,1);
});

test('boot, verified preview and direct requests deliver the same scene and geometry to their callback',async t=>{
  const counts=threads(t);
  const data=encode(JSON.stringify(fixture()));
  const read=p=>p.endsWith('.json')?data:new ArrayBuffer(4);
  const loader=new StagedResourceLoader({fetcher:async p=>new Response(read(p))});
  const onScene=(scene,geometry)=>{
    assert.equal(geometry.scene,scene);
    assert.equal(geometry.decorGrid.count,size);
    return geometry;
  };
  const boot=await loader.loadBootBundle({onScene});
  assert.equal(boot.scene,boot.geometry.scene);
  loader.release={sizeOf:p=>read(p).byteLength,read:async p=>read(p)};
  const preview=await loader.previewMapBundle(5,{onScene});
  assert.equal(preview.scene,preview.geometry.scene);
  const direct=await loader.loadMapBundle(5,false,onScene);
  assert.equal(direct.scene,direct.geometry.scene);
  assert.deepEqual(counts,{created:3,terminated:3});
  await assert.rejects(loader.loadMapBundle(7,false,()=>assert.fail('mismatched map')),/地图编号/);
  assert.equal(counts.terminated,4);
});

test('malformed large JSON and strict UTF-8 failures cannot be activated',async t=>{
  const counts=threads(t);
  const raw=encode('{"bad":"'+' '.repeat(300000)+'"}');
  new Uint8Array(raw)[12]=255;
  await assert.rejects(decodeScene(raw),TypeError);
  await assert.rejects(decodeScene(raw.slice(0,-1),{strict:false}),SyntaxError);
  assert.deepEqual(counts,{created:2,terminated:2});
});

test('a verified worker can finish after the network deadline, but the next fetch still has only 32 ms',async t=>{
  const tick=()=>new Promise(resolve=>setImmediate(resolve));
  t.mock.timers.enable({apis:['setTimeout']});
  const raw=encode(JSON.stringify(fixture()));
  let pending,slowMap=false,reads=0;
  install(t,class {
    postMessage() { pending=this; }
    terminate() { this.stopped=true; }
  });
  const loader=new StagedResourceLoader();
  loader.release={
    sizeOf:p=>p.endsWith('.json')?raw.byteLength:16,
    read:async p=>{
      if (p.endsWith('.json')) { reads++; return raw; }
      if (slowMap) return new Promise(()=>{});
      return new ArrayBuffer(16);
    },
  };
  const travel=new SceneTravel((id,opts)=>loader.previewMapBundle(id,opts),{budget:new ResourceBudget()});
  const finish=()=>{
    const scene={mapId:5,decor:[]};
    pending.onmessage({data:{scene,index:indexScene(scene,[])}});
  };
  for (const mode of ['ready','stalled','network','abort']) {
    slowMap=mode==='network';
    assert.equal(travel.hint(5),true);
    await tick();
    const ctrl=new AbortController();
    const load=travel.take(5,{waitMs:32,indexMs:250,signal:ctrl.signal});
    t.mock.timers.tick(80);
    await tick();
    assert.ok(!pending.stopped);
    if (mode==='abort') {
      ctrl.abort();
      await assert.rejects(load,{name:'AbortError'});
      assert.ok(pending.stopped);
      continue;
    }
    if (mode==='stalled') t.mock.timers.tick(171);
    else finish();
    await tick();
    if (slowMap) t.mock.timers.tick(33);
    assert.equal((await load)?.scene.mapId,mode==='ready'?5:undefined);
    assert.ok(pending.stopped);
  }
  assert.equal(reads,4);
  assert.equal(travel.stats.joined,1);
});
