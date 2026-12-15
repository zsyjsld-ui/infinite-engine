import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {compileScene} from '../../examples/compile-scene.mjs';
import {decodeCompiled,SCENE_TYPE} from '../scene-binary.mjs';
import {prepareScene,arrivalPlan} from '../renderer.mjs';
import {StagedResourceLoader} from '../resource-loader.mjs';

const encode=map=>Buffer.from(JSON.stringify(map));
const bytes=b=>b.buffer.slice(b.byteOffset,b.byteOffset+b.byteLength);

function fixture(length=4097) {
  const boxes=Array.from({length:75},(_,i)=>({x:i*250-600,y:40,w:512,h:80}));
  const map={mapId:7,spawn:{x:0,y:40},decorAssets:{a:[{w:2,h:3},{w:80,h:20,offX:-1600}]},
    groundImages:boxes.map((b,i)=>({...b,texture:'地'+i})),
    visualChunks:boxes.map((b,i)=>({...b,key:'mesh'+i})),
    decor:Array.from({length},(_,i)=>({asset:'a',x:i%100*128,y:Math.floor(i/100)*128,depth:i}))};
  map.decor[1].dynamic=true;
  map.decor[2].x=1600;
  map.decor[2].frameMs=40;
  map.decor[3].frameIndex=1;
  map.decor[4].x=2**46;
  map.decor[5].x=-513.5;
  return map;
}

test('compiled grids query the original buffer, preserve draw order and expand only visited pages',async()=>{
  const map=fixture(), source=encode(map), binary=compileScene(source);
  assert.ok(binary.length<source.length);
  assert.deepEqual(binary,compileScene(source));
  const input=bytes(binary);
  const {scene,geometry:g}=await decodeCompiled(input);
  const reference=await prepareScene(map);
  assert.equal(g.compiled,true);
  assert.deepEqual(g.cameraBounds,reference.cameraBounds);
  const grid=g.decorGrid;
  assert.equal(grid.count,map.decor.length);
  assert.equal(grid.pages.chunks.filter(Boolean).length,0);
  for (const key of ['decorGrid','groundGrid','chunkGrid']) {
    assert.equal(g[key].rows.size,0);
    assert.equal(g[key].packed.cells.buffer,input);
    assert.equal(g[key].packed.ids.buffer,input);
    for (const rect of [[0,0,400,256],[-2048,-2,-1,50],[2**46,0,2**46+1,80],[9999,700,11400,1500]]) {
      assert.deepEqual(g[key].query(...rect),reference[key].query(...rect));
    }
  }
  const local=grid.query(0,0,400,256);
  assert.ok(local.some(e=>e.decor.dynamic));
  assert.ok(local.some(e=>e.decor.frameMs===40));
  assert.equal(local[0].frames,scene.decorAssets.a);
  assert.ok(grid.pages.chunks.filter(Boolean).length<grid.pages.chunks.length);
  for (const camera of [null,{yaw:37,pitch:44}]) {
    const opts={width:800,height:450,camera};
    assert.deepEqual(arrivalPlan(g,opts),arrivalPlan(reference,opts));
  }
  assert.equal(local[0].decor,scene.decor[0]);
  assert.equal(grid.items,scene.decor);
  assert.deepEqual(scene,map);
  assert.deepEqual(g.preparedDecor,reference.preparedDecor);
  scene.decor[0].asset='changed';
  assert.equal(scene.decor[6].asset,'a');
});

test('wide ids and negative zero survive columns while unsupported host placements keep JSON',async()=>{
  const map=fixture(65537);
  Object.assign(map.decor.at(-1),{x:1,y:8192});
  const raw=Buffer.from(JSON.stringify(map).replace('"x":128,','"x":-0,'));
  const {geometry}=await decodeCompiled(bytes(compileScene(raw)));
  assert.ok(geometry.decorGrid.packed.ids instanceof Uint32Array);
  assert.equal(geometry.decorGrid.at(1).decor.x,-0);
  assert.ok(geometry.decorGrid.query(0,8192,10,8410).some(e=>e.decor.depth===65536));
  for (const edit of [m=>m.spatialIndex=false,m=>m.decor[0].asset='missing',
    m=>m.decor[0].extra={tag:'nested'},m=>m.decor[0].frameIndex=42]) {
    const m=fixture();
    edit(m);
    assert.equal(compileScene(encode(m)),null);
  }
  assert.equal(compileScene(Buffer.from('{}')),null);
});

