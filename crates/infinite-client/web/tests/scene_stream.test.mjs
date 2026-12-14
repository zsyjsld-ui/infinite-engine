import test from 'node:test';
import assert from 'node:assert/strict';
import {SceneGrid, ViewStream, overlaps} from '../scene-grid.mjs';
import {SpriteView} from '../renderer.mjs';
import {crowdScene, landscape} from '../../examples/crowd-view.mjs';
import {makeWebGL2Mock} from './webgl-mock.mjs';

const tick=()=>new Promise(resolve=>setImmediate(resolve));
const make=(scene,opts={})=>new SpriteView(makeWebGL2Mock(800,500).canvas,scene,null,opts);

test('spatial queries preserve input order and duplicates across negative cells and oversized entries', () => {
  const objects=Array.from({length:1000},(_,i)=>({
    x:i*319%8000-4000,y:i*177%7013-3500,w:i%700+10,h:i%600+1,
  }));
  objects.push(objects[8],{x:-90000,y:2,w:123456,h:27},{dynamic:true,x:8000,y:20,w:50,h:50});
  const grid=new SceneGrid(objects,x=>x);
  objects.at(-1).x=30;
  for(let i=-32;i<33;i++) {
    const box={left:i*63,top:i*43,right:i*63+800,bottom:i*43+660};
    const got=grid.query(box.left,box.top,box.right,box.bottom);
    grid.query(-501,-201,513,452,true);
    assert.deepEqual(got.filter(o=>overlaps(o,box)),objects.filter(o=>overlaps(o,box)));
  }
  assert.equal(grid.query(-1e8,-1e8,1e8,1e8),objects);
});

test('65,536 animated placements and 4096 ground sheets match a complete scan on a moving viewport', () => {
  const {scene,options,move}=landscape();
  const grid=make(scene), all=make({...scene,spatialIndex:false});
  for (let i=0;i<18;i++) {
    move(7900+i*79,8051+i*23);
    grid.draw(scene.spawn,100*i,options);
    all.draw(scene.spawn,100*i,options);
    assert.ok(grid.decorCandidates<700);
    assert.ok(grid.groundCandidates<80);
    assert.equal(grid.drawnSprites,all.drawnSprites);
    assert.equal(grid.culledCount,all.culledCount);
    assert.equal(grid.drawCalls,all.drawCalls);
    const order=view=>view.activeItems.map(it=>[it.x,it.y,it.depth,it.alpha,it.frame?.texture]);
    assert.deepEqual(order(grid),order(all));
  }
});

test('animation envelope includes a distant reaching frame and rebuilt placements', () => {
  const {scene,options}=crowdScene(1);
  scene.decor=Array.from({length:60},()=>({x:4000,y:3000,asset:'torch',depth:1,frameMs:100}));
  scene.decor[0].x=1150;
  scene.decor[0].y=120;
  scene.decorAssets={torch:[{texture:'layer-0',x:0,y:0,w:32,h:32},
    {texture:'layer-0',x:0,y:0,w:32,h:32,offX:-530}]};
  const view=make(scene);
  view.draw(scene.spawn,0,options);
  assert.equal(view.drawnSprites,4);
  view.draw(scene.spawn,100,options);
  assert.equal(view.drawnSprites,5);
  Object.assign(scene.decor[1],{x:100,y:90});
  view.refreshSceneGeometry();
  view.draw(scene.spawn,200,options);
  assert.equal(view.drawnSprites,5);
});

test('directional warmup limits rate, respects network hints and abandons reversed or discontinuous movement', async () => {
  const box={left:0,top:0,right:640,bottom:400}, calls=[];
  const stream=new ViewStream(async (path,{signal})=>{calls.push({path,signal});return 512*1024;});
  const go=(x,now,connection={},epoch=1)=>stream.predict({x,y:50},now,box,epoch,true,connection);
  assert.equal(go(100,0),null);
  assert.equal(go(110,40,{saveData:true}),null);
  assert.equal(go(120,80,{effectiveType:'slow-2g'}),null);
  const ahead=go(130,120);
  assert.ok(ahead.right>640 && ahead.left===0);
  stream.start(ahead,'next',120);
  await Promise.resolve();
  assert.equal(go(118,160),null);
  assert.ok(calls[0].signal.aborted);
  await tick();
  assert.equal(go(110,190),null);
  assert.equal(go(110,6000),null);
  assert.equal(go(125,6050,{},2),null);
  assert.equal(go(501,6100,{},2),null);
});

test('actual sprite view warms the closest unseen sheet once without occupying GPU memory',async ()=>{
  const {scene,options}=crowdScene(1);
  scene.clampCameraBounds=false;
  scene.groundImages=[
    {texture:'west',x:-100,y:50,w:70,h:70},
    {texture:'east',x:745,y:50,w:70,h:70},
    {texture:'near',x:670,y:50,w:70,h:70},
  ];
  const calls=[];
  const view=make(scene,{warmAsset:async name=>{calls.push(name);return 512*1024;}});
  view.draw(scene.spawn,0,options);
  view.draw({x:329,y:200},40,options);
  await tick();
  view.draw({x:334,y:200},80,options);
  assert.deepEqual(calls,['near']);
  assert.equal(view.textures.has('near'),false);
  assert.equal(view.stream.completed,1);
  assert.equal(view.cache.loading,0);
});

