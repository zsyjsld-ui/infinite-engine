import test from 'node:test';
import assert from 'node:assert/strict';
import {SpriteView,prepareScene} from '../renderer.mjs';
import {SceneResidency} from '../scene-residency.mjs';
import {ResourceBudget} from '../resource-budget.mjs';
import {sizeSurface} from '../staging.mjs';
import {makeWebGL2Mock} from './webgl-mock.mjs';

const turn=()=>new Promise(resolve=>setImmediate(resolve));
function map(id=2) {
  return {mapId:id,spawn:{x:0,y:0},visualChunks:[
    {key:'west',x:-80,y:-10,w:20,h:20},
    {key:'center',x:-10,y:-10,w:20,h:20},
    {key:'east',x:32,y:-10,w:20,h:20},
  ]};
}
function fixture(options={}) {
  const {canvas}=makeWebGL2Mock(640,480);
  const view=new SpriteView(canvas,{},null,{adaptiveQuality:false});
  view.resourceBudget=new ResourceBudget(()=>0);
  const frames=[], released=[];
  const adapter={canvas:{},camera:{yaw:32,pitch:30},loadChunk:key=>'live-'+key,
    previewChunk:(_,key)=>'preview-'+key,
    fallbackChunk:(scene,key)=>scene.mapId+'-'+key,
    releaseChunk:value=>released.push(value),
    render({chunks}) {
      frames.push([...chunks.wanted].map(key=>chunks.getVisual(key)));
    },...options};
  view.setWorldRenderer(adapter);
  return {view,adapter,budget:view.resourceBudget,frames,released};
}

test('dedicated startup surfaces use the target size before context creation, without a GPU wait',async()=>{
  const {canvas,gl}=makeWebGL2Mock(640,480);
  canvas.width=300;
  canvas.height=150;
  const sizes=[], clears=[];
  canvas.getContext=()=>{sizes.push([canvas.width,canvas.height]);return gl;};
  gl.clear=mask=>clears.push(mask);
  gl.finish=gl.flush=()=>assert.fail('forced synchronization');
  await SpriteView.prepare(canvas,undefined,{primeSurface:true});
  assert.deepEqual(sizes,[[640,480]]);
  assert.deepEqual(clears,[gl.COLOR_BUFFER_BIT]);
  canvas.width=320;
  await SpriteView.prepare(canvas);
  assert.equal(canvas.width,320);
  assert.equal(clears.length,1);
  const ctrl=new AbortController();
  ctrl.abort();
  await assert.rejects(SpriteView.prepare(canvas,ctrl.signal,{primeSurface:true}),{name:'AbortError'});
  assert.equal(sizes.length,2);
  assert.equal(canvas.width,320);
});

test('a hidden 3D target uses the reference view scale and avoids redundant resets',()=>{
  let w=100,h=100,writes=0;
  const target={get width(){return w;},get height(){return h;},
    set width(n){writes++;w=n;},set height(n){writes++;h=n;}};
  const base={clientWidth:800,clientHeight:600};
  assert.ok(sizeSurface(target,base,.85));
  assert.ok(sizeSurface(target,base,.85));
  assert.deepEqual([w,h,writes],[680,510,2]);
  for (const x of [0,-1,Infinity,NaN,20000]) {
    assert.equal(sizeSurface(target,{...base,clientWidth:x}),false);
  }
  assert.equal(writes,2);
});

test('first draw uses borrowed ground in paint order while true demand stays pending',async()=>{
  const pending=Promise.withResolvers(), scene=map();
  const {view,frames,released}=fixture({loadChunk:async key=>{
    await pending.promise;
    return 'real-'+key;
  }});
  const geometry=await prepareScene(scene);
  view.switchScene(scene,{geometry,keepWorldRenderer:true});
  view.draw(scene.spawn,16);
  const cut=view.health.transition;
  assert.deepEqual(frames[0],['2-west','2-center','2-east']);
  assert.deepEqual([cut.visibleChunks,cut.readyChunks,cut.fallbackChunks],[3,0,3]);
  assert.equal(view.chunkCache.get('center'),undefined);
  assert.equal(view.chunkCache.getVisual('outside'),undefined);
  assert.equal(view.chunkCache.cache.size,0);
  pending.resolve();
  await turn();
  view.draw(scene.spawn,32);
  assert.deepEqual(frames[1],['real-west','real-center','real-east']);
  assert.equal(view.chunkCache.proxies.size,0);
  assert.equal(cut.readyChunks,0);
  view.switchScene({});
  assert.deepEqual(released.sort(),frames[1].sort());
});

test('proxies retire on visibility changes and broken optional callbacks cannot interrupt retries',async()=>{
  let attempts=0, proxies=0;
  const q=new SceneResidency({retries:1,load:key=>{
    if (++attempts===1) throw Error('missing');
    return key;
  }});
  q.fallback=key=>{proxies++;return key+'-coarse';};
  q.update(['a'],0);
  await turn();
  assert.equal(q.getVisual('a'),'a-coarse');
  assert.equal(q.getVisual('a'),'a-coarse');
  assert.equal(proxies,1);
  q.update(['a'],1001);
  await turn();
  assert.equal(q.getVisual('a'),'a');
  q.update(['b']);
  assert.equal(q.getVisual('b'),'b-coarse');
  q.update(['c']);
  assert.equal(q.getVisual('b'),undefined);
  q.fallback=()=>{throw Error('optional');};
  assert.equal(q.getVisual('c'),undefined);
  q.update(['d']);
  q.fallback=async()=>{throw Error('unsupported');};
  assert.equal(q.getVisual('d'),undefined);
  q.dispose();
  await turn();
  assert.equal(q.proxies.size,0);
});

