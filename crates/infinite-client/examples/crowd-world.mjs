import { link, linked, prepareProgram, sizeSurface } from '../web/staging.mjs';
import { createSkinBatch } from '../web/skin-batch.mjs';
import { WorldHud } from '../web/world-hud.mjs';

// Minimal orthographic WebGL2 adapter. Geometry and shader are self-contained.
// One instanced draw per active mesh level. All share the same logical feet.
function mesh(sides) {
  const data=[];
  for (let i=0;i<sides;i++) {
    const point=(side,r,y) => [Math.cos(side*2*Math.PI/sides)*r,y,Math.sin(side*2*Math.PI/sides)*r];
    const a=point(i,9,1), b=point(i+1,9,1), c=point(i,7,20), d=point(i+1,7,20);
    const light=0.68+0.24*Math.cos(i*2*Math.PI/sides+1.1);
    for(const v of [a,b,c,c,b,d]) data.push(...v,light);
    for(const v of [c,d,[0,31,0]]) data.push(...v,light+0.3);
  }
  return new Float32Array(data);
}

function worldContext(canvas) {
  const gl=canvas.getContext('webgl2',{alpha:false,depth:true,antialias:false});
  if (!gl) throw Error('WebGL2 unavailable');
  return gl;
}

function worldProgram(gl) {
  return link(gl,`#version 300 es
  layout(location=0) in vec4 vertex;
  layout(location=1) in vec3 instance;
  uniform vec4 basis;
  uniform vec4 viewport;
  uniform vec3 eye;
  uniform vec3 units;
  out vec3 tint;
  void main(){
    vec2 local=instance.xy-viewport.xy;
    vec3 delta=instance.z<0.?vec3(vertex.x/units.x,0.,vertex.z*units.y/units.x):vertex.xyz;
    vec3 world=vec3(local.x/units.x,0.,local.y*units.y/units.x)+delta;
    vec2 plane=world.xz*units.x/vec2(1.,units.y);
    vec2 screen=mat2(basis.xy,basis.zw)*plane;
    screen.y-=world.y*units.z;
    gl_Position=vec4(screen*vec2(2.,-2.)/viewport.zw,-dot(world,eye)/4096.,1.);
    vec3 base=instance.z>1.5?vec3(1.,.72,.27):instance.z>.5?vec3(1.,.4,.37):vec3(.26,.83,.78);
    if (instance.z<0.) base=instance.z < -1.5 ? vec3(.08,.19,.19) : vec3(.09,.23,.22);
    tint=vertex.w*base;
  }`,`#version 300 es
  precision mediump float;
  in vec3 tint;
  out vec4 color;
  void main(){ color=vec4(tint,1.); }`);
}

// The hidden world canvas is dedicated to this adapter. Keep the classic
// view running until both shaders and the first overlay are ready.
export async function prepareCrowdWorld(canvas,camera,{labels,signal,surface,scale,asset,loadAsset,direct=false}={}) {
  signal?.throwIfAborted();
  sizeSurface(canvas,surface,scale);
  const gl=worldContext(canvas);
  // Decode on the worker while the world and overlay programs link.
  // All three jobs own their GL objects until the whole view is ready.
  async function prepareModel() {
    const value=loadAsset ? await loadAsset(signal) : asset;
    if (value) return createSkinBatch(gl,value,{direct,signal,shareGeometry:true});
  }
  const [base,hud,model]=await Promise.allSettled([
    prepareProgram(gl,()=>worldProgram(gl),signal),
    WorldHud.prepare(gl,canvas.ownerDocument,{labels,signal}),
    prepareModel(),
  ]);
  try {
    signal?.throwIfAborted();
    if (base.status==='rejected') throw base.reason;
    if (hud.status==='rejected') throw hud.reason;
    if (model.status==='rejected') throw model.reason;
    return crowdWorld(canvas,camera,{program:base.value,batch:hud.value,skin:model.value});
  } catch (error) {
    if (base.status==='fulfilled') gl.deleteProgram(base.value);
    if (hud.status==='fulfilled') hud.value.dispose();
    if (model.status==='fulfilled') model.value?.dispose();
    throw error;
  }
}

