import test from 'node:test';
import assert from 'node:assert/strict';
import {FramePacer,playing,startFrameLoop,watchFrameInput} from '../frame-pacing.mjs';
import {SpriteView} from '../renderer.mjs';
import {makeWebGL2Mock} from './webgl-mock.mjs';
import {crowdScene} from '../../examples/crowd-view.mjs';

test('time based caps remain stable across refresh rates and never double-submit',()=>{
  for (const hz of [30,50,60,75,90,120,144,165]) {
    const p=new FramePacer();
    let watch=0,idle=0;
    for (let i=0;i<13*hz;i++) {
      const now=1000*i/hz;
      const drew=p.due(now,{});
      if (now<1500) assert.ok(drew);
      if (now>=2000 && now<7000 && drew) watch++;
      if (now>=9000 && drew) idle++;
    }
    assert.ok(Math.abs(watch-150)<=1,String(hz));
    assert.ok(Math.abs(idle-60)<=1,String(hz));
    assert.equal(p.drawn+p.skipped,13*hz);
    assert.ok(p.callbackGap<1000/hz+.01);
    assert.equal(p.target,15);
    assert.ok(p.due(13000,{},true));
    assert.equal(p.target,0);
  }
});

function quiet(view={}) {
  const p=new FramePacer();
  p.due(0,view);
  p.due(8000,view);
  assert.equal(p.target,15);
  return p;
}

test('personal updates, camera input and approaching threats bypass the idle deadline',()=>{
  for (const u of [{result:1},{result:8},{mapDelta:{}},{rejected:{}},
    {events:[{attacker:'hero'}]},{events:[{target:'hero'}]}]) {
    const p=quiet();
    p.receive(u,'hero');
    assert.ok(p.due(8001,{}));
    assert.equal(p.target,0);
  }
  const p=quiet();
  p.receive({result:2},'hero');
  assert.equal(p.due(8001,{}),false);
  p.receive({events:[{attacker:'a',target:'b'}]},'hero');
  assert.equal(p.due(8016,{}),false);
  assert.equal(p.target,30);
  assert.equal(p.due(8034,{}),true);
  const root=new EventTarget(),dispose=watchFrameInput(p,root);
  root.dispatchEvent(new Event('pointermove'));
  assert.equal(p.due(8035,{}),false);
  root.dispatchEvent(new Event('pointerdown'));
  assert.equal(p.due(8036,{}),true);
  dispose();
  p.pending=false;
  root.dispatchEvent(new Event('keydown'));
  assert.equal(p.pending,false);
  for (const phase of [1,2,3,4,9]) assert.ok(playing({},{state:{phase}}));
  for (const sample of [{motion:{moving:true}},{phase:1},{phase:2},{displayWaiting:true},{catchupBacklogUs:5}])
    assert.ok(playing(sample));
  for (const panel of [{pendingApproach:{}},{personalWindup:true}]) assert.ok(playing({},panel));
  assert.ok(!playing({phase:3},{state:{phase:0}}));
});

test('measurements, map landings, newly resident textures and opt-out run at native cadence',()=>{
  for (const view of [{health:{run:{}}},{transition:{record:{}}},{cache:{readyRevision:1}},
    {cache:{queuedCount:2}},{deferredCatalog:['owner']},{chunkCache:{jobs:new Set([1])}}]) {
    const p=quiet();
    assert.ok(p.due(8016,view));
    assert.equal(p.target,0);
  }
  assert.ok(quiet().due(8016,{},false,false));
  const p=quiet();
  p.reset();
  assert.ok(p.due(90000,{}));
  assert.equal(p.callbackGap,0);
  assert.equal(p.fallbacks,0);
});

test('late slots do not accumulate, real stalls survive and trigger bounded fallback',()=>{
  const p=quiet();
  assert.ok(p.due(8320,{}));
  assert.equal(p.callbackGap,320);
  assert.equal(p.due(8335,{}),false);
  assert.ok(p.due(8600,{}));
  assert.equal(p.reason,'recovery');
  assert.equal(p.fallbacks,1);
  assert.equal(p.callbackGap,265);
  p.due(38599,{});
  assert.equal(p.target,0);
  p.due(41000,{});
  assert.equal(p.target,30);
});

