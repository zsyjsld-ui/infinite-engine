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

function compile(gl,program,type,source) {
  const shader=gl.createShader(type);
  gl.shaderSource(shader,source);
  gl.compileShader(shader);
  if (!gl.getShaderParameter(shader,gl.COMPILE_STATUS)) throw Error(gl.getShaderInfoLog(shader));
  gl.attachShader(program,shader);
  gl.deleteShader(shader);
}

export function crowdWorld(canvas, camera = {yaw:0,pitch:30}) {
  const gl=canvas.getContext('webgl2',{alpha:false,depth:true,antialias:false});
  if (!gl) throw Error('WebGL2 unavailable');
  const program=gl.createProgram();
  compile(gl,program,gl.VERTEX_SHADER,`#version 300 es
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
  }`);
  compile(gl,program,gl.FRAGMENT_SHADER,`#version 300 es
  precision mediump float;
  in vec3 tint;
  out vec4 color;
  void main(){ color=vec4(tint,1.); }`);
  gl.linkProgram(program);
  if (!gl.getProgramParameter(program,gl.LINK_STATUS)) throw Error(gl.getProgramInfoLog(program));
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
  let hud;
  return {
    canvas,camera,timingContext:gl,chunkCapacity:12,
    // The offline demo builds local floor instances. A host can instead
    // read its own versioned mesh data in this callback.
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
          const tile=chunks.get(key);
          if (!tile) continue;
          floor.data.set(tile,floor.used);
          floor.used+=3;
        }
      }
      const main=groups[0];
      main.data[main.used++]=position.x;
      main.data[main.used++]=position.y;
      main.data[main.used++]=2;
      const pad=34*u*z;
      for (const p of others) {
        const q=ground.screenPoint(p.x,p.y);
        if (q.x < -pad || q.x > ground.width+pad || q.y < -pad || q.y > ground.height+pad) continue;
        const group=groups[actorDetails?.get(p.id)?.level ?? 0];
        group.data[group.used++]=p.x;
        group.data[group.used++]=p.y;
        group.data[group.used++]=p.id===options.worldOverlay?.selectedTargetId?1:0;
      }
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
      if (options.worldOverlay?.bars?.length && canvas.parentElement) {
        if (!hud) {
          hud=canvas.ownerDocument.createElement('canvas');
          hud.style.pointerEvents='none';
          canvas.parentElement.append(hud);
        }
        hud.hidden=false;
        paintBattle(hud,ground,position,options,now);
      } else if (hud) hud.hidden=true;
      return {drawCalls,triangles,culledCount:others.length+1-rendered};
    },
    dispose(){
      hud?.remove();
      gl.deleteBuffer(instances);
      gl.deleteBuffer(vertices);
      gl.useProgram(null);
      gl.deleteProgram(program);
    },
  };
}

// Example adapter only. The engine supplies the shared selection and CSS
// anchors. The full-detail toggle also works with raw world coordinates.
function paintBattle(canvas,ground,position,options,now) {
  const {width,height,effectiveZoom:z,matrix:m}=ground;
  if (canvas.width!==width || canvas.height!==height) {
    canvas.width=width;
    canvas.height=height;
  }
  const ctx=canvas.getContext('2d');
  ctx.clearRect(0,0,width,height);
  const {vfx,flights,bars,labels}=options.worldOverlay;
  const feet=new Map(options.remotes.map(a=>[a.id,a]));
  feet.set(options.owner,position);
  const anchor=item=>{
    if (item.screenX!=null) return {x:item.screenX,y:item.screenY};
    const foot=feet.get(item.entityId) ?? item;
    const p=ground.screenPoint(foot.x,foot.y);
    return {x:p.x+(item.x-foot.x)*z,y:p.y+(item.y-foot.y)*z};
  };
  function ring(v,r,color) {
    const p=ground.screenPoint(v.x,v.y);
    ctx.beginPath();
    ctx.save();
    ctx.transform(m.a,m.b,m.c,m.d,p.x,p.y);
    ctx.arc(0,0,r,0,Math.PI*2);
    ctx.restore();
    ctx.strokeStyle=color;
    ctx.lineWidth=v.blast || v.danger ? 3 : 1.5;
    ctx.stroke();
  }
  for (const v of vfx) {
    const {x,y}=ground.screenPoint(v.x,v.y);
    const t=(now-(v.startedAt ?? now))/(v.durationMs ?? 600);
    ctx.globalAlpha=(1-t)*(v.alpha ?? 1);
    if (v.circles) {
      for (const c of v.circles) {
        ctx.fillStyle=c.color===0x5bf298?'#5bf298':'#ffcf68';
        ctx.fillRect(x+c.x*z,y+c.y*z,2*z,2*z);
      }
    } else if (v.kind==='fireball') {
      ctx.fillStyle='#ff6832';
      ctx.beginPath();
      ctx.arc(x,y-14*z,6*z,0,Math.PI*2);
      ctx.fill();
    } else if (v.danger) ring(v,v.radius,'#ff4927');
    else ring(v,(12+54*t)*v.scale,v.kind==='ice-wave'?'#89edff':v.kind==='star-heal'?'#52ffb5':'#ffd175');
  }
  ctx.globalAlpha=1;
  for (const f of flights) ring(f,f.radius,'#ffad38');
  for (const b of bars) {
    const {x,y}=anchor(b),w=b.widthPx;
    ctx.fillStyle='#0d1722';
    ctx.fillRect(x-w/2-1,y-1,w+2,6);
    ctx.fillStyle=b.entityId===options.owner?'#36ffda':b.entityId===options.worldOverlay.selectedTargetId?'#ffca44':'#f88168';
    ctx.fillRect(x-w/2,y,w*b.ratio,4);
  }
  ctx.textAlign='center';
  ctx.textBaseline='middle';
  ctx.lineWidth=3;
  ctx.strokeStyle='#071724';
  for (const label of labels) {
    const {x,y}=anchor(label);
    ctx.font='bold '+Math.round(12*(label.scale ?? 1))+'px system-ui';
    ctx.globalAlpha=label.alpha ?? 1;
    ctx.fillStyle='rgb('+[label.r,label.g,label.b].map(c=>Math.round(c*255)).join(',')+')';
    ctx.strokeText(label.text,x,y);
    ctx.fillText(label.text,x,y);
  }
  ctx.globalAlpha=1;
}
