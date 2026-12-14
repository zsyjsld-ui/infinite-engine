// Self-contained glTF 2.0, one indexed skinned primitive, one selected clip.
// Ignore materials and images. No external buffer fetches or scene scripting.
const identity=[1,0,0,0, 0,1,0,0, 0,0,1,0, 0,0,0,1];
const sizes={SCALAR:1,VEC3:3,VEC4:4,MAT4:16};
const components={5121:Uint8Array,5123:Uint16Array,5125:Uint32Array,5126:Float32Array};

function check(ok,part) {
  if (!ok) throw new Error('Invalid or unsupported skin GLB: '+part);
}
const index=(i,n)=>Number.isInteger(i) && i>=0 && i<n;

function open(buffer) {
  check(buffer instanceof ArrayBuffer && buffer.byteLength>=28 && buffer.byteLength<=32*1024*1024,'length');
  const header=new DataView(buffer);
  const u32=i=>header.getUint32(i,true);
  const start=20+u32(12);
  check(u32(0)===0x46546c67 && u32(4)===2 && u32(8)===buffer.byteLength &&
    u32(16)===0x4e4f534a && start<=2097152 && start%4===0 && start+8<=buffer.byteLength &&
    u32(start+4)===0x004e4942 && start+8+u32(start)===buffer.byteLength,'container');
  const doc=JSON.parse(new TextDecoder('utf-8',{fatal:true}).decode(new Uint8Array(buffer,20,start-20)));
  const bin=doc.buffers?.[0], length=bin?.byteLength;
  check(doc.asset?.version==='2.0' && !doc.extensionsRequired?.length && doc.buffers?.length===1 &&
    bin && bin.uri==null && index(length,u32(start)+1) && u32(start)-length<=3,'buffer');
  const cache=new Map();
  let bytes=0;
  function read(i,type,formats,limit,normalized=false) {
    const a=doc.accessors?.[i],v=doc.bufferViews?.[a?.bufferView];
    check(Number.isInteger(i) && a && v?.buffer===0 && !a.sparse && a.type===type &&
      formats.includes(a.componentType) && !!a.normalized===(normalized && a.componentType!==5126) &&
      Number.isInteger(a.count) && index(a.count-1,limit),'accessor '+i);
    if (cache.has(i)) return cache.get(i);
    const T=components[a.componentType],size=sizes[type],unit=T.BYTES_PER_ELEMENT;
    const at=v.byteOffset??0,offset=a.byteOffset??0,stride=v.byteStride??(size*unit);
    check(index(at,length) && index(v.byteLength,length-at+1) && index(offset,v.byteLength) &&
      (at+offset)%unit===0 && index(stride,253) && stride%unit===0 && stride>=size*unit &&
      offset+(a.count-1)*stride+size*unit<=v.byteLength,'layout '+i);
    bytes+=a.count*size*4;
    check(bytes<=48*1024*1024,'decoded bytes');
    const raw=new T(buffer,start+8+at+offset,(a.count-1)*stride/unit+size);
    const out=new (normalized ? Float32Array : T)(size*a.count);
    const divisor=a.normalized ? 2**(8*unit)-1 : 1;
    for (let j=0;j<a.count;j++) for (let k=0;k<size;k++) {
      const n=raw[j*(stride/unit)+k];
      check(Number.isFinite(n),'finite data');
      out[j*size+k]=n/divisor;
    }
    cache.set(i,out);
    return out;
  }
  return {doc,read};
}

function transform(t,r,s,m) {
  const [x,y,z,w]=r;
  m[0]=(1-2*(y*y+z*z))*s[0]; m[1]=2*(x*y+w*z)*s[0]; m[2]=2*(x*z-w*y)*s[0];
  m[4]=2*(x*y-w*z)*s[1]; m[5]=(1-2*(x*x+z*z))*s[1]; m[6]=2*(y*z+w*x)*s[1];
  m[8]=2*(x*z+w*y)*s[2]; m[9]=2*(y*z-w*x)*s[2]; m[10]=(1-2*(x*x+y*y))*s[2];
  m[12]=t[0]; m[13]=t[1]; m[14]=t[2]; m[15]=1;
}

