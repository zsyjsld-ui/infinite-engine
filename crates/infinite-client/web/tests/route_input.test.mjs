import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { BattlePanel } from '../battle-panel.mjs';
import { GroundView } from '../ground-view.mjs';

test('page uses owner-relative aim for keyboard, repeats and touch and retires rejected interactions', async t => {
  const element = () => ({ dataset:{}, style:{}, classList:{toggle(){},remove(){}},
    append(){}, insertBefore(){}, addEventListener(){}, querySelector:element });
  const doc = {hidden:false,body:element(),head:element(),getElementById:element,
    createElement:element,querySelector:()=>null,addEventListener(){}};
  for (const [key,value] of Object.entries({document:doc,addEventListener(){}})) {
    const prior = Object.getOwnPropertyDescriptor(globalThis,key);
    Object.defineProperty(globalThis,key,{value,configurable:true});
    t.after(()=>prior ? Object.defineProperty(globalThis,key,prior) : delete globalThis[key]);
  }
  const url = new URL('../app.mjs',import.meta.url);
  const source = readFileSync(url,'utf8').replaceAll('\r','');
  const boot = source.indexOf('try {\n  loader = new StagedResourceLoader(');
  assert(boot>0);
  // Use the actual input wiring with no network or browser boot.
  const hooks = registerHooks({load(u,ctx,next) {
    if (u!==url.href) return next(u,ctx);
    return {format:'module',shortCircuit:true,source:source.slice(0,boot)+
      'export {keyboard,skillPad,smartCursor}; export function inject(p,v,s){battlePanel=p;client=p.client;view=v;lastSample=s;}'};
  }});
  t.after(()=>hooks.deregister());
  const {keyboard,skillPad,smartCursor,inject} = await import(url);
  const sent = [], record = (...args)=>{sent.push(args);return true;};
  let route = false;
  const panel = new BattlePanel({ready:true},()=>false,()=>{},{
    abilities:true,ordnance:true,skillModes:{5:'direction',2:'point'},
    castHandlers:{castDirection:record,castPoint:record},portals:[{id:'gate',x:1350,y:900}],
    onInteract:()=>record('portal')
  },record,()=>route);
  panel.state={owner:{id:'self'},targets:[]};
  panel.componentData.rows=[2,5].map(instance=>({entity:'self',kind:3,instance}));
  const sample={authority:{x:16000,y:14400},epoch:1};
  const view=new GroundView({x:1000,y:900,width:800,height:600});
  inject(panel,view,sample);
  smartCursor.remember(view.screenPoint(1000,800));
  const plan=keyboard.onSkillSlot(4,{smartCast:true});
  assert.deepEqual(sent.pop(),[5,0,-32767]);
  inject(panel,view,{authority:{x:16000,y:11200}});
  plan.repeat();
  assert.deepEqual(sent.pop(),[5,0,32767]);
  inject(panel,view,sample);
  for(const slot of ['4','1']) for(const sign of [-1,1]){
    const evt={pointerId:3,clientX:300,clientY:230,pointerType:'touch'};
    skillPad.pointerDown(slot,evt,0);
    evt.clientX+=sign*55;
    skillPad.pointerMove(evt,60);
    skillPad.pointerUp(evt,100);
    assert.deepEqual(sent.pop(),slot==='4'?[5,sign*32767,0]:[2,16000+sign*1760,14400]);
  }
  const gate={x:1350,y:900},near={authority:{x:1310*16,y:14400},epoch:1};
  assert.equal(panel.pick(gate,[],sample),false);
  assert.equal(panel.tickApproach(near),false);
  route=true;
  assert.equal(panel.pick(gate,[],sample).kind,'portal');
  assert.equal(panel.tickApproach({...near,epoch:2}),false);
  assert.equal(panel.tickApproach(near),false);
  assert.deepEqual(sent,[]);
  const a={...gate,id:'a'},b={...gate,id:'b',approach:{x:1310,y:900},trigger:{x:1300,y:900},triggerRadiusPx:12};
  panel.scene.portals=[a,b];
  assert.equal(panel.pick(gate,[],sample),false);
  panel.scene.resolvePortal=choices=>choices[1];
  panel.navigate=(...params)=>record(...params);
  assert.equal(panel.pick(gate,[],sample).kind,'portal');
  assert.deepEqual(sent.pop(),[{x:1310*16,y:14400},192,{x:1300*16,y:14400}]);
  b.policyClosed=true;
  assert.equal(panel.tickApproach(near),false);
  b.policyClosed=false;
  assert.equal(panel.pick(gate,[],sample).kind,'portal');
  sent.pop();
  assert.equal(panel.tickApproach(near),true);
  assert.equal(panel.tickApproach(near),false);
  assert.deepEqual(sent.pop(),['portal']);
  panel.scene.stalls=[{stallId:'s',...gate}];
  assert.equal(panel.pick({...gate,y:848},[],sample).kind,'stall');
  sent.pop();
  panel.scene.stalls=[];
  assert.equal(panel.tickApproach(near),false);
  assert.deepEqual(sent,[]);
});
