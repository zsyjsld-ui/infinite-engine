import test from 'node:test';
import assert from 'node:assert/strict';
import {pressureSignal} from '../health-panel.mjs';
import {ClientHealth} from '../client-health.mjs';
import {GpuTime} from '../gpu-time.mjs';
import {SpriteView} from '../renderer.mjs';
import {makeWebGL2Mock} from './webgl-mock.mjs';
import {crowdScene} from '../../examples/crowd-view.mjs';

const frame={
  continuous:true,gap:16,cpu:2,decode:0,gpu:null,scale:1,level:0,adaptive:true,
  queued:0,ready:0,uploadLimit:8388608,textureBytes:0,textureLimit:67108864,evicted:0,uploaded:0,uploadMs:0,
};
function drive(health,frames,values={}) {
  for(let i=0;i<frames;i++) health.sample({...frame,...values});
}

test('classifies sustained signals without turning a missing GPU sample into a GPU diagnosis',()=>{
  for (const [values,expected,mode] of [
    [{},['stable'],'balanced'],
    [{gap:32},['pacing'],'balanced'],
    [{gap:32,cpu:19},['cpu'],'cpu'],
    [{gap:32,gpu:18},['gpu'],'gpu'],
    [{gap:32,decode:15,gpu:18},['gpu','cpu'],'balanced'],
    [{gap:32,cpu:19,uploadMs:16,queued:9},['assets'],'assets'],
    [{textureBytes:67108864},['stable'],'balanced'],
    [{textureBytes:67108865},['memory'],'memory'],
    [{evicted:1,uploaded:1024*1024},['memory'],'memory'],
    [{link:{clockMs:220,samples:5}},['network'],'balanced'],
    [{link:{clockMs:500,samples:1}},['stable'],'balanced'],
    [{link:{clockMs:70,jitterMs:68,samples:5}},['network'],'balanced'],
    [{link:{buffered:8192}},['network'],'balanced'],
  ]) {
    const h=new ClientHealth();
    h.start(1600);
    drive(h,1600/(values.gap ?? 16),values);
    assert.deepEqual(h.report.issues,expected);
    assert.equal(h.strategy,mode);
    assert.equal(h.networkBusy,expected.includes('network'));
    if (!values.gpu) assert.equal(h.report.timing.gpu,null);
  }
});

test('strategy requires persistent evidence and releases after sustained recovery',()=>{
  const h=new ClientHealth();
  drive(h,50,{cpu:17});
  assert.equal(h.strategy,'balanced');
  drive(h,50,{cpu:17});
  assert.equal(h.strategy,'cpu');
  drive(h,199);
  assert.equal(h.strategy,'cpu');
  drive(h,1);
  assert.equal(h.strategy,'balanced');
});

test('foreground-only reports bound samples, deduplicate echoes, ignore identities and allow restart',()=>{
  const h=new ClientHealth();
  assert.equal(h.start(-5),false);
  assert.ok(h.start(1000));
  assert.equal(h.start(),false);
  const link={clockMs:235,jitterMs:22,samples:4,echo:1024,url:'PRIVATE',token:'PRIVATE'};
  drive(h,10,{link});
  drive(h,2,{gap:75,link});
  h.sample({...frame,continuous:false,gap:70000});
  assert.equal(h.snapshot().elapsedMs,310);
  drive(h,2,{gap:55,world:true,link});
  drive(h,37,{world:true,link});
  const result=h.report;
  assert.deepEqual(result.modes,['classic','3d']);
  assert.equal(result.longFrames,4);
  assert.equal(result.longestRun,2);
  assert.equal(result.timing.clockMs.count,2);
  assert.equal(result.timing.gap.max,75);
  assert.equal(result.timing.gpu,null);
  assert.ok(!JSON.stringify(result).includes('PRIVATE'));
  assert.ok(h.start());
  assert.equal(h.report,null);
  h.cancel();
  assert.equal(h.snapshot().elapsedMs,null);
});

function timerGl() {
  return {
    ext:{TIME_ELAPSED_EXT:1,GPU_DISJOINT_EXT:2},
    QUERY_RESULT_AVAILABLE:3,QUERY_RESULT:4,CURRENT_QUERY:5,
    getExtension(){return this.ext;},
    getQuery(){return this.active;},
    getParameter(){this.checks++;return this.disjoint;},
    createQuery(){return {};},
    beginQuery(kind,q){this.active=q;},
    endQuery(){this.active=null;},
    getQueryParameter(q,kind){
      if(kind===3) return this.ready;
      assert.equal(this.ready,true);
      assert.ok(!this.disjoint);
      this.results++;
      return 18000000;
    },
    deleteQuery(){this.deleted++;},
    results:0,deleted:0,checks:0,
  };
}

