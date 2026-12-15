import test from 'node:test';
import assert from 'node:assert/strict';
import {SceneResidency,FrameBudget} from '../scene-residency.mjs';

test('stale map loads retire without publishing, failed keys do not spin, visible assets stay pinned', async ()=>{
  const step=()=>new Promise(resolve=>setImmediate(resolve));
  const released=[],fail=[],started=[];
  let resume;
  const q=new SceneResidency({capacity:1,concurrency:1,release:x=>released.push(x),onError:k=>fail.push(k),
    load:async k=>{
      started.push(k);
      if(k==='old')await new Promise(resolve=>{resume=resolve;});
      if(k==='bad')throw Error();
      return k;
    }});
  q.update(['old','skipped']);await step();
  q.update(['a','b','bad']);resume();await step();
  q.update(['a','b','bad']);await step();
  assert.deepEqual(started,['old','a','b','bad']);
  assert.deepEqual(fail,['bad']);
  assert.deepEqual(released,['old']);
  assert.equal(q.get('b'),'b');
  q.update(['a']);assert.deepEqual(released,['old','b']);
  q.dispose();q.dispose();assert.deepEqual(released,['old','b','a']);
});
test('frame budget holds through pauses and recovers gradually',()=>{
  const b=new FrameBudget();
  assert.equal(b.sample(10000),0);
  for(let i=0;i<30;i++)b.sample(40);
  assert.equal(b.level,2);
  for(let i=0;i<250;i++)b.sample(16);
  assert.equal(b.level,1);
});

test('suspension frees cold chunks, retires late work and waits for new demand',async()=>{
  const released=[], started=[];
  const step=()=>new Promise(resolve=>setImmediate(resolve));
  let finish;
  const q=new SceneResidency({capacity:4,concurrency:1,release:x=>released.push(x),
    load:key=>{
      started.push(key);
      return key==='late' ? new Promise(resolve=>{finish=resolve;}) : key;
    }});
  q.update(['old','hot']);
  await step();
  q.update(['hot','late','extra']);
  await step();
  q.suspend(); q.suspend();
  assert.deepEqual(released,['old']);
  finish('late');
  await step();
  assert.deepEqual(released,['old','late']);
  assert.deepEqual(started,['old','hot','late']);
  assert.equal(q.get('hot'),'hot');
  q.update(['hot','new']);
  await step();
  assert.deepEqual(started,['old','hot','late','new']);
  q.dispose();
});