test('two center-first previews overlap only with headroom and remain bounded on compact devices',async()=>{
  const scene=map(), geometry=await prepareScene(scene);
  for (const mode of ['normal','compact','network','gpu','one','spent']) {
    const started=[], pending=Promise.withResolvers();
    const {view,budget}=fixture({previewChunk:async(_,key)=>{
      started.push(key);
      await pending.promise;
      return key;
    }});
    const ctrl=new AbortController();
    if (mode==='gpu') budget.sample({gap:16,cpu:1,gpu:13,continuous:true});
    if (mode==='network') view.health.networkBusy=true;
    if (mode==='one') view.cache.maxConcurrent=1;
    const task=budget.preview();
    if (mode==='spent') task.charge(3);
    view.primeScene(geometry,{keepWorldRenderer:true,task,compact:mode==='compact',signal:ctrl.signal});
    await turn();
    assert.deepEqual(started,mode==='normal'?['center','east']:mode==='spent'?[]:['center'],mode);
    ctrl.abort();
    assert.equal(budget.waiters.size,0);
    pending.resolve();
    await turn();
    assert.equal(view.chunkCache.cache.size,0);
  }
});

test('a rejected in-flight preview falls back immediately to foreground demand after adoption',async()=>{
  const scene=map(), geometry=await prepareScene(scene), late=Promise.withResolvers();
  const errors=[],loads=[];
  const {view,frames,budget}=fixture({previewChunk:(_,key)=>key==='center'?late.promise:key,
    onChunkError:key=>errors.push(key),loadChunk:key=>{loads.push(key);return 'live-'+key;}});
  view.primeScene(geometry,{keepWorldRenderer:true,task:budget.preview()});
  await turn();
  view.switchScene(scene,{geometry,keepWorldRenderer:true});
  view.draw(scene.spawn,16);
  assert.deepEqual(frames[0],['west','2-center','east']);
  const cut=view.health.transition;
  assert.deepEqual([cut.preparedChunks,cut.readyChunks,cut.fallbackChunks],[2,2,1]);
  late.reject(Error('obsolete preview'));
  await turn();
  assert.deepEqual(loads,['center']);
  assert.deepEqual(errors,[]);
  assert.equal(view.chunkCache.get('center'),'live-center');
  assert.equal(view.chunkCache.backoff.size,0);
});

test('direct cutover wakes suspended work without waiting for another old frame',async()=>{
  const scene=map(), geometry=await prepareScene(scene);
  const {view,budget}=fixture();
  const task=budget.preview();
  task.charge(5);
  view.primeScene(geometry,{task,keepWorldRenderer:true});
  await turn();
  assert.ok(budget.waiters.size>0);
  view.switchScene(scene,{geometry,keepWorldRenderer:true});
  await turn();
  assert.ok(task.promoted);
  assert.equal(budget.waiters.size,0);
  assert.equal(view.chunkCache.cache.size,3);
});

test('CPU downshift overlaps cheap visible promises without increasing preview or texture limits',async()=>{
  for (const mode of ['overlap','expensive','network','explicit','memory','gpu','capacity','fixed']) {
    const jobs=[], starts=[];
    let clock=0;
    const scene=map();
    const {canvas}=makeWebGL2Mock(640,480);
    const view=new SpriteView(canvas,scene,null,{maxConcurrent:mode==='explicit'?1:2,
      adaptiveQuality:mode!=='fixed'});
    view.resourceBudget=new ResourceBudget(()=>clock);
    view.frameBudget.level=2;
    view.setWorldRenderer({canvas:{},camera:{yaw:32,pitch:30},chunkCapacity:mode==='capacity'?1:4,
      loadChunk(key){
        starts.push(key);
        const job=Promise.withResolvers();
        jobs.push(()=>job.resolve(key));
        if(mode==='expensive' || starts.length===2) clock+=1;
        return job.promise;
      },render(){}});
    if (mode==='fixed') view.cache.maxConcurrent=1;
    view.draw(scene.spawn,1);
    await turn();
    assert.deepEqual(starts,['center']);
    if (mode==='network') view.health.networkBusy=true;
    if (mode==='memory') view.health.resourcePressure='memory';
    if (mode==='gpu') view.health.issues=['gpu'];
    view.draw(scene.spawn,33);
    await turn();
    assert.equal(view.cache.maxConcurrent,1);
    assert.equal(starts.length,mode==='overlap'?2:1,mode);
    // The second dispatch spent a full millisecond. Only a single
    // outstanding job is now allowed to remain, with no extra refill.
    if (mode==='overlap') {
      assert.equal(view.chunkCache.concurrency,1);
      jobs.shift()();
      await turn();
      assert.equal(starts.length,2);
    }
    view.setWorldRenderer(null);
    for(const done of jobs) done();
    await turn();
  }
});
