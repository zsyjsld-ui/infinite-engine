import test from 'node:test';
import assert from 'node:assert/strict';
import { UploadGuard, UploadWindow, RECEIPT_BYTES } from '../upload-guard.mjs';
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
  for(let i=0;i<2;i++) assert.equal(tick(500,{echo:600}),2048);
  assert.equal(tick(100,{echo:600}),2048);
  assert.equal(tick(1,{echo:600}),0);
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

test('combat under pressure skips only unproven long paths while fallback is viable',async t=>{
  let now=1000;
  t.mock.method(performance,'now',()=>now);
  const d=new AssetDelivery({managed:false});
  d.participate(true,true);
  d.floor=768;
  const data=new Uint8Array(65536);
  const link={peer:{kbps:2048},dc:{readyState:'open'},longPathUntil:31000,
    get:async()=>data,close(){}};
  d.links.set('path',link);
  const request=()=>d.request('file',data.length);
  d.connecting();
  const pressure=()=>d.gameFrame({clockMs:280,samples:5,echo:now},16,1,false);
  pressure();
  assert.equal(await request(),data);
  d.combat();
  assert.equal(await request(),null);
  assert.equal(d.status().bypassed,1);
  assert.equal(await d.request('small',4096),data);
  link.speed=1500;link.speedUntil=now+200;
  assert.equal(await request(),data);
  now+=201;
  assert.equal(await request(),null);
  link.longPathUntil=now;
  assert.equal(await request(),data);
  link.longPathUntil=31000;
  d.originResult(0,0,0);
  assert.equal(await request(),data);
  d.originResult(65536,600,0);
  now+=5000;
  assert.equal(await request(),data);
  pressure();
  assert.equal(await request(),null);
  now+=3000;
  assert.equal(await request(),data);
  d.close();
});

test('channel startup samples only the selected pair without blocking on browser stats',async t=>{
  const saved=globalThis.RTCPeerConnection;
  t.after(()=>{
    if (saved===undefined) delete globalThis.RTCPeerConnection;
    else globalThis.RTCPeerConnection=saved;
  });
  let calls=0;
  globalThis.RTCPeerConnection=class {
    async getStats(){
      calls++;
      if (calls===3) throw Error('stats unavailable');
      return new Map([
        ['unselected',{type:'candidate-pair',state:'succeeded',currentRoundTripTime:1}],
        ['selected',{type:'candidate-pair',state:'succeeded',currentRoundTripTime:calls===1?0.29:0.04}],
        ['transport',{type:'transport',selectedCandidatePairId:'selected'}],
      ]);
    }
    close(){}
  };
  for(const distant of [true,false,false]){
    const d=new AssetDelivery({managed:false,fetcher:async()=>Response.json({
      selection:1,floor:768,peers:[{pair:'p',dial:false}],signals:[],
    })});
    await d.attach({counters:{peerBytes:0}});
    d.participate(true);
    await d.poll();
    const l=d.links.get('p');
    l.pc.ondatachannel({channel:{label:'ie-blocks-1',ordered:true,readyState:'open'}});
    l.dc.onopen();
    assert.equal(d.status().connected,1);
    await Promise.resolve();
    assert.equal(l.longPathUntil>performance.now(),distant);
    d.close();
  }
  assert.equal(calls,3);
});

test('a missing clock pauses actual sharing without blaming the uplink',()=>{
  const {guard,tick}=rig();
  assert.equal(tick(500,{samples:3}),2048);
  assert.equal(tick(1200,{samples:3,echo:500}),2048);
  assert.equal(tick(601,{samples:3,echo:500}),0);
  assert.equal(tick(50),2048);
  guard.sent();
  assert.equal(tick(550,{echo:2351}),2048);
  guard.sent();
  assert.equal(tick(551,{echo:2351}),0);
  assert.equal(guard.cap,2048);
  assert.equal(tick(500),2048);
});

test('unsmoothed queue growth yields before the averaged clock trips protection',()=>{
  const {guard,tick}=rig();
  assert.equal(tick(0),2048);
  guard.sent();
  assert.equal(tick(500,{latestMs:57,clockMs:39}),1024);
  // Repainting the same receipt must not count as a second rise.
  for(let i=0;i<20;i++) assert.equal(tick(16,{echo:500,latestMs:57,clockMs:39}),1024);
  guard.sent();
  assert.equal(tick(180,{latestMs:60,clockMs:42}),0);
  assert.equal(guard.cap,1024);
  assert.equal(tick(4999),0);
  assert.equal(tick(1),1024);
});

