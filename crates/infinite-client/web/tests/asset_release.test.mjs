import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import { publish, stagePage } from '../../examples/publish-assets.mjs';
import { BoundedTextureCache } from '../texture-cache.mjs';
import { SoundScheduler } from '../audio.mjs';
import { AssetCache } from '../asset-cache.mjs';
import { ResourceBudget } from '../resource-budget.mjs';
import { estimateTravel } from '../scene-travel.mjs';
import { AssetRelease } from '../asset-release.mjs';
import { BLOCK, blockPath, validateManifest } from '../asset-format.mjs';
import { StagedResourceLoader } from '../resource-loader.mjs';

function setup(t) {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'asset-test-'));
  t.after(() => fs.rmSync(temp,{recursive:true, force:true}));
  const src = path.join(temp,'input'), dest = path.join(temp,'output');
  const put = (name, bytes) => {
    fs.mkdirSync(path.dirname(path.join(src,name)),{recursive:true});
    fs.writeFileSync(path.join(src,name), bytes);
  };
  put('scene.json', '{"mapId":1}');
  put('client.wasm', Buffer.from([0,97,115,109,1,0,0,0]));
  put('map.bin','collision');
  put('maps/2/scene.json','{"mapId":2}');
  put('maps/2/map.bin','second');
  const build = () => publish(src,dest,'https://assets.example.org');
  const calls = [];
  const fetcher = async (url,options) => {
    assert.equal(options.credentials,'omit');
    assert.equal(options.referrerPolicy,'no-referrer');
    const u = new URL(url);
    assert.equal(u.origin,'https://assets.example.org');
    assert.match(u.pathname,/^\/assets\/(?:releases\/[a-f0-9]{64}\.json|blocks\/[a-f0-9]{2}\/[a-f0-9]{64}\.bin)$/);
    assert.equal(u.search,'');
    calls.push(u.pathname);
    const file = path.join(dest,u.pathname.slice(8));
    return fs.existsSync(file) ? new Response(fs.readFileSync(file)) : new Response(null,{status:404});
  };
  const cache = new AssetCache();
  const options = {cache, fetcher, baseBackoffMs:0, maxRetries:0};
  const open = (pin,opts={}) => AssetRelease.open(pin.url,{...options,...opts});
  const loader = pin => new StagedResourceLoader({assetPin:pin.url,fetcher,assetCache:cache,maxRetries:0});
  return {src,dest,put,build,calls,fetcher,cache,open,loader};
}

test('pinned boot, map cutover, no optional downloads, same release offline', async t => {
  const {put,build,calls,loader} = setup(t);
  put('mesh.glb','optional');
  const pin = build(), a = loader(pin);
  const boot = await a.loadBootBundle();
  assert.equal(boot.scene.mapId,1);
  await WebAssembly.compile(boot.wasmBuffer);
  assert.equal(calls.length,4);
  assert.equal((await a.loadMapBundle(2)).scene.mapId,2);
  assert.equal(calls.length,6);
  await assert.rejects(a.loadMapBundle(3,true),{status:404});
  assert.equal(calls.length,6);
  const b = loader(pin);
  b.fetcher = async () => { throw Error('offline'); };
  await b.loadBootBundle();
  await b.loadMapBundle(2);
  assert.equal(b.snapshot().assets.networkBytes,0);
  assert.equal(b.snapshot().assets.hits,6);
  assert.deepEqual(await b.preloadOptionalUrls(['mesh.glb']),[null]);
  assert.equal(b.degradedOptional.length,1);
});

