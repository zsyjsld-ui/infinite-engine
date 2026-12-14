import test from 'node:test';
import assert from 'node:assert/strict';
import {canPredict,SceneTravel} from '../scene-travel.mjs';
import {SpriteView,prepareScene,arrivalPlan} from '../renderer.mjs';
import {StagedResourceLoader} from '../resource-loader.mjs';
import {SceneResidency} from '../scene-residency.mjs';
import {makeWebGL2Mock} from './webgl-mock.mjs';
import {crowdScene,landscape} from '../../examples/crowd-view.mjs';

const turn=()=>new Promise(resolve=>setImmediate(resolve));
const point=x=>({x,y:100});
const portal={targetMapId:2,x:300,y:100,landing:point(700)};
const scene={mapId:1,portals:[portal]};

test('approach warms one nearby destination, reversal and discontinuities cancel it',async()=>{
  const loads=[];
  const travel=new SceneTravel((id,options)=>{loads.push({id,...options});return {id};});
  travel.update(scene,point(0),0);
  travel.update(scene,point(20),100);
  travel.update(scene,point(40),200);
  await turn();
  assert.equal(loads.length,1);
  assert.equal(loads[0].id,2);
  assert.deepEqual(loads[0].landing,point(700));
  travel.update(scene,point(20),300);
  assert.equal(loads[0].signal.aborted,true);
  assert.equal(await travel.take(2),null);
  const edge={x:410,y:0,w:10,h:512,targetMapId:4};
  const map={...scene,portals:[{...portal,policyClosed:true}],streamingEdges:[edge]};
  travel.update(map,point(10),2000);
  travel.update(map,point(40),2100);
  await turn();
  assert.equal(loads[1].id,4);
  travel.update(map,point(61),2200,{epoch:2});
  assert.equal(loads[1].signal.aborted,true);
  assert.equal(travel.job,null);
});

test('overlapping exits respect the selected portal, closure and server overrides',async()=>{
  const other={...portal,targetMapId:9};
  const map={...scene,portals:[portal,other]};
  const travel=new SceneTravel(id=>({id}));
  travel.update(map,point(0),0,{selected:other});
  await turn();
  assert.equal(travel.job.mapId,9);
  const {signal}=travel.job.controller;
  other.policyClosed=true;
  travel.update(map,point(0),100,{selected:other});
  assert.ok(signal.aborted);
  assert.equal(travel.hint(-1),false);
  assert.equal(travel.hint('9'),false);
  assert.equal(travel.hint(4294967296),false);
  travel.hint(2);
  assert.equal(await travel.take(3),null);
  travel.hint(2);
  await turn();
  assert.deepEqual(await travel.take(2),{id:2});
  assert.equal(await travel.take(2),null);
  assert.equal(travel.stats.hits,1);
});

test('a late result cannot replace a new hint or delay an unrelated handover',async()=>{
  const jobs=[];
  const travel=new SceneTravel((id,{signal})=>new Promise(resolve=>jobs.push({id,signal,resolve})));
  travel.hint(2);
  await turn();
  travel.hint(3);
  await turn();
  assert.equal(jobs[0].signal.aborted,true);
  jobs[0].resolve({id:2});
  const result=travel.take(3);
  jobs[1].resolve({id:3});
  assert.deepEqual(await result,{id:3});
  assert.equal(travel.stats.joined,1);
  travel.hint(4);
  assert.equal(await travel.take(4,{waitMs:0}),null);
  assert.ok(jobs[2].signal.aborted);
  travel.hint(5);
  const ctrl=new AbortController();
  const joining=travel.take(5,{signal:ctrl.signal});
  await turn();
  ctrl.abort();
  await assert.rejects(joining,{name:'AbortError'});
  assert.equal(jobs[3].signal.aborted,true);
});

test('an oversized prefix yields immediately to foreground demand',async()=>{
  let active;
  const travel=new SceneTravel((id,{signal,cacheOnly})=>{
    cacheOnly();
    active=signal;
    return new Promise(resolve=>signal.addEventListener('abort',()=>resolve(null)));
  });
  travel.hint(2);
  await turn();
  const next=travel.take(2);
  assert.equal(active.aborted,true);
  assert.equal(await next,null);
});

test('failed hints are optional and pressure stops speculation',async()=>{
  for (const v of [{health:{networkBusy:true}},{cache:{loading:1}},{tuning:'memory'},
    {tuning:'assets'},{qualityLevel:2},{chunkCache:{jobs:new Set([1])}}]) assert.equal(canPredict(v),false);
  assert.equal(canPredict({}, {saveData:true}),false);
  assert.equal(canPredict({}, {effectiveType:'slow-2g'}),false);
  assert.equal(canPredict({},{effectiveType:'4g'}),true);
  const travel=new SceneTravel(async()=>{throw Error('unavailable');});
  travel.hint(1);
  await turn();
  assert.equal(travel.stats.failed,1);
  assert.equal(await travel.take(1),null);
  travel.hint(2);
  const {signal}=travel.job.controller;
  travel.update(scene,point(30),20,{enabled:false});
  assert.ok(signal.aborted);
});

