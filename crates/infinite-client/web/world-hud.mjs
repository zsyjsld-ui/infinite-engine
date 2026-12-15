import { rasterGlyph, width, height } from './hud-glyphs.mjs';
import { stage, link, linked, prepareProgram } from './staging.mjs';

// Final orthographic WebGL2 pass. All positions are CSS pixels. A single
// instance buffer preserves the order of rings, particles, bars and text.
const columns=16, slots=256;
const numberRun=/^[+−-]?[0-9]{2,8}$/;
const vertex=`#version 300 es
layout(location=0) in vec4 box;
layout(location=1) in vec4 tint;
layout(location=2) in vec4 shape;
uniform vec2 viewport;
out vec2 local;
flat out vec2 extent;
flat out vec4 color;
flat out vec4 params;
void main() {
  vec2 corner=vec2(gl_VertexID & 1,gl_VertexID >> 1)*2.-1.;
  extent=box.zw;
  local=corner*(extent+(shape.x==3.?0.:1.));
  gl_Position=vec4((box.xy+local)/viewport*vec2(2.,-2.)+vec2(-1.,1.),0.,1.);
  color=tint;
  params=shape;
}`;
const fragment=`#version 300 es
precision highp float;
in vec2 local;
flat in vec2 extent;
flat in vec4 color;
flat in vec4 params;
uniform mat2 inverseBasis;
uniform sampler2D atlas;
out vec4 pixel;
void main() {
  float a=color.a;
  if (params.x==0.) {
    vec2 d=clamp(extent-abs(local)+.5,0.,1.);
    a*=d.x*d.y;
  } else if (params.x==1.) {
    a*=clamp(params.y-length(local)+.5,0.,1.);
  } else if (params.x==2.) {
    float d=length(inverseBasis*local)-params.y;
    float scale=max(.00001,length(vec2(dFdx(d),dFdy(d))));
    a*=clamp(params.z+.5-abs(d)/scale,0.,1.);
  } else {
    ivec2 uv=ivec2(params.yz+local+extent);
    float outline=texelFetch(atlas,uv,0).r*a;
    float fill=texelFetch(atlas,uv+ivec2(0,${height}),0).r*a;
    pixel=vec4(color.rgb,1.)*fill+vec4(7./255.,23./255.,36./255.,1.)*(outline*(1.-fill));
    return;
  }
  pixel=vec4(color.rgb*a,a);
}`;


function glyphHints(labels) {
  // Limit speculative work. Resolve reusable digits before names.
  const sizes=new Set();
  const names=new Map();
  for (let i=0;i<Math.min(256,labels.length);i++) {
    const {text,scale=1}=labels[i];
    const size=Math.round(scale*12);
    if (typeof text!=='string' || !text || text.length>32 || !(size>=1 && size<=26)) continue;
    if (numberRun.test(text)) {
      if (sizes.size<2) sizes.add(size);
    } else if (names.size<24) names.set(size+'/'+text,{text,size});
  }
  const result=[];
  for (const size of sizes) {
    for (const text of '+−-0123456789')
      result.push({text,size,key:size*65536+text.charCodeAt(0)});
  }
  for (const [key,{text,size}] of names) result.push({text,size,key});
  return result;
}

// Only send bounded glyph strings and font sizes, never scene objects.
// Worker failure, a blocked module or unsupported canvas leaves the original
// staged canvas path available. Do not strand a cancelled view on a worker.
function prepareGlyphs(hints,signal) {
  if (hints.length<12 || typeof Worker!=='function' || typeof OffscreenCanvas!=='function') return;
  let stop;
  const result=new Promise(resolve=>{
    let worker,timer;
    stop=()=>{
      clearTimeout(timer);
      worker?.terminate();
      worker=null;
      signal?.removeEventListener('abort',stop);
      resolve(null);
    };
    try {
      worker=new Worker(new URL('./hud-worker.mjs',import.meta.url),{type:'module'});
      worker.onmessage=({data})=>{
        if (data?.length===hints.length) resolve(data);
        stop();
      };
      worker.onmessageerror=stop;
      worker.onerror=e=>{e.preventDefault?.();stop();};
      signal?.addEventListener('abort',stop,{once:true});
      timer=setTimeout(stop,250);
      worker.postMessage(hints);
    } catch { stop(); }
  });
  return {result,stop};
}