test('WebGL timer waits asynchronously, discards disjoint and stuck queries and avoids conflicts',()=>{
  const timer=new GpuTime(),gl=timerGl();
  const sample=now=>{const t=timer.begin(gl,now);timer.end();return t;};
  assert.equal(timer.begin({},0),null);
  assert.equal(sample(0),null);
  assert.equal(sample(110),null);
  assert.equal(gl.checks,1); // No disjoint read while the result is unavailable.
  assert.equal(gl.results,0);
  gl.disjoint=gl.ready=true;
  assert.equal(sample(150),null);
  assert.equal(gl.results,0);
  assert.equal(gl.deleted,1);
  gl.disjoint=false;
  assert.equal(sample(260),18);
  assert.equal(sample(1500),null); // Even a ready result can be stale.
  assert.equal(gl.results,1);
  timer.reset();
  assert.equal(gl.deleted,4);
  gl.active={external:true};
  assert.equal(sample(1800),null);
  assert.ok(gl.active.external);
  assert.equal(timer.query,null);
});

test('a stuck timer retires without reading a result or repeatedly checking disjoint',()=>{
  const timer=new GpuTime(),gl=timerGl();
  for (const now of [0,120,160,240,500,990]) {
    assert.equal(timer.begin(gl,now),null);
    timer.end();
  }
  assert.equal(gl.checks,1);
  assert.equal(gl.deleted,0);
  timer.begin(gl,1050);
  timer.end();
  assert.equal(gl.checks,2);
  assert.equal(gl.deleted,1);
  assert.equal(gl.results,0);
  timer.reset();
});

test('reports count applied resource limits and only continuous scale changes',()=>{
  const h=new ClientHealth();
  h.start(1600);
  drive(h,25,{resourcePressure:'memory'});
  drive(h,25,{resourcePressure:'assets',scale:.85});
  h.reset();
  drive(h,50,{scale:1});
  assert.equal(h.report.scaleChanges,1);
  assert.equal(h.report.limitedFrames,50);
});

test('the live view handles CPU, GPU, network and fixed-quality policies independently',()=>{
  function run({cpu=0,gap=40,link,glTiming=false,adaptiveQuality=true}) {
    const m=makeWebGL2Mock(800,500);
    if(glTiming) Object.assign(m.gl,timerGl(),{ready:true});
    const {scene,options}=crowdScene(3);
    const view=new SpriteView(m.canvas,scene,null,{deviceMemory:8,adaptiveQuality});
    for(let i=0;i<=120;i++)view.draw(scene.spawn,i*gap,{...options,workMs:cpu,link});
    return view;
  }
  const cpu=run({cpu:21});
  assert.equal(cpu.tuning,'cpu');
  assert.equal(cpu.qualityLevel,2);
  assert.equal(cpu.renderScale,1);
  const gpu=run({glTiming:true});
  assert.equal(gpu.tuning,'gpu');
  assert.equal(gpu.renderScale,0.7);
  assert.equal(gpu.cache.maxConcurrent,2);
  const network=run({gap:16,link:{clockMs:250,samples:12}});
  assert.equal(network.health.networkBusy,true);
  assert.equal(network.qualityLevel,0);
  assert.equal(network.renderScale,1);
  const fixed=run({adaptiveQuality:false,glTiming:true});
  assert.equal(fixed.tuning,'fixed');
  assert.equal(fixed.renderScale,1);
  assert.equal(fixed.cache.maxConcurrent,4);
});

test('sustained CPU work reduces animation cost without resizing at startup, cut or recovery',()=>{
  const {scene,options}=crowdScene(3);
  const {canvas}=makeWebGL2Mock(800,500);
  const view=new SpriteView(canvas,scene);
  let time=0;
  const draw=(gap,workMs)=>{
    view.draw(scene.spawn,time+=gap,{...options,workMs});
    assert.equal(canvas.width,800);
    assert.equal(view.renderScale,1);
  };
  view.health.start(8000);
  for (let n=0;n<2;n++) {
    for(let i=0;i<=50;i++) draw(40,18);
    assert.equal(view.qualityLevel,2);
    assert.equal(view.tuning,'cpu');
    if (!n) view.switchScene(scene);
  }
  for(let i=0;i<500;i++) draw(16,0);
  assert.equal(view.qualityLevel,0);
  assert.equal(view.health.report.scaleChanges,0);
  assert.equal(view.health.report.maxLevel,2);
});