test('idle intervals cannot drive a downscale, native slow submissions still can',()=>{
  const {scene,options}=crowdScene(2);
  const view=new SpriteView(makeWebGL2Mock().canvas,scene);
  for (let i=0;i<60;i++) view.draw(scene.spawn,i*67,{...options,callbackGapMs:33,paced:true});
  assert.equal(view.qualityLevel,0);
  assert.equal(view.renderScale,1);
  for (let i=60;i<90;i++) view.draw(scene.spawn,i*67,options);
  assert.ok(view.qualityLevel>0);
});

test('foreground pulse wakes immediately, handoff cancels its loser and visibility stops timers',()=>{
  const timeouts=new Map(),raf=new Map();
  let id=0,now=0;
  const host={navigator:{platform:'Win32'},chrome:{},document:{hidden:false},
    performance:{now:()=>now},setTimeout:(fn,delay)=>{timeouts.set(++id,{fn,delay});return id;},
    clearTimeout:key=>timeouts.delete(key),
    requestAnimationFrame:fn=>{raf.set(++id,fn);return id;},cancelAnimationFrame:key=>raf.delete(key)};
  const display=stamp=>{
    assert.equal(raf.size,1);
    const [key,fn]=[...raf][0];
    raf.delete(key);
    now=Math.max(now+1,stamp);
    fn(stamp);
  };
  const pulse=(stamp,expected)=>{
    assert.equal(timeouts.size,1);
    const [key,{fn,delay}]=[...timeouts][0];
    timeouts.delete(key);
    assert.equal(delay,expected);
    now=stamp;
    fn();
  };
  const p=new FramePacer(),draws=[];
  const stop=startFrameLoop(p,t=>{if (!host.document.hidden && p.due(t,{})) draws.push(t);},host);
  display(0);display(8000);
  pulse(8016,16);
  assert.deepEqual(draws,[0,8000]);
  p.wake();p.wake();
  pulse(8020,0);
  assert.equal(raf.size,1);
  pulse(8040,20);
  display(8035); // stale RAF timestamp immediately after a timer won
  assert.deepEqual(draws,[0,8000,8020,8040,8041]);
  for (let i=1;i<=12;i++) display(8056+i*16);
  assert.deepEqual([...timeouts.values()].map(t=>t.delay),[80]);
  display(18000);
  assert.equal(timeouts.size,1);
  host.document.hidden=true;
  p.reset();
  assert.equal(timeouts.size,0);
  display(18100);
  assert.equal(timeouts.size,0);
  host.document.hidden=false;
  p.reset();
  display(80000);
  assert.equal(draws.at(-1),80000);
  stop();
  assert.equal(raf.size+timeouts.size,0);
});

test('touch browsers stay on their own refresh clock while idle',()=>{
  const p=new FramePacer();
  let cb,alarm;
  const host={performance:{now:()=>0},navigator:{platform:'iPhone',maxTouchPoints:5},document:{hidden:false},
    requestAnimationFrame:fn=>{cb=fn;return 1;},cancelAnimationFrame(){},
    setTimeout(fn){alarm=fn;return 1;},clearTimeout(){alarm=null;}};
  const stop=startFrameLoop(p,now=>p.due(now,{}),host);
  cb(0);cb(8000);cb(8016);
  assert.equal(p.target,15);
  assert.equal(p.skipped,1);
  assert.equal(alarm,null);
  stop();
});