// Affine column-major transforms. The root conversion (e.g. Z-up) is part
// of the hierarchy. World-space skinning applies no second mesh transform.
function multiply(a,b,k,out) {
  for (let j=0;j<16;j+=4) {
    const x=b[k+j],y=b[k+j+1],z=b[k+j+2];
    for (let i=0;i<3;i++) out[j+i]=a[i]*x+a[i+4]*y+a[i+8]*z+(j===12?a[i+12]:0);
  }
  out[15]=1;
}

function trackAt(track,time) {
  const {times,values,dest,step}=track;
  let lo=0,hi=times.length;
  while (lo+1<hi) {
    const mid=(lo+hi)>>1;
    if (times[mid]<=time) lo=mid;
    else hi=mid;
  }
  const n=dest.length,i=lo*n,j=Math.min(i+n,values.length-n);
  const t=step || i===j ? 0 : Math.max(0,(time-times[lo])/(times[hi]-times[lo]));
  let a=1-t,b=t;
  if (n===4) {
    let dot=0;
    for(let k=0;k<4;k++) dot+=values[i+k]*values[j+k];
    if (Math.abs(dot)<0.9995) {
      const angle=Math.acos(Math.abs(dot)),den=Math.sin(angle);
      a=Math.sin(a*angle)/den;
      b=Math.sin(b*angle)/den;
    }
    if (dot<0) b=-b;
  }
  for(let k=0;k<n;k++) dest[k]=values[i+k]*a+values[j+k]*b;
  if (n===4) {
    const length=Math.hypot(dest[0],dest[1],dest[2],dest[3]);
    check(length>1e-8,'quaternion');
    for(let k=0;k<4;k++) dest[k]/=length;
  }
}

function hierarchy(nodes) {
  check(Array.isArray(nodes) && index(nodes.length-1,512),'node count');
  function vec(input,defaults) {
    const v=input??defaults;
    check(Array.isArray(v) && v.length===defaults.length && v.every(Number.isFinite),'node transform');
    return new Float32Array(v);
  }
  const list=nodes.map(node=>({
    matrix:node.matrix!=null,local:vec(node.matrix,identity),world:new Float32Array(16),
    translation:vec(node.translation,[0,0,0]),rotation:vec(node.rotation,[0,0,0,1]),
    scale:vec(node.scale,[1,1,1]),parent:null,
  }));
  for (let i=0;i<nodes.length;i++) {
    const local=list[i].local;
    check(local[3]===0 && local[7]===0 && local[11]===0 && local[15]===1,'affine node');
    for (const child of nodes[i].children??[]) {
      check(index(child,list.length) && !list[child].parent,'child');
      list[child].parent=list[i];
    }
  }
  const order=[];
  function visit(node) {
    if (node.done) return;
    check(!node.visiting,'cycle');
    node.visiting=true;
    if (node.parent) visit(node.parent);
    node.done=true;
    order.push(node);
  }
  list.forEach(visit);
  return {list,order};
}