export class WorldHud {
  // Prepare on a dedicated world context before showing the first battle.
  static async prepare(gl,document,{labels=[],signal}={}) {
    signal?.throwIfAborted();
    const hints=glyphHints(labels);
    const pending=prepareGlyphs(hints,signal);
    let hud;
    try {
      const program=await prepareProgram(gl,()=>link(gl,vertex,fragment),signal);
      hud=new WorldHud(gl,document,program);
      const glyphs=await pending?.result;
      await stage(hud.prime(labels,glyphs,hints),{signal});
      signal?.throwIfAborted();
      return hud;
    } catch (error) {
      hud?.dispose();
      throw error;
    } finally {
      pending?.stop();
    }
  }

  *prime(labels,glyphs,hints=glyphHints(labels)) {
    this.remaining=64;
    for (let i=0;i<hints.length;i++) {
      const {text,size,key}=hints[i];
      if (!glyphs) this.bake(text,size,key);
      else if (glyphs[i]) this.store(key,glyphs[i]);
      yield;
    }
    // Exercise the actual VAO and blending path outside the visible clip.
    this.begin({matrix:{a:1,b:0,c:0,d:1},det:1,width:1,height:1});
    this.rect(-8,-8,1,1,0);
    this.flush();
  }

  constructor(gl,document,program) {
    this.gl=gl;
    this.data=new Float32Array(12*512);
    this.program=program ?? linked(gl,link(gl,vertex,fragment));
    this.viewport=gl.getUniformLocation(this.program,'viewport');
    this.inverseBasis=gl.getUniformLocation(this.program,'inverseBasis');
    this.vao=gl.createVertexArray();
    this.buffer=gl.createBuffer();
    gl.bindVertexArray(this.vao);
    gl.bindBuffer(gl.ARRAY_BUFFER,this.buffer);
    for (let i=0;i<3;i++) {
      gl.enableVertexAttribArray(i);
      gl.vertexAttribPointer(i,4,gl.FLOAT,false,48,i*16);
      gl.vertexAttribDivisor(i,1);
    }
    gl.bindVertexArray(null);
    this.entries=new Map();
    this.keys=[];
    this.next=0;
    this.frame=0;
    this.digits=[];
    const sheet=document.createElement('canvas');
    sheet.width=width;
    sheet.height=2*height;
    this.ink=sheet.getContext('2d',{willReadFrequently:true});
    this.mask=new Uint8Array(width*height*2);
    this.texture=gl.createTexture();
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D,this.texture);
    gl.texStorage2D(gl.TEXTURE_2D,1,gl.R8,width*columns,2*height*slots/columns);
    gl.texParameteri(gl.TEXTURE_2D,gl.TEXTURE_MAG_FILTER,gl.NEAREST);
    gl.texParameteri(gl.TEXTURE_2D,gl.TEXTURE_MIN_FILTER,gl.NEAREST);
  }

  begin(ground) {
    this.ground=ground;
    this.frame++;
    this.used=0;
    this.calls=0;
    this.remaining=4;
    const {a,b,c,d}=ground.matrix;
    this.rx=Math.hypot(a,c);
    this.ry=Math.hypot(b,d);
    this.gl.activeTexture(this.gl.TEXTURE0);
    this.gl.bindTexture(this.gl.TEXTURE_2D,this.texture);
  }

  push(x,y,w,h,color,alpha,kind=0,p=0,q=0) {
    if (this.used===12*4096) this.submit();
    const i=this.used;
    if (i===this.data.length) {
      const next=new Float32Array(i*2);
      next.set(this.data);
      this.data=next;
    }
    const data=this.data;
    data[i]=x;data[i+1]=y;data[i+2]=w;data[i+3]=h;
    data[i+4]=(color>>16&255)/255;
    data[i+5]=(color>>8&255)/255;
    data[i+6]=(color&255)/255;
    data[i+7]=Math.min(1,Math.max(0,alpha));
    data[i+8]=kind;data[i+9]=p;data[i+10]=q;
    this.used=i+12;
  }

  rect(x,y,w,h,color,alpha=1) {
    this.push(x+w/2,y+h/2,w/2,h/2,color,alpha);
  }

  disc(x,y,r,color,alpha=1) {
    this.push(x,y,r,r,color,alpha,1,r);
  }

  ring(x,y,r,color,alpha=1,line=1.5) {
    this.push(x,y,r*this.rx+line,r*this.ry+line,color,alpha,2,r,line/2);
  }

  // Restrict new uploads. Uncached or oversized text stays on the native
  // overlay. Never replace a slot referenced by the current batch.
  bake(text,size,key) {
    const ctx=this.ink;
    if (!ctx || !this.remaining || text.length>32 || size<1 || size>26) return;
    this.remaining--;
    const glyph=rasterGlyph(ctx,text,size,this.mask);
    if (glyph) return this.store(key,glyph);
  }

  store(key,{w,h,advance,cols,rows,left,top,mask}) {
    // Common digits may be in use on every frame. Skip them instead of
    // leaving the eviction cursor stuck behind a permanently hot slot.
    let slot=this.next;
    while (this.entries.get(this.keys[slot])?.frame===this.frame) {
      slot=(slot+1)%slots;
      if (slot===this.next) return;
    }
    this.next=(slot+1)%slots;
    this.entries.delete(this.keys[slot]);
    this.keys[slot]=key;
    const x=(slot%columns)*width,y=Math.floor(slot/columns)*height*2;
    const gl=this.gl;
    // A skin upload may have used unit zero during a staged warmup.
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D,this.texture);
    gl.texSubImage2D(gl.TEXTURE_2D,0,x+left,y+top,cols,rows,gl.RED,gl.UNSIGNED_BYTE,mask);
    const entry={w,h,advance,frame:0,x:x+width/2-w,y:y+height/2-h};
    this.entries.set(key,entry);
    return entry;
  }

  text(label,x,y) {
    const size=Math.round(12*(label.scale ?? 1));
    const {text,alpha=1}=label;
    if (typeof text!=='string' || text.length>32 || !Number.isFinite(size)) return false;
    const rgb=(Math.round(label.r*255)<<16)|(Math.round(label.g*255)<<8)|Math.round(label.b*255);
    // Reuse digits across changing scores. Resolve the entire run before
    // emitting any quad, so a cache miss cannot duplicate half a number.
    if (numberRun.test(text)) {
      let advance=0;
      for (let i=0;i<text.length;i++) {
        const key=size*65536+text.charCodeAt(i);
        const glyph=this.entries.get(key) ?? this.bake(text[i],size,key);
        if (!glyph) return false;
        glyph.frame=this.frame;
        this.digits[i]=glyph;
        advance+=glyph.advance;
      }
      let start=x-advance/2;
      for (let i=0;i<text.length;i++) {
        const g=this.digits[i];
        this.push(Math.round(start+g.advance/2),Math.round(y),g.w,g.h,rgb,alpha,3,g.x,g.y);
        start+=g.advance;
      }
      return true;
    }
    const key=size+'/'+text;
    const glyph=this.entries.get(key) ?? this.bake(text,size,key);
    if (!glyph) return false;
    glyph.frame=this.frame;
    this.push(Math.round(x),Math.round(y),glyph.w,glyph.h,rgb,alpha,3,glyph.x,glyph.y);
    return true;
  }

  // Caller owns the surrounding pass. Leaves texture unit 0 active, VAO
  // unbound, blending off and depth testing enabled.
  flush() {
    if (this.used) this.submit();
    return this.calls;
  }

  submit() {
    const gl=this.gl,g=this.ground,{a,b,c,d}=g.matrix;
    gl.bindVertexArray(this.vao);
    gl.useProgram(this.program);
    gl.disable(gl.DEPTH_TEST);
    gl.enable(gl.BLEND);
    gl.blendFunc(gl.ONE,gl.ONE_MINUS_SRC_ALPHA);
    gl.uniform2f(this.viewport,g.width,g.height);
    gl.uniformMatrix2fv(this.inverseBasis,false,[d/g.det,-b/g.det,-c/g.det,a/g.det]);
    gl.bindBuffer(gl.ARRAY_BUFFER,this.buffer);
    gl.bufferData(gl.ARRAY_BUFFER,this.data,gl.DYNAMIC_DRAW,0,this.used);
    gl.drawArraysInstanced(gl.TRIANGLE_STRIP,0,4,this.used/12);
    gl.bindVertexArray(null);
    gl.disable(gl.BLEND);
    gl.enable(gl.DEPTH_TEST);
    this.used=0;
    this.calls++;
  }

  dispose() {
    const gl=this.gl;
    gl.deleteVertexArray(this.vao);
    gl.deleteBuffer(this.buffer);
    gl.deleteTexture(this.texture);
    gl.deleteProgram(this.program);
    this.entries.clear();
    this.digits.length=this.keys.length=0;
  }
}
