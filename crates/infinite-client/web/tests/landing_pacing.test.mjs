import test from 'node:test';
import assert from 'node:assert/strict';
import {ResourceBudget} from '../resource-budget.mjs';
import {SpriteView,prepareScene} from '../renderer.mjs';
import {makeWebGL2Mock} from './webgl-mock.mjs';
import {crowdScene} from '../../examples/crowd-view.mjs';

const light={continuous:true,gap:16,cpu:1};
const busy={...light,cpu:4};
const repeat=(budget,sample,n)=>{ for(let i=0;i<n;i++) budget.sample(sample); };
const sheet=(n=4)=>({bytes:new Uint8Array(n*n*4),width:n,height:n});
const fixture=(opts={})=>{
  const {gl,canvas}=makeWebGL2Mock(800,500);
  const freed=[];
  gl.deleteTexture=t=>freed.push(t);
  const {scene}=crowdScene(1);
  const view=new SpriteView(canvas,scene,null,{adaptiveQuality:false,...opts});
  view.resourceBudget=new ResourceBudget(()=>0);
  let time=0;
  const frame=()=>view.draw(view.scene.spawn,time+=16,{workMs:4});
  frame();
  return {view,freed,frame,budget:view.resourceBudget};
};
function destination(count=1) {
  const {scene}=crowdScene(1);
  scene.groundImages=[];
  scene.clampCameraBounds=false;
  for(let i=0;i<count;i++) {
    const texture='tile'+i;
    scene.rawTextures[texture]={...sheet(),immutable:true};
    scene.groundImages.push({texture,x:300+i,y:180,w:48,h:48});
  }
  return scene;
}

test('landing forecast distinguishes sustained CPU work, late frames and recent GPU pressure',()=>{
  let now=0;
  const b=new ResourceBudget(()=>now);
  repeat(b,busy,2);
  assert.equal(b.landingMode,'immediate');
  b.sample({...light,decode:3});
  assert.equal(b.landingMode,'staged');
  repeat(b,light,7);
  assert.equal(b.landingMode,'staged');
  b.sample(light);
  assert.equal(b.landingMode,'immediate');
  b.sample({...light,gap:30});
  assert.equal(b.landingMode,'staged');
  b.sample({...light,gpu:13});
  repeat(b,light,5);
  assert.equal(b.landingMode,'gpu');
  b.sample(light);
  assert.equal(b.landingMode,'staged');
  b.sample({...light,gpuBusy:true});
  assert.equal(b.landingMode,'gpu');
  now+=251;
  assert.equal(b.landingMode,'immediate');
  b.sample({...light,continuous:false});
  assert.equal(b.landingMode,'immediate');
  repeat(b,{...light,gap:8,cpu:2.8},9);
  assert.equal(b.landingMode,'staged');
});

test('staged textures stay private, share the frame allowance and transfer once across a redirect',async()=>{
  const {view,budget,freed,frame}=fixture();
  const scene=destination(5), geometry=await prepareScene(scene);
  repeat(budget,busy,3);
  const task=budget.preview(), before=view.cache.frameTransfers;
  view.primeScene(geometry,{task});
  const staged=view.incoming.textures;
  assert.ok(staged.assets.size>0 && staged.assets.size<=2);
  assert.equal(view.cache.frameTransfers-before,staged.assets.size);
  const [key,saved]=staged.assets.entries().next().value;
  assert.ok(!view.cache.textures.has(key));
  frame();
  assert.ok(staged.assets.size<=4);
  const count=staged.assets.size;
  view.pauseMeasurements({redirect:true});
  task.promote();
  view.switchScene(scene,{geometry});
  const r=view.health.transition;
  assert.equal(r.mode,'staged');
  assert.equal(r.preparedTextures,count);
  assert.equal(view.texture(key).texture,saved.uploaded.texture);
  assert.ok(!freed.includes(saved.uploaded.texture));
  assert.equal(staged.assets.size,0);
  let queries=0;
  view.gpuTime.begin=()=>{queries++;return null;};
  frame();
  assert.equal(queries,0);
  frame();
  assert.equal(queries,1);
  view.switchScene(destination());
  assert.equal(view.health.transition.mode,'immediate');
  assert.equal(freed.filter(t=>t===saved.uploaded.texture).length,1);
});

test('cancel, supersession and changed specs cannot leak stale textures into the next map',async()=>{
  for (const change of ['abort','replace','new-spec','mutable']) {
    const {view,budget,freed}=fixture();
    const scene=destination(), spec=scene.rawTextures.tile0;
    const geometry=await prepareScene(scene), ctrl=new AbortController();
    repeat(budget,busy,3);
    view.primeScene(geometry,{task:budget.preview(),signal:ctrl.signal});
    const texture=view.incoming.textures.assets.get('tile0').uploaded.texture;
    if (change==='abort') ctrl.abort();
    if (change==='replace') view.primeScene(await prepareScene(destination()));
    if (change==='new-spec') scene.rawTextures.tile0={...spec,bytes:spec.bytes.slice()};
    if (change==='mutable') spec.immutable=false;
    view.switchScene(scene,{geometry});
    assert.notEqual(view.cache.textures.get('tile0')?.texture,texture,change);
    assert.equal(freed.filter(t=>t===texture).length,1,change);
  }
});