export function readSkinClip(buffer,animation=0) {
  const {doc,read}=open(buffer);
  const {list,order}=hierarchy(doc.nodes);
  const models=doc.nodes.filter(n=>n.mesh!=null);
  const node=models[0],mesh=doc.meshes?.[node?.mesh],skin=doc.skins?.[node?.skin];
  check(models.length===1 && mesh?.primitives?.length===1 && Array.isArray(skin?.joints) &&
    index(skin.joints.length-1,128),'one skinned mesh, 1–128 joints');
  const primitive=mesh.primitives[0],attrs=primitive.attributes;
  check((primitive.mode??4)===4 && !primitive.targets && attrs && attrs.JOINTS_1==null &&
    attrs.WEIGHTS_1==null,'triangles with at most four influences');
  const bones=skin.joints.map(i=>{
    check(index(i,list.length),'joint');
    return list[i];
  });
  const count=bones.length;
  const bind=skin.inverseBindMatrices==null ? null : read(skin.inverseBindMatrices,'MAT4',[5126],count);
  check(new Set(bones).size===count && (!bind || bind.length===16*count),'joint table');
  for(let i=0;bind && i<bind.length;i+=16)
    check(bind[i+3]===0 && bind[i+7]===0 && bind[i+11]===0 && bind[i+15]===1,'affine bind matrix');
  const positions=read(attrs.POSITION,'VEC3',[5126],250000);
  const vertices=positions.length/3;
  const normals=read(attrs.NORMAL,'VEC3',[5126],vertices);
  const joints=read(attrs.JOINTS_0,'VEC4',[5121,5123],vertices);
  const weights=read(attrs.WEIGHTS_0,'VEC4',[5126,5121,5123],vertices,true);
  const indices=read(primitive.indices,'SCALAR',[5121,5123,5125],1500000);
  check(normals.length===positions.length && joints.length===vertices*4 &&
    weights.length===joints.length && indices.length%3===0,'primitive counts');
  for(const i of indices) check(i<vertices && i<2**(indices.BYTES_PER_ELEMENT*8)-1,'index');
  for(let i=0;i<weights.length;i+=4) {
    let sum=0;
    for(let k=i;k<i+4;k++) {
      check(joints[k]<count && weights[k]>=0,'influence');
      sum+=weights[k];
    }
    check(sum>0 && Number.isFinite(sum),'weight sum');
    for(let k=i;k<i+4;k++) weights[k]/=sum;
  }
  const clip=doc.animations?.[animation];
  check(Array.isArray(clip?.channels) && index(clip.channels.length-1,list.length*3),'animation');
  const targets=new Set();
  let duration=0;
  const validatedTimes=new Set();
  const tracks=clip.channels.map(channel=>{
    const {node,path}=channel.target;
    check(index(node,list.length) && !list[node].matrix &&
      ['translation','rotation','scale'].includes(path),'animation target');
    const dest=list[node][path],s=clip.samplers[channel.sampler];
    check(!targets.has(dest) && ['LINEAR','STEP'].includes(s?.interpolation??'LINEAR'),'sampler');
    targets.add(dest);
    const times=read(s.input,'SCALAR',[5126],65536);
    const values=read(s.output,dest.length===4?'VEC4':'VEC3',[5126],times.length);
    check(values.length===dest.length*times.length && times[0]>=0,'keyframes');
    if (!validatedTimes.has(times)) {
      for(let i=1;i<times.length;i++) check(times[i]>times[i-1],'time order');
      validatedTimes.add(times);
    }
    duration=Math.max(duration,times[times.length-1]);
    return {times,values,dest,step:s.interpolation==='STEP'};
  });
  check(duration>0,'duration');
  const matrix=new Float32Array(16);
  return {positions,normals,joints,weights,indices,count,duration,tracks,order,bones,bind,matrix};
}

export function sampleSkin(clip,time,out,offset=0) {
  const {tracks,order,bones,bind,matrix,count}=clip;
  for(const track of tracks) trackAt(track,time);
  for(const n of order) {
    if (!n.matrix) transform(n.translation,n.rotation,n.scale,n.local);
    multiply(n.parent?.world??identity,n.local,0,n.world);
  }
  for(let j=0;j<count;j++) {
    multiply(bones[j].world,bind??identity,bind?16*j:0,matrix);
    for(let r=0;r<3;r++) for(let c=0;c<4;c++) out[offset++]=matrix[c*4+r];
  }
}

