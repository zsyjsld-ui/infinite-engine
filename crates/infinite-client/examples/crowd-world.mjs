// Minimal orthographic WebGL2 adapter. Geometry and shader are self-contained.
// One instanced draw, one depth buffer, the same logical feet as the sprites.
function mesh() {
  const data=[];
  for (let i=0;i<6;i++) {
    const point=(side,r,y) => [Math.cos(side*Math.PI/3)*r,y,Math.sin(side*Math.PI/3)*r];
    const a=point(i,9,1), b=point(i+1,9,1), c=point(i,7,20), d=point(i+1,7,20);
    const light=0.68+0.24*Math.cos(i*Math.PI/3+1.1);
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
    vec3 world=vec3(local.x/units.x,0.,local.y*units.y/units.x)+vertex.xyz;
    vec2 plane=world.xz*units.x/vec2(1.,units.y);
    vec2 screen=mat2(basis.xy,basis.zw)*plane;
    screen.y-=world.y*units.z;
    gl_Position=vec4(screen*vec2(2.,-2.)/viewport.zw,-dot(world,eye)/4096.,1.);
    vec3 base=instance.z>1.5?vec3(1.,.72,.27):instance.z>.5?vec3(1.,.4,.37):vec3(.26,.83,.78);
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
  const geometry=mesh(), vertices=gl.createBuffer(), instances=gl.createBuffer();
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
  let data=new Float32Array(3*128);
  return {
    canvas,camera,
    render({ground,position,options}) {
      if (gl.isContextLost()) throw Error('3D context lost');
      const {matrix:m,eye:e,pixelsPerUnit:u,depthRatio:r,effectiveZoom:z}=ground;
      const others=options.remotes ?? [];
      if (data.length<3*(others.length+1)) data=new Float32Array(6*(others.length+1));
      let n=0;
      data[n++]=position.x;
      data[n++]=position.y;
      data[n++]=2;
      const pad=34*u*z;
      for (const p of others) {
        const q=ground.screenPoint(p.x,p.y);
        if (q.x < -pad || q.x > ground.width+pad || q.y < -pad || q.y > ground.height+pad) continue;
        data[n++]=p.x;
        data[n++]=p.y;
        data[n++]=p.id===options.worldOverlay?.selectedTargetId?1:0;
      }
      gl.viewport(0,0,canvas.width,canvas.height);
      gl.clear(gl.COLOR_BUFFER_BIT|gl.DEPTH_BUFFER_BIT);
      gl.uniform4f(basis,m.a,m.b,m.c,m.d);
      gl.uniform4f(viewport,ground.x,ground.y,ground.width,ground.height);
      gl.uniform3f(eye,e.x,e.y,e.z);
      gl.uniform3f(units,u,r,u*z*ground.cosPitch);
      gl.bufferData(gl.ARRAY_BUFFER,data,gl.DYNAMIC_DRAW,0,n);
      gl.drawArraysInstanced(gl.TRIANGLES,0,geometry.length/4,n/3);
      return {drawCalls:1,culledCount:others.length+1-n/3};
    },
    dispose(){
      gl.deleteBuffer(instances);
      gl.deleteBuffer(vertices);
      gl.useProgram(null);
      gl.deleteProgram(program);
    },
  };
}
