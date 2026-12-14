import { link, prepareProgram, yieldTask } from './staging.mjs';
import { sampleSkin } from './skin-clip.mjs';

// Indexed 4-weight linear blend skinning. The same three affine rows per
// joint feed the direct comparison path and the shared GPU palette.
function programFor(gl,joints,direct) {
  const vertex=`#version 300 es
    precision highp float;
    layout(location=0) in vec3 position;
    layout(location=1) in vec3 normal;
    layout(location=2) in uvec4 bones;
    layout(location=3) in vec4 weights;
    layout(location=4) in vec4 actor;
    layout(location=5) in vec2 heading;
    uniform vec4 basis;
    uniform vec4 view;
    uniform vec3 units;
    uniform vec3 eye;
    uniform vec4 model;
    out vec3 tint;
    ${direct ? 'uniform vec4 pose['+3*joints+'];' : 'uniform highp sampler2D palette;'}
    vec4 row(int i) {
      return ${direct ? 'pose[i]' : 'texelFetch(palette,ivec2(i,int(actor.z)),0)'};
    }
    void main() {
      vec4 x=vec4(0.),y=x,z=x;
      for (int k=0;k<4;k++) {
        int j=int(bones[k])*3;
        x+=weights[k]*row(j);
        y+=weights[k]*row(j+1);
        z+=weights[k]*row(j+2);
      }
      vec4 p=vec4(position,1.);
      vec3 offset=(vec3(dot(x,p),dot(y,p),dot(z,p))-model.xyz)*model.w;
      vec3 n=vec3(dot(x.xyz,normal),dot(y.xyz,normal),dot(z.xyz,normal));
      mat2 turn=mat2(heading,vec2(-heading.y,heading.x));
      offset.xz=turn*offset.xz;
      n.xz=turn*n.xz;
      vec2 foot=(actor.xy-view.xy)*vec2(1.,units.y)/units.x;
      vec3 world=offset+vec3(foot.x,0.,foot.y);
      vec2 screen=mat2(basis.xy,basis.zw)*(world.xz*units.x/vec2(1.,units.y));
      screen.y-=world.y*units.z;
      gl_Position=vec4(screen*vec2(2.,-2.)/view.zw,-dot(world,eye)/4096.,1.);
      vec3 base=actor.w>1.5?vec3(1.,.71,.23):actor.w>.5?vec3(1.,.34,.31):vec3(.23,.83,.78);
      n=normalize(n);
      float light=max(0.,dot(n,normalize(vec3(-.45,.85,.4))));
      tint=base*(.48+.65*light)+vec3(.12,.18,.22)*(1.-abs(dot(n,eye)));
    }`;
  const fragment=`#version 300 es
    precision mediump float;
    in vec3 tint;
    out vec4 color;
    void main() {color=vec4(tint,1.);}`;
  return link(gl,vertex,fragment);
}

const type=(gl,array)=>array instanceof Float32Array ? gl.FLOAT :
  array instanceof Uint8Array ? gl.UNSIGNED_BYTE : array instanceof Uint16Array ? gl.UNSIGNED_SHORT : gl.UNSIGNED_INT;

// Keep the previous scene live while the driver links a new variant.
export async function createSkinBatch(gl,asset,{
  direct=false,height=34,signal,uploadBytes=512*1024,pause=nextFrame,shareGeometry=false,
}={}) {
  signal?.throwIfAborted();
  if (!(height>0 && Number.isFinite(height))) throw RangeError('model height');
  if (direct && asset.clip.count*3+8>gl.getParameter(gl.MAX_VERTEX_UNIFORM_VECTORS))
    throw RangeError('direct pose exceeds vertex uniform limit');
  if (!Number.isSafeInteger(uploadBytes) || uploadBytes<4096) throw RangeError('skin upload budget');
  const program=await prepareProgram(gl,()=>programFor(gl,asset.clip.count,direct),signal);
  const batch=new SkinBatch(gl,asset,program,direct);
  try {
    signal?.throwIfAborted();
    batch.setup(height,shareGeometry);
    await batch.upload(uploadBytes,pause,signal);
    signal?.throwIfAborted();
    return batch;
  } catch (error) {
    gl.bindVertexArray(null);
    batch.dispose();
    throw error;
  }
}

