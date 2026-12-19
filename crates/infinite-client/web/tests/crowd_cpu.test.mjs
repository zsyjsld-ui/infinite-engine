import test from 'node:test';
import assert from 'node:assert/strict';
import { SpriteView } from '../renderer.mjs';
import { resolvePaperdollLayers } from '../sprite-geometry.mjs';
import { combatDisplay } from '../combat-display.mjs';
import { crowdScene, battleFrame } from '../../examples/crowd-view.mjs';
import { makeWebGL2Mock } from './webgl-mock.mjs';

test('reused slots pick up live catalog, equipment, palette and model changes',()=>{
  const {scene,options}=crowdScene(1);
  const app=options.appearances.get(options.owner);
  const cache={};
  const resolve=()=>resolvePaperdollLayers(scene,null,app,cache);
  const reference=resolvePaperdollLayers(scene,null,app);
  const layers=resolve(), head=layers[0];
  assert.deepEqual(layers,reference);
  const hair={idle:{texture:'new-style'}};
  scene.paperdoll.hair['1:1']=hair;
  app.palette=1;
  app.bodyPaletteId='new-palette';
  app.armor=0;
  assert.equal(resolve(),layers);
  assert.equal(layers[0],head);
  assert.equal(layers.length,3);
  assert.equal(head.paletteId,'new-palette');
  assert.equal(layers[1].clipSet,hair);
  assert.equal(layers[2].clipSet,scene.paperdoll.weapons[1]);
  assert.ok(layers.every(v=>v.paletteRow===1));
  assert.equal(reference[0].paletteRow,0);
  assert.equal(reference.length,4);
  app.model=2;
  assert.equal(resolve()[1].clipSet,scene.paperdoll.hair[1]);
  app.style=2;
  assert.equal(resolve()[1].clipSet,scene.paperdoll.hair[2]);
  assert.equal(resolvePaperdollLayers(scene,null,null,cache),null);
  assert.equal(layers.length,0);
});

test('depth runs preserve full ordering with interleaved actors, sorted effects and culled actors',t=>{
  // Exercise full ordering independently of host preemption during mock GL
  // uploads. The real-time upload budget is covered by texture cache tests.
  t.mock.method(performance, 'now', () => 0);
  const {scene,options}=crowdScene(6);
  const view=new SpriteView(makeWebGL2Mock(800,500).canvas,scene);
  const [a,b,c,d,e]=options.remotes;
  a.y=c.y=scene.spawn.y;
  b.y=e.y=150;
  d.x=-300;
  options.vfx=[{kind:'star-heal',x:50,y:150,layer:'sorted'}];
  let samples=0;
  const original=view.hitFlashes.sample.bind(view.hitFlashes);
  view.hitFlashes.sample=(...args)=>{samples++;return original(...args);};
  view.draw(scene.spawn,0,options);
  assert.equal(samples,6);
  assert.equal(view.drawnSprites,20);
  assert.equal(view.drawRuns.length,5);
  assert.equal(view.activeItems[0].kind,'vfx');
  assert.deepEqual(view.activeItems.filter(v=>v.foot).map(v=>v.foot),[b,e,scene.spawn,a,c]);
  for (let frame=1;frame<=60;frame++) {
    for (const [j,actor] of options.remotes.entries()) actor.y=140+(frame*7+j*3)%5;
    d.x=frame%2 ? 60 : -300;
    view.draw(scene.spawn,frame*16,options);
    const expected=view.drawPool.slice(0,view.activeItems.length)
      .sort((l,r)=>l.depth-r.depth || l.order-r.order);
    for (let i=0;i<expected.length;i++) assert.equal(view.activeItems[i],expected[i]);
  }
  options.remotes=[];
  view.draw(scene.spawn,1100,options);
  assert.equal(view.remoteAnimation.size,0);
  assert.equal(view.actorBudget.actors.size,1);
  const old=view.drawPool[0];
  const target=crowdScene(1);
  view.switchScene(target.scene);
  assert.equal(view.activeItems.length,0);
  assert.equal(view.drawRuns.length,0);
  for (const item of view.drawPool) {
    for (const key of ['frame','surfaceTex','foot','ringFoot','paletteId','tint','drop']) {
      assert.equal(item[key],null);
    }
  }
  view.draw(target.scene.spawn,1200,target.options);
  assert.equal(view.drawPool[0],old);
  assert.equal(view.drawnSprites,4);
});