test('paired cold requests seed opposite public blocks, assemble in order and keep tails intact', async t => {
  const {put,build,open}=setup(t);
  const blocks=[1,2,3,4].map(n=>Buffer.alloc(BLOCK,n));
  const body=Buffer.concat([...blocks,Buffer.alloc(777,5)]);
  put('crowd.glb',body);
  put('copies.glb',Buffer.concat([blocks[0],blocks[0]]));
  const pin=build();
  for (const lane of [2,3]) {
    const calls=[];
    const delivery={attach(){},stripe:()=>lane,request(id,size,partial,route){calls.push([id,route])}};
    const r=await open(pin,{cache:new AssetCache(),delivery});
    assert.deepEqual(Buffer.from(await r.read('crowd.glb')),body);
    const ids=r.files['/crowd.glb'].blocks;
    assert.deepEqual(calls.map(([id])=>ids.indexOf(id)),lane===2?[2,3,0,1,4]:[3,2,1,0,4]);
    assert.deepEqual(calls.map(([,route])=>route),['probe','peer','origin','peer',undefined]);
    assert.equal(r.snapshot().networkBytes>=body.length,true);
    assert.equal(r.assembling,0);
  }
  const calls=[];
  const delivery={attach(){},stripe:()=>3,request(id,size,partial,route){calls.push(route)}};
  const r=await open(pin,{cache:new AssetCache(),delivery});
  await r.read('copies.glb');
  assert.deepEqual(calls,[undefined]);
});

test('consent or rate changes resume ordinary loading without requesting the seed twice', async t => {
  const {put,build,open}=setup(t);
  const bytes=Buffer.concat([1,2,3,4].map(n=>Buffer.alloc(BLOCK,n)));
  put('crowd.glb',bytes);
  const routes=[];
  const delivery={attach(){},stripe:()=>routes.length?null:3,
    request(id,size,partial,route){routes.push(route)}};
  const r=await open(build(),{delivery});
  assert.deepEqual(Buffer.from(await r.read('crowd.glb')),bytes);
  assert.deepEqual(routes,['probe',undefined,undefined,undefined]);
  assert.equal(r.snapshot().hits,0);
  assert.equal(r.assembling,0);
});

test('one edited byte transfers one block, renamed assets reuse bytes, old tabs stay pinned', async t => {
  const {src,put,build,calls,open} = setup(t);
  const a = Buffer.concat([Buffer.alloc(BLOCK,1),Buffer.alloc(BLOCK,2),Buffer.alloc(17,3)]);
  put('tree.glb',a);
  const first = build();
  assert.equal(build().version,first.version);
  assert.equal(build().written,0);
  const old = await open(first);
  assert.deepEqual(Buffer.from(await old.read('tree.glb')),a);
  const b = Buffer.from(a);
  b[BLOCK+7]++;
  fs.renameSync(path.join(src,'tree.glb'),path.join(src,'树.glb'));
  put('树.glb',b);
  const second = build();
  assert.notEqual(second.version,first.version);
  assert.equal(second.written,BLOCK);
  calls.length = 0;
  const current = await open(second);
  assert.deepEqual(Buffer.from(await current.read('./树.glb')),b);
  assert.equal(calls.length,2);
  assert.deepEqual(Buffer.from(await old.read('/tree.glb')),a);
  assert.equal(calls.length,2);
  await assert.rejects(current.read('tree.glb'),{status:404});
});

test('interrupted download resumes verified blocks after reopening the release', async t => {
  const {put,build,open,fetcher,calls} = setup(t);
  const model = Buffer.concat([Buffer.alloc(BLOCK,4),Buffer.alloc(BLOCK,5),Buffer.alloc(11,6)]);
  put('bridge.glb',model);
  const pin = build();
  const a = await open(pin,{concurrency:1,fetcher:async (...args) => {
    if (calls.length === 3) throw Error('disconnected');
    return fetcher(...args);
  }});
  await assert.rejects(a.read('/bridge.glb'),/disconnected/);
  calls.length = 0;
  const b = await open(pin);
  assert.deepEqual(Buffer.from(await b.read('bridge.glb')),model);
  assert.equal(b.snapshot().networkBytes,11);
  assert.equal(calls.length,1);
});

