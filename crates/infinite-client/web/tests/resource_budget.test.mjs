import test from 'node:test';
import assert from 'node:assert/strict';
import {ResourceBudget} from '../resource-budget.mjs';
import {SceneTravel,estimateTravel,primeArrival} from '../scene-travel.mjs';
import {SpriteView,prepareScene} from '../renderer.mjs';
import {stage} from '../staging.mjs';
import {makeWebGL2Mock} from './webgl-mock.mjs';

const frame={continuous:true,gap:1000/60,cpu:3};
const busy={...frame,cpu:12,decode:3};
const turn=()=>new Promise(resolve=>setImmediate(resolve));

test('CPU, packet decode, GPU and late frames back off immediately and recover gradually',()=>{
  for (const pressure of [busy,{...frame,gpu:15},{...frame,gap:34},{...frame,cpu:NaN}]) {
    const budget=new ResourceBudget();
    for (let i=0;i<6;i++) budget.sample(frame);
    assert.equal(budget.sliceMs,5);
    budget.sample({...frame,cpu:12});
    assert.ok(budget.sliceMs>0 && budget.sliceMs<2);
    budget.sample(pressure);
    budget.sample(pressure);
    assert.equal(budget.sliceMs,0);
    assert.equal(budget.snapshot().pauses,1);
    for (const ms of [0,0,1,2,3,4,5,5]) {
      budget.sample(frame);
      assert.equal(budget.sliceMs,ms);
    }
    budget.sample({...frame,continuous:false});
    assert.equal(budget.sliceMs,0);
    budget.sample({...frame,gap:0});
    assert.equal(budget.sliceMs,2);
  }
});

test('a foreground freeze or costly startup cannot restart preview work on the stalled frame',()=>{
  for (const event of [{gap:501},{gap:3000},{gap:0,cpu:14},{gap:0,gpuBusy:true}]) {
    const budget=new ResourceBudget(()=>0);
    budget.sample({...frame,...event});
    assert.equal(budget.preview().remaining(),0);
    for (const ms of [0,0,1,2]) {
      budget.sample(frame);
      assert.equal(budget.sliceMs,ms);
    }
  }
});

test('resource and foreground pressure pause existing previews but still allow a redirect',async()=>{
  const budget=new ResourceBudget(()=>0);
  for (const blocker of [{resourcePressure:'memory'},{resourcePressure:'assets'},
      {foreground:true},{networkBusy:true}]) {
    budget.sample(frame);
    const asset=budget.preview(), destination=budget.preview();
    assert.ok(asset.remaining()>0);
    budget.sample({...frame,...blocker});
    assert.equal(asset.remaining(),0);
    const pending=asset.wait(), demanded=destination.wait();
    destination.promote();
    await demanded;
    assert.equal(budget.waiters.size,1);
    budget.sample(frame);
    await pending;
    assert.equal(budget.waiters.size,0);
  }
});

test('fast refresh narrows slices, a single miss does not grant time, moving back to 60 Hz recovers',()=>{
  const budget=new ResourceBudget();
  for (let i=0;i<24;i++) budget.sample({...frame,gap:1000/120});
  assert.ok(budget.frameMs<9 && budget.sliceMs<2.5);
  budget.sample(frame);
  assert.ok(budget.frameMs<9 && !budget.sliceMs);
  for (let i=0;i<16;i++) budget.sample(frame);
  assert.equal(budget.frameMs,1000/60);
  assert.equal(budget.sliceMs,5);
});

test('consecutive stages and different jobs share time until the next real draw',async()=>{
  let clock=0, steps=0;
  const budget=new ResourceBudget(()=>clock);
  const first=budget.preview(), second=budget.preview();
  function* work(n) {
    while (n--) { clock++; steps++; yield; }
    return steps;
  }
  budget.sample(frame); // 3 ms
  await stage(work(1),{task:first});
  const pending=stage(work(3),{task:second});
  await turn();
  assert.equal(steps,3);
  assert.equal(budget.snapshot().waiting,1);
  budget.sample(frame);
  assert.equal(await pending,4);
  assert.equal(budget.snapshot().waiting,0);
  clock+=20; // Late callback must not use last frame's unspent time.
  const ctrl=new AbortController();
  const stale=stage(work(1),{signal:ctrl.signal,task:first});
  assert.equal(steps,4);
  ctrl.abort();
  await assert.rejects(stale,{name:'AbortError'});
  assert.equal(budget.snapshot().waiting,0);
});

