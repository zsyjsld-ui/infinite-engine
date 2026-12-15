import test from 'node:test';
import assert from 'node:assert/strict';
import {readSkinClip,prepareSkin,sampleSkin,localIndices} from '../skin-clip.mjs';
import {createSkinBatch} from '../skin-batch.mjs';
import {prepareCrowdWorld} from '../../examples/crowd-world.mjs';
import {GroundView} from '../ground-view.mjs';
import {makeWebGL2Mock} from './webgl-mock.mjs';

// A tiny joint chain, intentionally out of hierarchy order. Interleaved
// normals, normalized byte weights, inverse binds and a non-joint root.
function fixture(edit=()=>{}) {
  const bin=new Uint8Array(1024);
  const doc={asset:{version:'2.0'},buffers:[{}],bufferViews:[],accessors:[],
    nodes:[{mesh:0,skin:0},{translation:[1,0,0]},{children:[1],translation:[0,1,0]},
      {children:[2],matrix:[1,0,0,0,0,1,0,0,0,0,1,0,2,0,0,1]}]};
  let offset=0;
  function block(bytes) {
    const id=doc.bufferViews.push({buffer:0,byteOffset:offset,byteLength:bytes.byteLength})-1;
    bin.set(new Uint8Array(bytes.buffer),offset);
    offset+=Math.ceil(bytes.byteLength/4)*4;
    return id;
  }
  function add(bufferView,type,count,componentType=5126,byteOffset=0,normalized=false) {
    return doc.accessors.push({bufferView,type,count,componentType,byteOffset,normalized})-1;
  }
  const f=data=>block(new Float32Array(data)),u=data=>block(new Uint8Array(data));
  const verts=f([0,0,0,0,0,1, 2,1,0,0,0,1, 2,2,0,0,0,1]);
  doc.bufferViews[verts].byteStride=24;
  const attributes={
    POSITION:add(verts,'VEC3',3),NORMAL:add(verts,'VEC3',3,5126,12),
    JOINTS_0:add(u([0,1,0,0,0,1,0,0,0,1,0,0]),'VEC4',3,5121),
    WEIGHTS_0:add(u([0,255,0,0,255,0,0,0,128,127,0,0]),'VEC4',3,5121,0,true),
  };
  doc.meshes=[{primitives:[{attributes,indices:add(u([0,1,2]),'SCALAR',3,5121)}]}];
  const inverse=x=>[1,0,0,0,0,1,0,0,0,0,1,0,x,-1,0,1];
  doc.skins=[{joints:[1,2],inverseBindMatrices:add(f([...inverse(-1),...inverse(0)]),'MAT4',2)}];
  const input=add(f([0,1]),'SCALAR',2);
  doc.animations=[{samplers:[
    {input,output:add(f([0,1,0,0,3,0]),'VEC3',2)},
    {input,output:add(f([0,0,0,1,0,0,1,0]),'VEC4',2)},
  ],channels:[{sampler:0,target:{node:2,path:'translation'}},{sampler:1,target:{node:1,path:'rotation'}}]}];
  doc.buffers[0].byteLength=offset;
  edit(doc,bin);
  const text=new TextEncoder().encode(JSON.stringify(doc));
  const n=Math.ceil(text.length/4)*4;
  const glb=new ArrayBuffer(n+28+offset);
  new Uint32Array(glb,0,5).set([0x46546c67,2,glb.byteLength,n,0x4e4f534a]);
  new Uint8Array(glb,20,n).fill(32).set(text);
  new Uint32Array(glb,20+n,2).set([offset,0x004e4942]);
  new Uint8Array(glb,28+n).set(bin.subarray(0,offset));
  return glb;
}

const near=(a,b)=>assert.ok(Math.abs(a-b)<.00001,a+' vs '+b);
function point(clip,rows,vertex,offset=0) {
  const xyz=clip.positions.slice(vertex*3,vertex*3+3);
  const p=[0,0,0];
  for(let i=4*vertex;i<4*vertex+4;i++) for(let r=0;r<3;r++) {
    const v=offset+clip.joints[i]*12+r*4;
    p[r]+=clip.weights[i]*(rows[v+3]+xyz.reduce((s,x,j)=>s+x*rows[v+j],0));
  }
  return p;
}