test('repair damaged cache, retry wrong server bytes and reject truncation or oversized data', async t => {
  const {open,build,calls,cache,fetcher} = setup(t);
  let corrupt = false;
  const release = await open(build(),{maxRetries:1,fetcher:async (...args)=>{
    if (corrupt) { corrupt=false; return new Response('bad-bytes'); }
    return fetcher(...args);
  }});
  const id = release.files['/map.bin'].blocks[0];
  await cache.put(id,new Uint8Array(9));
  corrupt=true;
  assert.equal(Buffer.from(await release.read('map.bin')).toString(),'collision');
  assert.equal(calls.length,2);
  const stats=release.snapshot();
  assert.equal(stats.repaired,1);
  assert.equal(stats.corrupt,2);
  assert.equal(stats.retries,1);
  for (const body of ['short','too many bytes']) {
    const bad = await open(build(),{fetcher:async()=>new Response(body)});
    await assert.rejects(bad.read('maps/2/map.bin'));
    assert.equal(await cache.get(bad.files['/maps/2/map.bin'].blocks[0]),undefined);
  }
});

test('textures and sound use the preloaded blocks when the asset link drops', async t => {
  const {put,build,open,calls} = setup(t);
  put('actor.webp','pixels');
  put('walk.ogg','sound');
  const pin = build();
  await (await open(pin)).prefetch(['actor.webp','walk.ogg']);
  assert.equal(calls.length,3);
  const offline = await open(pin,{fetcher:async()=>{throw Error('offline')}});
  const readAsset = offline.read.bind(offline);
  const saved = Object.getOwnPropertyDescriptor(globalThis,'createImageBitmap');
  t.after(()=>saved ? Object.defineProperty(globalThis,'createImageBitmap',saved) : delete globalThis.createImageBitmap);
  globalThis.createImageBitmap = blob => blob.text();
  const images = new BoundedTextureCache({readAsset, uploadTexture(){}, deleteTexture(){}});
  assert.equal(await images.fetchBitmap('/actor.webp'),'pixels');
  const sound = new SoundScheduler({soundManifest:{walk:'/walk.ogg'},fetchArrayBuffer:readAsset});
  sound.ctx = {decodeAudioData:async data=>new TextDecoder().decode(data)};
  assert.equal(await sound.preload(),1);
  assert.equal(sound.buffers.get('walk'),'sound');
  assert.equal(offline.snapshot().networkBytes,0);
});

test('same-hash demand shares an in-flight block but delivers independent buffers', async t => {
  const {put,build,open,calls} = setup(t);
  put('sound.ogg','same');
  put('sprite.png','same');
  const rel = await open(build());
  const [a,b] = await Promise.all([rel.read('sound.ogg'),rel.read('sprite.png')]);
  assert.notEqual(a,b);
  assert.deepEqual(a,b);
  assert.equal(rel.snapshot().coalesced,1);
  assert.equal(calls.length,2);
  const stop = new AbortController();
  stop.abort();
  await assert.rejects(rel.read('sound.ogg',{signal:stop.signal}),{name:'AbortError'});
});

test('background hints yield to foreground and retire when a scene changes', async t => {
  const {put,build,open,calls,fetcher} = setup(t);
  put('one.glb','first');
  put('two.glb','second model');
  const gate = Promise.withResolvers(), started = Promise.withResolvers();
  const release = await open(build(),{concurrency:1,fetcher:async (...args)=>{
    if (calls.length === 1) { started.resolve(); await gate.promise; }
    return fetcher(...args);
  }});
  await release.prefetch(['one.glb'],{saveData:true});
  await release.prefetch(['two.glb'],{effectiveType:'slow-2g'});
  assert.equal(calls.length,1);
  const warm = release.prefetch(['one.glb','two.glb']);
  await started.promise;
  const read = release.read('map.bin');
  await release.prefetch([]);
  gate.resolve();
  await Promise.all([warm,read]);
  assert.equal(calls.length,3);
  assert.ok(calls.at(-1).endsWith(blockPath(release.files['/map.bin'].blocks[0])));
  await release.read('one.glb');
  assert.equal(calls.length,3);
});

test('generated page pins exactly one version and does not overwrite an existing page', t => {
  const {src,build} = setup(t);
  const pin = build();
  const template = new URL('../index.html',import.meta.url);
  const page = path.join(src,'..','new.html');
  stagePage(template,page,pin);
  const html = fs.readFileSync(page,'utf8');
  assert.equal(html.split(pin.tag).length,2);
  assert.throws(()=>stagePage(template,page,pin),{code:'EEXIST'});
  assert.throws(()=>stagePage(page,page+'.next',pin),/one asset marker/);
});