// Walk adjacent triangles, preferring to finish low-valence vertices.
// The 24-entry FIFO is a cheap proxy, not a hardware assumption. Discard
// the candidate if it makes locality worse. Opaque triangles only.
export function localIndices(indices,vertices) {
  check(indices.length%3===0 && index(vertices-1,250000),'triangle count');
  const offsets=new Uint32Array(vertices+1);
  for(const i of indices) {
    check(index(i,vertices),'triangle index');
    offsets[i+1]++;
  }
  for(let i=1;i<=vertices;i++) offsets[i]+=offsets[i-1];
  const edges=new Uint32Array(indices.length);
  const cursor=offsets.slice();
  for(let i=0;i<indices.length;i++) edges[cursor[indices[i]]++]=i-i%3;
  const live=new Uint32Array(vertices);
  for(let i=0;i<vertices;i++) live[i]=offsets[i+1]-offsets[i];
  const used=new Uint8Array(indices.length/3);
  const stack=new Uint32Array(indices.length);
  const result=new indices.constructor(indices.length);
  let next=0,top=0,write=0,current=-1;
  while (write<indices.length) {
    while (current<0 && top) {
      const v=stack[--top];
      if (live[v]) current=v;
    }
    if (current<0) {
      while (next<vertices && !live[next]) next++;
      check(next<vertices,'triangle index');
      current=next;
    }
    const first=top;
    for(let i=offsets[current];i<offsets[current+1];i++) {
      const tri=edges[i];
      if (used[tri/3]) continue;
      used[tri/3]=1;
      for(let j=tri;j<tri+3;j++) {
        const v=indices[j];
        result[write++]=v;
        if (--live[v]) stack[top++]=v;
      }
    }
    current=-1;
    for(let i=top-1;i>=first;i--) {
      const v=stack[i];
      if (live[v] && (current<0 || live[v]<live[current])) current=v;
    }
  }
  function misses(order) {
    live.fill(0);
    let loads=0;
    for(const i of order) if (live[i]<=loads) live[i]=++loads+23;
    return loads;
  }
  return misses(result)<misses(indices) ? result : indices;
}

// Bound every weighted vertex without reskinning the entire mesh per pose.
// Each influence lands inside its transformed joint box. The normalized,
// nonnegative blend is inside their union's axis-aligned enclosure.
function jointBoxes(clip) {
  const boxes=Array.from({length:clip.count},()=>[Infinity,Infinity,Infinity,-Infinity,-Infinity,-Infinity]);
  for(let i=0;i<clip.weights.length;i++) {
    if (!clip.weights[i]) continue;
    const box=boxes[clip.joints[i]];
    for(let k=0;k<3;k++) {
      const x=clip.positions[3*(i>>2)+k];
      box[k]=Math.min(box[k],x);
      box[k+3]=Math.max(box[k+3],x);
    }
  }
  return boxes;
}

function extend(box,boxes,rows,start) {
  for(let j=0;j<boxes.length;j++) {
    const b=boxes[j];
    if (b[0]===Infinity) continue;
    for(let r=0;r<3;r++) {
      const at=start+12*j+4*r;
      let low=rows[at+3],high=low;
      for(let k=0;k<3;k++) {
        const a=rows[at+k]*b[k],c=rows[at+k]*b[k+3];
        low+=Math.min(a,c);
        high+=Math.max(a,c);
      }
      box[r]=Math.min(box[r],low);
      box[r+3]=Math.max(box[r+3],high);
    }
  }
}

// Prepare once per asset, outside the render loop. Limit both memory and
// work per turn. Only complete clips may become visible.
export async function prepareSkin(clip,{fps=60,signal,yieldTask=()=>new Promise(r=>setTimeout(r,0))}={}) {
  signal?.throwIfAborted();
  check(Number.isFinite(fps) && fps>0 && fps<=120,'frame rate');
  const stride=clip.count*12;
  const frames=Math.ceil(clip.duration*fps);
  check(index(frames-1,2048) && frames*stride<=2097152,'palette budget');
  const rows=new Float32Array(stride*frames);
  const boxes=jointBoxes(clip);
  const box=[Infinity,Infinity,Infinity,-Infinity,-Infinity,-Infinity];
  let start=performance.now(),work=0;
  for(let i=0;i<frames;i++) {
    sampleSkin(clip,clip.duration*i/frames,rows,i*stride);
    extend(box,boxes,rows,i*stride);
    if (++work>=16 || performance.now()-start>=2) {
      if (i+1<frames) await yieldTask();
      signal?.throwIfAborted();
      start=performance.now();
      work=0;
    }
  }
  check(box.every(Number.isFinite) && box[4]>box[1] && rows.every(Number.isFinite),'animation bounds');
  const ordered=localIndices(clip.indices,clip.positions.length/3);
  return {clip,rows,frames,box,ordered};
}
