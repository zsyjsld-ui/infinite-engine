import test from 'node:test';
import assert from 'node:assert/strict';
import {SpriteView,prepareScene} from '../renderer.mjs';
import {BoundedTextureCache} from '../texture-cache.mjs';
import {makeWebGL2Mock} from './webgl-mock.mjs';

function scene() {
  const tileIds=Array(2048).fill(1);
  return {spawn:{x:10,y:10},gridWidth:32,tileIds,tiles:{1:{w:48,h:24}},
    decorAssets:{tree:[{texture:'a',w:20,h:32},{texture:'b',w:30,h:24,offX:-7}]},
    decor:tileIds.map((_,i)=>({asset:'tree',x:i%64*40,y:Math.floor(i/64)*20,frameMs:100})),
    groundImages:tileIds.map((_,i)=>({x:i*3,y:10,w:20,h:24})),
    visualChunks:tileIds.map((_,i)=>({x:i*10,y:20,w:400,h:30,key:String(i)}))};
}

test('staging yields during map construction and preserves bounds, animated extents and query order',async()=>{
  const old=scene(),next=scene();
  const view=new SpriteView(makeWebGL2Mock().canvas,old);
  const sync=new SpriteView(makeWebGL2Mock().canvas,next);
  let pauses=0;
  const geometry=await prepareScene(next,{budgetMs:0,pause:()=>{
    pauses++;
    assert.equal(view.scene,old);
  }});
  assert.ok(pauses>40);
  assert.throws(()=>view.switchScene(old,{geometry}),/Different prepared scene/);
  assert.equal(view.scene,old);
  view.switchScene(next,{geometry});
  assert.deepEqual(view.cameraBounds,sync.cameraBounds);
  assert.equal(view.preparedDecor[0].box.x,-7);
  for (const key of ['groundGrid','decorGrid','chunkGrid']) {
    assert.deepEqual(view[key].query(310,60,540,480),sync[key].query(310,60,540,480));
  }
  const ctrl=new AbortController();
  await assert.rejects(prepareScene(old,{budgetMs:0,signal:ctrl.signal,pause:()=>ctrl.abort()}),
    {name:'AbortError'});
  assert.equal(view.scene,next);
});

test('retaining the adapter still retires old chunk loads and actor history, default switch disposes',async()=>{
  const view=new SpriteView(makeWebGL2Mock().canvas,{});
  let disposed=0,started;
  const data=new Promise(resolve=>{started=resolve;});
  const renderer={canvas:{},render(){},dispose(){disposed++;},
    loadChunk(_key,signal){started(signal);return new Promise(resolve=>signal.addEventListener('abort',()=>resolve(null)));}};
  view.setWorldRenderer(renderer);
  const previous=view.chunkCache;
  previous.update(['same'],0);
  const signal=await data;
  view.actorBudget.actors.set(1,{});
  view.switchScene({},{keepWorldRenderer:true});
  assert.equal(signal.aborted,true);
  assert.notEqual(view.chunkCache,previous);
  assert.equal(view.actorBudget.actors.size,0);
  assert.equal(view.worldRenderer,renderer);
  assert.equal(disposed,0);
  view.switchScene({});
  assert.equal(disposed,1);
  assert.equal(view.worldRenderer,null);
});

test('shader submission precedes completion checks and failed links are reclaimed',async()=>{
  const {canvas,gl}=makeWebGL2Mock();
  let compiled=0,links=0,checks=0,deleted=0;
  gl.compileShader=()=>compiled++;
  gl.linkProgram=()=>links++;
  gl.getShaderParameter=()=>assert.fail('synchronous stage query');
  gl.getExtension=()=>({COMPLETION_STATUS_KHR:99});
  gl.isContextLost=()=>false;
  gl.getProgramParameter=(_,p)=>{
    assert.equal(compiled,2);
    assert.equal(links,1);
    return p!==99 || ++checks>1;
  };
  const prepared=await SpriteView.prepare(canvas);
  assert.equal(checks,2);
  new SpriteView(canvas,{},null,{}, {prepared});
  assert.equal(links,1);
  gl.getExtension=()=>null;
  gl.getProgramParameter=()=>false;
  gl.deleteProgram=()=>deleted++;
  await assert.rejects(SpriteView.prepare(canvas),/link failed/);
  assert.equal(deleted,1);
});