test('speculative downloads cannot displace a small boot set under cache pressure', async t => {
  const {put,build,fetcher} = setup(t);
  for (let i=0;i<10;i++) put(i+'.glb',Buffer.alloc(1024,i));
  const pin = build();
  const cache = new AssetCache(4096);
  const opts = {assetPin:pin.url,assetCache:cache,fetcher,maxRetries:0};
  const a = new StagedResourceLoader(opts);
  await a.loadBootBundle();
  await a.release.prefetch(Array.from({length:10},(_,i)=>i+'.glb'));
  assert.ok(cache.bytes <= 4096);
  const b = new StagedResourceLoader({...opts,fetcher:async()=>{throw Error('offline')}});
  await b.loadBootBundle();
  assert.equal(b.snapshot().assets.networkBytes,0);
  await assert.rejects(b.release.read('0.glb'),/offline/);
});

test('cache keeps most recently used data under its limit', async () => {
  const cache = new AssetCache(8);
  for (const key of ['a','b']) await cache.put(key,new Uint8Array(4));
  await cache.get('a');
  await cache.put('c',new Uint8Array(3));
  assert.equal(await cache.get('b'),undefined);
  assert.equal((await cache.get('a')).length,4);
  await cache.put('c',new Uint8Array(2));
  assert.equal(cache.bytes,6);
});

test('untrusted URLs, malformed catalogs, path escape and mismatched release fail closed', async t => {
  const {src,build,dest,open,put,calls} = setup(t);
  const pin = build();
  await assert.rejects(open({url:pin.url.replace('https:','http:')}));
  await assert.rejects(open({url:pin.url + '?key=omit'}));
  await assert.rejects(open({url:'https://example.org/latest.json'}));
  assert.equal(calls.length,0);
  await assert.rejects(open(pin,{fetcher:async()=>new Response('{}')}));
  const r = await open(pin);
  for (const bad of ['../secret','https://a.invalid/model','x?token=1','//host/x','%2f']) {
    await assert.rejects(r.read(bad));
  }
  assert.throws(()=>validateManifest({format:1,files:{...r.files,'/x':{size:44,blocks:[]}}}));
  put('accounts.txt','not public');
  assert.throws(build,/Unexpected public asset/);
  assert.throws(()=>publish(src,src));
  assert.throws(()=>publish(src,dest,'https://example.org/path'));
});

test('camera warmup uses only the first verified block and shares it with foreground reads', async t => {
  const {put,build,open,calls,fetcher} = setup(t);
  const data=Buffer.alloc(BLOCK+200,17);
  put('east.webp',data);
  const pin=build();
  const gate=Promise.withResolvers(), started=Promise.withResolvers();
  const release=await open(pin,{concurrency:2,fetcher:async (...args)=>{
    if (calls.length===1) { started.resolve(); await gate.promise; }
    return fetcher(...args);
  }});
  const stop=new AbortController();
  const warm=release.warm('east.webp',{signal:stop.signal});
  await started.promise;
  assert.equal(await release.warm('map.bin'),0);
  assert.equal(release.assembling,0);
  const foreground=release.read('east.webp');
  stop.abort();
  gate.resolve();
  await assert.rejects(warm,{name:'AbortError'});
  assert.deepEqual(Buffer.from(await foreground),data);
  assert.equal(release.counters.coalesced,1);
  assert.equal(calls.length,3);
  assert.equal(await release.warm('east.webp'),BLOCK);
  assert.equal(calls.length,3);
  assert.equal(await (await open(pin,{concurrency:1})).warm('east.webp'),0);
});

