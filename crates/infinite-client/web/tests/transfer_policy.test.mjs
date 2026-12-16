import test from 'node:test';
import assert from 'node:assert/strict';
import { OriginRate, Progress, slower } from '../transfer-policy.mjs';
import { AssetDelivery } from '../delivery.mjs';
import { UploadGuard } from '../upload-guard.mjs';

const block=262144;
test('only recent substantial verified origin reads steer transfers',()=>{
  const r=new OriginRate();
  assert.equal(r.reference(0,0),0);
  assert.equal(r.reference(8192,0),1024);
  r.sample(8192,1,0);
  assert.equal(r.measured(0),0);
  r.sample(65536,512,0);
  r.sample(65536,256,0);
  assert.equal(r.reference(0,0),1536);
  assert.equal(r.reference(768,0),768);
  assert.equal(r.reference(0,30000),0);
  r.failed(0);
  assert.equal(r.reference(768,9999),0);
  assert.equal(r.reference(768,10000),768);
  assert.equal(slower(block,700,768),false);
  assert.equal(slower(block,320,768),true);
  assert.equal(slower(8192,1,768),false);
});

test('ignore a single dip and protect a nearly complete tail',()=>{
  const p=new Progress(0);
  const advance=(t,n)=>p.check(t,n*2048,block,768);
  for (const [t,n] of [[100,1],[300,4],[350,5],[500,20],[700,23]])
    assert.equal(advance(t,n),false);
  assert.equal(advance(900,26),true);
  assert.equal(new Progress(0).check(400,0,block,0),false);
  assert.equal(new Progress(0).check(400,0,block,768),true);
  const tail=new Progress(0);
  tail.check(100,block-2048,block,768);
  assert.equal(tail.check(500,block-2048,block,768),false);
});

test('allow a paced browser to ramp up but do not excuse sustained slowness',()=>{
  const p=new Progress(0);
  for (const [at,n] of [[50,1],[300,9],[550,17],[800,25],[1050,33]])
    assert.equal(p.check(at,n*2048,block,1024),false);
  assert.equal(p.check(1300,41*2048,block,1024),true);
});

test('skip a known slow peer, switch on miss and allow a fresh probe after expiry',async()=>{
  const d=new AssetDelivery({managed:false});
  d.floor=768;
  d.participate(true);
  const calls=[];
  function peer(id,speed,miss=false) {
    const link={peer:{kbps:2048},speed,speedUntil:Infinity,dc:{readyState:'open'},close(){},
      async get(){calls.push(id);return miss?null:new Uint8Array(block)}};
    d.links.set(id,link);
    return link;
  }
  const slow=peer('slow',320);
  assert.equal(await d.request('one',block),null);
  assert.equal(d.status().bypassed,1);
  peer('miss',1500,true);
  peer('good',900);
  assert.ok(await d.request('two',block));
  assert.deepEqual(calls,['miss','good']);
  slow.speedUntil=0;
  assert.ok(await d.request('three',block));
  assert.equal(calls.at(-1),'slow');
  d.close();
});

test('fast direct transfers spare peers until the origin sample expires',async()=>{
  const d=new AssetDelivery({managed:false});
  d.participate(true);
  d.turn=1;
  d.originResult(524288,2000,0);
  let calls=0;
  d.links.set('ready',{peer:{kbps:2048},dc:{readyState:'open'},close(){},
    async get(){calls++;return new Uint8Array(block)}});
  assert.equal(await d.request('one',block),null);
  assert.equal(calls,0);
  d.origin.until=0;
  assert.ok(await d.request('two',block));
  assert.equal(calls,1);
  d.close();
});

test('only pressure during a recent upload reduces the learned limit',()=>{
  let now=0;
  const g=new UploadGuard(2048,()=>now);
  g.connecting();
  const sample=(buffered=0)=>g.observe({clockMs:30,samples:4,echo:now,buffered},16,5,false);
  sample(2048);
  assert.equal(g.cap,2048);
  g.sent();
  sample(2048);
  sample(2048);
  assert.equal(g.cap,1024);
  now=1000;
  g.sent();
  sample(2048);
  assert.equal(g.rate({}),512);
  for(now=1500;now<=16500;now+=500) sample();
  assert.equal(g.cap,768);
  now=40000;
  sample();
  assert.equal(g.cap,768);
  g.sent();
  g.combat();
  sample(2048);
  assert.equal(g.cap,768);
  assert.equal(g.rate({}),0);
});
