import test from 'node:test';
import assert from 'node:assert/strict';
import { BattlePresentation } from '../battle-presentation.mjs';

test('group HP loss is separate from a personal hit, never credited to the observer', () => {
  const view=new BattlePresentation();
  const state=(n,id='boss')=>({owner:{id:'me'},vitals:[
    {id:'me',health:{current:90,maximum:100}}, {id,health:{current:n,maximum:1000}},
  ]});
  view.receive(state(1000),[],0);
  view.receive(state(1000),[{kind:3,attacker:'me',target:'boss',a:20,b:980,ms:50}],50);
  assert.equal(view.damage('boss',50).amount,20);
  view.receive(state(760),[],500);
  assert.equal(view.netLoss('boss',500),240);
  assert.equal(view.lastBatch.damage,20);
  assert.equal(view.lastBatch.count,1);
  assert.equal(view.netLoss('boss',951),null);
  view.receive(state(770),[],1000);
  assert.equal(view.netLoss('boss',1000),null);
  view.receive(state(0),[],1100);
  assert.equal(view.netLoss('boss',1100),null);
  view.receive(state(620,'next'),[],1200);
  assert.equal(view.netLoss('next',1200),null);
});

test('normal individual effects do not add a second number', () => {
  const view=new BattlePresentation();
  const state=n=>({owner:{id:'me'},vitals:[{id:'them',health:{current:n,maximum:100}}]});
  view.receive(state(100),[],0);
  view.receive(state(88),[{kind:3,attacker:'me',target:'them',a:12,b:88,ms:50}],50);
  assert.equal(view.netLoss('them',50),null);
  assert.equal(view.damage('them',50).amount,12);
});