test('one large upload-time spike stops sharing, an idle or stale link does not cut its cap',()=>{
  const {guard,tick}=rig();
  tick(0);
  assert.equal(tick(500,{latestMs:94,clockMs:43}),2048);
  assert.equal(guard.cap,2048);
  guard.sent();
  assert.equal(tick(500,{latestMs:94,clockMs:43}),0);
  assert.equal(guard.cap,1024);
  const idle=rig();
  idle.tick(0);
  idle.guard.sent();
  idle.tick(1200,{latestMs:88,clockMs:42});
  assert.equal(idle.guard.cap,2048);
});

test('a late receipt promptly pauses an active sender and a fresh receipt reopens it',()=>{
  const {guard,tick}=rig();
  tick(0);
  assert.equal(tick(650,{echo:0}),2048);
  tick(50);
  guard.sent();
  assert.equal(tick(649,{echo:700}),2048);
  assert.equal(tick(1,{echo:700}),0);
  assert.equal(guard.cap,2048);
  assert.equal(tick(100),2048);
});

test('sliced uploads probe gently, ramp up and restart after idle without slowing legacy blocks',async t=>{
  let now=100;
  const waits=[];
  t.mock.method(performance,'now',()=>now);
  t.mock.method(globalThis,'setTimeout',(cb,delay)=>{waits.push(delay);cb();return 1;});
  const delivery=new AssetDelivery();
  delivery.rate=()=>2048;
  delivery.canSend=()=>true;
  for (now of [100,500,600,900,1150,1400,1650,1900,2410]) {
    assert.equal(await delivery.pace(2048),true);
  }
  now=2500;
  assert.equal(await delivery.pace(16384,false),true);
  assert.deepEqual(waits.map(ms=>Math.round(ms*100)),[3200,3200,2133,1600,1280,1067,914,800,3200,6400]);
});

test('combat preempts an in-flight slice before a 512 kbps uplink builds a backlog',async t=>{
  let now=1000;
  t.mock.method(performance,'now',()=>now);
  const delivery=new AssetDelivery({managed:false});
  delivery.participate(true,true);
  delivery.connecting();
  delivery.gameFrame({clockMs:40,samples:6,echo:960},16,4,false);
  const attack=now+350;
  let tail=now, sent=0;
  t.mock.method(globalThis,'setTimeout',(cb,delay)=>{
    if (now<attack && now+delay>=attack) {
      const end=now+delay;
      now=attack;
      delivery.combat();
      now=end;
    } else now+=delay;
    cb();
    return 1;
  });
  while (sent<32 && await delivery.pace(2048)) {
    assert.ok(now<attack);
    delivery.guard.sent();
    tail=Math.max(now,tail)+2048*8/512;
    sent++;
  }
  assert.ok(sent>0 && now>=attack);
  assert.ok(tail-attack<=32);
  assert.equal(delivery.rate(),0);
});

test('ordered byte receipts bound the initial flight and ignore a single delayed callback',()=>{
  const w=new UploadWindow();
  const block=RECEIPT_BYTES;
  assert.equal(w.acknowledge(block,0),false);
  for(let i=0;i<10;i++) {
    const at=i*40;
    assert.ok(w.permits(block));
    for(let j=0;j<4;j++) w.record(block/4,at);
    if(!i) assert.equal(w.permits(block+1),false);
    assert.equal(w.acknowledge((i+2)*block,at+40),false);
    assert.ok(w.acknowledge((i+1)*block,at+40));
    assert.equal(w.acknowledge((i+1)*block,at+40),false);
  }
  assert.equal(w.limit,2048);
  w.record(block,1600);
  assert.ok(w.acknowledge(block*11,1666));
  assert.equal(w.limit,2048);
  w.record(block,1670);
  assert.ok(w.acknowledge(block*12,1736));
  assert.ok(w.limit<1024);
  assert.equal(w.permits(41*1024),false);
});