test('GPU contention can still lower density after a CPU-only period at the lowest animation rate',()=>{
  const {scene,options}=crowdScene(2);
  const {canvas,gl}=makeWebGL2Mock(800,500);
  Object.assign(gl,timerGl(),{ready:false});
  const view=new SpriteView(canvas,scene);
  const draw=i=>view.draw(scene.spawn,i*40,{...options,workMs:20});
  for (let i=0;i<=60;i++) draw(i);
  assert.equal(view.qualityLevel,2);
  assert.equal(view.renderScale,1);
  view.health.start(2400);
  gl.ready=true;
  for (let i=61;i<=120;i++) draw(i);
  assert.equal(view.renderScale,.7);
  assert.equal(view.health.report.scaleChanges,2);
  assert.ok(view.health.report.issues.includes('gpu'));
});

test('cache and queue limits survive a simultaneous GPU diagnosis and release after recovery',()=>{
  const {scene,options}=crowdScene(2);
  const view=new SpriteView(makeWebGL2Mock().canvas,scene,null,{deviceMemory:8});
  view.draw(scene.spawn,0,options);
  const h=view.health;
  drive(h,50,{gpu:18,textureBytes:frame.textureLimit+1});
  assert.equal(h.resourcePressure,null);
  drive(h,50,{gpu:18,queued:5});
  assert.equal(h.strategy,'gpu');
  assert.equal(h.resourcePressure,'assets');
  view.frameBudget.level=2;
  view.draw(scene.spawn,16,options);
  assert.equal(view.cache.maxConcurrent,1);
  assert.equal(view.resourceBudget.sliceMs,0);
  assert.equal(view.cache.maxUploadBytesPerFrame,2*1024*1024);
  drive(h,50,{gpu:18,textureBytes:frame.textureLimit+1});
  assert.equal(h.snapshot().resourcePressure,'memory');
  drive(h,198,{gpu:18});
  assert.equal(h.resourcePressure,'memory');
  drive(h,2,{gpu:18});
  view.draw(scene.spawn,32,options);
  assert.equal(view.cache.maxConcurrent,2);
  assert.equal(view.resourcePressure,null);
});

test('alternating non-resource signals cannot leave an expired cache limit in force',()=>{
  const h=new ClientHealth();
  drive(h,100,{queued:8});
  assert.equal(h.strategy,'assets');
  for (let i=0;i<4;i++) drive(h,50,i%2 ? {cpu:14} : {gpu:16});
  assert.equal(h.resourcePressure,null);
  assert.equal(h.strategy,'balanced');
});

test('a single severe foreground freeze is reported while hidden time and cutovers are excluded',()=>{
  const {scene,options}=crowdScene(2);
  const view=new SpriteView(makeWebGL2Mock(800,500).canvas,scene);
  view.draw(scene.spawn,10,options);
  view.health.start(1000);
  for(let i=1;i<=20;i++) view.draw(scene.spawn,10+i*16,options);
  view.pauseMeasurements();
  view.draw(scene.spawn,60000,options);
  assert.equal(view.health.run.stats.elapsed,320);
  view.switchScene(scene);
  view.draw(scene.spawn,70000,options);
  assert.equal(view.health.run.stats.elapsed,320);
  view.draw(scene.spawn,70300,options);
  for(let i=1;i<=24;i++) view.draw(scene.spawn,70300+i*16,options);
  assert.equal(view.health.report.activeMs,1004);
  assert.equal(view.health.report.longFrames,1);
  assert.deepEqual(view.health.report.issues,['pacing']);
});

test('scheduled network protection defers speculative reads only and resumes on recovery',async()=>{
  const {scene,options}=crowdScene(1);
  const reads=[];
  const view=new SpriteView(makeWebGL2Mock(800,500).canvas,scene,null,
    {warmAsset:async name=>{reads.push(name);return 128;}});
  for(let n=0;n<=60;n++) view.draw(scene.spawn,n*16,{...options,link:{samples:12,clockMs:230}});
  assert.equal(view.health.networkBusy,true);
  scene.groundImages=[{texture:'east',x:688,y:80,w:64,h:64}];
  view.refreshSceneGeometry();
  view.draw(scene.spawn,976,options);
  view.draw({x:324,y:200},992,options);
  await new Promise(resolve=>setImmediate(resolve));
  assert.deepEqual(reads,[]);
  assert.equal(view.drawnSprites,4);
  for(let n=1;n<=99;n++) view.draw(scene.spawn,992+n*16,options);
  assert.equal(view.health.networkBusy,false);
  view.draw({x:325,y:200},2592,options);
  await new Promise(resolve=>setImmediate(resolve));
  assert.deepEqual(reads,['east']);
  assert.equal(view.renderScale,1);
});

