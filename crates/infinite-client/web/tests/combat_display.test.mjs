import test from 'node:test';
import assert from 'node:assert/strict';
import { BattlePresentation } from '../battle-presentation.mjs';
import { combatDisplay } from '../combat-display.mjs';
import { SpriteView } from '../renderer.mjs';
import { makeWebGL2Mock } from './webgl-mock.mjs';
import { crowdScene, battleFrame } from '../../examples/crowd-view.mjs';

function mock(level=0) {
  return {width:800,height:500,scene:{},qualityLevel:level,effectiveZoom:1,
    screenPoint:(x,y)=>({x,y})};
}

test('own damage and healing survive later remote events without altering authoritative samples',()=>{
  const battle=new BattlePresentation();
  const state={owner:{id:'me'},vitals:[{id:'boss',health:{current:500,maximum:1000}}]};
  const events=(attacker,amount)=>[3,8].map(kind=>({kind,target:'boss',attacker,a:amount,b:500,ms:amount}));
  battle.receive(state,[...events('me',35),...events('other',8)],50);
  battle.receive(state,events('other',22),300);
  for (const key of ['damage','healing']) {
    assert.equal(battle[key]('boss',320).amount,22);
    assert.equal(battle[key]('boss',320,true).sourceId,'me');
    assert.equal(battle[key]('boss',1049,true).amount,35);
    assert.equal(battle[key]('boss',1050,true).amount,22);
    assert.equal(battle[key]('boss',1300,true),null);
  }
  assert.equal(battle.lastBatch.count,1);
  assert.equal(battle.lastBatch.damage,35);
  battle.receive(state,events('me',49),1400);
  state.vitals[0].health.current=0;
  battle.receive(state,[],1450);
  assert.equal(battle.damage('boss',1470,true),null);
  assert.equal(battle.healing('boss',1470,true),null);
});

test('both effect lists share limits while owner, incoming, selected, custom and warning effects survive',()=>{
  const view=mock(2);
  const sparks=Array.from({length:20},(_,x)=>({x,radius:1}));
  const fx={x:140,y:150,kind:'sparks',sourceId:'other',cosmetic:true,circles:sparks};
  const main=Array.from({length:30},(_,i)=>({...fx,x:50+38*(i%10),y:100+40*Math.floor(i/10)}));
  const special=[
    {...fx,sourceId:'me'}, {...fx,targetId:'me'}, {...fx,sourceId:'target'},
    {...fx,critical:true}, {...fx,danger:true}, {...fx,telegraph:true},
    {...fx,sourceId:'focus'}, {...fx,cosmetic:false},
    {x:2,y:1,kind:'custom'}, {x:3,y:2,kind:'star-heal'},
    {x:9,y:2,kind:'fireball',sourceId:'remote'},
    {x:9,y:5,kind:'ice-wave',sourceId:'remote',layer:'ground'},
  ];
  const overlay={vfx:[...main,...special],flights:[{x:1,y:1,radius:2}],selectedTargetId:'target'};
  const raw={vfx:main,owner:'me',criticalActors:new Set(['focus']),worldOverlay:overlay};
  const saved=structuredClone(raw);
  const output=combatDisplay(view,raw,{x:100,y:100},50);
  assert.equal(output.worldOverlay.flights,overlay.flights);
  assert.deepEqual(output.worldOverlay.vfx,special);
  assert.equal(view.combatStats.protected,special.length);
  assert.ok(view.combatStats.merged>0);
  assert.ok(view.combatStats.optionalPixels<=800*500*0.28);
  assert.ok(output.vfx.length>0 && output.vfx.length<=11);
  assert.ok(output.vfx.every(v=>v.circles.length===3));
  assert.deepEqual(output.vfx[0].circles,[sparks[0],sparks[6],sparks[13]]);
  assert.deepEqual(combatDisplay(view,raw,{x:100,y:100},51),output);
  assert.deepEqual(raw,saved);
  view.scene.combatBudget=false;
  assert.equal(combatDisplay(view,raw,{x:100,y:100},52),raw);
  assert.equal(view.combatStats,null);
});

