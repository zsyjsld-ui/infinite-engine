import test from 'node:test';
import assert from 'node:assert/strict';
import { UploadGuard } from '../upload-guard.mjs';
import { AssetDelivery } from '../delivery.mjs';
import { FramePacer, personalCombat } from '../frame-pacing.mjs';

function rig() {
  let now=0;
  const guard=new UploadGuard(2048,()=>now);
  guard.connecting();
  const tick=(ms,extras={},gap=16,cpu=8,waiting=false)=>{
    now+=ms;
    guard.observe({clockMs:36,jitterMs:3,samples:6,buffered:0,echo:now,inputFallbacks:0,...extras},gap,cpu,waiting);
    return guard.rate({});
  };
  return {guard,tick};
}

test('only local battle events, windups and active attack phases request protection',()=>{
  const pacer=new FramePacer();
  const hit=(attacker,target)=>({events:[{attacker,target}]});
  assert.equal(pacer.receive(hit(7,8),1),false);
  assert.equal(pacer.receive(hit(7,1),1),true);
  assert.equal(pacer.receive(hit(1,8),1),true);
  assert.equal(personalCombat({state:{phase:0}}),false);
  assert.equal(personalCombat({state:{phase:3}}),true);
  assert.equal(personalCombat({personalWindup:true}),true);
  const {guard,tick}=rig();
  assert.equal(tick(0),2048);
  guard.combat();
  assert.equal(tick(7900),0);
  guard.combat();
  assert.equal(tick(7999),0);
  assert.equal(tick(1),1024);
  assert.equal(tick(4000),2048);
});

test('no upload while reconnecting or when the frame and clock stop advancing',()=>{
  const {guard,tick}=rig();
  assert.equal(guard.rate(),0);
  assert.equal(tick(100,{samples:2}),0);
  assert.equal(tick(500),2048);
  for(let i=0;i<3;i++) assert.equal(tick(500,{echo:600}),2048);
  assert.equal(tick(301,{echo:600}),0);
  assert.equal(tick(200),2048);
  guard.connecting();
  assert.equal(guard.rate(),0);
  guard.now=()=>123456;
  assert.equal(guard.rate(),0);
});

test('latency drift, send queues, fallback, input stalls and long frames stop uploads',()=>{
  for (const [extras,gap,cpu,waiting] of [[{clockMs:90}],[{jitterMs:36}],[{buffered:4096}],
      [{inputFallbacks:1}],[{},120],[{},16,51],[{},16,6,true]]) {
    const {tick}=rig();
    assert.equal(tick(1),2048);
    assert.equal(tick(1,extras,gap,cpu,waiting),0);
    assert.equal(tick(4999),0);
    assert.equal(tick(1),1024);
    assert.equal(tick(4000),2048);
  }
  const {tick}=rig();
  assert.equal(tick(16),2048);
  // The baseline follows a new receipt by 0.25 ms per echo.
  assert.equal(tick(250,{clockMs:48}),2048);
  assert.equal(tick(250,{clockMs:48.5}),1024);
  assert.equal(tick(50,{},60),1024);
  assert.equal(tick(50,{},60),1024);
  assert.equal(tick(50,{},60),0);
});

test('reported cellular, constrained and metered signals suppress voluntary upload',()=>{
  const guard=new UploadGuard(2048,()=>0);
  for (const link of [{type:'cellular',effectiveType:'4g'},{saveData:true},{effectiveType:'3g'},{effectiveType:'slow-2g'}])
    assert.equal(guard.rate(link),0);
  assert.equal(guard.rate({type:'wifi'}),2048);
});

test('verified performance outranks advertised speed and new reads cannot jump the queue',async()=>{
  const d=new AssetDelivery({managed:false});
  d.participate(true);
  d.floor=1024;
  const order=[],done=[];
  for(const [id,speed] of [['slow',200],['fast',1800]]) {
    d.links.set(id,{peer:{kbps:2048},speed,dc:{readyState:'open'},close(){},
      get:key=>new Promise(resolve=>{order.push([id,key]);done.push(()=>resolve(new Uint8Array(1)))})});
  }
  const first=d.request('one',1),second=d.request('two',1),third=d.request('three',1);
  await Promise.resolve();
  assert.deepEqual(order,[['fast','one'],['slow','two']]);
  done.shift()();
  await first;
  const last=d.request('four',1);
  await Promise.resolve();
  assert.deepEqual(order[2],['fast','three']);
  done.shift()();
  await second;
  assert.deepEqual(order[3],['slow','four']);
  for (const finish of done) finish();
  await Promise.all([third,last]);
  assert.equal(d.waiters.length,0);
  d.close();
});

test('only active participants report origin speed and only healthy volunteers hint at a pack',async t=>{
  const saved=globalThis.RTCPeerConnection;
  globalThis.RTCPeerConnection=class {};
  t.after(()=>{
    if (saved===undefined) delete globalThis.RTCPeerConnection;
    else globalThis.RTCPeerConnection=saved;
  });
  const calls=[];
  const d=new AssetDelivery({managed:false,fetcher:async(url,{headers})=>{
    calls.push(headers);
    return Response.json({selection:1,floor:0,peers:[],signals:[]});
  }});
  await d.attach({pack:{},counters:{peerBytes:0}});
  d.sourceBytes=524288;
  d.originResult(524288,2000,0);
  await d.poll();
  assert.equal(calls[0]['X-Infinite-Supply'],undefined);
  assert.equal(calls[0]['X-Infinite-Origin-Kbps'],undefined);
  d.participate(true,true);
  d.sourceBytes+=524288;
  await d.poll();
  assert.equal(calls[1]['X-Infinite-Supply'],'pack');
  assert.equal(calls[1]['X-Infinite-Origin-Kbps'],'2097');
  d.combat();
  await d.poll();
  assert.equal(calls[2]['X-Infinite-Supply'],'auto');
  assert.equal(calls[2]['X-Infinite-Origin-Kbps'],undefined);
  d.close();
});

test('cold scheduling is optional, bounded and always subordinate to the local player',()=>{
  const d=new AssetDelivery({managed:false});
  d.participate(true,true);
  const peer={serves:true,kbps:2048};
  d.links.set('pair',{peer,dc:{readyState:'open'},close(){}});
  assert.equal(d.stripe(),null);
  for (const lane of [-1,3.5,2**25,'1']) {
    peer.stripe=lane;
    assert.equal(d.stripe(),null);
  }
  peer.stripe=0;
  assert.equal(d.stripe(),0);
  d.origin.sample(524288,2000,performance.now());
  assert.equal(d.stripe(),null);
  d.origin.reset();
  peer.kbps=512;
  assert.equal(d.stripe(),null);
  peer.kbps=2048;
  assert.equal(d.stripe(),0);
  d.combat();
  assert.equal(d.stripe(),null);
  assert.equal(d.canSend(),false);
  d.close();
});

test('revoke sharing immediately interrupts uploads, not a separate download',()=>{
  const d=new AssetDelivery({managed:false});
  d.participate(true,true);
  const closed=[];
  for(const sending of [true,false]) d.links.set(sending,{sending,close:()=>closed.push(sending)});
  d.combat();
  assert.deepEqual(closed,[true]);
  assert.equal(d.canSend(),false);
  assert.equal(d.join,true);
  d.close();
});