test('map prediction only consumes bounded pinned content without affecting foreground progress',async t=>{
  const {put,build,calls,loader}=setup(t);
  put('maps/3/scene.json','{"mapId":4}');
  put('maps/3/map.bin','mismatched');
  put('maps/4/scene.json','{"mapId":4,"large":"'+ 'x'.repeat(BLOCK+17)+'"}');
  put('maps/4/map.bin',Buffer.alloc(2*BLOCK,7));
  const target=loader(build());
  await target.loadBootBundle();
  const before=target.snapshot();
  const a=await target.previewMapBundle(2,{onScene:async scene=>({scene})});
  assert.equal(a.geometry.scene,a.scene);
  assert.equal(Buffer.from(a.mapBuffer).toString(),'second');
  assert.equal(target.snapshot().loadedBytes,before.loadedBytes);
  assert.equal(target.snapshot().phase,'ready');
  const at=calls.length;
  await target.loadMapBundle(2);
  assert.equal(calls.length,at);
  assert.equal(await target.previewMapBundle(3),null);
  assert.equal(calls.length,at+1);
  const start=target.release.snapshot().networkBytes;
  assert.equal(await target.previewMapBundle(4,{compact:true,onScene:()=>assert.fail('large parse')}),null);
  const bytes=target.release.snapshot().networkBytes-start;
  assert.ok(bytes>=BLOCK && bytes<=2*BLOCK);
});

test('pressure between verified blocks suspends map and prefix reads until recovery or abort',async t=>{
  const {put,build,open,calls,fetcher}=setup(t);
  const payload=Buffer.concat([Buffer.alloc(BLOCK,8),Buffer.alloc(12,9)]);
  put('pair.bin',payload);
  const pin=build();
  for (const prefix of [true,false]) {
    const budget=new ResourceBudget(()=>0);
    const ctrl=new AbortController();
    const reader=await open(pin,{cache:new AssetCache(),fetcher:async(...args)=>{
      const result=await fetcher(...args);
      if (args[0].includes('/blocks/')) budget.sample({continuous:true,gap:16,cpu:16});
      return result;
    }});
    const opts={signal:ctrl.signal,background:true,task:budget.preview()};
    const start=calls.length;
    const blocked=Promise.withResolvers();
    const wait=opts.task.wait.bind(opts.task);
    opts.task.wait=signal=>{
      const promise=wait(signal);
      if (budget.snapshot().waiting) blocked.resolve();
      return promise;
    };
    const load=prefix ? reader.warmPrefix('pair.bin',2*BLOCK,opts) : reader.read('pair.bin',opts);
    await Promise.race([load,blocked.promise]);
    assert.equal(budget.snapshot().waiting,1);
    assert.equal(calls.length,start+1);
    if (prefix) {
      ctrl.abort();
      await assert.rejects(load,{name:'AbortError'});
      assert.equal(calls.length,start+1);
    } else {
      for (let i=0;i<3;i++) budget.sample({continuous:true,gap:16,cpu:3});
      assert.deepEqual(Buffer.from(await load),payload);
      assert.equal(calls.length,start+2);
    }
    assert.equal(reader.assembling,0);
    assert.equal(budget.snapshot().waiting,0);
  }
});

test('paused preload lists retire on scene change and never stall a foreground read',async t=>{
  const {open,build,calls}=setup(t);
  const release=await open(build());
  const budget=new ResourceBudget();
  budget.sample({continuous:true,gap:16,cpu:16});
  const before=calls.length;
  const old=release.prefetch(['map.bin'],{},budget);
  assert.equal(budget.snapshot().waiting,1);
  assert.equal(Buffer.from(await release.read('maps/2/map.bin')).toString(),'second');
  await release.prefetch([]);
  await old;
  assert.equal(budget.snapshot().waiting,0);
  assert.equal(calls.length,before+1);
  assert.equal(release.snapshot().preloadFailures,0);
});

test('background reads reserve the final slot and stop requesting new blocks after cancellation',async t=>{
  const {put,build,open,calls,fetcher}=setup(t);
  put('map2.bin',Buffer.concat([Buffer.alloc(BLOCK,8),Buffer.alloc(BLOCK,9)]));
  const pin=build();
  const single=await open(pin,{concurrency:1});
  const count=calls.length;
  await assert.rejects(single.read('map2.bin',{background:true}),/slot/);
  assert.equal(calls.length,count);
  assert.equal(single.assembling,0);
  const request=new AbortController();
  const reader=await open(pin,{concurrency:2,fetcher:async(...args)=>{
    const v=await fetcher(...args);
    if(args[0].includes('/blocks/'))request.abort();
    return v;
  }});
  const first=calls.length;
  await assert.rejects(reader.read('map2.bin',{background:true,signal:request.signal}),{name:'AbortError'});
  assert.equal(calls.length,first+1);
  assert.equal(reader.assembling,0);
  assert.equal((await reader.read('map2.bin')).byteLength,2*BLOCK);
  assert.equal(calls.length,first+2);
});

