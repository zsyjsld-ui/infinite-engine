import test from 'node:test';
import assert from 'node:assert/strict';
import {TransitionMonitor} from '../gpu-time.mjs';
import {ResourceBudget} from '../resource-budget.mjs';
import {SpriteView} from '../renderer.mjs';
import {BoundedTextureCache} from '../texture-cache.mjs';
import {makeWebGL2Mock} from './webgl-mock.mjs';
import {crowdScene} from '../../examples/crowd-view.mjs';

function syncGl() {
  return {
    SYNC_GPU_COMMANDS_COMPLETE:1, TIMEOUT_EXPIRED:2,
    ALREADY_SIGNALED:3, CONDITION_SATISFIED:4, WAIT_FAILED:5,
    issued:0, retired:0, polls:0, state:2,
    fenceSync(condition,flags) {
      assert.equal(condition,this.SYNC_GPU_COMMANDS_COMPLETE);
      assert.equal(flags,0);
      assert.equal(this.issued,this.retired);
      return ++this.issued;
    },
    clientWaitSync(sync,flags,timeout) {
      assert.equal(sync,this.issued);
      assert.deepEqual([flags,timeout],[0,0]);
      this.polls++;
      return this.state;
    },
    deleteSync(sync) {assert.equal(sync,++this.retired);}
  };
}

const sample={continuous:true,cpu:3,uploadMs:1,gpu:null,gap:16};

test('GPU timer initialization stays off cold draws, immediate landings and unsignalled fences',()=>{
  const {gl,canvas}=makeWebGL2Mock();
  Object.assign(gl,syncGl());
  const {scene,options}=crowdScene(1);
  const view=new SpriteView(canvas,scene);
  let queries=0;
  view.gpuTime.begin=()=>{queries++;return null;};
  const draw=t=>view.draw(scene.spawn,t,options);
  draw(0);
  assert.equal(queries,0);
  draw(16);
  assert.equal(queries,1);
  view.switchScene(scene);
  draw(32);
  draw(48);
  draw(64);
  assert.equal(queries,1);
  gl.state=gl.ALREADY_SIGNALED;
  draw(80);
  assert.equal(queries,2);
});

test('a normal one-frame GPU delay never throttles uploads, sustained delay yields without blocking',()=>{
  const gl=syncGl(), monitor=new TransitionMonitor();
  const record=monitor.start(gl,-6,-2);
  const budget=new ResourceBudget(()=>0);
  for(let i=0;i<12;i++){
    if (i===2) gl.state=gl.ALREADY_SIGNALED;
    if (i===3) gl.state=gl.TIMEOUT_EXPIRED;
    if (i===5) gl.state=gl.CONDITION_SATISFIED;
    const gpuBusy=monitor.pending(gl);
    assert.equal(gpuBusy,i===4);
    budget.sample({...sample,gpuBusy});
    if (i===4) assert.equal(budget.sliceMs,0);
    monitor.submitted(gl,i*16+(i>=3 ? 70 : 0),{...sample,gpu:i===7 ? 8 : null},true);
  }
  assert.equal(record.switchMs,4);
  assert.equal(record.firstSubmitMs,6);
  assert.equal(record.peakSubmitGapMs,86);
  assert.equal(record.longGaps,1);
  assert.equal(record.peakGpuMs,8);
  assert.equal(record.pacedFrames,1);
  assert.equal(record.fenceChecks,11);
  assert.equal(gl.issued,gl.retired);
  assert.equal(monitor.record,null);
  assert.equal(monitor.pending(gl),false);
  assert.equal(gl.polls,11);
  assert.ok(budget.sliceMs>0);
});

test('failed, absent and stuck fences cannot lock out resources, context changes retire the old marker',()=>{
  for (const state of [2,5]) {
    const gl=syncGl(),monitor=new TransitionMonitor();
    gl.state=state;
    const record=monitor.start(gl,0);
    for(let i=0;i<10;i++){
      const pending=monitor.pending(gl);
      if(i>=4) assert.equal(pending,false);
      monitor.submitted(gl,i*16,sample,true);
    }
    assert.equal(record.peakGpuMs,null);
    assert.equal(gl.retired,1);
    assert.equal(gl.issued,1);
    assert.equal(gl.polls,state===2 ? 4 : 1);
    monitor.start(gl,1);
    monitor.submitted(gl,0,sample);
    assert.equal(monitor.pending({}),false);
    assert.equal(gl.retired,2);
    const noTimer=monitor.start({},1);
    for(let i=0;i<12;i++)monitor.submitted({},i*16,sample);
    assert.equal(noTimer.fenceChecks,0);
    assert.equal(noTimer.frames,12);
  }
});

test('a driver exception disables optional feedback without interrupting the draw',()=>{
  for (const method of ['fenceSync','clientWaitSync','deleteSync']) {
    const gl=syncGl(),monitor=new TransitionMonitor();
    gl.state=gl.CONDITION_SATISFIED;
    gl[method]=()=>{throw Error('lost');};
    const record=monitor.start(gl,2);
    for(let i=0;i<12;i++){
      assert.equal(monitor.pending(gl),false);
      monitor.submitted(gl,i*16,sample,true);
    }
    assert.equal(record.frames,12);
    assert.equal(record.pacedFrames,0);
    assert.equal(monitor.gl,null);
  }
});