test('concurrent measured peers share a single local budget and yield even with fresh receipts',async t=>{
  let now=2000;
  const waits=[];
  t.mock.method(performance,'now',()=>now);
  t.mock.method(globalThis,'setTimeout',(cb,delay)=>{waits.push([cb,delay]);return 1});
  const d=new AssetDelivery({managed:false});
  d.participate(true,true);
  d.connecting();
  d.gameFrame({samples:8,clockMs:40,echo:1960},16,4,false);
  const fast=new UploadWindow();
  fast.limit=2048;
  d.guard.cap=512;
  const one=d.pace(2048,true,fast),two=d.pace(2048,true,new UploadWindow());
  assert.deepEqual(waits.map(x=>x[1]),[32,64]);
  now+=32;
  waits[0][0]();
  assert.equal(await one,true);
  d.combat();
  now+=32;
  waits[1][0]();
  assert.equal(await two,false);
});

test('progress is negotiated on both ends and cannot be used as a completion signal',async t=>{
  const saved=globalThis.RTCPeerConnection;
  t.after(()=>{
    if(saved===undefined)delete globalThis.RTCPeerConnection;
    else globalThis.RTCPeerConnection=saved;
  });
  globalThis.RTCPeerConnection=class {close(){}};
  const requests=[];
  const d=new AssetDelivery({managed:false,fetcher:async(url,options)=>{
    const body=JSON.parse(options.body);
    requests.push(body);
    return Response.json({selection:1,floor:512,slices:true,receipts:true,signals:[],
      peers:[{pair:'p',dial:false,slices:true,receipts:body.receipts===true}]});
  }});
  t.after(()=>d.close());
  await d.attach({counters:{peerBytes:0}});
  d.participate(true);
  await d.poll();
  const link=d.links.get('p'),out=[];
  const channel={label:'ie-blocks-1',ordered:true,readyState:'open',send:msg=>out.push(msg)};
  link.pc.ondatachannel({channel});
  const key='a'.repeat(64);
  const slice=()=>channel.onmessage({data:new ArrayBuffer(2048)});
  const compatible=link.get(key,8192);
  assert.equal(out.shift(),'get2 '+key);
  for(let i=0;i<4;i++)slice();
  assert.equal((await compatible).length,8192);
  assert.equal(out.length,0);
  await d.poll();
  assert.equal('receipts' in requests[0],false);
  assert.equal(requests[1].receipts,true);
  const measured=link.get(key,16384);
  assert.equal(out.shift(),'get3 '+key);
  for(let i=0;i<8;i++)slice();
  assert.deepEqual(out,['rcv 8192']);
  assert.equal((await measured).length,16384);
  channel.onmessage({data:'rcv 8192'});
  assert.equal(link.closed,true);
});

test('flat delivery prevents compounded growth unless a local timer missed its wake',()=>{
  for(const delayed of [false,true]){
    const w=new UploadWindow();
    for(let i=0;i<6;i++){
      const at=i*128;
      if(delayed)w.woke(at-10,at);
      w.record(RECEIPT_BYTES,at);
      w.acknowledge((i+1)*RECEIPT_BYTES,at+40);
    }
    assert.equal(w.limit,delayed?1250:640);
    w.record(RECEIPT_BYTES,768);
    assert.ok(w.acknowledge(7*RECEIPT_BYTES,850));
    assert.ok(w.limit<512);
  }
});

test('directional pressure prevents a new upload without penalizing an idle contributor',()=>{
  const {guard,tick}=rig();
  assert.equal(tick(10),2048);
  assert.equal(tick(500,{uplinkBusy:true}),0);
  assert.equal(guard.cap,2048);
  assert.equal(tick(250),0);
  assert.equal(tick(250),2048);
  guard.sent();
  assert.equal(tick(400,{uplinkBusy:true,latestMs:57}),0);
  assert.equal(guard.cap,1024);
});

test('a whole connection backlog pauses new contributions without assigning blame to the uploader',()=>{
  const {guard,tick}=rig();
  assert.equal(tick(10),2048);
  guard.sent();
  assert.equal(tick(500,{connectionBusy:true,uplinkBusy:false}),0);
  assert.equal(guard.cap,2048);
  assert.equal(tick(300),0);
  assert.equal(tick(200),2048);
});