function indexedScene(mapId) {
  return JSON.stringify({mapId,decorAssets:{plant:[{w:64,h:54}]},
    decor:Array.from({length:16384},(_,i)=>({x:i%256*64,y:Math.floor(i/256)*64,asset:'plant',frameIndex:0}))});
}

test('publisher preserves JSON, deduplicates compiled scenes and serves only selected blocks on boot and preview',async t=>{
  const {put,build,calls,loader,open}=setup(t);
  put('scene.json',indexedScene(1));
  put('maps/2/scene.json',indexedScene(2));
  put('unrelated/scene.json',indexedScene(3));
  const pin=build();
  assert.equal(pin.compiled,2);
  assert.equal(build().written,0);
  const staged=loader(pin);
  const onScene=(_,g)=>g;
  const boot=await staged.loadBootBundle({onScene});
  const release=staged.release;
  assert.equal(boot.geometry.compiled,true);
  assert.equal(release.scenePath('./scene.json'),'/scene.isc1');
  assert.equal(release.scenePath('/unrelated/scene.json'),'/unrelated/scene.json');
  assert.equal(estimateTravel(2,boot.scene,release),release.sizeOf('/maps/2/scene.isc1')+6);
  assert.ok(release.sizeOf('/maps/2/scene.json')>BLOCK);
  await release.prefetch(['/maps/2/scene.json'],{});
  for (const id of release.files['/maps/2/scene.isc1'].blocks) assert.ok(calls.includes('/assets/'+blockPath(id)));
  const preview=await staged.previewMapBundle(2,{onScene,compact:true});
  assert.equal(preview.geometry.compiled,true);
  assert.equal(preview.scene.mapId,2);
  assert.equal(Buffer.from(preview.mapBuffer).toString(),'second');
  for (const name of ['/scene.json','/maps/2/scene.json']) {
    for (const id of release.files[name].blocks) assert.ok(!calls.includes('/assets/'+blockPath(id)));
  }
  const old=await open(pin);
  assert.equal(Buffer.from(await old.read('/maps/2/scene.json')).toString(),indexedScene(2));
  assert.equal((await staged.loadMapBundle(2,false,onScene)).geometry.compiled,true);
});

test('a broken optional block recovers only from the original JSON in the same pinned release',async t=>{
  const {put,build,loader,open,dest,calls}=setup(t);
  put('maps/2/scene.json',indexedScene(2));
  const pin=build();
  const release=await open(pin);
  const id=release.files['/maps/2/scene.isc1'].blocks[0];
  fs.writeFileSync(path.join(dest,blockPath(id)),'bad block');
  put('maps/2/scene.json','{"mapId":3}');
  build();
  const staged=loader(pin);
  const target=await staged.loadMapBundle(2,false,(_,g)=>g);
  assert.equal(target.geometry,undefined);
  assert.equal(target.scene.mapId,2);
  assert.equal(target.scene.decor.length,16384);
  assert.ok(calls.includes('/assets/'+blockPath(id)));
  assert.ok(calls.every(p=>p.startsWith('/assets/')));
});

test('a hidden view cancels budget waiters without starting a block read',async t=>{
  const {open,build,calls}=setup(t);
  const release=await open(build());
  const budget=new ResourceBudget();
  budget.suspended=true;
  budget.reset();
  const before=calls.length;
  const pending=release.prefetch(['map.bin'],{},budget);
  assert.equal(budget.snapshot().waiting,1);
  release.cancelPrefetch();
  await pending;
  assert.equal(budget.snapshot().waiting,0);
  assert.equal(calls.length,before);
  assert.equal(release.snapshot().preloadFailures,0);
});

import { pack } from '../../examples/pack-assets.mjs';
import { AssetDelivery } from '../delivery.mjs';