test('a non-joint transform, inverse binds and quaternion interpolation deform weighted vertices',()=>{
  const clip=readSkinClip(fixture());
  assert.deepEqual([...clip.normals],[0,0,1,0,0,1,0,0,1]);
  const rows=new Float32Array(24);
  sampleSkin(clip,0,rows);
  assert.deepEqual(point(clip,rows,1),[4,1,0]);
  sampleSkin(clip,.5,rows);
  const rotated=point(clip,rows,1),mixed=point(clip,rows,2);
  near(rotated[0],3);
  near(rotated[1],3);
  near(mixed[0],(2*128+4*127)/255);
  near(mixed[1],3);
  sampleSkin(clip,0,rows);
  assert.deepEqual(point(clip,rows,1),[4,1,0]);
});

test('STEP holds keys, antipodal quaternions use the short arc, the end key is addressable',()=>{
  const clip=readSkinClip(fixture(d=>{d.animations[0].samplers[0].interpolation='STEP';}));
  clip.tracks[1].values.set([0,0,0,-1],4);
  const out=new Float32Array(24);
  sampleSkin(clip,.8,out);
  assert.deepEqual(point(clip,out,1),[4,1,0]);
  sampleSkin(clip,1,out);
  assert.deepEqual(point(clip,out,1),[4,3,0]);
});

test('a transferred palette matches independent sampling exactly and bounds every posed vertex',async()=>{
  const source=readSkinClip(fixture());
  const baked=await prepareSkin(source);
  const {clip,rows,frames,box}=structuredClone(baked,{transfer:[baked.rows.buffer]});
  const sample=new Float32Array(24);
  assert.equal(frames,60);
  assert.equal(rows.byteLength,60*2*48);
  for(let f=0;f<frames;f++) {
    sampleSkin(clip,f/frames,sample);
    assert.deepEqual(rows.slice(f*24,f*24+24),sample);
    for(let i=0;i<3;i++) point(clip,rows,i,f*24).forEach((x,k)=>{
      assert.ok(x>=box[k]-.00001 && x<=box[k+3]+.00001);
    });
  }
});

test('unsupported assets, malformed references and unbounded palette sizes fail before publication',async()=>{
  for (const change of [
    d=>{d.nodes[1].children=[3];},d=>{d.skins[0].joints[0]=7;},
    d=>{d.meshes[0].primitives[0].attributes.JOINTS_1=2;},
    d=>{d.animations[0].samplers[0].interpolation='CUBICSPLINE';},
    d=>{d.accessors[0].count=1e9;},d=>{d.bufferViews[0].byteStride=8;},
    d=>{d.bufferViews[1].byteLength=1;},d=>{d.buffers[0].uri='external.bin';},
    (d,b)=>{b[d.bufferViews[1].byteOffset]=7;},
    (d,b)=>{b[d.bufferViews[2].byteOffset+1]=0;},
    (d,b)=>{b[d.bufferViews[3].byteOffset]=9;},
  ]) assert.throws(()=>readSkinClip(fixture(change)),/skin GLB/);
  assert.throws(()=>readSkinClip(fixture().slice(0,-1)));
  const clip=readSkinClip(fixture());
  await assert.rejects(prepareSkin({...clip,duration:40}),/palette/);
  const ctrl=new AbortController();
  await assert.rejects(prepareSkin(clip,{signal:ctrl.signal,yieldTask:()=>ctrl.abort()}),{name:'AbortError'});
});

test('index locality never changes winding, triangle multiplicity or source storage',()=>{
  const triangles=a=>Array.from({length:a.length/3},(_,i)=>a.slice(3*i,3*i+3).join('/')).sort();
  const a=new Uint16Array(3*600);
  for(let i=0;i<600;i++) {
    const v=(i*73)%189;
    a.set([v,v+1,v+2],3*i);
  }
  a[1]=a[0];
  const saved=a.slice(),ordered=localIndices(a,200);
  assert.deepEqual(a,saved);
  assert.notEqual(ordered,a);
  assert.deepEqual(triangles(ordered),triangles(saved));
  assert.throws(()=>localIndices(a,4));
});