test('a redirect can finish paused work without a new frame, without waking other previews',async()=>{
  const budget=new ResourceBudget(()=>0);
  const other=budget.preview(), ctrl=new AbortController();
  let starts=0;
  const travel=new SceneTravel(async (id,{signal,task})=>{
    starts++;
    budget.sample(busy);
    await task.wait(signal);
    return {id};
  },{budget});
  travel.hint(7);
  await turn();
  const extra=other.wait(ctrl.signal);
  assert.equal(budget.snapshot().waiting,2);
  assert.deepEqual(await travel.take(7,{waitMs:32}),{id:7});
  assert.equal(budget.snapshot().promotions,1);
  assert.equal(budget.snapshot().waiting,1);
  ctrl.abort();
  await assert.rejects(extra,{name:'AbortError'});
  travel.hint(8);
  await turn();
  travel.reset();
  await turn();
  assert.equal(starts,1);
  assert.equal(budget.snapshot().waiting,0);
  assert.equal(travel.stats.failed,0);
});

test('automatic hints use target size and headroom, explicit intent and tiny remote maps remain valid',async()=>{
  const budget=new ResourceBudget(()=>0);
  const scene={mapId:1,portals:[{x:450,y:0,targetMapId:2}]};
  const approach=(bytes,x=450)=>{
    const t=new SceneTravel(id=>({id}),{budget,estimate:()=>bytes});
    const map={...scene,portals:[{...scene.portals[0],x}]};
    t.update(map,{x:0,y:0},0);
    t.update(map,{x:20,y:0},100);
    return t;
  };
  const local=estimateTravel(2,{mapId:2});
  assert.equal(local,0);
  assert.notEqual(estimateTravel(2,{mapId:2,visualChunks:[{}]}),0);
  const tiny=estimateTravel(2,scene,{sizeOf:()=>512});
  assert.equal(tiny,1024);
  const small=approach(local,120);
  assert.ok(!small.job && !approach(tiny).job);
  assert.equal((await approach(tiny,120).take(2)).id,2);
  assert.equal((await approach(3*1024*1024).take(2)).id,2);
  assert.ok(!approach(4*1024*1024,700).job);
  small.hint(2);
  assert.equal((await small.take(2)).id,2);
  for (let i=0;i<4;i++) budget.sample(frame);
  assert.ok(!approach(512*1024).job);
  budget.sample({...frame,cpu:12});
  assert.equal((await approach(512*1024).take(2)).id,2);
  budget.sample(busy);
  assert.ok(!approach(4*1024*1024,120).job);
});

test('only one bounded landing image is decoded, transferred on match or closed on retirement',async t=>{
  const name='/near.png', reads=[], warmed=[];
  const release={
    sizeOf:()=>64,
    warm:path=>warmed.push(path),
    read:async path=>{
      reads.push(path);
      const bytes=new ArrayBuffer(64), h=new DataView(bytes);
      [0x89504e47,0x0d0a1a0a,13,0x49484452,512,512].forEach((v,i)=>h.setUint32(i*4,v));
      return bytes;
    }
  };
  const scene={spawn:{x:0,y:0},groundImages:[name,'/second.png'].map(texture=>
    ({x:-10,y:-10,w:20,h:20,texture}))};
  const geometry=await prepareScene(scene);
  const view=new SpriteView(makeWebGL2Mock(300,300).canvas,{},null,{
    readAsset:async()=>new ArrayBuffer(0)
  });
  const original=globalThis.createImageBitmap;
  const closed=[];
  let decoded=0;
  globalThis.createImageBitmap=async()=>{
    const id=++decoded;
    return {width:512,height:512,close:()=>closed.push(id)};
  };
  t.after(()=>{
    if (original) globalThis.createImageBitmap=original;
    else delete globalThis.createImageBitmap;
  });
  const preview=()=>{
    const ctrl=new AbortController();
    primeArrival(view,geometry,{release,signal:ctrl.signal,task:view.resourceBudget.preview()});
    return ctrl;
  };
  const old=preview();
  await turn();
  assert.deepEqual(reads,[name]);
  assert.deepEqual(warmed,['/second.png']);
  assert.equal(view.cache.textures.has(name),false);
  old.abort();
  assert.deepEqual(closed,[1]);
  preview();
  await turn();
  view.switchScene(scene,{geometry});
  assert.deepEqual(closed,[1,2]);
  assert.ok(view.cache.textures.get(name).texture);
  assert.equal(view.cache.frameUploadedBytes,1024*1024);
  view.switchScene({});
});

