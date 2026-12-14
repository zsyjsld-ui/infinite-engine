import {test} from 'node:test';
import assert from 'node:assert/strict';
import {fleet,freshness} from './health.mjs';
import {capacity,forecast,planningSignal,resources} from './planning.mjs';

function host(changes={},metrics={}) {
  return {live:{players:60,compute:5000,storage:'Healthy',recommended:88,target:4400,
    sizing:{worker:96,primary:120,egress:88,connections:409,free:349,shared:false,dense:false,...metrics},
    ...changes}};
}
const plan = (n,stale=null)=>capacity(n,planningSignal(fleet([n],['node']),0,stale));

test('show the binding resource and never spend the same connection twice',()=>{
  const a=plan(host());
  assert.equal(a.spare,28);
  assert.match(forecast(a,80).title,/可覆盖/);
  assert.match(forecast(a,93).title,/出口带宽/);
  assert.match(forecast(a,100).title,/分流/);
  assert.match(forecast(plan(host({},{shared:true})),93).action,/同组/);
  assert.match(forecast(plan(host({},{primary:70})),80).action,/单核/);
  assert.match(forecast(plan(host({},{worker:70})),80).action,/CPU/);
  const full=plan(host({},{free:1}));
  assert.equal(full.spare,1);
  assert.match(forecast(full,62).title,/连接名额/);
  const busy=plan(host({pressure:'Cpu'},{worker:40}));
  assert.equal(busy.spare,0);
  assert.match(forecast(busy,70).title,/工作线程/);
});

test('growth cannot exceed half the current sample or the host estimate',()=>{
  const a=plan(host({recommended:200},{egress:200}));
  assert.equal(a.spare,30);
  assert.match(forecast(a,94).title,/分批/);
  for(const n of [59,-1,1.5,NaN,Infinity,1000001]) assert.equal(forecast(a,n).gaps,undefined);
  assert.equal(plan(host({recommended:67})).spare,7);
  assert.equal(plan(host({},{egress:72,dense:true})).spare,12);
});

test('missing, stale, reduced or incident samples never authorize a green projection',()=>{
  for(const data of [{sizing:null},{players:7},{recommended:null},{thinned:true},{failed:1},
      {paceSeconds:300},{pressure:'Network'},{pressure:'Scheduling'},{recovery:{waiting:2}},
      {pressure:'Cpu',warningKind:'DelayedAcks'}]) {
    const a=plan(host(data));
    assert.ok(!a.spare);
    assert.equal(forecast(a,70).gaps,undefined);
  }
  const node=host();
  assert.equal(plan(node,freshness(1,15000,false,true)).spare,null);
  const view=fleet([node],['node'],{readOnly:true});
  assert.equal(capacity(node,planningSignal(view,0,null)).spare,null);
  assert.equal(plan(host({paceSeconds:42})).label,'接入限速中');
});

test('simple budget uses actual allocation, preserves margins and enforces map minimums',()=>{
  const n={next:[4,2000,5000,8500],cpuFloor:1200,netFloor:2500,ceiling:9000};
  assert.deepEqual(resources(n,2,4.5).values,[4,2000,4500,8500]);
  assert.deepEqual(resources(n,1.5,5).values,[2,1500,5000,8500]);
  assert.deepEqual(resources(n,66,5).values,[64,66000,5000,8500]);
  for(const [cpu,net] of [[0,5],[1.4,5],[1.5,2],[1.5,5.0011],[NaN,5],[2,0]]) {
    assert.ok(resources(n,cpu,net).error);
  }
});

test('machine headroom limits single and partitioned estimates without counting a shared uplink twice',()=>{
  const entry={mode:'Open',used:70,hostCpu:58,tx:3080};
  const node=host({entry});
  assert.equal(plan(node).spare,4);
  node.live.multi=true;
  node.live.sizing=null;
  node.setup={partitions:[1,2].map(slot=>({slot,players:30,epoch:'3',entry,spare:3}))};
  assert.equal(plan(node).spare,3);
  entry.hostCpu=82;
  assert.equal(plan(node).spare,0);
  entry.hostCpu=null;
  assert.equal(plan(node).spare,null);
  entry.hostCpu=60;
  for(const l of node.setup.partitions) l.spare=null;
  assert.equal(plan(node).spare,null);
});