test('layout prioritizes personal, selected and low health information, leaves warning space clear',()=>{
  const bar={x:130,y:90,ratio:1};
  const label={x:130,y:70,kind:'actor',text:'name'};
  const labels=[
    {...label,entityId:'me'}, {...label,entityId:'target'},
    {...label,kind:'damage',sourceId:'me',entityId:'other',text:'−18'},
    {...label,entityId:'other',kind:'drop'},
    {...label,kind:'damage',entityId:'remote',x:300,y:280},
    {...label,kind:'control',entityId:'me',text:'stun'},
  ];
  const bars=[{...bar,entityId:'me'}, {...bar,entityId:'target'}, {...bar,x:300,y:280},
    {...bar,x:500,entityId:'full'}, {...bar,x:500,entityId:'low',ratio:0.1}];
  const raw={owner:'me',worldOverlay:{selectedTargetId:'target',labels,bars,
    flights:[{x:300,y:280,blast:true,radius:65}]}};
  const out=combatDisplay(mock(),raw,{x:130,y:140},100).worldOverlay;
  assert.deepEqual(out.bars.map(b=>b.entityId),['me','target','low']);
  assert.equal(out.labels.length,5);
  assert.equal(out.labels[0],labels[3]);
  assert.equal(new Set(out.labels.slice(1).map(l=>l.screenY)).size,4);
  assert.equal(out.labels.find(l=>l.kind==='damage').sourceId,'me');
  assert.ok(out.labels.slice(1).every(l=>l.screenY>=0 && l.screenX===130));
  assert.equal(labels[0].screenY,undefined);
});

test('the hundred-actor replay reduces decorative work, retains four layers and scales with pressure',()=>{
  const {scene,options}=crowdScene(100,true);
  const frame=battleFrame(options,scene.spawn,100);
  const view=new SpriteView(makeWebGL2Mock(1280,720).canvas,scene);
  view.draw(scene.spawn,100,frame);
  const normal=view.combatStats;
  assert.equal(view.drawnSprites,400);
  assert.equal(normal.input,302);
  assert.equal(normal.protected,8);
  assert.equal(normal.particlesIn,1600);
  assert.ok(normal.kept<normal.input && normal.particlesOut<normal.particlesIn);
  assert.ok(normal.labelsOut<=36 && normal.barsOut<=64);
  assert.equal(view.drawnVfx,normal.kept);
  assert.equal(view.drawnLabels,normal.labelsOut);
  view.frameBudget.level=2;
  view.draw(scene.spawn,116,frame);
  assert.equal(view.combatStats.protected,8);
  assert.ok(view.combatStats.optionalPixels<normal.optionalPixels);
  assert.ok(view.combatStats.labelsOut<normal.labelsOut);
  assert.equal(frame.worldOverlay.vfx.length,302);
  view.draw(scene.spawn,132,options);
  assert.equal(view.combatStats,null);
});

test('rotated cameras place selected feedback above the corresponding feet without changing world data',()=>{
  const {scene,options}=crowdScene(2);
  const target=options.remotes[0];
  target.x=scene.spawn.x+35;
  target.y=scene.spawn.y;
  const label={entityId:target.id,kind:'damage',x:target.x,y:target.y-30,text:'−88'};
  options.worldOverlay.labels=[label];
  const view=new SpriteView(makeWebGL2Mock(800,500).canvas,scene);
  let output;
  const camera={pitch:38,yaw:90};
  view.setWorldRenderer({canvas:{},camera,render:frame=>{output=frame.options;}});
  for (const angle of [90,45,-55]) {
    camera.yaw=angle;
    view.draw(scene.spawn,200-angle,options);
    const foot=view.screenPoint(target.x,target.y);
    const placed=output.worldOverlay.labels[0];
    assert.equal(placed.screenX,foot.x);
    assert.equal(placed.screenY,foot.y-30*view.effectiveZoom);
    assert.equal(placed.y,label.y);
    assert.equal(label.screenX,undefined);
  }
  view.setWorldRenderer(null);
  view.draw(scene.spawn,400,options);
  assert.equal(view.drawnLabels,1);
});