function device() {
  const {gl}=makeWebGL2Mock();
  const stats={deleted:0,uploads:[],poses:[],draws:[],batches:[],disabled:false};
  const noop=()=>{},release=()=>stats.deleted++;
  Object.assign(gl,{
    createVertexArray:()=>({}),bindVertexArray:noop,deleteVertexArray:release,deleteBuffer:release,
    deleteShader:noop,deleteProgram:release,deleteTexture:release,vertexAttribIPointer:noop,
    texStorage2D:noop,vertexAttribDivisor:noop,uniform3f:noop,vertexAttrib4f:noop,vertexAttrib2f:noop,
    getExtension:()=>null,getParameter:()=>512,
    texSubImage2D(...args){stats.uploads.push(args.at(-1).byteLength);},
    uniform4fv(_,data){stats.poses.push(data.slice());},
    bufferData(target,array,usage,offset,count) {
      if (usage===gl.DYNAMIC_DRAW) stats.batches.push(array.slice(offset,offset+count));
    },
    drawElementsInstanced(mode,indices,type,base,instances){stats.draws.push(instances);},
    drawElements(){stats.draws.push(1);},
  });
  return {gl,stats};
}
const ground=new GroundView({width:800,height:500,x:0,y:0});

test('an atlas uploads once, splits large crowds, preserves live motion and releases every GPU resource',async()=>{
  const {gl,stats}=device();
  const asset=await prepareSkin(readSkinClip(fixture()));
  const batch=await createSkinBatch(gl,asset);
  const remotes=Array.from({length:130},(_,i)=>({id:i,x:i,y:2,skinPhase:0}));
  const details=new Map(remotes.map(p=>[p.id,{update:true,visible:p.id!==1}]));
  const draw=t=>batch.draw(ground,{x:0,y:0},{owner:'owner',remotes},details,t);
  const first=draw(500);
  assert.deepEqual(stats.draws,[128,2]);
  assert.equal(first.rendered,130);
  assert.equal(first.uploadBytes,130*24);
  assert.equal(first.samples,0);
  assert.equal(stats.batches[0][8],30);
  details.get(0).update=false;
  remotes[0].x=42;
  remotes[0].skinHeading=Math.PI/2;
  draw(750);
  assert.equal(stats.batches[2][6],42);
  assert.equal(stats.batches[2][8],30);
  assert.equal(stats.batches[2][11],1);
  assert.equal(stats.batches[2][14],45);
  details.get(0).update=true;
  details.get(1).visible=true;
  draw(1000);
  assert.equal(stats.batches[4][8],0);
  assert.equal(stats.batches[4][14],0);
  assert.deepEqual(stats.uploads,[asset.rows.byteLength]);
  batch.dispose();
  assert.equal(stats.deleted,9);
});

test('direct and shared draws use identical quantized samples for independent animation clocks',async()=>{
  const asset=await prepareSkin(readSkinClip(fixture()));
  const positions={owner:'a',remotes:[{id:'b',x:4,y:0,skinPhase:.5}]};
  const {gl,stats}=device();
  const direct=await createSkinBatch(gl,asset,{direct:true});
  const batched=await createSkinBatch(gl,asset);
  const submit=b=>b.draw(ground,{x:0,y:0},positions,new Map(),316);
  assert.equal(submit(direct).samples,2);
  assert.equal(submit(batched).samples,0);
  assert.deepEqual(stats.draws,[1,1,2]);
  for(let i=0;i<2;i++) {
    const offset=stats.batches[0][i*6+2]*24;
    assert.deepEqual(asset.rows.slice(offset,offset+24),stats.poses[i]);
  }
});

test('cancelling shader preparation cannot publish a partial model',async()=>{
  const {gl,stats}=device();
  const asset=await prepareSkin(readSkinClip(fixture()));
  const controller=new AbortController();
  gl.getExtension=()=>({COMPLETION_STATUS_KHR:1});
  gl.isContextLost=()=>false;
  let polls=0;
  gl.getProgramParameter=()=>++polls>=3;
  const pending=createSkinBatch(gl,asset,{signal:controller.signal});
  controller.abort();
  await assert.rejects(pending,{name:'AbortError'});
  assert.equal(polls,3);
  assert.equal(stats.deleted,1);
  assert.deepEqual(stats.uploads,[]);
  assert.deepEqual(stats.draws,[]);
});