test('early CPU relief leaves pixels intact, accounts for separate gaps and resets on a cut',()=>{
  const {scene,options}=crowdScene(2);
  for (const adaptiveQuality of [true,false]) {
    const {canvas}=makeWebGL2Mock(800,500);
    const view=new SpriteView(canvas,scene,null,{adaptiveQuality});
    let now=0;
    const draw=dt=>view.draw(scene.spawn,now+=dt,{...options,workMs:26});
    draw(0);
    view.health.start(1000);
    for(let i=0;i<4;i++)draw(32);
    assert.equal(view.qualityLevel,0);
    assert.equal(view.cpuLimited,adaptiveQuality);
    draw(32);
    assert.equal(view.qualityLevel,adaptiveQuality?1:0);
    let queries=0;
    view.gpuTime.begin=()=>{queries++;return null;};
    draw(451);
    assert.equal(queries,0);
    assert.equal(view.qualityLevel,adaptiveQuality?1:0);
    for(let i=0;i<13;i++)draw(32);
    assert.equal(queries,13);
    const report=view.health.report;
    assert.equal(report.delayedFrames,1);
    assert.equal(report.cpuLimitedFrames,adaptiveQuality?15:0);
    assert.equal(report.timing.gap.max,451);
    assert.equal(report.minScale,1);
    view.switchScene(scene);
    assert.equal(view.cpuLimited,false);
    assert.equal(view.resourceBudget.delayed(450),false);
  }
});

function indicator(platform='Win32',options={}) {
  const view={adaptiveQuality:true,resourceBudget:{overruns:2,lastCost:30},health:{issues:[]}};
  const doc={hidden:false,createElement:()=>({
    style:{},setAttribute(){},append(){},
    remove(){this.parentNode=null;button.dot=null;},
    animate(_,timing){
      if (options.fail) throw Error('animations disabled');
      assert.ok(Number.isFinite(timing.iterations));
      button.animations++;
      return {cancel(){button.cancels++;}};
    },
  })};
  const button={title:'check',ownerDocument:doc,animations:0,cancels:0,append(dot){
    this.dot=dot;
    dot.parentNode=this;
  }};
  const navigator={platform,connection:{}};
  const reduced={matches:false};
  const update=pressureSignal(button,view,{navigator,reduced,...options});
  return {button,view,navigator,reduced,update,doc};
}

test('classic pressure indicator requires sustained work and retires on recovery or GPU pressure',()=>{
  const {view,button,update,doc}=indicator();
  view.resourceBudget.overruns=1;
  update(5);
  assert.equal(button.animations,0);
  view.resourceBudget.overruns=2;
  update(30);
  update(65);
  assert.equal(button.animations,1);
  view.resourceBudget.lastCost=12;
  update(175);
  assert.ok(button.dot);
  update(600);
  assert.equal(button.cancels,1);
  assert.equal(button.title,'check');
  view.resourceBudget.lastCost=30;
  update(650);
  view.health.issues=['gpu'];
  update(680);
  assert.equal(button.cancels,2);
  view.health.issues=[];
  view.worldRenderer={};
  update(720);
  assert.ok(!button.dot);
  view.worldRenderer=null;
  update(750);
  doc.hidden=true;
  update(780);
  assert.equal(button.cancels,3);
  assert.equal(button.dot,null);
});

test('busy feedback works without animation and respects user preferences',()=>{
  for (const platform of ['MacIntel','iPhone','Linux armv8l']) {
    const {button,update}=indicator(platform);
    update(30);
    assert.ok(button.dot);
    assert.equal(button.animations,0);
  }
  const {update,reduced,navigator,button}=indicator();
  update(30);
  reduced.matches=true;
  update(300);
  assert.equal(button.cancels,1);
  reduced.matches=false;
  navigator.connection.saveData=true;
  update(600);
  assert.equal(button.animations,1);
  for (const opts of [{animatePressure:false},{fail:true}]) {
    const fallback=indicator('Win32',opts);
    fallback.update(10);
    assert.ok(fallback.button.dot);
    assert.equal(fallback.button.animations,0);
  }
});