function progressive(fetchBitmap) {
  const {canvas,gl}=makeWebGL2Mock();
  const uploads=[],freed=[],stores=[],flags=[];
  Object.assign(gl,{UNPACK_SKIP_ROWS:42,RGBA8:44,texStorage2D(...args){stores.push(args);},
    texSubImage2D(_,level,x,y,w,h,format,type,data){uploads.push({y,w,h,format,data});},
    deleteTexture:t=>freed.push(t),pixelStorei:(key,v)=>flags.push([key,v])});
  const view=new SpriteView(canvas,{rawTextures:{}},null,{maxUploadBytesPerFrame:4096,fetchBitmap});
  return {view,gl,uploads,freed,stores,flags};
}
const sheet=(format='indexed8')=>({format,width:513,height:15,bytes:new Uint8Array(513*15*(format==='indexed8'?1:4))});

test('an expensive row upload defers the foreground texture until the next frame',t=>{
  let now=0;
  t.mock.method(performance,'now',()=>now);
  const {view,gl}=progressive();
  const upload=gl.texSubImage2D;
  t.mock.method(gl,'texSubImage2D',(...args)=>{now+=3;upload(...args);});
  view.scene.rawTextures.large=sheet();
  view.scene.rawTextures.hero={width:1,height:1,bytes:new Uint8Array(4)};
  assert.equal(view.texture('large'),null);
  assert.equal(view.cache.frameUploadMs,3);
  assert.equal(view.texture('hero',true),null);
  assert.equal(view.cache.readyRevision,0);
  view.cache.beginFrame(1);
  assert.ok(view.texture('hero',true));
});

test('odd width R8 sheets obey byte limits and publish once, with a foreground escape between slices',t=>{
  // Isolate byte budgeting from host scheduling pauses during the mock upload.
  t.mock.method(performance,'now',()=>0);
  const {view,uploads,stores,flags,gl}=progressive();
  const raw=view.scene.rawTextures;
  raw.large=sheet();
  raw.hero={width:1,height:1,bytes:new Uint8Array(4)};
  const c=view.cache;
  assert.equal(view.texture('large'),null);
  assert.equal(c.frameUploadedBytes,3591);
  assert.equal(c.readyRevision,0);
  assert.equal(c.textureBytes,0);
  assert.equal(c.partialBytes,513*15);
  assert.equal(view.textureBytes,513*15);
  assert.ok(view.texture('hero',true));
  assert.equal(c.readyRevision,1);
  c.beginFrame(1);
  assert.equal(view.texture('large'),null);
  c.beginFrame(2);
  assert.equal(view.texture('large').indexed,true);
  assert.equal(c.textureBytes,513*15+4);
  assert.equal(c.partialBytes,0);
  assert.equal(view.textureBytes,c.textureBytes);
  assert.equal(c.readyRevision,2);
  assert.equal(c.readyBytes,0);
  assert.equal(stores.length,1);
  assert.deepEqual(uploads.map(a=>[a.y,a.h,a.data.byteOffset]),[[0,7,0],[7,7,3591],[14,1,7182]]);
  assert.deepEqual(flags.at(-1),[gl.UNPACK_ALIGNMENT,4]);
});