test('peripheral pose sampling is staggered while movement, combat and selected actors stay live',()=>{
  const {scene,options}=crowdScene(100);
  const view=make(scene);
  for (const p of options.remotes) p.x=590;
  options.combat={pose(id){
    if(id==='p0') return {action:'attack',target:'p4',progress:0};
    if(id==='p2') return {action:'attack',target:'p0',progress:0};
    return null;
  }};
  options.criticalActors=new Set(['p5']);
  for(let i=0;i<=30;i++) view.draw(scene.spawn,i*40,options);
  const actors=view.actorBudget.actors;
  assert.equal(view.qualityLevel,2);
  assert.equal(actors.get('p7').level,2);
  for (let i=1;i<=8;i++) {
    for(const p of options.remotes) p.x+=0.25;
    view.draw(scene.spawn,1200+i*16,options);
    assert.equal(view.drawnSprites,400);
    for(let n=0;n<=5;n++) {
      const state=actors.get('p'+n);
      assert.equal(state.level,0);
      assert.equal(state.update,true);
    }
    assert.ok(view.actorBudget.updated>10 && view.actorBudget.updated<40);
    assert.ok(view.activeItems.some(a=>a.foot?.id==='p8' && a.x===590+i*0.25-16));
  }
  const p=options.remotes[6];
  p.y=scene.spawn.y;
  p.x=550;
  view.draw(scene.spawn,1344,options);
  assert.equal(actors.get('p7').level,2); // inside hysteresis band
  p.x=530;
  view.draw(scene.spawn,1360,options);
  assert.equal(actors.get('p7').level,1);
  options.worldOverlay.selectedTargetId='p7';
  view.draw(scene.spawn,1376,options);
  assert.equal(actors.get('p7').level,0);
  options.remotes=[];
  view.draw(scene.spawn,1392,options);
  assert.equal(actors.size,1);
});

test('3D chunk loads follow a rotated view, retire stale results and release resident data on exit',async ()=>{
  const {scene,options}=crowdScene(2);
  scene.clampCameraBounds=false;
  scene.visualChunks=[{x:0,y:0,w:80,h:80,key:'a'},{x:2100,y:0,w:80,h:80,key:'b'}];
  const view=make(scene), pending=new Map(), released=[];
  let visible;
  const renderer={canvas:{},camera:{yaw:0},chunkCapacity:1,
    loadChunk:(key,signal)=>new Promise(resolve=>pending.set(key,{resolve,signal})),
    releaseChunk:value=>released.push(value),
    render({chunks,actorDetails}) {
      visible=Array.from(chunks.wanted);
      assert.ok(actorDetails.has('p1'));
    }};
  view.setWorldRenderer(renderer);
  view.draw(scene.spawn,0,options);
  await tick();
  assert.deepEqual(visible,['a']);
  renderer.camera.yaw=90;
  view.draw({x:2400,y:100},40,options);
  await tick();
  assert.deepEqual(visible,['b']);
  assert.equal(pending.get('a').signal.aborted,true);
  pending.get('a').resolve(1);
  pending.get('b').resolve(2);
  await tick();
  assert.deepEqual(released,[1]);
  assert.equal(view.chunkCache.get('b'),2);
  view.setWorldRenderer(null);
  assert.deepEqual(released,[1,2]);
});

test('leaving a region drops queued scenery, aborts old decoding and keeps shared and explicit loads',async ()=>{
  const {scene,options}=crowdScene(1);
  scene.clampCameraBounds=false;
  scene.groundImages=['old','old-queued','shared'].map((texture,i)=>({texture,x:100+i*60,y:30,w:60,h:60}));
  scene.groundImages.push({texture:'shared',x:2100,y:100,w:60,h:60});
  const calls=[], closed=[];
  const view=make(scene,{maxConcurrent:1,fetchBitmap:(url,signal)=>new Promise(resolve=>{
    calls.push({url,signal,finish:()=>resolve({width:8,height:8,close:()=>closed.push(url)})});
  })});
  view.draw(scene.spawn,0,options);
  view.texture('explicit');
  await tick();
  view.draw({x:2200,y:200},20,options);
  assert.equal(calls[0].signal.aborted,false);
  view.draw({x:2200,y:200},40,options);
  assert.equal(calls[0].signal.aborted,true);
  assert.equal(view.cache.retired,2);
  assert.equal(view.cache.textures.has('old-queued'),false);
  calls[0].finish();
  await tick();
  assert.equal(calls[1].url,'shared');
  calls[1].finish();
  await tick();
  assert.equal(calls[2].url,'explicit');
  calls[2].finish();
  await tick();
  assert.deepEqual(closed,['old','shared','explicit']);
  assert.equal(view.cache.failures.length,0);
  assert.equal(view.cache.inFlight.size,0);
  assert.equal(view.cache.queuedCount,0);
});

test('a visible 3D chunk retries transient failures on the render clock with bounded backoff',async ()=>{
  const {scene,options}=crowdScene(1);
  scene.visualChunks=[{x:0,y:0,w:400,h:400,key:'visible'}];
  const view=make(scene);
  let attempts=0;
  view.setWorldRenderer({canvas:{},render(){},loadChunk:async()=>{
    if (++attempts<3) throw Error('transient');
    return 'ready';
  }});
  for (const [now,n] of [[0,1],[999,1],[1000,2],[4999,2],[5000,3]]) {
    view.draw(scene.spawn,now,options);
    await tick();
    assert.equal(attempts,n);
  }
  assert.equal(view.chunkCache.get('visible'),'ready');
  assert.equal(view.chunkCache.backoff.size,0);
  view.setWorldRenderer(null);
});