test('shared model variants reuse live vertex buffers and retire only the last reference',async()=>{
  const {gl,stats}=device();
  const asset=await prepareSkin(readSkinClip(fixture()));
  // Tiny fixtures otherwise reuse the exact source index view.
  asset.ordered=asset.ordered.slice();
  const buffers=[],deleted=[];
  gl.createBuffer=()=>{const b={};buffers.push(b);return b;};
  gl.deleteBuffer=b=>deleted.push(b);
  const first=await createSkinBatch(gl,asset,{shareGeometry:true});
  const second=await createSkinBatch(gl,asset,{direct:true,shareGeometry:true});
  assert.equal(buffers.length,7);
  first.dispose();
  assert.equal(deleted.length,2);
  second.draw(ground,{x:0,y:0},{owner:0},new Map(),27);
  assert.deepEqual(stats.draws,[1]);
  second.dispose();
  assert.deepEqual(new Set(deleted),new Set(buffers));
  assert.equal(deleted.length,7);
});

test('large buffers and pose rows respect slice boundaries and clean up cancelled uploads',async()=>{
  const {gl,stats}=device();
  const asset=await prepareSkin(readSkinClip(fixture()));
  asset.clip.positions=new Float32Array(3001);
  const charges=[0],offsets=[];
  const charge=n=>{charges[charges.length-1]+=n;};
  gl.bufferData=(_,data)=>{if (typeof data!=='number') charge(data.byteLength);};
  gl.bufferSubData=(_,offset,data,first,n)=>{
    assert.equal(first*data.BYTES_PER_ELEMENT,offset);
    charge(n*data.BYTES_PER_ELEMENT);
    if (data===asset.clip.positions) offsets.push(offset);
  };
  gl.texSubImage2D=(_,level,x,y,w,h,format,type,rows)=>{
    assert.equal(rows.byteOffset,y*96);
    assert.equal(rows.byteLength,h*96);
    charge(rows.byteLength);
  };
  const opts={uploadBytes:4096,pause:()=>charges.push(0)};
  const first=await createSkinBatch(gl,asset,opts);
  assert.deepEqual(offsets,[0,4096,8192]);
  assert.ok(charges.every(n=>n<=4096));
  const expected=[asset.clip.positions,asset.clip.joints,asset.clip.normals,asset.clip.weights,
    asset.ordered,asset.rows].reduce((n,a)=>n+a.byteLength,0);
  assert.equal(charges.reduce((a,b)=>a+b),expected);
  const request=new AbortController();
  await assert.rejects(createSkinBatch(gl,asset,{...opts,signal:request.signal,pause:()=>request.abort()}),
    {name:'AbortError'});
  assert.equal(stats.deleted,9);
  first.dispose();
  assert.equal(stats.deleted,18);
});

test('cold world overlaps model loading, retains one batch and releases partial preparations',async()=>{
  const asset=await prepareSkin(readSkinClip(fixture()));
  for (const mode of ['ready','static','cancel','invalid','failed-link']) {
    const {gl,stats}=device(), ctrl=new AbortController();
    const noop=()=>{};
    let links=0,checks=0;
    const canvas={getContext:()=>gl,ownerDocument:{createElement:()=>({getContext:()=>null})}};
    Object.assign(gl,{uniform2f:noop,uniformMatrix2fv:noop,drawArraysInstanced:noop,
      disable:noop,linkProgram(){links++;},
      getProgramParameter(){checks++;return mode!=='failed-link'||checks!==2;}});
    const loadAsset=async signal=>{
      assert.equal(signal,ctrl.signal);
      assert.equal(links,2);
      assert.equal(checks,0);
      if(mode==='invalid')throw Error('invalid model');
      if(mode==='cancel')ctrl.abort();
      return asset;
    };
    const options=mode==='static'?{asset}:{loadAsset,signal:ctrl.signal};
    const pending=prepareCrowdWorld(canvas,{},options);
    if(mode==='cancel'||mode==='invalid'||mode==='failed-link') {
      if(mode==='cancel')await assert.rejects(pending,{name:'AbortError'});
      else await assert.rejects(pending,mode==='invalid'?/invalid model/:/link failed/);
      assert.equal(stats.deleted,mode==='failed-link'?11:mode==='invalid'?5:2);
      continue;
    }
    const renderer=await pending;
    const first=renderer.skinStats;
    assert.equal(first.joints,asset.clip.count);
    assert.equal(renderer.poseBudget,18);
    const uploaded=stats.uploads.length;
    await renderer.setSkin(asset);
    assert.equal(renderer.skinStats,first);
    assert.equal(stats.uploads.length,uploaded);
    assert.equal(links,3);
    renderer.dispose();
    assert.equal(stats.deleted,16);
  }
});
