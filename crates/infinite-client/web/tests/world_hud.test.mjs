import test from 'node:test';
import assert from 'node:assert/strict';
import { WorldHud } from '../world-hud.mjs';
import { rasterGlyph, height, width } from '../hud-glyphs.mjs';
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
  return {hud,stats,gl,ink};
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

test('tight glyph uploads cover both original masks with aligned rows and unchanged bearings',()=>{
  const {ink}=make();
  for (const text of ['7','队员','−632','abcde']) {
    ink.getImageData=(left,top,w,h)=>{
      const data=new Uint8ClampedArray(4*w*h);
      for (let y=0;y<h;y++) for (let x=0;x<w;x++)
        data[(y*w+x)*4+3]=(left+x+(top+y)*7)&255;
      return {data};
    };
    const g=rasterGlyph(ink,text,12);
    assert.ok(g.cols%8===0 && g.mask.length===g.cols*g.rows);
    assert.ok(g.mask.length<width*height*2);
    assert.deepEqual(g,rasterGlyph(ink,text,12,new Uint8Array(width*height*2)));
    assert.equal(g.advance,8*text.length);
    for (const dy of [0,height]) for (let y=-g.h;y<g.h;y++) for (let x=-g.w;x<g.w;x++) {
      const u=width/2+x,v=height/2+y+dy;
      assert.equal(g.mask[(v-g.top)*g.cols+u-g.left],(u+v*7)&255);
    }
  }
});

test('warmup transfers only bounded glyph hints and falls back on worker failure or timeout',async t=>{
  const previous={Worker:globalThis.Worker,OffscreenCanvas:globalThis.OffscreenCanvas};
  t.after(()=>{for(const [key,v] of Object.entries(previous)){
    if (v===undefined) delete globalThis[key]; else globalThis[key]=v;
  }});
  globalThis.OffscreenCanvas=class {};
  for (const mode of ['success','blocked','timeout','cancel','bad-shader']) {
    const {gl,ink,stats,hud}=make();
    hud.dispose();
    const ctrl=new AbortController();
    let stopped=0,readbacks=0;
    const original=ink.getImageData;
    const doc={createElement:()=>({getContext:()=>({...ink,getImageData(...args){
      readbacks++;return original(...args);
    }})})};
    globalThis.Worker=class {
      postMessage(hints) {
        assert.equal(hints.length,37);
        assert.equal(hints[0].text,'+');
        assert.ok(!JSON.stringify(hints).includes('PRIVATE'));
        if(mode==='success')this.onmessage({data:hints.map(h=>rasterGlyph(ink,h.text,h.size))});
        if(mode==='blocked')this.onerror({});
        if(mode==='cancel')setImmediate(()=>ctrl.abort());
      }
      terminate(){stopped++;}
    };
    if (mode==='bad-shader') gl.getProgramParameter=()=>false;
    const labels=[label('−123'),...Array.from({length:300},(_,i)=>({...label('队员'+i),id:'PRIVATE'}))];
    const pending=WorldHud.prepare(gl,doc,{labels,signal:ctrl.signal});
    if (mode==='cancel') await assert.rejects(pending,{name:'AbortError'});
    else if (mode==='bad-shader') await assert.rejects(pending,/link failed/);
    else {
      const next=await pending;
      assert.equal(readbacks,mode==='success'?0:37);
      assert.equal(next.entries.size,37);
      assert.equal(stats.uploads,37);
      next.dispose();
    }
    assert.equal(stopped,1);
    assert.equal(stats.freed,mode==='bad-shader'?5:8);
  }
});