test('import reads the index lazily, accepts reusable old blocks and excludes executable content',async t=>{
  const {src,dest,put,build,calls,open,cache}=setup(t);
  const file=path.join(src,'..','local.iepack');
  const big=Buffer.alloc(BLOCK+3,39);
  put('maps/2/data.bin',big);
  const old=build();
  pack(dest,old.version,file);
  const raw=fs.readFileSync(file);
  assert.throws(()=>pack(dest,old.version,file));
  assert.throws(()=>pack(dest,old.version,path.join(dest,'bad.iepack')));
  big[BLOCK]=10;
  put('maps/2/data.bin',big);
  const pin=build();
  const release=await open(pin,{delivery:new AssetDelivery({managed:false})});
  const slices=[];
  await release.importPack({size:raw.length,slice(a,b){slices.push(b-a);return new Blob([raw.subarray(a,b)])}});
  assert.equal(slices.length,2);
  assert.equal(calls.length,1);
  await assert.rejects(release.importPack(new Blob([raw.subarray(0,-1)])));
  const id=release.files['/client.wasm'].blocks[0];
  await cache.put(id,new Uint8Array(fs.readFileSync(path.join(src,'client.wasm'))));
  assert.equal(await release.share(id),null);
  assert.equal(await release.share('a'.repeat(64)),null);
  assert.equal((await release.share(release.files['/map.bin'].blocks[0])).length,9);
  assert.equal(calls.length,1);
  const bytes=await release.read('maps/2/data.bin');
  assert.deepEqual(Buffer.from(bytes),big);
  assert.equal(calls.length,2);
  assert.equal(release.snapshot().packBytes,BLOCK);
  assert.equal(release.delivery.sourceBytes,3);
  assert.equal(Math.max(...slices),BLOCK);
});

test('damaged local or peer content falls back per block and never warms from network',async t=>{
  const {src,dest,put,build,calls,open}=setup(t);
  put('tile.bin',Buffer.alloc(256,5));
  const pin=build();
  const file=path.join(src,'..','test.iepack');
  pack(dest,pin.version,file);
  const raw=fs.readFileSync(file);
  raw[raw.length-1]^=1;
  let requests=0;
  const delivery=new AssetDelivery({managed:false});
  delivery.request=async(_id,size)=>{requests++;return new Uint8Array(size)};
  const r=await open(pin,{delivery});
  await r.importPack(new Blob([raw]));
  await r.prefetch(['tile.bin']);
  await assert.rejects(r.warm('tile.bin'));
  await assert.rejects(r.warmPrefix('tile.bin',BLOCK));
  await assert.rejects(r.read('tile.bin',{background:true}));
  assert.equal(requests,0);
  assert.equal(calls.length,1);
  assert.equal(new Uint8Array(await r.read('tile.bin'))[0],5);
  assert.equal(requests,1);
  assert.equal(calls.length,2);
  assert.equal(r.snapshot().peerFailures,1);
  assert.equal((await r.read('tile.bin')).byteLength,256);
  assert.equal(calls.length,2);
});

test('peer first and all-player origin lanes react to a live change and keep sharing opt-in',async t=>{
  const {put,build,calls,open}=setup(t);
  const data=Buffer.alloc(5,8);
  put('other.bin',data);
  const d=new AssetDelivery({managed:false});
  const r=await open(build(),{delivery:d});
  d.participate(true,false);
  assert.equal(d.canSend(),false);
  d.links.set('test',{dc:{readyState:'open'},get:async()=>data,close(){}});
  assert.equal(await d.request('x',5),null);
  d.floor=1024;
  await Promise.all([r.read('other.bin'),r.read('other.bin')]);
  assert.equal(calls.length,1);
  assert.equal(r.snapshot().peerBytes,5);
  d.participate(false,false);
  assert.equal(await d.request('x',5),null);
  assert.equal(d.links.size,0);
});