test('invalid digest, truncated columns, foreign cell sizes and invalid ids cannot reach the renderer',async()=>{
  const binary=compileScene(encode(fixture()));
  function reseal(b) {
    const end=b.length-32;
    b.set(createHash('sha256').update(b.subarray(0,end)).digest(),end);
    return bytes(b);
  }
  const bad=Buffer.from(binary);
  bad[8]^=1;
  await assert.rejects(decodeCompiled(bytes(bad)));
  await assert.rejects(decodeCompiled(reseal(Buffer.from(binary.subarray(0,-2)))));
  const cell=Buffer.from(binary);
  cell.write('"cell":513',cell.indexOf('"cell":512'));
  await assert.rejects(decodeCompiled(reseal(cell)));
  const id=Buffer.from(binary);
  id.writeUInt16LE(65535,id.length-34);
  await assert.rejects(decodeCompiled(reseal(id)));
  // Corruption in a later batch and a float column must be rejected
  // even with a matching digest. Integer coordinates need no float pass.
  const wide=compileScene(encode(fixture(8201)));
  const end=8+wide.readUInt32LE(4);
  const {columns}=JSON.parse(wide.subarray(8,end).toString());
  assert.deepEqual(columns.keys,[0,8201]);
  assert.equal(columns.x[0],4);
  const badKey=Buffer.from(wide);
  badKey[end+8200]=255;
  await assert.rejects(decodeCompiled(reseal(badKey)));
  const badFloat=Buffer.from(wide);
  badFloat.writeDoubleLE(Infinity,Math.ceil((end+8201)/8)*8+8200*8);
  await assert.rejects(decodeCompiled(reseal(badFloat)));
  assert.equal(await decodeCompiled(bytes(binary),{metaBudget:16}),null);
  const abort=new AbortController();
  const result=decodeCompiled(bytes(binary),{signal:abort.signal});
  abort.abort();
  await assert.rejects(result,{name:'AbortError'});
});

test('HTTP selects ISC1 only by content type and retries corrupt data once with JSON only',async()=>{
  const map=fixture(), binary=compileScene(encode(map)), calls=[];
  let corrupt=false;
  const loader=new StagedResourceLoader({maxRetries:0,fetcher:async(url,{headers})=>{
    if (url.endsWith('/map.bin')) return new Response('collision');
    assert.equal(url,'/maps/7/scene.json');
    calls.push(headers.Accept);
    if (headers.Accept==='application/json') return Response.json(map);
    return new Response(corrupt ? binary.subarray(0,16) : binary,{headers:{'Content-Type':SCENE_TYPE+'; v=1'}});
  }});
  const run=()=>loader.loadMapBundle(7,false,(_,g)=>g);
  assert.equal((await run()).geometry.compiled,true);
  assert.equal(calls.length,1);
  corrupt=true;
  const legacy=await run();
  assert.deepEqual(legacy.scene,map);
  assert.equal(legacy.geometry,undefined);
  assert.deepEqual(calls,[calls[0],calls[0],'application/json']);
  assert.ok(calls[0].includes(SCENE_TYPE));
});

test('light JSON responses use text directly and cancellation never causes a second fetch',async()=>{
  const source=encode(fixture());
  let calls=0;
  const abort=new AbortController();
  const loader=new StagedResourceLoader({maxRetries:0,fetcher:async()=>{
    calls++;
    if (calls===1) {
      const res=new Response(source,{headers:{'Content-Length':source.length}});
      res.arrayBuffer=()=>assert.fail('copied JSON');
      return res;
    }
    abort.abort();
    return new Response('invalid',{headers:{'Content-Type':SCENE_TYPE}});
  }});
  assert.equal((await loader.fetchWithRetry('/scene.json','scene',true,false,{lightLoad:true})).scene.mapId,7);
  await assert.rejects(loader.fetchWithRetry('/scene.json','scene',true,false,{signal:abort.signal}),{name:'AbortError'});
  assert.equal(calls,2);
});