test('no extra uploads under light load, GPU backlog, exhausted budget or opt-out',async()=>{
  for (const reason of ['light','gpu','bytes','time','off','memory','promoted','network','mutable']) {
    const {view,budget}=fixture();
    const scene=destination();
    if (reason!=='light') repeat(budget,busy,3);
    if (reason==='gpu') budget.sample({...light,gpu:14});
    if (reason==='mutable') scene.rawTextures.tile0.immutable=false;
    if (reason==='off') scene.prefetchAhead=false;
    if (reason==='bytes') view.cache.frameUploadedBytes=view.cache.maxUploadBytesPerFrame;
    if (reason==='memory') view.tuning='memory';
    if (reason==='network') view.tuning='assets';
    const task=budget.preview();
    if (reason==='time') task.charge(10);
    if (reason==='promoted') task.promote();
    const ctrl=new AbortController(), before=view.cache.frameTransfers;
    view.primeScene(await prepareScene(scene),{task,signal:ctrl.signal});
    assert.equal(view.cache.frameTransfers,before,reason);
    ctrl.abort();
  }
});

test('a pinned bitmap changes owners once, oversized atlases stay on demand',async()=>{
  const {view,budget,frame}=fixture({assetVersion:'v1',readAsset:async()=>new ArrayBuffer(0)});
  repeat(budget,busy,3);
  const scene=destination(2);
  delete scene.rawTextures.tile0;
  scene.rawTextures.tile1={...sheet(140),immutable:true};
  const geometry=await prepareScene(scene);
  view.primeScene(geometry,{compact:true,task:budget.preview()});
  let closed=0;
  view.incoming.image={path:'tile0',bitmap:{width:16,height:16,close(){closed++;}}};
  frame();
  const staged=view.incoming.textures;
  const texture=staged.assets.get('tile0').uploaded.texture;
  assert.ok(!staged.assets.has('tile1') && staged.bytes<=65536);
  view.switchScene(scene,{geometry});
  assert.equal(view.texture('tile0').texture,texture);
  assert.equal(closed,1);
});

test('visible demand bypasses deferred pins and obsolete catalogs never drain on a new map',async()=>{
  const {view,budget,frame}=fixture();
  const scene=destination();
  scene.rawTextures.tile0.pinned=true;
  for(let i=0;i<12;i++) scene.rawTextures['extra'+i]={...sheet(),pinned:true};
  const geometry=await prepareScene(scene);
  budget.sample({...light,gpuBusy:true});
  view.switchScene(scene,{geometry});
  assert.equal(view.health.transition.mode,'gpu');
  assert.equal(view.health.transition.deferredTextures,12);
  assert.ok(view.texture('tile0'));
  frame();
  assert.ok(!view.cache.textures.has('extra0'));
  assert.ok(view.texture('extra10'));
  frame();
  assert.ok(view.texture('extra0') && !view.cache.textures.has('extra4'));
  view.switchScene(destination());
  for(let i=0;i<5;i++) frame();
  assert.ok(!view.cache.textures.has('extra4'));
});

test('a budget reduction retires speculative objects without evicting the current map',async()=>{
  const {view,frame,budget,freed}=fixture();
  repeat(budget,busy,3);
  const scene=destination();
  view.primeScene(await prepareScene(scene),{task:budget.preview()});
  const staged=view.incoming.textures;
  const texture=staged.assets.get('tile0').uploaded.texture;
  view.cache.targetBytes=view.cache.textureBytes;
  frame();
  assert.equal(staged.assets.size,0);
  assert.ok(freed.includes(texture));
  assert.ok(!view.cache.textures.has('tile0'));
});

test('catalog hints finish after the first draw, even without further continuous samples',async()=>{
  const {view,frame,budget}=fixture();
  const scene=destination();
  scene.rawTextures.later={...sheet(),pinned:true};
  const geometry=await prepareScene(scene);
  repeat(budget,busy,3);
  view.switchScene(scene,{geometry});
  frame();
  assert.equal(view.health.transition.remainingTextures,1);
  view.draw(scene.spawn,100,{continuous:false});
  assert.equal(view.health.transition.remainingTextures,0);
  assert.ok(view.cache.textures.get('later').texture);
});

test('speculative upload failure falls back to demand after releasing its partial set',async()=>{
  const {view,frame,budget,freed}=fixture();
  repeat(budget,busy,3);
  const scene=destination(3), geometry=await prepareScene(scene);
  const upload=view.cache.uploadTexture;
  let texture;
  view.cache.uploadTexture=(...args)=>{
    if (texture) throw Error('transient upload failure');
    const entry=upload(...args);
    texture=entry.texture;
    return entry;
  };
  view.primeScene(geometry,{task:budget.preview()});
  if (view.incoming.task) frame();
  assert.ok(texture && freed.includes(texture));
  assert.equal(view.incoming.task,null);
  view.cache.uploadTexture=upload;
  view.switchScene(scene,{geometry});
  assert.equal(view.health.transition.preparedTextures,0);
  assert.ok(view.texture('tile0').texture);
});

test('a late redirect cannot carry CPU pressure past its deadline',()=>{
  const {view,budget}=fixture();
  repeat(budget,busy,3);
  view.pauseMeasurements({redirect:true});
  view.redirect.expires=-1;
  view.switchScene(destination());
  assert.equal(view.health.transition.mode,'immediate');
});