test('credit only verified peer bytes and skip local share work after revocation',async t=>{
  const {put,build,calls,open}=setup(t);
  put('other.bin',Buffer.from('world'));
  const d=new AssetDelivery({managed:false});
  const release=await open(build(),{delivery:d});
  d.participate(true,true);
  d.floor=2048;
  const checks=[];
  d.links.set('test',{dc:{readyState:'open'},get:async()=>Buffer.from('wrong'),
    checked:valid=>checks.push(valid),close(){}});
  assert.equal(new TextDecoder().decode(await release.read('other.bin')),'world');
  assert.deepEqual(checks,[false]);
  assert.equal(release.snapshot().peerBytes,0);
  assert.equal(calls.length,2);
  const id=release.files['/other.bin'].blocks[0];
  assert.equal(await release.share(id,()=>false),null);
  d.close();
});

test('an interrupted block is repaired once and credited only after full verification',async t=>{
  const {put,build,open,fetcher}=setup(t);
  const bytes=Buffer.alloc(8192,42);
  put('repair.bin',bytes);
  const pin=build();
  for (const mode of ['suffix','ignored','bad-offset','bad-prefix','short','unavailable']) {
    const delivery=new AssetDelivery({managed:false});
    const calls=[];
    delivery.request=async(id,size,save)=>{
      assert.equal(size,bytes.length);
      save(Buffer.alloc(2048,mode==='bad-prefix'?7:42));
      return null;
    };
    const release=await open(pin,{cache:new AssetCache(),delivery,fetcher:async(url,opts)=>{
      if (!url.includes('/blocks/')) return fetcher(url,opts);
      const range=opts.headers?.Range;
      calls.push(range);
      if (!range || mode==='ignored') return new Response(bytes);
      assert.equal(range,'bytes=2048-');
      if (mode==='unavailable') return new Response(null,{status:416});
      const start=mode==='bad-offset'?2047:2048;
      const body=bytes.subarray(mode==='short'?4000:2048);
      return new Response(body,{status:206,headers:{'Content-Range':'bytes '+start+'-8191/8192'}});
    }});
    assert.deepEqual(Buffer.from(await release.read('/repair.bin')),bytes);
    assert.deepEqual(Buffer.from(await release.read('/repair.bin')),bytes);
    assert.deepEqual(calls,mode==='suffix'||mode==='ignored'?['bytes=2048-']:['bytes=2048-',undefined]);
    assert.equal(release.snapshot().peerBytes,mode==='suffix'?2048:0);
    assert.equal(delivery.sourceBytes,mode==='suffix'?6144:8192);
    assert.equal(delivery.status().resumedBytes,mode==='suffix'?2048:0);
    assert.equal(delivery.status().originKbps,0);
    delivery.close();
  }
});

test('verified suffixes inform subsequent reads without duplicate transfer or probing',async t=>{
  const {put,build,open,fetcher}=setup(t);
  const a=Buffer.alloc(BLOCK,41),b=Buffer.alloc(BLOCK,42);
  put('first.bin',a);
  put('next.bin',b);
  const delivery=new AssetDelivery({managed:false});
  const requested=[],ranges=[];
  const release=await open(build(),{delivery,cache:new AssetCache(),fetcher:async(url,opts)=>{
    if (!url.includes('/blocks/')) return fetcher(url,opts);
    if (!opts.headers?.Range) return fetcher(url,opts);
    ranges.push(opts.headers.Range);
    return new Response(a.subarray(16384),{status:206,headers:{
      'Content-Range':'bytes 16384-'+(BLOCK-1)+'/'+BLOCK}});
  }});
  delivery.participate(true);
  delivery.floor=1024;
  delivery.links.set('test',{peer:{kbps:2048},dc:{readyState:'open'},close(){},
    async get(id,size,prefix) {
      requested.push(id);
      prefix(a.subarray(0,16384));
      this.speed=320;
      this.speedUntil=Infinity;
      return null;
    }});
  assert.deepEqual(Buffer.from(await release.read('first.bin')),a);
  const first=delivery.status();
  assert.ok(first.originKbps>0);
  assert.equal(first.resumedBytes,16384);
  assert.deepEqual(Buffer.from(await release.read('next.bin')),b);
  assert.equal(delivery.status().bypassed,1);
  assert.deepEqual(ranges,['bytes=16384-']);
  assert.equal(requested.length,1);
  assert.equal(release.snapshot().peerBytes,16384);
  assert.equal(delivery.sourceBytes,2*BLOCK-16384);
  delivery.close();
});