test('one foreground clock covers missing refresh callbacks and yields on resume',()=>{
  const p=new FramePacer(),frames=[],timers=new Map(),callbacks=new Map();
  const doc=new EventTarget(),host=new EventTarget();
  let id=0,t=0,ready=false;
  doc.hidden=false;
  Object.assign(host,{navigator:{platform:'iPhone'},document:doc,performance:{now:()=>t},
    requestAnimationFrame:fn=>{callbacks.set(++id,fn);return id;},
    cancelAnimationFrame:key=>callbacks.delete(key),
    setTimeout:(fn,delay)=>{timers.set(++id,{fn,due:t+delay});return id;},
    clearTimeout:key=>timers.delete(key)});
  const refresh=(wall,stamp=wall)=>{
    assert.equal(callbacks.size,1);
    const [key,fn]=[...callbacks][0];
    callbacks.delete(key);
    t=wall;
    fn(stamp);
  };
  const alarm=(due,wall=due)=>{
    assert.equal(timers.size,1);
    const [key,task]=[...timers][0];
    assert.equal(task.due,due);
    timers.delete(key);
    t=wall;
    task.fn();
  };
  const stop=startFrameLoop(p,now=>{
    if (p.recovering && p.recoveryFrames===1) p.reset();
    if (p.due(now,{},true)) frames.push(now);
  },host,()=>ready);
  assert.equal(timers.size,0);
  ready=true;
  p.reset();
  refresh(16);
  alarm(80); // healthy refresh moves the deadline forward
  assert.deepEqual(frames,[16]);
  alarm(96);
  assert.equal(callbacks.size,1);
  alarm(130,900); // delayed timers never replay missed frames
  assert.deepEqual(frames,[16,96,900]);
  assert.ok(p.recovering);
  refresh(905,870);
  assert.equal(p.recovering,false);
  assert.equal(frames.length,3);
  refresh(920);
  assert.deepEqual(frames,[16,96,900,920]);
  assert.equal(p.snapshot().maxRefreshGap,889);
  assert.equal(p.recoveryEpisodes,1);
  assert.equal(p.recoveryFrames,2);
  doc.hidden=true;
  doc.dispatchEvent(new Event('visibilitychange'));
  p.wake();
  assert.equal(timers.size,0);
  doc.hidden=false;
  doc.dispatchEvent(new Event('visibilitychange'));
  host.dispatchEvent(new Event('pagehide'));
  assert.equal(timers.size,0);
  host.dispatchEvent(new Event('pageshow'));
  alarm(1000);
  assert.equal(p.recoveryEpisodes,2);
  ready=false;
  alarm(1034);
  assert.equal(p.recovering,false);
  assert.equal(timers.size,0);
  ready=true;
  refresh(1060);
  stop();
  host.dispatchEvent(new Event('pageshow'));
  assert.equal(callbacks.size+timers.size,0);
});

test('a single sparse Windows refresh does not impose a second 80 ms stall',()=>{
  let wall=0,id=0;
  const callbacks=new Map(),alarms=new Map(),host=new EventTarget(),document=new EventTarget();
  document.hidden=false;
  Object.assign(host,{document,navigator:{platform:'Win32'},chrome:{},performance:{now:()=>wall},
    requestAnimationFrame:fn=>{callbacks.set(++id,fn);return id},
    cancelAnimationFrame:k=>callbacks.delete(k),
    setTimeout:(fn,ms)=>{alarms.set(++id,{fn,due:wall+ms});return id},
    clearTimeout:k=>alarms.delete(k)});
  const p=new FramePacer(),frames=[];
  const stop=startFrameLoop(p,t=>{p.due(t,{},true);frames.push(t)},host);
  function next(list,t){
    assert.equal(list.size,1);
    const [key,v]=[...list][0];
    list.delete(key);wall=t;
    if(list===alarms){assert.equal(v.due,t);v.fn()}else v(t);
  }
  next(alarms,80);
  next(callbacks,100);
  next(alarms,114);
  next(alarms,134);
  assert.equal(p.recoveryEpisodes,1);
  next(callbacks,150);next(callbacks,166);
  next(alarms,168);
  assert.deepEqual(frames,[80,100,134,150,166]);
  assert.equal([...alarms.values()][0].due,246);
  stop();
  assert.equal(callbacks.size+alarms.size,0);
});