test('scratch reuse never writes to input or a result retained by an adapter',()=>{
  const {scene,options}=crowdScene();
  const view=new SpriteView(makeWebGL2Mock(800,500).canvas,scene);
  let output;
  const camera={yaw:0,pitch:35};
  view.setWorldRenderer({canvas:{},camera,render:frame=>{output=frame.options.worldOverlay;}});
  const first=battleFrame(options,scene.spawn,100);
  const input=structuredClone(first.worldOverlay);
  view.draw(scene.spawn,100,first);
  const firstResult=output, saved=structuredClone(firstResult);
  for (let i=1;i<30;i++) {
    camera.yaw=i*11;
    view.frameBudget.level=i%3;
    const frame=battleFrame(options,scene.spawn,100+i*16);
    if (i%2) frame.worldOverlay.vfx.length=7;
    view.draw(scene.spawn,100+i*16,frame);
    const bar=output.bars.find(b=>b.entityId===options.owner);
    const foot=view.screenPoint(scene.spawn.x,scene.spawn.y);
    assert.ok(Math.abs(bar.screenX-foot.x)<1e-8);
    assert.ok(Math.abs(bar.screenY-(foot.y-37*view.effectiveZoom))<1e-8);
  }
  assert.deepEqual(first.worldOverlay,input);
  assert.deepEqual(firstResult,saved);
});

test('large bursts and extreme projections leave tie order and subsequent small frames intact',()=>{
  const view={scene:{},qualityLevel:0,effectiveZoom:1,width:512000,height:720,
    screenPoint(x,y,z,out){out.x=x;out.y=y;return out;}};
  const fx={x:40,y:70,kind:'butterfly',sourceId:'other'};
  const far=Array.from({length:2100},(_,index)=>({...fx,index}));
  const near={...fx,x:256000};
  const result=combatDisplay(view,{vfx:far,worldOverlay:{vfx:[near]}},{},0);
  assert.deepEqual(result.vfx,[far[0]]);
  assert.deepEqual(result.worldOverlay.vfx,[near]);
  assert.equal(view.combatStats.merged,2099);
  const small={vfx:[near,fx]};
  assert.deepEqual(combatDisplay(view,small,{},16).vfx,small.vfx);
  assert.equal(view.combatStats.merged,0);
});

test('CJK labels use a readback canvas and share rasterizations until text changes',t=>{
  const prev=Object.getOwnPropertyDescriptor(globalThis,'OffscreenCanvas');
  t.after(()=>{
    if (prev) Object.defineProperty(globalThis,'OffscreenCanvas',prev);
    else delete globalThis.OffscreenCanvas;
  });
  let reads=0, hint;
  globalThis.OffscreenCanvas=class {
    getContext(kind,options) {
      hint=options?.willReadFrequently;
      return {measureText:()=>({width:64}),clearRect(){},strokeText(){},fillText(){},
        getImageData(x,y,w,h){reads++;return {data:new Uint8Array(4*w*h)};}};
    }
  };
  const {scene,options}=crowdScene(1);
  const {canvas,gl}=makeWebGL2Mock();
  gl.texSubImage2D=()=>{};
  const view=new SpriteView(canvas,scene);
  const label={text:'减速 4.2s',x:320,y:140};
  options.worldOverlay.labels=[label];
  view.draw(scene.spawn,0,options);
  view.draw(scene.spawn,16,options);
  assert.equal(hint,true);
  assert.equal(reads,1);
  label.text='减速 4.1s';
  view.draw(scene.spawn,32,options);
  assert.equal(reads,2);
});
