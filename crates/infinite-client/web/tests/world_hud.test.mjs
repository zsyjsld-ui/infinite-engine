import test from 'node:test';
import assert from 'node:assert/strict';
import { WorldHud } from '../world-hud.mjs';
import { GroundView } from '../ground-view.mjs';
import { makeWebGL2Mock } from './webgl-mock.mjs';

const ground=new GroundView({width:800,height:500,x:0,y:0,pitch:49,yaw:77});
const label=(text,scale=1)=>({text,scale,alpha:.6,r:1,g:0,b:0});
function make() {
  const {gl}=makeWebGL2Mock();
  const stats={uploads:0,draws:[],freed:0};
  const noop=()=>{},freed=()=>stats.freed++;
  Object.assign(gl,{
    deleteShader:noop,createVertexArray:()=>({}),bindVertexArray:noop,vertexAttribDivisor:noop,
    texStorage2D:noop,disable:noop,uniform2f:noop,uniformMatrix2fv:noop,
    deleteVertexArray:freed,deleteBuffer:freed,deleteTexture:freed,deleteProgram:freed,
    texSubImage2D(_,level,x,y,w,h,format,type,data) {
      assert.equal(data.length,w*h);
      assert.equal(format,gl.RED);
      stats.uploads++;
    },
    drawArraysInstanced(_,first,vertices,count){stats.draws.push([vertices,count]);},
  });
  const ink={clearRect:noop,strokeText:noop,fillText:noop,
    measureText:text=>({actualBoundingBoxLeft:4*text.length,actualBoundingBoxRight:4*text.length,
      actualBoundingBoxAscent:7,actualBoundingBoxDescent:7,width:8*text.length}),
    getImageData:(_,y,w,h)=>({data:new Uint8ClampedArray(w*h*4)})};
  const hud=new WorldHud(gl,{createElement:()=>({getContext:()=>ink})});
  hud.begin(ground);
  return {hud,stats};
}

test('rotated warnings, particles, bars and scores share one ordered instance stream',()=>{
  const {hud,stats}=make();
  hud.ring(500,230,48,0xffad38,1,3);
  assert.ok(Math.abs(hud.data[2]-(48*Math.hypot(ground.matrix.a,ground.matrix.c)+3))<.001);
  assert.ok(Math.abs(hud.data[3]-(48*Math.hypot(ground.matrix.b,ground.matrix.d)+3))<.001);
  for(let i=0;i<1600;i++) hud.rect(i,100,2,2,0x5bf298,.9);
  hud.disc(90,200,6,0xff6832,1);
  assert.equal(hud.text(label('−123'),90,170),true);
  assert.equal(hud.flush(),1);
  assert.deepEqual(stats.draws,[[4,1606]]);
  assert.equal(stats.uploads,4);
  hud.begin(ground);
  assert.ok(hud.text({...label('−321'),alpha:.1,r:0,b:1},91,160));
  assert.equal(stats.uploads,4);
  assert.ok(Math.abs(hud.data[7]-.1)<.001);
  assert.equal(hud.data[6],1);
  hud.dispose();
  assert.equal(hud.entries.size,0);
  assert.equal(stats.freed,4);
});

test('bounded text uploads leave a miss entirely to the native overlay',()=>{
  const {hud,stats}=make();
  assert.equal(hud.text(label('自己'),70,20),true);
  assert.equal(hud.text(label('−1234'),70,30),false);
  assert.equal(stats.uploads,4);
  hud.flush();
  assert.deepEqual(stats.draws,[[4,1]]);
  hud.begin(ground);
  assert.equal(hud.text(label('−1234'),70,30),true);
  assert.equal(hud.text(label('too wide for a slot'),70,40),false);
  assert.equal(hud.text(label('自己',4),70,20),false);
  assert.equal(stats.uploads,6);
  hud.flush();
  assert.deepEqual(stats.draws,[[4,1],[4,5]]);
});

test('a full atlas cannot overwrite an entry referenced earlier this frame',()=>{
  const {hud,stats}=make();
  for(let i=0;i<256;i++) {
    if(i%4===0) hud.begin(ground);
    assert.ok(hud.text(label('队员'+i),0,0));
    if(i%4===3) hud.flush();
  }
  hud.begin(ground);
  assert.ok(hud.text(label('队员0'),0,0));
  assert.ok(hud.text(label('队员256'),0,0));
  assert.equal(stats.uploads,257);
  for (let i=0;i<=256;i++) {
    if (i!==1) assert.ok(hud.text(label('队员'+i),0,0));
  }
  assert.equal(hud.text(label('队员1'),0,0),false);
  hud.flush();
  hud.begin(ground);
  assert.ok(hud.text(label('队员1'),0,0));
  assert.equal(stats.uploads,258);
  assert.equal(hud.entries.size,256);
});

test('oversized full-detail bursts preserve draw order with a bounded upload buffer',()=>{
  const {hud,stats}=make();
  for (let i=0;i<9000;i++) hud.rect(i,80,1,2,0xffa500);
  assert.equal(hud.flush(),3);
  assert.deepEqual(stats.draws,[[4,4096],[4,4096],[4,808]]);
  assert.equal(hud.data.length,4096*12);
});
