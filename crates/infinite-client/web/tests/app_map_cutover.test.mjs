import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {createHash} from 'node:crypto';
import {registerHooks} from 'node:module';

function map(id, width) {
  const fields = Buffer.alloc(16);
  fields.writeUInt32LE(width); fields.writeUInt32LE(8, 4); fields.writeUInt32LE(128, 8);
  return Buffer.concat([Buffer.from('IPACKMAP-V1:' + id + '\0'), fields]);
}
function welcome(asset, epoch) {
  const b = Buffer.alloc(96);
  b.write('NB01'); b[4] = 128;
  for (const at of [8,16,24,72]) b.writeBigUInt64LE(1n,at);
  b.writeBigUInt64LE(epoch,8); b.writeUInt32LE(50,32); b.writeUInt32LE(16,36);
  createHash('sha256').update(asset).digest().copy(b,40); b.writeUInt32LE(1,84);
  return b;
}
function movementWelcome(asset, epoch) {
  const b = Buffer.alloc(72);
  b.write('NM04'); b[4] = 128;
  for (const at of [8,16,24]) b.writeBigUInt64LE(1n,at);
  b.writeBigUInt64LE(epoch,8); b.writeUInt32LE(50,32); b.writeUInt32LE(16,36);
  createHash('sha256').update(asset).digest().copy(b,40);
  return b;
}
function redirect(mapId, epoch) {
  const endpoint = Buffer.from('ws://localhost/map' + mapId), b = Buffer.alloc(68+endpoint.length);
  b.write('NC01'); b[4]=5; b.writeUInt32LE(mapId,5); b.writeUInt16LE(1,9);
  b.writeBigUInt64LE(epoch,11); b.writeUInt32LE(2,19); b.writeUInt32LE(2,23);
  b.writeBigUInt64LE(10n,27); b[67]=endpoint.length; endpoint.copy(b,68); return b;
}

