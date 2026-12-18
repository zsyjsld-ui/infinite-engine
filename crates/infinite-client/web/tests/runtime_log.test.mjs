import test from 'node:test';
import assert from 'node:assert/strict';
import {RuntimeLog,previousEvents} from '../runtime-log.mjs';

function fixture(){
  let t=0;
  const h=new EventTarget();
  const doc=new EventTarget();
  doc.hidden=false;
  Object.assign(h,{performance:{now:()=>t},document:doc,
    setInterval:fn=>{h.sample=fn;return 1},clearInterval:()=>{h.sample=null}});
  Object.defineProperty(h,'indexedDB',{get(){throw new Error('disabled')}});
  return {h,log:new RuntimeLog(h),at:n=>t=n};
}

test('blocked persistent storage still permits bounded numeric diagnostic exports',()=>{
  const {log,at}=fixture();
  log.add('token',{secret:1});
  for(let i=1;i<=300;i++){
    at(i*300);
    log.add('close',{wt:1,code:1006,message:'private',url:'sensitive'});
    log.add('close',{wt:1,code:1007});
  }
  log.persist();
  const json=log.export(), x=JSON.parse(json);
  assert.equal(x.events.length,128);
  assert.equal(x.skipped,300);
  assert.equal(x.evicted,173);
  assert.equal(x.storage,'memory');
  assert.equal(x.events.at(-1).seq,301);
  assert.doesNotMatch(json,/token|private|sensitive/);
  const record={...x.events[0],extra:'private',data:{wt:1,code:'secret',arbitrary:'secret'}};
  const prior=previousEvents([record,{...record,event:'secret'},null]);
  assert.equal(prior.length,1);
  assert.deepEqual(prior[0].data,{wt:1});
  assert.doesNotMatch(JSON.stringify(prior),/secret|private/);
});

test('spikes, refresh recovery, background and context events survive without payloads',()=>{
  const {h,log,at}=fixture();
  const p={callbackGap:82,nativeGapMs:120,nativeLagMs:6,timerLateMs:12,recovering:true};
  const stop=log.watch(p);
  at(300);
  log.frame(p,3,{clockMs:256,jitterMs:60,buffered:7000,token:'sensitive'},8);
  at(700);
  log.frame({...p,callbackGap:16,recovering:false},1,{clockMs:17},0);
  at(5000);h.sample();
  const data=log.events.at(-1).data;
  assert.equal(data.rttMs,256);
  assert.equal(data.frames,2);
  assert.equal(data.fallbackFrames,1);
  assert.equal(data.timerLateMs,12);
  assert.equal(data.nativeGapMs,120);
  assert.equal(p.nativeGapMs,0);
  h.document.hidden=true;
  h.document.dispatchEvent(new Event('visibilitychange'));
  h.dispatchEvent(new Event('webglcontextlost'));
  h.dispatchEvent(new Event('error'));
  at(10000);h.sample();
  assert.deepEqual(log.events.slice(-3).map(x=>x.event),['hidden','context_lost','error']);
  assert.equal(log.events.filter(x=>x.event==='recovery').length,2);
  assert.doesNotMatch(log.export(),/sensitive/);
  stop();
  assert.equal(h.sample,null);
});
