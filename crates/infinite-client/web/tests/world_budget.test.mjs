import test from 'node:test';
import assert from 'node:assert/strict';
import { GroundView } from '../ground-view.mjs';
import { SpriteView } from '../renderer.mjs';
import { ActorBudget } from '../scene-residency.mjs';
import { crowdScene, battleFrame } from '../../examples/crowd-view.mjs';
import { makeWebGL2Mock } from './webgl-mock.mjs';

test('projected cylinders never reject a visible point at any camera edge',()=>{
  const bounds={radius:13,minY:-5,maxY:61};
  for (const yaw of [0,33,90,217]) for (const pitch of [5,30,72,90]) {
    const g=new GroundView({width:480,height:300,x:570,y:410,zoom:1.7,
      depthRatio:3,pixelsPerUnit:2.5,yaw,pitch});
    for (const [x,y] of [[0,0],[479,299],[0,150],[240,299]]) {
      for (const height of [-5,61]) for(let j=0;j<32;j++) {
        const v=g.worldPoint(x,y,height),angle=j*Math.PI/16;
        const foot=g.screenPoint(v.x-13*2.5*Math.cos(angle),v.y-13*2.5/3*Math.sin(angle));
        assert.equal(g.actorVisible(foot,bounds),true);
      }
    }
    assert.equal(g.actorVisible({x:1e5,y:0},bounds),false);
  }
  const g=new GroundView({width:480,height:300,x:0,y:0});
  assert.equal(g.actorVisible({x:240,y:340},bounds),true);
  assert.equal(g.actorVisible({x:240,y:370},bounds),false);
  assert.equal(g.actorVisible({x:240,y:-20},bounds),false);
  for(const invalid of [null,{}, {radius:1,maxY:NaN},{radius:-2,maxY:3},{...bounds,maxY:-9}])
    assert.equal(g.actorVisible({x:1e5,y:0},invalid),true);
});

test('3D projection is shared with HUD layout and culling is opt-in and visual only',()=>{
  const {scene,options}=crowdScene(5);
  const view=new SpriteView(makeWebGL2Mock(800,500).canvas,scene);
  const [target,unknown]=options.remotes;
  target.x=unknown.x=2000;
  let frame;
  const renderer={canvas:{},camera:{yaw:33,pitch:47},intersect:()=>[],render:f=>{frame=f;}};
  view.setWorldRenderer(renderer);
  const display=battleFrame(options,scene.spawn,0);
  display.worldOverlay.selectedTargetId='p1';
  display.worldOverlay.vfx=[];
  display.worldOverlay.flights=[];
  view.draw(scene.spawn,0,display);
  const details=frame.actorDetails;
  assert.equal(details.get('p1').visible,true);
  const cached=details.get('p3').screen;
  const project=frame.ground.screenPoint.bind(frame.ground);
  let calls=0;
  frame.ground.screenPoint=(...args)=>{calls++;return project(...args);};
  renderer.actorBounds=a=>a===unknown ? null : {radius:10,maxY:40};
  renderer.camera.yaw=7;
  view.draw(scene.spawn,16,display);
  assert.equal(calls,5);
  assert.equal(details.get('p3').screen,cached);
  assert.deepEqual(cached,project(options.remotes[2].x,options.remotes[2].y));
  assert.equal(view.actorBudget.culled,1);
  assert.equal(details.get('p1').update,false);
  assert.equal(details.get('p2').visible,true);
  assert.equal(frame.options.remotes,options.remotes);
  assert.ok(view.visibleIds.has('p1'));
  assert.equal(frame.options.worldOverlay.selectedTargetId,'p1');
  view.setWorldRenderer(null);
  assert.equal(details.size,0);
  view.draw(scene.spawn,32,options);
  assert.equal(view.actorBudget.culled,0);
  assert.equal(details.get('p1').screen,undefined);
});

function simulation(count=20) {
  const {scene,options}=crowdScene(count);
  const ground=new GroundView({width:800,height:500,x:scene.spawn.x,y:scene.spawn.y});
  const budget=new ActorBudget();
  const view={scene,ground,qualityLevel:2,width:800,height:500,screenPoint:ground.screenPoint.bind(ground),
    hitFlashes:{flashes:new Map()},worldRenderer:{actorBounds:{radius:10,maxY:40},poseBudget:2}};
  for(const p of options.remotes) Object.assign(p,{x:650,y:200});
  options.worldOverlay={};
  const draw=t=>budget.update(view,scene.spawn,t,options);
  return {budget,view,options,draw};
}

test('background pose quota favors older samples while critical actions and positions stay current',()=>{
  const {budget,view,options,draw}=simulation(15);
  const actors=draw(0);
  assert.equal(budget.updated,15);
  options.worldOverlay.selectedTargetId='p1';
  options.remotes[1].hitFlash=1;
  options.criticalActors=new Set(['p3']);
  options.combat={pose:id=>id==='p0'?{target:'p4'}:null};
  view.qualityLevel=1;
  const seen=new Set();
  for (let i=1;i<=5;i++) {
    for (const p of options.remotes) p.x+=1;
    draw(i*10);
    assert.equal(budget.updated,7);
    if (i===1) assert.equal(budget.postponed,8);
    for (let j=0;j<=4;j++) assert.ok(actors.get('p'+j).update);
    for (let j=5;j<15;j++) {
      const state=actors.get('p'+j);
      if (state.update) seen.add(j);
      assert.equal(state.screen.x,730+i);
      assert.equal(state.point.x,650+i);
    }
    options.remotes.reverse();
  }
  assert.equal(seen.size,10);
  draw(151);
  assert.equal(budget.updated,15);
  assert.equal(budget.postponed,0);
  view.scene.actorLod=false;
  draw(152);
  assert.equal(budget.updated,15);
});

test('re-entry, changing model, motion, epoch and missing actors invalidate postponed poses',()=>{
  const {options,view,draw,budget}=simulation();
  const actors=draw(0);
  const p=options.remotes.at(-1), state=actors.get(p.id);
  view.qualityLevel=1;
  draw(1);
  assert.equal(state.pending,true);
  p.x=740;
  draw(2);
  assert.equal(state.visible,false);
  assert.equal(state.pending,false);
  p.x=715;
  draw(3);
  assert.ok(state.visible && state.update);
  options.appearances.get(p.id).model=8;
  draw(4);
  assert.equal(state.update,true);
  p.motion={moving:true};
  draw(5);
  assert.equal(state.update,true);
  options.epoch=41;
  draw(6);
  assert.equal(budget.updated,20);
  view.qualityLevel=0;
  draw(7);
  assert.equal(budget.updated,20);
  options.remotes=[];
  draw(8);
  assert.equal(actors.size,1);
  assert.equal(budget.deferred.length,0);
});