test('boot starts independent reads and overlaps scene indexing with required transfers',async()=>{
  const requests=new Map();
  const loader=new StagedResourceLoader({fetcher:url=>new Promise(resolve=>requests.set(url,resolve))});
  let built;
  const pending=loader.loadBootBundle({onScene:scene=>built={scene}});
  assert.equal(requests.size,3);
  requests.get('/scene.json')(new Response('{"mapId":2}'));
  await turn();
  assert.equal(built.scene.mapId,2);
  requests.get('/map.bin')(new Response('map'));
  requests.get('/client.wasm')(new Response('wasm'));
  const bundle=await pending;
  assert.equal(bundle.geometry.scene,bundle.scene);
  assert.equal(loader.completedItems,3);
  assert.equal(loader.phase,'ready');
  assert.equal(await loader.previewMapBundle(3),null);
  assert.equal(requests.size,3);
});

test('entry plan prioritizes hero, central ground and visible decor over offscreen pins',async()=>{
  const {scene:map}=crowdScene(1);
  map.player={idle:{texture:'hero'}};
  map.clampCameraBounds=false;
  map.groundImages=[
    {texture:'far',x:550,y:100,w:50,h:50},
    {texture:'near',x:300,y:180,w:40,h:40},
    {texture:'other',x:5000,y:100,w:50,h:50}];
  map.decorAssets={tree:[{texture:'crown',w:40,h:40}]};
  map.decor=[{asset:'tree',x:300,y:180}];
  map.rawTextures.pinned={pinned:true,bytes:new Uint8Array(4096),width:32,height:32};
  const geometry=await prepareScene(map);
  const plan=arrivalPlan(geometry,{width:800,height:500});
  assert.deepEqual([...plan.paths],['hero','near','far','crown']);
  const started=[];
  const {canvas}=makeWebGL2Mock(800,500);
  const view=new SpriteView(canvas,{},null,{maxConcurrent:1,fetchBitmap:async url=>{
    started.push(url);return {width:1,height:1};
  }});
  view.switchScene(map,{geometry});
  await turn();
  assert.deepEqual(started,[...plan.paths]);
  assert.equal(view.cache.textures.has('other'),false);
});

test('large maps materialize only queried objects and still include reaching animation and dynamic placements',async()=>{
  const {scene:map}=landscape();
  const geometry=await prepareScene(map);
  const grid=geometry.decorGrid;
  assert.equal(grid.items.length,65536);
  assert.equal(grid.expanded,undefined);
  const local=grid.query(8010,8000,8480,8460);
  assert.ok(local.length>0 && local.length<1000);
  assert.equal(grid.expanded,undefined);
  assert.equal(grid.query(8010,8000,8480,8460),local);
  const long={x:2100,y:5,asset:'tall',frameMs:20};
  const moving={x:7000,y:14,asset:'tall',dynamic:true};
  map.decorAssets.tall=[{w:1,h:2},{w:40,h:42,offX:-2090}];
  map.decor.push(long,moving);
  const next=await prepareScene(map);
  assert.deepEqual(next.decorGrid.query(0,0,100,100).slice(-2).map(e=>e.decor),[long,moving]);
});

test('previewed chunks are isolated, adopted once and released on cancellation or mismatch',async()=>{
  const {canvas}=makeWebGL2Mock(300,300);
  const view=new SpriteView(canvas,{});
  const calls=[],released=[];
  const renderer={canvas:{},render(){},loadChunk:async key=>'live-'+key,
    previewChunk:async(scene,key)=>{calls.push(key);return scene.mapId+'-'+key;},
    releaseChunk:value=>released.push(value),camera:{yaw:22,pitch:32}};
  view.setWorldRenderer(renderer);
  const map={mapId:2,spawn:{x:0,y:0},visualChunks:[{key:'outer',x:50,y:50,w:35,h:40},
    {key:'center',x:-10,y:-10,w:20,h:20},{key:'far',x:9900,y:9900,w:20,h:20}]};
  const geometry=await prepareScene(map);
  const ctrl=new AbortController();
  view.primeScene(geometry,{keepWorldRenderer:true,signal:ctrl.signal,compact:true});
  await turn();
  assert.deepEqual(calls,['center']);
  assert.equal(view.chunkCache.get('center'),undefined);
  ctrl.abort();
  assert.deepEqual(released,['2-center']);
  view.primeScene(geometry,{keepWorldRenderer:true});
  await turn();
  view.switchScene(map,{geometry,keepWorldRenderer:true});
  assert.equal(view.chunkCache.get('center'),'2-center');
  assert.equal(view.chunkCache.get('outer'),'2-outer');
  assert.equal(view.chunkCache.get('far'),undefined);
  view.primeScene(geometry,{keepWorldRenderer:true});
  await turn();
  view.switchScene({...map,mapId:3},{keepWorldRenderer:true});
  assert.equal(view.chunkCache.get('center'),undefined);
  assert.equal(released.length,5);
});

test('center-first loading leaves the original visible draw order untouched',async()=>{
  const calls=[];
  const cache=new SceneResidency({load:async key=>calls.push(key),concurrency:1});
  cache.update(['left','center','right'],0,['center','right','left']);
  await turn();
  assert.deepEqual(calls,['center','right','left']);
  assert.deepEqual([...cache.wanted],['left','center','right']);
  cache.dispose();
});