export function crowdWorld(canvas, camera = {yaw:0,pitch:30}, {program,batch,skin}={}) {
  const gl=worldContext(canvas);
  program ??= linked(gl,worldProgram(gl));
  gl.useProgram(program);
  const location=name=>gl.getUniformLocation(program,name);
  const basis=location('basis'), viewport=location('viewport'), eye=location('eye'), units=location('units');
  const groups=[6,4,3].map(sides=>({geometry:mesh(sides),data:new Float32Array(3*128)}));
  const floor={geometry:[-256,0,-256,1, 256,0,-256,1, -256,0,256,1,
      -256,0,256,1, 256,0,-256,1, 256,0,256,1],data:new Float32Array(3*32)};
  groups.push(floor);
  const geometry=new Float32Array(groups.flatMap(g=>[...g.geometry]));
  const vertices=gl.createBuffer(), instances=gl.createBuffer();
  gl.bindBuffer(gl.ARRAY_BUFFER,vertices);
  gl.bufferData(gl.ARRAY_BUFFER,geometry,gl.STATIC_DRAW);
  gl.enableVertexAttribArray(0);
  gl.vertexAttribPointer(0,4,gl.FLOAT,false,0,0);
  gl.bindBuffer(gl.ARRAY_BUFFER,instances);
  gl.enableVertexAttribArray(1);
  gl.vertexAttribPointer(1,3,gl.FLOAT,false,0,0);
  gl.vertexAttribDivisor(1,1);
  gl.enable(gl.DEPTH_TEST);
  gl.clearColor(0.045,0.105,0.145,1);
  if (batch) {
    gl.uniform4f(viewport,1000,1000,1,1);
    gl.uniform4f(basis,1,0,0,1);
    gl.uniform3f(units,1,1,1);
    gl.bufferData(gl.ARRAY_BUFFER,groups[0].data,gl.DYNAMIC_DRAW,0,3);
    gl.drawArraysInstanced(gl.TRIANGLES,0,3,1);
  }
  let hud, loading, currentAsset=skin?.asset, currentDirect=skin?.direct;
  return {
    canvas,camera,timingContext:gl,chunkCapacity:12,previewCapacity:8,
    actorBounds:skin?.bounds ?? {radius:9,maxY:31},
    poseBudget:skin ? 18 : undefined,skinStats:skin?.stats,
    async setSkin(asset,direct=false) {
      loading?.abort();
      const request=loading=new AbortController();
      if (asset===currentAsset && direct===currentDirect) return;
      // Coalesce same-turn changes before allocating driver resources.
      if (asset) {
        await Promise.resolve();
        request.signal.throwIfAborted();
      }
      const next=asset ? await createSkinBatch(gl,asset,{direct,signal:request.signal,shareGeometry:true}) : null;
      if (request.signal.aborted) {
        next?.dispose();
        request.signal.throwIfAborted();
      }
      gl.bindBuffer(gl.ARRAY_BUFFER,instances);
      skin?.dispose();
      skin=next;
      currentAsset=asset;
      currentDirect=direct;
      this.actorBounds=skin?.bounds ?? {radius:9,maxY:31};
      this.poseBudget=skin ? 18 : undefined;
      this.skinStats=skin?.stats;
    },
    // The offline demo builds local floor instances. A host can instead
    // read its own versioned mesh data in this callback.
    // Until the versioned floor data arrives, use the same bounds with
    // a single, neutral ground material. No IO or GL allocation here.
    fallbackChunk(scene,key) {
      const [,x,y]=key.split('/').map(Number);
      return [x*64+256,y*64+256,-1];
    },
    previewChunk(scene,key,signal) {
      return this.loadChunk(key,signal);
    },
    async loadChunk(key,signal) {
      await new Promise(resolve=>setTimeout(resolve,0));
      signal.throwIfAborted();
      const [,x,y]=key.split('/').map(Number);
      return [x*64+256,y*64+256,(x+y)%16?-1:-2];
    },
    render({ground,position,options,actorDetails,chunks,now}) {
      if (gl.isContextLost()) throw Error('3D context lost');
      const {matrix:m,eye:e,pixelsPerUnit:u,depthRatio:r,effectiveZoom:z}=ground;
      const others=options.remotes ?? [];
      for (const g of groups) {
        if (g.data.length<3*(others.length+1)) g.data=new Float32Array(6*(others.length+1));
        g.used=0;
      }
      if (chunks) {
        if (floor.data.length<3*chunks.wanted.size) floor.data=new Float32Array(6*chunks.wanted.size);
        for (const key of chunks.wanted) {
          const tile=chunks.getVisual ? chunks.getVisual(key) : chunks.get(key);
          if (!tile) continue;
          floor.data.set(tile,floor.used);
          floor.used+=3;
        }
      }
      if (!skin) {
        const main=groups[0];
        main.data[main.used++]=position.x;
        main.data[main.used++]=position.y;
        main.data[main.used++]=2;
        for (const p of others) {
          const detail=actorDetails?.get(p.id);
          if (detail?.visible===false) continue;
          const group=groups[detail?.level ?? 0];
          group.data[group.used++]=p.x;
          group.data[group.used++]=p.y;
          group.data[group.used++]=p.id===options.worldOverlay?.selectedTargetId?1:0;
        }
      }
      // An in-progress model upload may have changed ARRAY_BUFFER.
      gl.bindBuffer(gl.ARRAY_BUFFER,instances);
      gl.viewport(0,0,canvas.width,canvas.height);
      gl.clear(gl.COLOR_BUFFER_BIT|gl.DEPTH_BUFFER_BIT);
      gl.uniform4f(basis,m.a,m.b,m.c,m.d);
      gl.uniform4f(viewport,ground.x,ground.y,ground.width,ground.height);
      gl.uniform3f(eye,e.x,e.y,e.z);
      gl.uniform3f(units,u,r,u*z*ground.cosPitch);
      let drawCalls=0, rendered=0, first=0, triangles=0;
      for (const group of groups) {
        const count=group.geometry.length/4, actors=group.used/3;
        if (actors) {
          gl.bufferData(gl.ARRAY_BUFFER,group.data,gl.DYNAMIC_DRAW,0,group.used);
          gl.drawArraysInstanced(gl.TRIANGLES,first,count,actors);
          drawCalls++;
          if (group!==floor) rendered+=actors;
          triangles+=actors*count/3;
        }
        first+=count;
      }
      if (skin) {
        const result=skin.draw(ground,position,options,actorDetails,now);
        rendered=result.rendered;
        drawCalls+=result.drawCalls;
        triangles+=result.triangles;
        gl.useProgram(program);
        gl.bindBuffer(gl.ARRAY_BUFFER,instances);
      }
      const overlay=options.worldOverlay;
      if (canvas.parentElement && (overlay?.bars?.length || overlay?.labels?.length ||
          overlay?.vfx?.length || overlay?.flights?.length)) {
        if (!hud) {
          hud=canvas.ownerDocument.createElement('canvas');
          hud.style.pointerEvents='none';
          batch ??= new WorldHud(gl,canvas.ownerDocument);
          canvas.parentElement.append(hud);
        }
        drawCalls+=paintBattle(hud,ground,actorDetails,options,now,batch);
        gl.useProgram(program);
        gl.bindBuffer(gl.ARRAY_BUFFER,instances);
      } else if (hud) hud.hidden=true;
      return {drawCalls,triangles,culledCount:others.length+1-rendered};
    },
    dispose(){
      hud?.remove();
      batch?.dispose();
      loading?.abort();
      skin?.dispose();
      gl.deleteBuffer(instances);
      gl.deleteBuffer(vertices);
      gl.useProgram(null);
      gl.deleteProgram(program);
    },
  };
}