test('partial uploads are reclaimed on expiry, override, scene changes and failed row copies',()=>{
  for (const action of ['stale','discard','override','scene','error','hide']) {
    const {view,freed,gl}=progressive();
    view.scene.rawTextures.test=sheet('indexed-v1');
    const c=view.cache;
    view.texture('test',false,true);
    const texture=c.normalReadyUploads[0].partial;
    assert.ok(c.partialBytes>0);
    if (action==='hide') view.setHidden(true);
    if (action==='stale') {c.beginFrame(2);c.endFrame();}
    if (action==='discard') c.discard('test');
    if (action==='override') c.registerUploaded('test',{texture:{},width:1,height:1,bytes:4});
    if (action==='scene') view.switchScene({});
    if (action==='error') {
      gl.texSubImage2D=()=>{throw Error('copy failed');};
      c.beginFrame(1);
      assert.equal(c.failures.length,1);
      assert.equal(c.textures.get('test').texture,undefined);
    }
    assert.equal(c.partialBytes,0,action);
    assert.equal(c.readyBytes,0,action);
    assert.equal(c.queuedCount,0,action);
    assert.deepEqual(freed,[texture],action);
  }
});

test('decoded images retain their backing until completion and restore unpack skip on errors',async()=>{
  let closed=0;
  const bitmap={width:512,height:5,close(){closed++;}};
  const {view,gl,flags,uploads}=progressive(async()=>bitmap);
  view.texture('bitmap');
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(closed,0);
  assert.equal(uploads[0].h,2);
  assert.equal(uploads[0].data,bitmap);
  gl.texSubImage2D=()=>{throw Error('copy failed');};
  view.cache.beginFrame(1);
  assert.deepEqual(flags.slice(-2),[[gl.UNPACK_SKIP_ROWS,2],[gl.UNPACK_SKIP_ROWS,0]]);
  assert.equal(closed,1);
  assert.equal(view.cache.readyBytes,0);
});

test('pinned catalogs use the queue and only explicit immutable identities survive a scene change',()=>{
  const {view,freed}=progressive();
  const pinned={...sheet(),pinned:true,immutable:true};
  const next={rawTextures:{image:pinned}};
  view.switchScene(next);
  assert.equal(view.cache.queuedCount,1);
  for(let i=1;i<3;i++)view.cache.beginFrame(i);
  const item=view.texture('image');
  view.switchScene({...next});
  assert.equal(view.texture('image'),item);
  view.switchScene({rawTextures:{image:{...pinned,bytes:pinned.bytes.slice()}}});
  assert.ok(freed.includes(item.texture));
  assert.equal(view.texture('image'),null);
});

test('many small arrivals share a single per-frame transfer limit',()=>{
  const cache=new BoundedTextureCache({uploadTexture:()=>({texture:{},bytes:4}),deleteTexture(){}});
  for(let i=0;i<80;i++)cache.request('sprite'+i,false,{width:1,height:1});
  assert.ok(cache.readyRevision>0 && cache.readyRevision<=24);
  for(let i=1;cache.queuedCount && i<100;i++)cache.beginFrame(i);
  assert.equal(cache.readyRevision,80);
});

test('immutable landing atlases finish pending rows without an extra transfer allowance',async()=>{
  const {view,uploads,stores,freed}=progressive();
  const raw={...sheet(),immutable:true};
  view.scene.rawTextures.image=raw;
  view.texture('image');
  const entry=view.cache.normalReadyUploads[0],partial=entry.partial;
  assert.ok(partial);
  const first=view.cache.frameUploadedBytes;
  const next={rawTextures:{image:raw},spawn:{x:0,y:0},player:{idle:{texture:'image'}}};
  const geometry=await prepareScene(next);
  view.switchScene(next,{geometry});
  assert.equal(view.cache.frameUploadedBytes,first);
  assert.equal(view.cache.highReadyUploads[0],entry);
  assert.equal(view.cache.readyBytes,raw.bytes.length);
  assert.equal(stores.length,1);
  view.cache.beginFrame(1);
  view.cache.beginFrame(2);
  assert.deepEqual(uploads.map(u=>u.y),[0,7,14]);
  assert.equal(view.texture('image').texture,partial);
  assert.ok(!freed.includes(partial));
  assert.equal(view.cache.readyBytes,0);
  assert.equal(view.cache.queuedCount,0);
});

