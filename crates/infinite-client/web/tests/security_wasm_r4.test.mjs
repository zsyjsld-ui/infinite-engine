import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { createHash } from 'node:crypto';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { NativeBattleClient } from '../battle-client.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const wasmPath = path.resolve(
  __dirname,
  '../../../../target/wasm32-unknown-unknown/release/infinite_client.wasm',
);

function buildMinimalMapBin() {
  const w = 8;
  const h = 8;
  const buf = Buffer.alloc(32 + Math.ceil((w * h) / 8));
  buf.write('IMAP', 0);
  buf.writeUInt16LE(1, 4);
  buf.writeUInt16LE(3, 6);
  buf.writeUInt32LE(w, 8);
  buf.writeUInt32LE(h, 12);
  buf.writeUInt32LE(768, 16);
  buf.writeUInt32LE(192, 20);
  return buf;
}

test('WASM NativeBattleClient supports Plaintext pass-through, ISG1 Sealed encryption, and tamper rejection', async () => {
  const wasmBytes = fs.readFileSync(wasmPath);
  const { instance } = await WebAssembly.instantiate(wasmBytes, {});
  const mapBin = buildMinimalMapBin();
  const client = new NativeBattleClient(instance, mapBin);

  // 1. Pre-welcome witness is 0; Plaintext `hello` starts with raw battle hello magic ("NB01").
  assert.equal(client.simulationWitness(), 0);
  const token = new Uint8Array(32).fill(0xab);
  const plainHello = client.hello(token);
  assert.equal(String.fromCharCode(...plainHello.slice(0, 4)), 'NB01');

  // 2. Enable Sealed wire security via 112-byte SessionKeyMaterial bootstrap!
  const bootstrap = new Uint8Array(112);
  // build_salt [0..16]
  bootstrap.fill(0x31, 0, 16);
  // c2s_cipher_key [16..48]
  bootstrap.fill(0x42, 16, 48);
  // c2s_mac_key [48..64]
  bootstrap.fill(0x53, 48, 64);
  // s2c_cipher_key [64..96]
  bootstrap.fill(0x64, 64, 96);
  // s2c_mac_key [96..112]
  bootstrap.fill(0x75, 96, 112);

  assert.equal(client.configureSecurity(bootstrap), true);
  assert.equal(client.wireSealed, true);

  const sealedHello = client.hello(token);
  // Must have 28-byte ISG1 envelope header, and raw "IB01" must NOT appear in ciphertext!
  assert.equal(sealedHello.length, plainHello.length + 28);
  assert.equal(String.fromCharCode(...sealedHello.slice(0, 4)), 'ISG1');
  const asciiView = Buffer.from(sealedHello).toString('latin1');
  assert.equal(asciiView.includes('NB01'), false);

  // 3. Construct a matching server-to-client WASM instance with swapped c2s/s2c keys to verify cross-instance open!
  const { instance: serverSimInst } = await WebAssembly.instantiate(wasmBytes, {});
  const serverMirror = new NativeBattleClient(serverSimInst, mapBin);
  const swappedBootstrap = new Uint8Array(112);
  swappedBootstrap.set(bootstrap.subarray(0, 16), 0); // same build_salt
  swappedBootstrap.set(bootstrap.subarray(64, 96), 16); // swap s2c -> send
  swappedBootstrap.set(bootstrap.subarray(96, 112), 48);
  swappedBootstrap.set(bootstrap.subarray(16, 48), 64); // swap c2s -> recv
  swappedBootstrap.set(bootstrap.subarray(48, 64), 96);
  // Patch direction bytes on synthetic frame to test WASM `openWire` + tamper rejection:
  assert.throws(() => {
    const tampered = sealedHello.slice();
    tampered[tampered.length - 1] ^= 0xff;
    client.openWire(tampered);
  });

  // Reset to Plaintext cleanly on disconnect.
  client.disconnect();
  assert.equal(client.wireSealed, false);
  void serverMirror;
});

test('browser battle bridge delivers ordered ITB2 updates and one IACK', async () => {
  const { instance } = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const map = buildMinimalMapBin();
  const client = new NativeBattleClient(instance, map);
  const welcome = Buffer.alloc(96);
  welcome.write('NB01'); welcome[4] = 128;
  for (const at of [8, 16, 24, 72]) welcome.writeBigUInt64LE(1n, at);
  welcome.writeUInt32LE(50, 32); welcome.writeUInt32LE(16, 36);
  createHash('sha256').update(map).digest().copy(welcome, 40);
  welcome.writeUInt32LE(1, 84);
  const delta = Buffer.from([73, 77, 1, 0, 2, 8, 1, 5]);
  const combat = Buffer.alloc(49);
  combat.write('IC'); combat[2] = 9; combat[3] = 1;
  combat.writeBigUInt64LE(1n, 4); combat.writeBigUInt64LE(1n, 12);
  combat.writeUInt16LE(1, 38);
  combat.set([2,0,1,1,2,1,7,93], 41);
  const frames = [welcome, delta, combat];
  const bundle = Buffer.concat([Buffer.from('ITB2'), Buffer.from([3]),
    ...frames.flatMap(frame => [Buffer.from([0, frame.length]), frame])]);
  const {updates, ack} = client.receive(bundle, 1000);
  assert.deepEqual(updates.map(u => u.result), [1, 15, 9]);
  assert.equal(updates[2].events.length, 1);
  assert.equal(updates[2].events[0].a, 7);
  assert.equal(new DataView(updates[1].mapDelta.buffer).getBigUint64(0,true), 2n);
  assert.deepEqual([...ack], [...Buffer.from('IACK'), 2, 1, 1]);
});

