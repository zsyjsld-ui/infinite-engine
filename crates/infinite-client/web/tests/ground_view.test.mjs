import {test} from 'node:test';
import assert from 'node:assert/strict';
import {GroundView, viewMove} from '../ground-view.mjs';
import {targetRadius} from '../client.mjs';

test('a miss, an upper floor and an occluder never pick through to an actor',()=>{
  const v=new GroundView({width:800,height:600,x:80,y:150,yaw:25,pitch:30});
  const ground={surface:1,kind:'ground',distance:850};
  const actor={surface:1,kind:'actor',id:4,distance:848};
  const pick=(hits,filter)=>v.pickSurface(400,300,1,()=>hits,filter);
  assert.equal(pick([]),null);
  assert.equal(pick([ground,actor]),null);
  assert.equal(pick([actor,{...ground,surface:2,distance:844}],()=>true),null);
  assert.equal(pick([ground,actor,{kind:'blocker',distance:848}],()=>true),null);
  assert.equal(pick([ground,actor],id=>id===4).elevation,1);
  const p=pick([ground]);
  assert(Math.hypot(p.x-80,p.y-150)<1e-8);
});

test('classic coordinates, cell radius normalization and axis projection',()=>{
  const v = new GroundView({width:1280,height:720,x:120,y:40,zoom:1.5});
  assert.deepEqual(v.screenPoint(124,42), {x:646,y:363});
  assert.deepEqual(v.worldPoint(646,363), {x:124,y:42});
  assert.deepEqual(viewMove(null,23,42), {x:23,y:42});
  assert.deepEqual([undefined,NaN,-1,24,32,64].map(targetRadius), [24,24,0,24,32,32]);
  assert.throws(()=>v.update({width:1,height:1,x:0,y:0,pitch:0}),RangeError);
});

test('all rotated corners stay inside the owner view and ray intersections preserve logical points',()=>{
  for(const [width,height] of [[1280,720],[390,844],[844,390]]) {
    for(let yaw=0;yaw<360;yaw+=45) for(const pitch of [5,15,30,45,60,90]) {
      const v=new GroundView({width,height,x:580,y:1100,ownerX:500,ownerY:900,yaw,pitch,
        zoom:width/870,margin:32,pixelsPerUnit:30.4});
      for(const sx of [0,width]) for(const sy of [0,height]) {
        const p=v.worldPoint(sx,sy);
        assert(Math.abs(p.x-500)<=992.00001 && Math.abs(p.y-900)<=736.00001);
        const at=v.screenPoint(p.x,p.y);
        assert(Math.hypot(at.x-sx,at.y-sy)<1e-7);
        const ray=v.ray(sx,sy),o=ray.origin,d=ray.direction,h=1.25,t=(h-o.y)/d.y;
        const hit=v.worldPoint(sx,sy,h),pos=v.scenePoint(hit.x,hit.y,h);
        assert(Math.hypot(pos.x-o.x-t*d.x,pos.z-o.z-t*d.z)<1e-7);
      }
      const dir=viewMove(v,0,-1);
      const {a,b,c,d}=v.matrix;
      assert(Math.abs(a*dir.x+c*dir.y)<2*v.effectiveZoom*2);
      assert(b*dir.x+d*dir.y<0 && Math.hypot(dir.x,dir.y)<=32767);
    }
  }
});