test('a different raw source never inherits the previous partial allocation',async()=>{
  for (const mutable of [false,true]) {
    const {view,freed}=progressive();
    const raw={...sheet(),immutable:!mutable};
    view.scene.rawTextures.image=raw;
    view.texture('image');
    const old=view.cache.normalReadyUploads[0].partial;
    const next={rawTextures:{image:mutable?raw:{...raw,bytes:raw.bytes.slice()}},
      spawn:{x:0,y:0},player:{idle:{texture:'image'}}};
    view.switchScene(next,{geometry:await prepareScene(next)});
    assert.ok(freed.includes(old));
    assert.equal(view.cache.highReadyUploads[0].y,undefined);
    assert.equal(view.cache.readyBytes,raw.bytes.length);
    view.switchScene({});
    assert.equal(view.cache.readyBytes,0);
    assert.equal(view.cache.queuedCount,0);
  }
});

test('cold labels share the initial RGBA upload and later names use individual tiles',async t=>{
  const previous=globalThis.OffscreenCanvas;
  t.after(()=>{
    if (previous===undefined) delete globalThis.OffscreenCanvas;
    else globalThis.OffscreenCanvas=previous;
  });
  let checks=0,tiles=0,deleted=0,drawn=0;
  const reads=[],uploads=[];
  const {canvas,gl}=makeWebGL2Mock();
  const ctx={
    measureText:()=>({width:84}),clearRect(){},save(){},restore(){},beginPath(){},rect(){},clip(){},
    strokeText(){},fillText(){drawn++;},
    getImageData(x,y,w,h){
      const data=new Uint8ClampedArray(w*h*4);
      reads.push({w,h,data});
      return {data};
    },
  };
  globalThis.OffscreenCanvas=class {getContext(){return ctx;}};
  gl.getProgramParameter=()=>{assert.ok(drawn>0);checks++;return true;};
  gl.texImage2D=(...args)=>uploads.push(args);
  gl.texSubImage2D=()=>tiles++;
  gl.deleteProgram=()=>deleted++;
  const labels=[{text:'1234'},{text:'队员0'},...Array.from({length:40},(_,i)=>({text:'队员'+i}))];
  const prepared=await SpriteView.prepare(canvas,undefined,{labels});
  assert.equal(checks,1);
  assert.equal(drawn,24);
  const view=new SpriteView(canvas,{},null,{}, {prepared});
  assert.equal(view.labelEntries.size,24);
  assert.equal(reads.length,1);
  const upload=uploads.at(-1);
  assert.equal(upload.length,9);
  assert.deepEqual(upload.slice(3,5),[512,512]);
  assert.ok(upload[8] instanceof Uint8Array);
  assert.equal(upload[8].buffer,reads[0].data.buffer);
  assert.equal(tiles,0);
  await view.prepareLabels([{text:'队员0\n队员23'},{text:'新队员'}]);
  assert.equal(tiles,1);
  assert.equal(reads[1].h,18);
  ctx.fillText=()=>{throw Error('canvas lost');};
  await assert.rejects(SpriteView.prepare(canvas,undefined,{labels}),/canvas lost/);
  assert.equal(deleted,1);
});

test('failed whole-sheet uploads release the handle and restore unpack alignment',()=>{
  const {view,gl,freed,flags}=progressive();
  assert.throws(()=>view.upload(new Uint8Array(0),2,2,'indexed8'));
  gl.texImage2D=()=>{throw Error('bad source');};
  assert.throws(()=>view.upload(new Uint8Array(4),2,2,'indexed8'),/bad source/);
  assert.deepEqual(flags.at(-1),[gl.UNPACK_ALIGNMENT,4]);
  assert.equal(freed.length,1);
  assert.equal(view.textureBytes,0);
});