function nextFrame() {
  if (!globalThis.requestAnimationFrame || globalThis.document?.hidden) return yieldTask();
  return new Promise(resolve=>{
    // A tab can become hidden after scheduling. Do not strand a cancelled upload.
    const timer=setTimeout(()=>{ cancelAnimationFrame(id); resolve(); },100);
    const id=requestAnimationFrame(()=>{ clearTimeout(timer); resolve(); });
  });
}

// Only completed immutable buffers are shared. The last live VAO releases
// its references, even when a replacement is cancelled midway.
const meshes=new WeakMap();

class SkinBatch {
  constructor(gl,asset,program,direct) {
    this.gl=gl;
    this.asset=asset;
    this.direct=direct;
    this.buffers=[];
    this.pending=[];
    this.previous=new WeakMap();
    this.instances=new Float32Array(6*128);
    this.program=program;
  }

  setup(height,share) {
    const {gl,asset,direct}=this;
    const {clip,rows,frames,box}=asset;
    if (share && !meshes.has(gl)) meshes.set(gl,new WeakMap());
    this.shared=share ? meshes.get(gl) : null;
    this.vao=gl.createVertexArray();
    gl.bindVertexArray(this.vao);
    const buffer=(target,data)=>{
      let entry=data && this.shared?.get(data);
      if (!entry || entry.target!==target) {
        entry={handle:gl.createBuffer(),target,data,refs:0};
        if (data) this.pending.push(entry);
      }
      entry.refs++;
      this.buffers.push(entry);
      gl.bindBuffer(target,entry.handle);
      return entry.handle;
    };
    const vertex=(slot,array,n)=>{
      buffer(gl.ARRAY_BUFFER,array);
      gl.enableVertexAttribArray(slot);
      if (slot===2) gl.vertexAttribIPointer(slot,n,type(gl,array),0,0);
      else gl.vertexAttribPointer(slot,n,gl.FLOAT,false,0,0);
    };
    vertex(0,clip.positions,3);
    vertex(1,clip.normals,3);
    vertex(2,clip.joints,4);
    vertex(3,clip.weights,4);
    buffer(gl.ELEMENT_ARRAY_BUFFER,direct ? clip.indices : asset.ordered);
    this.indexType=type(gl,clip.indices);
    const location=name=>gl.getUniformLocation(this.program,name);
    this.basis=location('basis');
    this.view=location('view');
    this.units=location('units');
    this.eye=location('eye');
    this.model=location('model');
    this.scale=height/(box[4]-box[1]);
    this.bounds={radius:.5*this.scale*Math.hypot(box[3]-box[0],box[5]-box[2]),maxY:height};
    if (direct) {
      this.pose=location('pose[0]');
      this.scratch=new Float32Array(clip.count*12);
    } else {
      this.stream=buffer(gl.ARRAY_BUFFER);
      for(let i=4;i<=5;i++) {
        gl.enableVertexAttribArray(i);
        gl.vertexAttribPointer(i,i===4?4:2,gl.FLOAT,false,24,i===4?0:16);
        gl.vertexAttribDivisor(i,1);
      }
      this.texture=gl.createTexture();
      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D,this.texture);
      gl.texStorage2D(gl.TEXTURE_2D,1,gl.RGBA32F,clip.count*3,frames);
      gl.texParameteri(gl.TEXTURE_2D,gl.TEXTURE_MIN_FILTER,gl.NEAREST);
      gl.texParameteri(gl.TEXTURE_2D,gl.TEXTURE_MAG_FILTER,gl.NEAREST);
      this.pending.push({data:rows,stride:clip.count*48});
    }
    gl.bindVertexArray(null);
    this.stats={joints:clip.count,frames,textureBytes:direct?0:rows.byteLength,
      samples:0,uploadBytes:0,drawCalls:0,rendered:0,triangles:0};
  }

  async upload(budget,pause,signal) {
    const {gl}=this;
    let left=budget;
    for (const entry of this.pending) {
      const {target,handle,data,stride}=entry;
      const unit=stride ?? data.BYTES_PER_ELEMENT;
      for (let offset=0;offset<data.byteLength;) {
        if (left<unit) {
          await pause();
          signal?.throwIfAborted();
          left=budget;
        }
        const size=Math.min(data.byteLength-offset,Math.max(1,Math.floor(left/unit))*unit);
        if (stride) {
          gl.activeTexture(gl.TEXTURE0);
          gl.bindTexture(gl.TEXTURE_2D,this.texture);
          gl.texSubImage2D(gl.TEXTURE_2D,0,0,offset/stride,stride/16,size/stride,gl.RGBA,gl.FLOAT,
            data.subarray(offset/4,(offset+size)/4));
        } else {
          gl.bindVertexArray(this.vao);
          gl.bindBuffer(target,handle);
          if (size===data.byteLength) gl.bufferData(target,data,gl.STATIC_DRAW);
          else {
            if (!offset) gl.bufferData(target,data.byteLength,gl.STATIC_DRAW);
            gl.bufferSubData(target,offset,data,offset/unit,size/unit);
          }
          gl.bindVertexArray(null);
        }
        offset+=size;
        left-=size;
      }
      if (handle && this.shared && !this.shared.has(data)) this.shared.set(data,entry);
    }
    this.pending.length=0;
  }

  // Per-instance clocks are normalized cycles. The owner, action changes
  // and re-entry use the live pose, even under background throttling.
  draw(ground,position,options,details,now) {
    const gl=this.gl,{clip,frames,box}=this.asset,stats=this.stats;
    const {matrix:m,eye:e,pixelsPerUnit:u,depthRatio:r,effectiveZoom:z}=ground;
    gl.useProgram(this.program);
    gl.bindVertexArray(this.vao);
    gl.uniform4f(this.basis,m.a,m.b,m.c,m.d);
    gl.uniform4f(this.view,ground.x,ground.y,ground.width,ground.height);
    gl.uniform3f(this.units,u,r,u*z*ground.cosPitch);
    gl.uniform3f(this.eye,e.x,e.y,e.z);
    gl.uniform4f(this.model,(box[0]+box[3])/2,box[1],(box[2]+box[5])/2,this.scale);
    if (!this.direct) {
      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D,this.texture);
      gl.bindBuffer(gl.ARRAY_BUFFER,this.stream);
    }
    let used=0,draws=0,rendered=0;
    const data=this.instances;
    const submit=()=>{
      gl.bufferData(gl.ARRAY_BUFFER,data,gl.DYNAMIC_DRAW,0,used);
      gl.drawElementsInstanced(gl.TRIANGLES,clip.indices.length,this.indexType,0,used/6);
      used=0;
      draws++;
    };
    const others=options.remotes;
    const clock=now/(clip.duration*1000);
    for(let i=-1;i<(others?.length??0);i++) {
      const actor=i<0 ? position : others[i],id=i<0 ? options.owner : actor.id;
      const detail=details.get(id);
      if (detail?.visible===false) continue;
      const role=i<0 ? 2 : id===options.worldOverlay?.selectedTargetId ? 1 : 0;
      let frame=detail?.update===false ? this.previous.get(detail) : undefined;
      if (frame===undefined) {
        const phase=clock+(Number.isFinite(actor.skinPhase)?actor.skinPhase:detail?.phase??0);
        frame=Math.floor((phase-Math.floor(phase))*frames);
        if (detail) this.previous.set(detail,frame);
      }
      const angle=Number.isFinite(actor.skinHeading)?actor.skinHeading:0;
      const cos=Math.cos(angle),sin=Math.sin(angle);
      if (this.direct) {
        sampleSkin(clip,clip.duration*frame/frames,this.scratch);
        gl.uniform4fv(this.pose,this.scratch);
        gl.vertexAttrib4f(4,actor.x,actor.y,frame,role);
        gl.vertexAttrib2f(5,cos,sin);
        gl.drawElements(gl.TRIANGLES,clip.indices.length,this.indexType,0);
        draws++;
      } else {
        data[used++]=actor.x;data[used++]=actor.y;data[used++]=frame;
        data[used++]=role;data[used++]=cos;data[used++]=sin;
        if (used===data.length) submit();
      }
      rendered++;
    }
    if (used) submit();
    gl.bindVertexArray(null);
    stats.rendered=rendered;
    stats.triangles=rendered*clip.indices.length/3;
    stats.drawCalls=draws;
    stats.samples=this.direct ? rendered : 0;
    stats.uploadBytes=rendered*(24+(this.scratch?.byteLength??0));
    return stats;
  }

  dispose() {
    const gl=this.gl;
    gl.deleteVertexArray(this.vao);
    for (const entry of this.buffers) {
      if (--entry.refs) continue;
      if (this.shared?.get(entry.data)===entry) this.shared.delete(entry.data);
      gl.deleteBuffer(entry.handle);
    }
    this.buffers.length=0;
    if (this.texture) gl.deleteTexture(this.texture);
    gl.deleteProgram(this.program);
  }
}