test('remote damage cannot displace notices inside an explicit warning, expiry restores them',()=>{
  const warning={x:300,y:250,telegraph:true,radius:76,startedAt:10,durationMs:300};
  const spark={x:300,y:250,cosmetic:true,kind:'butterfly'};
  const info={x:300,y:250,entityId:77,kind:'damage',text:'−88'};
  const frame={vfx:[spark,warning],worldOverlay:{labels:[info]}};
  const view=mock();
  const active=combatDisplay(view,frame,{},100);
  assert.deepEqual(active.vfx,[warning]);
  assert.equal(active.worldOverlay.labels.length,0);
  const done=combatDisplay(view,frame,{},311);
  assert.ok(done.vfx.includes(spark));
  assert.equal(done.worldOverlay.labels.length,1);
});

test('personal feedback stays inside the top edge while the actor is visible',()=>{
  const view=mock();
  const frame={owner:0,worldOverlay:{bars:[{entityId:0,x:140,y:-60,ratio:0.4}],
    labels:[{kind:'damage',entityId:0,x:140,y:-110,text:'−10'}]}};
  const display=combatDisplay(view,frame,{x:140,y:8},500).worldOverlay;
  assert.ok(display.bars[0].screenY>=0);
  assert.ok(display.labels[0].screenY>display.bars[0].screenY+12);
  assert.equal(combatDisplay(view,frame,{x:140,y:-10},500).worldOverlay.labels.length,0);
});

test('procedural effects sample admitted indices once, preserve protected circles and support full detail',()=>{
  const view=mock(2), calls=[];
  const fx={kind:'particles',x:150,y:100,sourceId:'other',cosmetic:true,circleCount:20};
  const outside={...fx,x:-400};
  const me={...fx,x:220,sourceId:'me'};
  const array={...fx,x:360,critical:true,circles:[{x:9}]};
  const data={owner:'me',vfx:[fx,outside],worldOverlay:{vfx:[me,array]},
    sampleCircle(v,i){calls.push([v,i]);return {x:i,radius:1};}};
  const out=combatDisplay(view,data,{x:0,y:0},0);
  assert.equal(out.vfx.length,1);
  assert.deepEqual(out.vfx[0].circles.map(c=>c.x),[0,6,13]);
  assert.equal(out.worldOverlay.vfx[0].circles.length,20);
  assert.equal(out.worldOverlay.vfx[1],array);
  assert.equal(calls.length,23);
  assert.ok(calls.every(([item])=>item===fx||item===me));
  assert.equal(view.combatStats.particlesIn,61);
  assert.equal(view.combatStats.particlesOut,24);
  assert.equal(fx.circles,undefined);
  calls.length=0;
  view.scene.combatBudget=false;
  const full=combatDisplay(view,data,{},0);
  assert.equal(full.vfx[1].circles.length,20);
  assert.equal(calls.length,60);
  for (const circleCount of [1.5,-1,Infinity,4097]) {
    assert.throws(()=>combatDisplay(view,{...data,vfx:[{...fx,circleCount}]},{},0),RangeError);
  }
});

test('the hundred-actor burst retains identical particle positions and colours to the eager replay',()=>{
  const {scene,options}=crowdScene(100,true);
  for (const level of [0,1,2]) for (const budget of [true,false]) {
    const display=battleFrame(options,scene.spawn,760,224);
    const eager=structuredClone(display.worldOverlay);
    for (const v of eager.vfx) if (v.circleCount) {
      v.circles=Array.from({length:v.circleCount},(_,i)=>display.sampleCircle(v,i));
    }
    const view=mock(level);
    view.scene.combatBudget=budget;
    const actual=combatDisplay(view,display,scene.spawn,760).worldOverlay;
    const expected=combatDisplay(view,{...display,worldOverlay:eager},scene.spawn,760).worldOverlay;
    assert.deepEqual(actual,expected);
  }
});