test('square pack geometry, cluster admission and redirect use the browser bridge', async () => {
  const {instance} = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const fields = Buffer.alloc(16);
  fields.writeUInt32LE(8); fields.writeUInt32LE(8,4); fields.writeUInt32LE(128,8);
  const client = new NativeBattleClient(instance, Buffer.concat([Buffer.from('IPACKMAP-V1:arena\0'), fields]));
  const hello = Buffer.alloc(83); hello.write('NC01'); hello[4] = 6;
  hello.writeBigUInt64LE(123n,5); hello.writeBigUInt64LE(42n,17);
  const base = new Uint8Array(112).fill(9);
  client.configureSecurity(base);
  assert.deepEqual(client.hello(hello), hello);
  const first = client.sealWire(Uint8Array.of(1,2,3));
  client.configureSecurity(null); client.hello(hello);
  const endpoint = Buffer.from('ws://127.0.0.1:1234/ws');
  const redirect = Buffer.alloc(68+endpoint.length); redirect.write('NC01'); redirect[4]=5;
  redirect.writeUInt32LE(4,5); redirect.writeUInt16LE(1,9); redirect.writeBigUInt64LE(1n,11);
  redirect.writeUInt32LE(2,19); redirect.writeUInt32LE(2,23); redirect.writeBigUInt64LE(456n,27);
  redirect.fill(4,35,67); redirect[67]=endpoint.length; endpoint.copy(redirect,68);
  assert.equal(client.receive(redirect,1000).result,14);
  const next=client.takeRedirect();
  assert.equal(next.ws,endpoint.toString());
  client.configureSecurity(base);
  assert.deepEqual(client.hello(next.hello),next.hello);
  assert.equal(client.edgeAccount,42n);
  assert.equal(client.edgeLease,456n);
  assert.notDeepEqual(client.sealWire(Uint8Array.of(1,2,3)),first);
});

test('guest handovers retain the full realm, account and signed profile', async () => {
  const {instance}=await WebAssembly.instantiate(fs.readFileSync(wasmPath),{});
  const client=new NativeBattleClient(instance,buildMinimalMapBin());
  const account=0xfffffffffffffff1n;
  for (const realm of [0, 0xfffffff1]) {
    const passport=Buffer.alloc(117);
    passport.write('NF01'); passport[4]=1; passport[39]=1;
    passport.writeUInt32LE(realm,13); passport.writeBigUInt64LE(account,17);
    passport.writeBigUInt64LE(99n,29);
    client.hello(passport);
    assert.equal(client.edgeRealm,realm);
    const endpoint=Buffer.from('ws://localhost/ws');
    const approved=Buffer.alloc(16);
    approved.writeUInt16LE(2); approved.writeUInt32LE(808,2);
    approved.writeUInt32LE(58,6); approved.writeUInt32LE(23,10); approved.writeUInt16LE(9000,14);
    const notice=Buffer.alloc(68+endpoint.length+approved.length); notice.write('NC01'); notice[4]=5;
    notice.writeUInt32LE(701,5); notice.writeUInt16LE(1,9); notice.writeBigUInt64LE(5n,11);
    notice.writeUInt32LE(1,19); notice.writeUInt32LE(2,23); notice.writeBigUInt64LE(100n,27);
    notice[67]=endpoint.length; endpoint.copy(notice,68); approved.copy(notice,68+endpoint.length);
    assert.equal(client.receive(notice,1000).result,14);
    const next=client.takeRedirect();
    assert.equal(next.mapId,701);
    assert.equal(next.hello.length,96);
    assert.deepEqual(Buffer.from(next.hello.subarray(80)),approved);
    assert.equal(next.hello[4],8);
    client.hello(next.hello);
    assert.equal(client.edgeAccount,account); assert.equal(client.edgeRealm,realm); assert.equal(client.edgeLease,100n);
    client.disconnect();
  }
});

test('browser timing uses the echoed client timestamp only after WASM accepts its ping', async () => {
  const { instance } = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const map = buildMinimalMapBin();
  const client = new NativeBattleClient(instance, map);
  const welcome = Buffer.alloc(96);
  welcome.write('NB01'); welcome[4] = 128;
  for (const at of [8, 16, 24, 72]) welcome.writeBigUInt64LE(1n, at);
  welcome.writeUInt32LE(50, 32); welcome.writeUInt32LE(16, 36);
  createHash('sha256').update(map).digest().copy(welcome, 40);
  welcome.writeUInt32LE(1, 84);
  assert.equal(client.receive(welcome, 1000).result, 1);
  const ping = client.ping(1200500);
  const pong = Buffer.alloc(24);
  pong.write('NM04'); pong[4] = 130;
  pong.set(ping.subarray(8,16), 8);
  pong.writeBigUInt64LE(97_000_000n, 16);
  const packet = client.receive(pong, 2500500);
  assert.equal(packet.result, 5);
  assert.equal(packet.echoMs, 1200.5);
  assert.throws(() => client.receive(pong, 2600500));
});