// Example adapter only. The engine supplies the shared selection and CSS
// anchors. The full-detail toggle also works with raw world coordinates.
function paintBattle(canvas,ground,actorDetails,options,now,batch) {
  const {width,height,effectiveZoom:z}=ground;
  if (canvas.width!==width || canvas.height!==height) {
    canvas.width=width;
    canvas.height=height;
  }
  const {vfx=[],flights=[],bars=[],labels=[]}=options.worldOverlay;
  const p={x:0,y:0};
  function anchor(item) {
    if (item.screenX!=null) {
      p.x=item.screenX;
      p.y=item.screenY;
    } else {
      const detail=actorDetails?.get(item.entityId);
      if (detail?.screen) {
        p.x=detail.screen.x+(item.x-detail.point.x)*z;
        p.y=detail.screen.y+(item.y-detail.point.y)*z;
      } else ground.screenPoint(item.x,item.y,0,p);
    }
    return p;
  }
  batch.begin(ground);
  for (const v of vfx) {
    const {x,y}=ground.screenPoint(v.x,v.y,0,p);
    const t=(now-(v.startedAt ?? now))/(v.durationMs ?? 600);
    const alpha=(1-t)*(v.alpha ?? 1);
    if (v.circles) {
      for (const c of v.circles) {
        batch.rect(x+c.x*z,y+c.y*z,2*z,2*z,c.color===0x5bf298?0x5bf298:0xffcf68,alpha);
      }
    } else if (v.kind==='fireball') {
      batch.disc(x,y-14*z,6*z,0xff6832,alpha);
    } else if (v.danger) batch.ring(x,y,v.radius,0xff4927,alpha,3);
    else batch.ring(x,y,(12+54*t)*v.scale,v.kind==='ice-wave'?0x89edff:v.kind==='star-heal'?0x52ffb5:0xffd175,alpha);
  }
  for (const f of flights) {
    ground.screenPoint(f.x,f.y,0,p);
    batch.ring(p.x,p.y,f.radius,0xffad38,1,f.blast || f.danger ? 3 : 1.5);
  }
  for (const b of bars) {
    const {x,y}=anchor(b),w=b.widthPx;
    batch.rect(x-w/2-1,y-1,w+2,6,0x0d1722);
    batch.rect(x-w/2,y,w*b.ratio,4,b.entityId===options.owner?0x36ffda:
      b.entityId===options.worldOverlay.selectedTargetId?0xffca44:0xf88168);
  }
  // Preserve label order. Once a native label is needed, draw the entire
  // remainder at CSS resolution above the batch, including protected text.
  let native=batch.gl.drawingBufferWidth!==width || batch.gl.drawingBufferHeight!==height;
  let ctx;
  for (const label of labels) {
    const {x,y}=anchor(label);
    if (!native && batch.text(label,x,y)) continue;
    native=true;
    if (!ctx) {
      ctx=canvas.getContext('2d');
      ctx.clearRect(0,0,width,height);
      ctx.textAlign='center';
      ctx.textBaseline='middle';
      ctx.lineWidth=3;
      ctx.strokeStyle='#071724';
    }
    ctx.font='bold '+Math.round(12*(label.scale ?? 1))+'px system-ui';
    ctx.globalAlpha=label.alpha ?? 1;
    ctx.fillStyle='rgb('+Math.round(label.r*255)+','+Math.round(label.g*255)+','+Math.round(label.b*255)+')';
    ctx.strokeText(label.text,x,y);
    ctx.fillText(label.text,x,y);
  }
  const hideNative=!ctx;
  if (canvas.hidden!==hideNative) canvas.hidden=hideNative;
  return batch.flush();
}
