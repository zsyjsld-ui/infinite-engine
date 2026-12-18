import test from 'node:test';
import assert from 'node:assert/strict';
import {RuntimeLog, previousEvents} from '../runtime-log.mjs';
import {incidentSummary,restore} from '../incidents.mjs';
import {CombatTiming} from '../combat-timing.mjs';

function clock() {
  let now=0;
  const host={document:{hidden:false},performance:{now:()=>now}};
  const log=new RuntimeLog(host);
  const at=t=>{now=t*1000};
  const sample=(t,data={})=>{
    at(t);
    log.add('window',{hidden:0,frames:300,worstGapMs:17,...data});
  };
  return {log,host,at,sample,read:()=>JSON.parse(log.incidentBundle())};
}

test('capture before, trigger and after across ordinary eviction and restart',()=>{
  const {log,at,sample,read}=clock();
  for(let t=5;t<40;t+=5) sample(t);
  sample(40,{worstGapMs:250,rttMs:320});
  at(41);
  log.add('combat',{confirmMs:301,account:'private'});
  assert.equal(read().incidents[0].complete,false);
  for(let t=45;t<=55;t+=5) sample(t);
  sample(60,{worstGapMs:500});
  for(let t=65;t<1400;t+=5) sample(t);
  const data=read();
  assert.ok(data.evicted>0 && !log.events.some(e=>e.upMs===40000));
  assert.equal(data.suppressed,1);
  assert.equal(data.incidents.length,1);
  assert.match(incidentSummary(data),/画面停顿、网络延迟、战斗确认延迟/);
  assert.match(incidentSummary(data),/内存/);
  const c=data.incidents[0];
  assert.ok(c.complete && !c.beforeTruncated && !c.afterTruncated);
  assert.deepEqual(c.events.map(e=>e.upMs/1000),[10,15,20,25,30,35,40,41,45,50,55]);
  assert.deepEqual(c.signals.map(s=>s.code),['frame_stall','link_delay','combat_delay']);
  assert.equal(c.repeats,1);
  assert.ok(!JSON.stringify(c).includes('private'));
  c.events[0].data.token='private';
  c.signals.push({code:'private'});
  c.events[0].url='private';
  const restored=restore(c,previousEvents);
  assert.ok(restored.complete && restored.restored && !JSON.stringify(restored).includes('private'));
  c.events[1].run++;
  assert.equal(restore(c,previousEvents),null);
  assert.equal(restore({events:'private'},previousEvents),null);
});

test('background, normal close and skipped acknowledgements are not live stalls',()=>{
  const {log,at,sample,read,host}=clock();
  sample(5,{hidden:1,worstGapMs:600,rttMs:600,bufferedBytes:60000,fallbackFrames:25});
  log.add('close',{unexpected:0,code:1000});
  const timing=new CombatTiming();
  timing.sent(1,'attack',0);
  assert.equal(timing.confirm(2,1000),undefined);
  host.document.hidden=true;
  timing.sent(3,'attack',0);
  log.combat(timing.confirm(3,500));
  host.document.hidden=false;
  assert.equal(read().incidents.length,0);
  assert.equal(read().recent.length,3);
  assert.match(incidentSummary(read()),/未触发/);
  at(6);
  timing.sent(4,'attack',100,321,true);
  log.combat(timing.confirm(4,350));
  assert.equal(timing.confirm(4,560),undefined);
  at(7);
  log.add('close',{unexpected:1,code:1006});
  const c=read().incidents[0];
  assert.deepEqual(c.signals.map(h=>h.code),['combat_delay','disconnect']);
  assert.deepEqual(c.events.at(-2).data,{confirmMs:250,queuedBytes:321,uplinkBusy:1});
  assert.ok(c.beforeTruncated && !c.complete);
});

test('bounded under event storms, incomplete on long pause, newest three retained',()=>{
  const {log,at,sample,read}=clock();
  for(let i=0;i<65;i++) {
    at(i/4);
    log.add('error');
    log.add('rejection');
  }
  assert.ok(read().incidents[0].afterTruncated && !read().incidents[0].complete);
  assert.ok(read().incidents[0].events.length<=81);
  at(100);log.add('context_lost');
  sample(150,{fallbackFrames:15,bufferedBytes:32768});
  assert.ok(read().incidents[1].afterTruncated && !read().incidents[1].complete);
  at(250);log.add('scene',{elapsedMs:8000});
  const data=read();
  assert.equal(data.incidents.length,3);
  assert.deepEqual(data.incidents.map(c=>c.signals[0].code),['scene_wait','refresh_stall','context_lost']);
  assert.equal(data.storage,'memory');
});

test('continuous lag keeps the original onset, quiet recovery allows a new case',()=>{
  const {sample,read}=clock();
  for (let t=5;t<=420;t+=5) sample(t,{rttMs:320});
  assert.equal(read().incidents.length,1);
  assert.equal(read().incidents[0].events.at(-1).upMs,20000);
  sample(425);
  sample(480,{rttMs:330});
  assert.equal(read().incidents.length,2);
});