test('page accepts different destination geometry and restores the ticket issuer map on a fresh session', async t => {
  const a=map('meadow',8), b=map('castle',16), c=map('lobby',12), elements=new Map(), sockets=[], urls=[], frames=[];
  const token=Buffer.alloc(83); token.write('NC01'); token[4]=6; token.writeBigUInt64LE(9n,5); token.writeBigUInt64LE(42n,17);
  const moveToken=Buffer.alloc(32, 7);
  let sessionPayload = {ws:'ws://localhost/home', token:token.toString('base64')};
  const applicationModule='./test-panel.mjs';
  const assets = {
    '/client.wasm': readFileSync(new URL('../../../../target/wasm32-unknown-unknown/release/infinite_client.wasm',import.meta.url)),
    '/scene.json': JSON.stringify({name:'Meadow', mapId:1, mode:'battle', applicationModule}), '/map.bin':a,
    '/maps/2/scene.json': JSON.stringify({name:'Castle', mapId:2, mode:'battle', applicationModule}), '/maps/2/map.bin':b,
    '/maps/3/scene.json': JSON.stringify({name:'Lobby', mapId:3, mode:'movement'}), '/maps/3/map.bin':c,
  };
  const element=id=>{
    if(!elements.has(id))elements.set(id,{style:{},addEventListener(){},replaceChildren(){}});
    return elements.get(id);
  };
  // A runtime's fetch implementation can lazily compile and instantiate
  // its own HTTP parser here. Only count the exact client bytes, and only
  // exempt modules we actually saw compiled for another purpose.
  const unrelated = new WeakSet();
  const wasm = globalThis.WebAssembly;
  let compiled, instances = 0;
  let wall = Date.now();
  t.mock.method(Date, 'now', () => wall);
  const extensions=[];
  const globals={
    onTestPanel:options=>extensions.push(options),
    WebAssembly: {
      async compile(bytes) {
        if (!Buffer.from(bytes).equals(assets['/client.wasm'])) {
          const module = await wasm.compile(bytes);
          unrelated.add(module);
          return module;
        }
        assert.equal(compiled, undefined);
        return compiled = await wasm.compile(bytes);
      },
      async instantiate(module, imports) {
        if (unrelated.has(module)) return wasm.instantiate(module, imports);
        assert.equal(module, compiled);
        instances++;
        return wasm.instantiate(module, imports);
      },
      Instance: class { constructor() { throw new RangeError('synchronous instantiation unavailable'); } },
    },
    fetch:async url=>{
      urls.push(url);
      if (url === '/session') return new Response(JSON.stringify(sessionPayload));
      if (url === '/maps/3/map.bin') {
        wall += 12000;
        sessionPayload = {...sessionPayload,ws:'ws://localhost/new-lobby'};
      }
      assert.ok(Object.hasOwn(assets,url),url);
      return new Response(assets[url]);
    },
    document:{hidden:false,body:{classList:{toggle(){}}},getElementById:element,addEventListener(){}},
    location:{search:''},addEventListener(){},requestAnimationFrame:cb=>frames.push(cb),
    WebSocket:class {constructor(url){this.url=url;this.sent=[];sockets.push(this);} send(p){this.sent.push(p);} close(){}},
  };
  for (const [k,value] of Object.entries(globals)){
    const saved=Object.getOwnPropertyDescriptor(globalThis,k);
    Object.defineProperty(globalThis,k,{value,configurable:true,writable:true});
    t.after(()=>saved?Object.defineProperty(globalThis,k,saved):delete globalThis[k]);
  }
  const mocks={
    './renderer.mjs':'export const prepareScene=async scene=>({scene}); export class SpriteView{cache={maxBytes:1<<26};static prepare(){} switchScene(s,{geometry}){if(geometry.scene!==s)throw Error("wrong scene");this.scene=s}}',
    './battle-panel.mjs':'export class BattlePanel{dispose(){} receive(){} attachExtension(){}}',
    './test-panel.mjs':'export function createApplicationExtension(options){globalThis.onTestPanel(options)}',
  };
  const hooks=registerHooks({resolve(specifier,ctx,next){
    if(ctx.parentURL?.endsWith('/app.mjs')&&Object.hasOwn(mocks,specifier))
      return {url:'data:text/javascript,'+encodeURIComponent(mocks[specifier]),shortCircuit:true};
    return next(specifier,ctx);
  }});
  t.after(()=>hooks.deregister());
  await import('../app.mjs');
  const feed=(ws,data)=>ws.onmessage({data});
  async function nextSocket(n){
    for(let i=0;i<100 && sockets.length<n;i++)await new Promise(resolve=>setImmediate(resolve));
    assert.equal(sockets.length,n,element('error').textContent);
    const ws=sockets[n-1];ws.onopen();return ws;
  }
  const home=await nextSocket(1);feed(home,welcome(a,1n));feed(home,redirect(2,2n));
  const castle=await nextSocket(2);
  assert.equal(castle.url,'ws://localhost/map2');assert.equal(castle.sent[0][4],7);
  assert.equal(element('title').textContent,'无限引擎 · Castle');feed(castle,welcome(b,2n));
  feed(castle,redirect(2,3n));const otherChannel=await nextSocket(3);feed(otherChannel,welcome(b,3n));
  assert.equal(urls.filter(url=>url==='/maps/2/map.bin').length,1);
  // A prepared return to the boot scene can switch within the redirect
  // callback. Reuse code, but never construct the next extension on a hint.
  assert.equal(extensions.length,2);
  assert.equal(extensions[1].hintScene(1),true);
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(extensions.length,2);
  feed(otherChannel,redirect(1,4n));
  assert.equal(element('title').textContent,'无限引擎 · Meadow');
  assert.equal(extensions.length,3);
  assert.notEqual(extensions[0].battlePanel,extensions[2].battlePanel);
  assert.equal(extensions[1].hintScene(1),false);
  const returned=await nextSocket(4);
  feed(returned,welcome(a,4n));
  // Cutover from battle scene (NativeBattleClient) -> pure movement scene (NativeClient) MUST call init_map, not init_battle_map!
  const before = urls.filter(url=>url==='/session').length;
  sessionPayload = {ws:'ws://localhost/lobby', mapId:3, token:moveToken.toString('base64'),ticketTtlMs:10000};
  element('reconnect').onclick();const lobby=await nextSocket(5);
  assert.equal(lobby.url,'ws://localhost/new-lobby');
  assert.equal(urls.filter(url=>url==='/session').length,before+2);
  assert.equal(urls.filter(url=>url==='/maps/3/map.bin').length,1);
  assert.equal(String.fromCharCode(...lobby.sent[0].subarray(0,4)),'NM04');
  assert.equal(element('title').textContent,'无限引擎 · Lobby');
  feed(lobby,movementWelcome(c,5n));
  assert.equal(element('error').textContent,undefined);

  // Restore ticket issuer battle map on fresh session while STILL keeping instances === 1!
  sessionPayload = {ws:'ws://localhost/home', token:token.toString('base64')};
  element('reconnect').onclick();const back=await nextSocket(6);feed(back,welcome(a,6n));
  assert.equal(extensions.length,4);
  assert.equal(element('title').textContent,'无限引擎 · Meadow');
  assert.equal(element('error').textContent,undefined);assert.equal(frames.length,1);
  assert.equal(urls.filter(url=>url==='/client.wasm').length,1);
  assert.equal(instances,1);
});