test('the active 3D context owns the marker and the health report keeps a detached cutover sample',()=>{
  const {canvas,gl}=makeWebGL2Mock();
  Object.assign(gl,syncGl());
  const world=syncGl();
  const {scene,options}=crowdScene(2);
  const view=new SpriteView(canvas,scene);
  view.setWorldRenderer({canvas:{},render(){},timingContext:world});
  view.health.start(1000);
  view.switchScene(scene,{keepWorldRenderer:true});
  for(let i=0;i<65;i++) view.draw(scene.spawn,i*16,options);
  assert.equal(world.issued,1);
  assert.equal(world.retired,1);
  assert.equal(gl.issued,0);
  const result=view.health.report.transition;
  assert.equal(result.frames,12);
  assert.equal(result.pacedFrames,2);
  view.switchScene(scene);
  view.draw(scene.spawn,2000,options);
  assert.equal(view.health.snapshot().transition.frames,1);
  assert.equal(gl.issued,1);
  view.pauseMeasurements();
  assert.equal(gl.retired,1);
  assert.equal(result.frames,12);
});

function cache() {
  return new BoundedTextureCache({uploadTexture:(_,w,h)=>({texture:{},width:w,height:h,bytes:w*h*4}),
    deleteTexture(){},maxUploadBytesPerFrame:4*1024*1024});
}
const image={width:512,height:512};

test('a cutover can change owner pins without giving a frame two upload allowances',()=>{
  const c=cache();
  c.beginFrame(7,{idle:{texture:'previous'}});
  for(let i=0;i<4;i++) c.request('old'+i,true,image);
  assert.equal(c.frameUploadedBytes,4*1024*1024);
  c.retirePending();
  c.beginFrame(7,{idle:{texture:'next'}});
  assert.deepEqual([...c.pinned],['next']);
  assert.equal(c.request('next',true,image),null);
  c.beginFrame(7);
  assert.equal(c.frameUploadedBytes,4*1024*1024);
  assert.equal(c.queuedCount,1);
  c.beginFrame(8);
  assert.ok(c.request('next',true,image));
  assert.equal(c.frameUploadedBytes,1024*1024);
});

test('backpressure only narrows secondary uploads and drains the rest on recovery',()=>{
  const c=cache();
  c.gpuBusy=true;
  assert.ok(c.request('near',false,image));
  assert.equal(c.request('far',false,image),null);
  assert.ok(c.request('player',true,image));
  assert.equal(c.queuedCount,1);
  c.gpuBusy=false;
  c.beginFrame(1);
  assert.equal(c.queuedCount,0);
  assert.ok(c.request('far'));
});

test('fifteen atlas slots preserve vertex order, palette binding and the overflow sprite',()=>{
  const {canvas,gl,drawLog}=makeWebGL2Mock();
  const units=[],batches=[];
  gl.uniform1i=(loc,unit)=>{if (loc.name.startsWith('uImage')) units.push(unit);};
  gl.bufferData=(_,data)=>batches.push(data.slice());
  const view=new SpriteView(canvas,{});
  const pal=view.registerPaletteLut('custom',new Uint8Array(1024));
  for (let i=0;i<16;i++) {
    view.quad({texture:{id:100+i},indexed:true},i,0,1,1,0,0,1,1,1,1,1,1,pal);
  }
  view.flush();
  assert.deepEqual(units,[0,2,3,4,5,6,7,8,9,10,11,12,13,14,15]);
  assert.deepEqual(drawLog.map(x=>x.vertices),[90,6]);
  assert.deepEqual(drawLog.map(x=>x.unit0),[100,115]);
  assert.ok(drawLog.every(x=>x.unit1===pal.texture.id));
  for(let i=0;i<16;i++) {
    const b=batches[i<15 ? 0 : 1],base=(i%15)*54;
    assert.equal(b[base],i);
    assert.equal(b[base+8],(i%15)*4+.5);
  }
});

test('an idle scene checks the landing once, then measures gaps without further GPU traffic',()=>{
  const gl=syncGl(), monitor=new TransitionMonitor();
  gl.state=gl.ALREADY_SIGNALED;
  const record=monitor.start(gl,100,102);
  for (let i=0;i<12;i++) {
    assert.equal(monitor.pending(gl),false);
    monitor.submitted(gl,117+i*16,sample,false);
  }
  assert.equal(record.firstSubmitMs,17);
  assert.equal(record.peakSubmitGapMs,16);
  assert.equal(record.fenceChecks,1);
  assert.equal(gl.issued,1);
  assert.equal(gl.retired,1);
});

test('a costly first draw cannot restart speculative work just because the gap was reset',()=>{
  const budget=new ResourceBudget(()=>0);
  budget.sample({...sample,gap:0,switchMs:4,cpu:7,decode:3});
  assert.equal(budget.sliceMs,0);
  for(const ms of [0,0,1,2]) {
    budget.sample(sample);
    assert.equal(budget.sliceMs,ms);
  }
  budget.sample({...sample,gap:0,switchMs:1});
  assert.equal(budget.sliceMs,2);
});
