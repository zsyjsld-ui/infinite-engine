import {test} from 'node:test';
import assert from 'node:assert/strict';
import {CombatTiming} from '../combat-timing.mjs';

test('only exact acknowledgements time combat, only the latest state draws',()=>{
  const t=new CombatTiming();
  assert.equal(t.latestLine(),'');
  t.sent(1n,5,0);
  t.sent(3n,6,3);
  t.confirm(0n,10);
  assert.equal(t.snapshot().pending,2);
  t.confirm(3n,23);
  t.sent(4n,5,25);
  t.confirm(4n,65);
  t.confirm(4n,69);
  t.submitted(75);
  t.sent(5n,7,79);
  t.reject(5n);
  t.confirm(5n,85);
  t.submitted(86);
  const {attacks,all,pending,rejected,skipped,merged}=t.snapshot();
  assert.deepEqual({pending,rejected,skipped,merged},{pending:0,rejected:1,skipped:1,merged:1});
  assert.deepEqual(all.confirmMs,{samples:2,p50:20,p95:40,max:40});
  assert.equal(all.inputToDrawMs.samples,1);
  assert.equal(attacks.confirmToDrawMs.p50,10);
  assert.equal(attacks.inputToDrawMs.p95,50);
  assert.equal(attacks.inputToGpuMs,null);
  assert.match(t.latestLine(),/确认 40 \/ 提交 50 \/ GPU —/);
});

test('timeout and history storage stay bounded even without authority replies',()=>{
  const t=new CombatTiming();
  for(let i=1n;i<=50n;i++) t.sent(i,5,0);
  assert.equal(t.snapshot().overflow,18);
  assert.equal(t.snapshot().pending,32);
  t.suspend();
  t.confirm(50n,10000);
  assert.equal(t.snapshot().all.confirmMs,null);
  for(let i=1;i<=200;i++){
    t.sent(BigInt(i),5,i);
    t.confirm(BigInt(i),2*i);
    t.submitted(2*i+3);
  }
  assert.deepEqual(t.snapshot().all.confirmMs,{samples:128,p50:136,p95:194,max:200});
});

test('optional GPU sample is nonblocking, bounded and cancelled across suspension',async()=>{
  const t=new CombatTiming();
  let pending=0,polls=0;
  const gl={
    SYNC_GPU_COMMANDS_COMPLETE:1,ALREADY_SIGNALED:2,TIMEOUT_EXPIRED:3,
    fenceSync(){assert.equal(pending++,0);return {};},
    deleteSync(){pending--;},flush(){},
    clientWaitSync(_,flags,timeout){
      assert.equal(flags+timeout,0);
      return ++polls===1 ? gl.TIMEOUT_EXPIRED : gl.ALREADY_SIGNALED;
    }
  };
  function send(seq){
    const at=performance.now();
    t.sent(seq,5,at);
    t.confirm(seq,at);
    t.submitted(at,gl);
  }
  send(1n);
  send(2n);
  assert.equal(t.snapshot().missedGpu,1);
  for(let i=0;i<100 && pending;i++)await new Promise(resolve=>setTimeout(resolve,5));
  assert.equal(pending,0);
  assert.equal(t.snapshot().all.inputToGpuMs.samples,1);
  send(3n);
  assert.equal(pending,1);
  t.suspend();
  assert.equal(pending,0);
  assert.equal(t.snapshot().all.inputToGpuMs.samples,1);
});

test('repeated combat cannot extend the grace period of the oldest outstanding input',()=>{
  const t=new CombatTiming();
  t.sent(1n,5,100,720,true);
  t.sent(2n,6,195,80,false);
  assert.equal(t.yielding(219),true);
  assert.equal(t.yielding(220),false);
  t.confirm(1n,230);
  assert.equal(t.snapshot().attacks.queuedBytes.max,720);
  assert.equal(t.snapshot().attacks.uplinkBusy,1);
  t.reject(2n);
  assert.equal(t.yielding(240),false);
});