test('invalid, oversized or late images cannot enter a replacement scene',async t=>{
  const original=globalThis.createImageBitmap;
  t.after(()=>{
    if (original) globalThis.createImageBitmap=original;
    else delete globalThis.createImageBitmap;
  });
  let calls=0, closed=0;
  const delayed=Promise.withResolvers();
  globalThis.createImageBitmap=()=>{calls++;return delayed.promise;};
  const geometry=await prepareScene({spawn:{x:0,y:0},groundImages:[
    {x:0,y:0,w:10,h:10,texture:'test.png'}]});
  const view=new SpriteView(makeWebGL2Mock(300,300).canvas,{},null,{readAsset:async()=>{}});
  const data=new ArrayBuffer(48), h=new DataView(data);
  const release={sizeOf:()=>48,read:async()=>data};
  const preview=()=>primeArrival(view,geometry,{release,task:view.resourceBudget.preview()});
  preview();
  await turn();
  [0x89504e47,0x0d0a1a0a,13,0x49484452,512,9000].forEach((v,i)=>h.setUint32(i*4,v));
  preview();
  await turn();
  assert.equal(calls,0);
  h.setUint32(20,512);
  preview();
  await turn();
  assert.equal(calls,1);
  view.switchScene({});
  delayed.resolve({width:512,height:512,close:()=>closed++});
  await turn();
  assert.equal(closed,1);
  assert.equal(view.cache.textures.has('test.png'),false);
});

test('a paused 3D preview releases its waiter on disposal and promotes only the matching landing',async()=>{
  const view=new SpriteView(makeWebGL2Mock(300,300).canvas,{});
  const calls=[];
  view.setWorldRenderer({canvas:{},render(){},camera:{yaw:0,pitch:30},
    loadChunk:key=>'live-'+key,previewChunk:(_,key)=>{calls.push(key);return key;}});
  const scene={spawn:{x:0,y:0},visualChunks:[{key:'home',x:-10,y:-10,w:20,h:20}]};
  const geometry=await prepareScene(scene);
  const budget=view.resourceBudget;
  budget.sample(busy);
  const task=budget.preview(), ctrl=new AbortController();
  view.primeScene(geometry,{keepWorldRenderer:true,task,signal:ctrl.signal});
  await turn();
  assert.equal(budget.snapshot().waiting,1);
  ctrl.abort();
  assert.equal(budget.snapshot().waiting,0);
  const next=budget.preview();
  view.primeScene(geometry,{keepWorldRenderer:true,task:next});
  await turn();
  assert.deepEqual(calls,[]);
  next.promote();
  view.switchScene(scene,{keepWorldRenderer:true,geometry});
  await turn();
  assert.deepEqual(calls,['home']);
  assert.equal(view.chunkCache.get('home'),'home');
});

test('persistent CPU pressure defers optional work through brief recoveries, independently of frame cadence',()=>{
  const b=new ResourceBudget(()=>0);
  const sample=(n,f)=>{for(let i=0;i<n;i++)b.sample({...frame,...f});};
  sample(12,{gap:34,gpu:16});
  assert.equal(b.cpuLimited,false);
  sample(3,busy);
  assert.equal(b.cpuLimited,false);
  sample(1,frame);
  sample(4,busy);
  assert.equal(b.snapshot().cpuLimited,true);
  sample(7,frame);
  assert.equal(b.preview().remaining(),0);
  sample(1,frame);
  assert.equal(b.cpuLimited,false);
  assert.ok(b.preview().remaining()>0);
  sample(6,busy);
  sample(32,{cpu:12});
  assert.equal(b.cpuLimited,false);
  assert.ok(b.preview().remaining()>0);
  sample(6,busy);
  sample(1,{continuous:false});
  assert.equal(b.cpuLimited,false);
  assert.equal(b.delayed(450),false);
  sample(1,{cpu:411});
  assert.equal(b.delayed(450),false);
  sample(1,{cpu:22});
  assert.equal(b.delayed(450),true);
  b.reset();
  assert.equal(b.delayed(450),false);
});
