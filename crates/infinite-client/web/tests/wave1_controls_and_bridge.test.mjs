import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { createHash } from 'node:crypto';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  NativeBattleClient,
  applyMapDeltaToScene,
} from '../battle-client.mjs';
import {
  BattlePanel,
  arbitratePrimaryOrder,
} from '../battle-panel.mjs';
import {
  PointerGestureController,
  ClassicKeyboardController,
  SmartCastCursor,
  WorldPrimaryHold,
  VirtualJoystick,
  MobileSkillPad,
} from '../touch-input.mjs';
import { Histogram, PerformanceWindow } from '../performance-window.mjs';
import { BoundedTextureCache } from '../texture-cache.mjs';
import { SpriteView } from '../renderer.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const wasmPath = path.resolve(
  __dirname,
  '../../../../target/wasm32-unknown-unknown/release/infinite_client.wasm',
);

function buildMapBin(w = 8, h = 8) {
  const buf = Buffer.alloc(32 + Math.ceil((w * h) / 8));
  buf.write('IMAP', 0);
  buf.writeUInt16LE(1, 4);
  buf.writeUInt16LE(3, 6);
  buf.writeUInt32LE(w, 8);
  buf.writeUInt32LE(h, 12);
  buf.writeUInt32LE(w * 96, 16);
  buf.writeUInt32LE(h * 24, 20);
  return buf;
}

function buildWelcome(mapBuf, epoch = 1n) {
  const b = Buffer.alloc(96);
  b.write('NB01');
  b[4] = 128;
  for (const at of [8, 16, 24, 72]) b.writeBigUInt64LE(1n, at);
  b.writeBigUInt64LE(epoch, 8);
  b.writeUInt32LE(50, 32);
  b.writeUInt32LE(16, 36);
  createHash('sha256').update(mapBuf).digest().copy(b, 40);
  b.writeUInt32LE(1, 84);
  return b;
}

test('WASM advertises packing on edge Welcome only, bound to the current epoch and stream', async () => {
  const { instance } = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const map = buildMapBin();
  const client = new NativeBattleClient(instance, map);
  const ticket = Buffer.alloc(83);
  ticket.write('NC01'); ticket[4] = 6;
  ticket.writeBigUInt64LE(111n, 5); ticket.writeBigUInt64LE(42n, 17);
  for (const epoch of [1n, 0xfffffffffffe0001n]) {
    client.hello(ticket);
    const welcome = buildWelcome(map, epoch);
    welcome.writeBigUInt64LE(33n, 72);
    const { ack, ackUnreliable } = client.receive(welcome, 1000);
    assert.equal(ackUnreliable, false);
    const expected = Buffer.alloc(22);
    expected.write('IACK'); expected[4] = 32; expected[5] = 2;
    expected.writeBigUInt64LE(epoch, 6); expected.writeBigUInt64LE(33n, 14);
    assert.deepEqual(Buffer.from(ack), expected);
    client.disconnect();
  }
  client.hello(new Uint8Array(32));
  assert.equal(client.receive(buildWelcome(map), 2000).ack, null);
});

test('WASM receives a packed ITB2 combat subframe and acknowledges the original sequence', async () => {
  const { instance } = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const map = buildMapBin();
  const client = new NativeBattleClient(instance, map);
  client.receive(buildWelcome(map), 1000);
  const hit = [2, 0, 1, 1, 2, 1, 7, 93];
  // One common-HP byte, then twenty IC v9 events. Seed two hits literally
  // and reproduce the next 144 bytes in two runs with stride eight.
  const wire = Uint8Array.of(...Buffer.from('ITB2'), 0x81, 1,
    0x82, 9, 1, 1, 1, 0, 0, 0, 20, 0, 0xa1, 1, 22, 0,
    16, 0, ...hit, ...hit, 0xff, 8, 0x81, 8);
  const { updates, ack } = client.receive(wire, 1100);
  assert.equal(updates.length, 1);
  assert.equal(updates[0].events.length, 20);
  assert.ok(updates[0].events.every(e => e.a === 7));
  assert.deepEqual([...ack], [...Buffer.from('IACK'), 2, 1, 1]);
});

test('WASM restores v2 hit records in order with one combat receipt', async () => {
  const { instance } = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const map = buildMapBin();
  const client = new NativeBattleClient(instance, map);
  const welcome = buildWelcome(map);
  welcome.writeBigUInt64LE(5n, 72);
  client.receive(welcome, 1000);
  // Same wire vector as the Rust edge test. The target is the next entity.
  const body = [0];
  const damage = [];
  for (let i = 0; i < 20; i++) {
    const amount = (i * 13) % 53 + 1;
    damage.push(amount);
    body.push(...(i === 0 ? [0x8a, 0] : [0x8e]), (i * 47) % 113, amount, 100 - amount);
  }
  const wire = Uint8Array.of(...Buffer.from('ITB2'), 0x81, 5,
    0x82, 9, 1, 1, 1, 0, 0, 0, 20, 0, 0x8e, 1, 82, 0x40, ...body);
  const { updates, ack } = client.receive(wire, 1100);
  assert.deepEqual(updates[0].events.map(e => e.a), damage);
  assert.deepEqual([...ack], [...Buffer.from('IACK'), 2, 5, 1]);
});

test('WASM goal selection follows a single passage closing and reopening at a block seam', async () => {
  const { instance } = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const map = buildMapBin(96, 64);
  map.writeUInt32LE(768, 16);
  map.writeUInt32LE(192, 20);
  // A solid column except for (32, 0). The owner and goal are on opposite sides.
  for (let y = 1; y < 64; y++) map[32 + (y * 96 + 32) / 8] |= 1;
  const client = new NativeBattleClient(instance, map);
  client.receive(buildWelcome(map), 1000);
  const owner = Buffer.alloc(48 + 116);
  owner.write('NB01');
  owner[4] = 129;
  owner.writeUInt32LE(116, 44);
  const movement = owner.subarray(48);
  movement.write('NM04');
  movement[4] = 129;
  movement.writeBigUInt64LE(1n, 8);
  movement.writeBigUInt64LE(1n, 16);
  movement.writeInt32LE(8 * 768, 48);
  movement.writeUInt16LE(120, 56);
  client.receive(owner, 1100);
  const goal = { x: 88 * 768, y: 0 };
  assert.deepEqual(client.selectGoal(goal, 24), goal);
  // IM v1, epoch, width, count, (linear index << 1) | blocked.
  client.receive(Uint8Array.of(73, 77, 1, 0, 2, 96, 1, 65), 1200);
  assert.equal(client.selectGoal(goal, 24), null);
  const shore = client.selectGoal(goal, 24, true);
  assert.ok(shore && shore.x < 32 * 768);
  client.receive(Uint8Array.of(73, 77, 1, 0, 3, 96, 1, 64), 1300);
  assert.deepEqual(client.selectGoal(goal, 24), goal);
  // A cell can appear more than once. The JS scene and Rust prediction must
  // both keep the final value, including across chunks of the same epoch.
  const scene = { gridWidth: 96, navigation: { blocked: new Uint8Array(96 * 64) } };
  for (const [i, edits] of [[65, 7, 64], [64, 6, 65], [64]].entries()) {
    const delta = Uint8Array.of(73, 77, 1, 0, 4, 96, edits.length, ...edits);
    const update = client.receive(delta, 1400 + i * 100);
    applyMapDeltaToScene(scene, update.mapDelta);
    assert.equal(scene.navigation.blocked[32], i === 1 ? 1 : 0);
    assert.deepEqual(client.selectGoal(goal, 24), i === 1 ? null : goal);
  }
});

function makeDomNode(tag = 'div') {
  const node = {
    tagName: tag.toUpperCase(),
    id: '',
    className: '',
    style: {},
    dataset: {},
    hidden: false,
    disabled: false,
    textContent: '',
    children: [],
    classList: {
      set: new Set(),
      toggle(cls, force) {
        const on = force === undefined ? !this.set.has(cls) : Boolean(force);
        if (on) this.set.add(cls);
        else this.set.delete(cls);
      },
      contains(cls) {
        return this.set.has(cls);
      },
    },
    append(...els) {
      this.children.push(...els);
    },
    insertBefore(el) {
      this.children.push(el);
    },
    remove() {},
    querySelector(sel) {
      if (sel.includes(' ')) {
        const idx = sel.indexOf(' ');
        const first = sel.slice(0, idx).trim();
        const rest = sel.slice(idx + 1).trim();
        for (const c of this.children) {
          if (matchesSelector(c, first)) {
            const sub = c.querySelector(rest);
            if (sub) return sub;
          }
          const nested = c.querySelector?.(sel);
          if (nested) return nested;
        }
        return null;
      }
      for (const c of this.children) {
        if (matchesSelector(c, sel)) return c;
        const found = c.querySelector?.(sel);
        if (found) return found;
      }
      return null;
    },
    querySelectorAll(sel) {
      const out = [];
      for (const c of this.children) {
        if (matchesSelector(c, sel)) out.push(c);
        if (c.querySelectorAll) out.push(...c.querySelectorAll(sel));
      }
      return out;
    },
  };
  Object.defineProperty(node, 'innerHTML', {
    get() {
      return '';
    },
    set(html) {
      this.children.length = 0;
      const re = /<(h2|small|div|button|p|i|span|b)(?:\s+class="([^"]*)")?[^>]*>([^<]*)/g;
      let m;
      while ((m = re.exec(html)) !== null) {
        const child = makeDomNode(m[1]);
        child.className = m[2] ?? '';
        child.textContent = m[3] ?? '';
        if (m[1] === 'div' && m[2] === 'battle-progress') {
          child.append(makeDomNode('i'));
        }
        this.children.push(child);
      }
    },
  });
  return node;
}

function matchesSelector(el, sel) {
  if (!el) return false;
  const attrMatch = /^([a-z0-9]+)?\[data-([a-z-]+)(?:="([^"]*)")?\]$/i.exec(sel);
  if (attrMatch) {
    const [, tag, key, val] = attrMatch;
    if (tag && el.tagName.toLowerCase() !== tag.toLowerCase()) return false;
    const camel = key.replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
    if (!(camel in el.dataset)) return false;
    return val === undefined ? true : String(el.dataset[camel]) === val;
  }
  if (sel.startsWith('.')) {
    const cls = sel.slice(1);
    return el.className.split(/\s+/).includes(cls);
  }
  if (sel.includes(' ')) {
    const parts = sel.split(/\s+/);
    if (parts.length === 2 && matchesSelector(el, parts[0])) {
      return Boolean(el.querySelector(parts[1]));
    }
  }
  return el.tagName.toLowerCase() === sel.toLowerCase();
}

test('single-frame IM\\x01 and NC01 bridge via output_len(), applyMapDeltaToScene syncs blocked, and resetMap reuses single WASM instance', async () => {
  const wasmBytes = fs.readFileSync(wasmPath);
  const { instance } = await WebAssembly.instantiate(wasmBytes, {});
  const map8 = buildMapBin(8, 8);
  const client = new NativeBattleClient(instance, map8);

  const edgeHello = Buffer.alloc(83);
  edgeHello.write('NC01');
  edgeHello[4] = 6;
  edgeHello.writeBigUInt64LE(123n, 5);
  edgeHello.writeBigUInt64LE(42n, 17);
  client.hello(edgeHello);

  const blocked = new Array(64).fill(0);
  blocked[1 * 8 + 1] = 1;
  const scene = {
    gridWidth: 8,
    gridHeight: 8,
    navigation: { blocked },
  };

  // 1. Welcome snapshots baseline blocked cells
  const wRes = client.receive(buildWelcome(map8, 1n), 1000);
  assert.equal(wRes.result, 1);
  applyMapDeltaToScene(scene, null, true);

  // 2. Standalone (non-ITB2) IM\x01 frame decodes mapDelta via output_len() and mutates scene.navigation.blocked live!
  // IM\x01\0 format: ['I','M', 1, 0, epoch=2, width=8, count=1, packed=(13<<1)|1=27 -> col=5,row=1,blocked=true]
  const standaloneDelta = Buffer.from([73, 77, 1, 0, 2, 8, 1, 27]);
  const dRes = client.receive(standaloneDelta, 1050);
  assert.equal(dRes.result, 15);
  assert.ok(dRes.mapDelta instanceof Uint8Array && dRes.mapDelta.byteLength >= 12);
  const applied = applyMapDeltaToScene(scene, dRes.mapDelta, false);
  assert.equal(applied.geometryEpoch, 2n);
  assert.equal(scene.navigation.blocked[1 * 8 + 5], 1);

  // Baseline reset on reconnect / new Welcome restores original blocked cells
  applyMapDeltaToScene(scene, null, true);
  assert.equal(scene.navigation.blocked[1 * 8 + 5], 0);
  assert.equal(scene.navigation.blocked[1 * 8 + 1], 1);

  // 3. Standalone (non-ITB2) NC01 redirect populates inline raw `redirect` bytes (matching ITB2) AND takeRedirect()!
  const endpoint = Buffer.from('ws://127.0.0.1:9100/map2');
  const redirect = Buffer.alloc(68 + endpoint.length);
  redirect.write('NC01');
  redirect[4] = 5;
  redirect.writeUInt32LE(2, 5);
  redirect.writeUInt16LE(1, 9);
  redirect.writeBigUInt64LE(9n, 11);
  redirect.writeUInt32LE(2, 19);
  redirect.writeUInt32LE(2, 23);
  redirect.writeBigUInt64LE(777n, 27);
  redirect[67] = endpoint.length;
  endpoint.copy(redirect, 68);

  const rRes = client.receive(redirect, 1100);
  assert.equal(rRes.result, 14);
  assert.ok(rRes.redirect instanceof Uint8Array && rRes.redirect.byteLength >= 68);
  const nextHop = client.takeRedirect();
  assert.equal(nextHop?.ws, 'ws://127.0.0.1:9100/map2');

  // 4. resetMap re-initializes the SAME WebAssembly.Instance to 16x16 map without re-instantiating WASM
  const map16 = buildMapBin(16, 16);
  client.configureSecurity(new Uint8Array(112).fill(0x22));
  assert.equal(client.wireSealed, true);
  client.resetMap(map16);
  assert.equal(client.wireSealed, false);
  const wRes16 = client.receive(buildWelcome(map16, 2n), 2000);
  assert.equal(wRes16.result, 1);
});

function buildOwnerState(epoch = 1n, tick = 1n) {
  const inner = Buffer.alloc(116);
  inner.write('NM04', 0);
  inner[4] = 129;
  inner.writeBigUInt64LE(epoch, 8);
  inner.writeBigUInt64LE(tick, 16);
  inner.writeUInt32LE(768, 48);
  inner.writeUInt32LE(192, 52);
  inner.writeUInt16LE(3200, 56);
  inner.writeBigUInt64LE(tick * 50_000n, 76);
  inner.writeUInt32LE(100, 112);

  const outer = Buffer.alloc(48 + 116);
  outer.write('NB01', 0);
  outer[4] = 129;
  outer.writeUInt32LE(116, 44);
  inner.copy(outer, 48);
  return outer;
}

function buildAppReply(epoch, seq, status = 0) {
  const b = Buffer.alloc(32);
  b.write('NA01', 0);
  b[4] = 129;
  b.writeBigUInt64LE(epoch, 8);
  b.writeBigUInt64LE(seq, 16);
  b.writeUInt16LE(status, 24);
  return b;
}

test('NativeBattleClient queues concurrent sendApplication requests (multi-drop pickups) in FIFO order without dropping', async () => {
  const { instance } = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const map8 = buildMapBin(8, 8);
  const client = new NativeBattleClient(instance, map8);
  assert.equal(client.receive(buildWelcome(map8, 1n), 1000).result, 1);
  assert.equal(client.receive(buildOwnerState(1n, 1n), 50_000).result, 2);
  assert.equal(client.ready, true);

  const sentWire = [];
  const mockSocket = {
    readyState: 1,
    bufferedAmount: 0,
    send(pkt) {
      sentWire.push(new Uint8Array(pkt));
    },
    close() {},
  };

  // Drop #101 dispatches immediately (seq=1); drops #102 and #103 queue instead of being dropped!
  assert.ok(client.sendApplication(mockSocket, 7, 101, 1_100_000) > 0);
  assert.equal(client.applicationPending, true);
  assert.equal(sentWire.length, 1);

  assert.equal(client.sendApplication(mockSocket, 7, 102, 1_110_000), 1);
  assert.equal(client.sendApplication(mockSocket, 7, 102, 1_115_000), 1); // Duplicate dropId 102 deduplicated!
  assert.equal(client.sendApplication(mockSocket, 7, 103, 1_120_000), 1);
  assert.deepEqual(client.applicationQueue.map(q => q.argument), [102, 103]);

  // Real WASM NA01 reply for seq=1 clears applicationPending -> flushApplicationQueue emits #102 (seq=2)!
  const rep1 = client.receive(buildAppReply(1n, 1n, 0), 1_150_000);
  assert.equal(rep1.result, 12);
  assert.equal(rep1.application.sequence, 1n);
  assert.equal(client.applicationPending, false);
  assert.ok(client.flushApplicationQueue(mockSocket, 1_200_000) > 0);
  assert.equal(sentWire.length, 2);
  assert.equal(client.applicationPending, true);
  assert.deepEqual(client.applicationQueue.map(q => q.argument), [103]);

  // Real WASM NA01 reply for seq=2 clears applicationPending -> flushApplicationQueue emits #103 (seq=3)!
  const rep2 = client.receive(buildAppReply(1n, 2n, 0), 1_250_000);
  assert.equal(rep2.result, 12);
  assert.equal(rep2.application.sequence, 2n);
  assert.ok(client.flushApplicationQueue(mockSocket, 1_300_000) > 0);
  assert.equal(sentWire.length, 3);
  assert.equal(client.applicationQueue.length, 0);
  // Verify wire packet #3 carries sequence=3 and argument=103!
  const dv3 = new DataView(sentWire[2].buffer, sentWire[2].byteOffset, sentWire[2].byteLength);
  assert.equal(dv3.getBigUint64(16, true), 3n);
  assert.equal(dv3.getUint32(28, true), 103);
});

test('bundled reconnect resets ordered input and receipt watermarks before the first state', async () => {
  const {instance} = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const map = buildMapBin();
  const client = new NativeBattleClient(instance, map);
  client.receive(buildWelcome(map), 1000);
  client.receive(buildOwnerState(), 50_000);
  client.seq = client.lastOrderedSeq = client.lastMovementSeq = client.lastAckedServerSeq = 45n;
  client.disconnect();
  const welcome = buildWelcome(map, 2n);
  const owner = buildOwnerState(2n);
  const bundle = Buffer.concat([Buffer.from('ITB2'), Buffer.from([2, 0, welcome.length]),
    welcome, Buffer.from([0, (owner.length & 127) | 128, owner.length >> 7]), owner]);
  client.receive(bundle, 60_000);
  assert.equal(client.ready, true);
  assert.deepEqual([client.seq,client.lastOrderedSeq,client.lastMovementSeq,client.lastAckedServerSeq],
    [0n,0n,0n,0n]);
});

test('delayed geometry cannot roll back newer obstacles or suppress same-version chunks', async () => {
  const {instance} = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const map = buildMapBin();
  const client = new NativeBattleClient(instance, map);
  const scene = { gridWidth: 8, gridHeight: 8, navigation: {blocked: new Uint8Array(64)} };
  const delta = (version, cell) => Buffer.from([73,77,1,0,version,8,1,cell]);
  client.receive(buildWelcome(map), 1000);
  const earlier = client.receive(delta(2, 26), 1100).mapDelta;
  for (const cell of [27,29]) {
    applyMapDeltaToScene(scene, client.receive(delta(3, cell), 1200).mapDelta);
  }
  const late = client.receive(delta(2, 26), 1300);
  applyMapDeltaToScene(scene, late.mapDelta);
  applyMapDeltaToScene(scene, earlier);
  assert.equal(scene.navigation.geometryEpoch, 3n);
  assert.deepEqual([...scene.navigation.blocked.slice(13,15)], [1,1]);
  client.disconnect();
  client.receive(buildWelcome(map, 2n), 1400);
  applyMapDeltaToScene(scene, null, true);
  applyMapDeltaToScene(scene, client.receive(delta(2, 27), 1500).mapDelta);
  assert.equal(scene.navigation.geometryEpoch, 2n);
  assert.equal(scene.navigation.blocked[13], 1);
});

test('stale redirect cannot detach a replacement session after a regular reconnect', async () => {
  const {instance} = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const map = buildMapBin();
  const client = new NativeBattleClient(instance, map);
  const ticket = Buffer.alloc(83);
  ticket.write('NC01'); ticket[4] = 6;
  ticket.writeBigUInt64LE(123n, 5);
  ticket.writeBigUInt64LE(42n, 17);
  client.hello(ticket);
  client.receive(buildWelcome(map), 1000);
  const redirect = Buffer.alloc(68);
  redirect.write('NC01'); redirect[4] = 5;
  redirect.writeUInt32LE(2, 5); redirect.writeUInt16LE(1, 9);
  redirect.writeBigUInt64LE(9n, 11); redirect.writeUInt32LE(2, 19);
  redirect.writeUInt32LE(2, 23); redirect.writeBigUInt64LE(777n, 27);
  client.receive(redirect, 1100);
  client.disconnect();
  client.hello(ticket);
  client.receive(buildWelcome(map, 2n), 1200);
  assert.equal(client.takeRedirect(), null);
  client.receive(buildOwnerState(2n), 60_000);
  assert.equal(client.ready, true);
});

test('empty redirect polls preserve unread combat events and their acknowledgement', async () => {
  const {instance} = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const client = new NativeBattleClient(instance, buildMapBin());
  client.receive(buildWelcome(buildMapBin()), 1000);
  const combat = Buffer.alloc(49);
  combat.write('IC'); combat[2] = 9; combat[3] = 1;
  combat.writeBigUInt64LE(1n, 4); combat.writeBigUInt64LE(1n, 12);
  combat.writeUInt16LE(1, 38);
  combat.set([2,0,1,1,2,1,7,93], 41);
  client.load(combat);
  const api = instance.exports;
  assert.equal(api.receive_frame(combat.length, 2000n), 9);
  assert.equal(api.take_edge_redirect(1n, 2n), 0);
  assert.equal(api.prepare_seamless_handover(), 0);
  assert.equal(api.make_combat_ack(), 20);
  const events = client.output(api.drain_battle_events());
  assert.equal(new DataView(events.buffer).getUint32(4, true), 1);
});

for (const bundled of [false, true]) {
  test(`${bundled ? 'bundled' : 'single'} delta before first owner state cannot mark a reconnect ready`, async () => {
    const {instance} = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
    const map = buildMapBin();
    const client = new NativeBattleClient(instance, map);
    client.receive(buildWelcome(map), 1000);
    client.receive(buildOwnerState(), 50_000);
    client.disconnect();
    client.receive(buildWelcome(map, 2n), 60_000);
    // A compact delta for tick 2 arrives before the base state for tick 1.
    const inner = Buffer.from([78,77,48,52,133,0,4,0,2,1,1,116,16,0,0,0,2]);
    const header = buildOwnerState(2n).subarray(0,48);
    header.writeUInt32LE(inner.length, 44);
    const frame = Buffer.concat([header, inner]);
    const record = Buffer.concat([Buffer.from([0,frame.length]), frame]);
    const packet = bundled ? Buffer.concat([Buffer.from('ITB2'),Buffer.from([2]),record,record]) : frame;
    const ignored = client.receive(packet, 61_000, {isDatagram:true});
    assert.equal(client.ready, false);
    assert.ok(!ignored?.ack);
    const accepted = client.receive(buildOwnerState(2n), 62_000);
    assert.equal(client.ready, true);
    assert.ok(accepted.ack);
    const duplicate = client.receive(buildOwnerState(2n), 63_000, {isDatagram:true});
    assert.equal(duplicate.result, 4);
    assert.ok(duplicate.ack);
    assert.equal(client.ready, true);
  });
}

function applicationFixture(wasm) {
  const map = buildMapBin();
  const client = new NativeBattleClient(new WebAssembly.Instance(wasm, {}), map);
  client.receive(buildWelcome(map), 1000);
  client.receive(buildOwnerState(), 50_000);
  const sent = [];
  const socket = { readyState: 1, bufferedAmount: 0, send: b => sent.push(Buffer.from(b)) };
  return { client, sent, socket };
}

for (const bundled of [false, true]) {
  test(`late ${bundled ? 'bundled' : 'single'} duplicate never releases the next application request`, async () => {
    const { client, sent, socket } = applicationFixture(await WebAssembly.compile(fs.readFileSync(wasmPath)));
    client.sendApplication(socket, 7, 101, 100_000);
    client.sendApplication(socket, 7, 102, 110_000);
    client.sendApplication(socket, 7, 103, 120_000);
    assert.ok(client.retryApplication(socket, 1_150_000) > 0);
    assert.deepEqual(sent[0], sent[1]);
    const first = buildAppReply(1n, 1n);
    assert.equal(client.receive(first, 1_200_000).result, 12);
    assert.ok(client.flushApplicationQueue(socket, 1_210_000) > 0);
    const late = bundled ? Buffer.concat([
      Buffer.from('ITB2'), Buffer.from([2, 0, first.length]), first, Buffer.from([0, first.length]), first,
    ]) : first;
    assert.equal(client.receive(late, 1_220_000).result, 13);
    assert.equal(client.applicationPending, true);
    assert.equal(client.flushApplicationQueue(socket, 1_230_000), 0);
    assert.ok(client.retryApplication(socket, 2_300_000) > 0);
    assert.deepEqual(sent[2], sent[3]);
    assert.equal(client.receive(buildAppReply(1n, 2n), 2_310_000).result, 12);
    assert.ok(client.flushApplicationQueue(socket, 2_320_000) > 0);
    assert.equal(sent[4].readBigUInt64LE(16), 3n);
    assert.equal(sent[4].readUInt32LE(28), 103);
  });
}

test('queued application data is immutable and different extended arguments are preserved', async () => {
  const { client, sent, socket } = applicationFixture(await WebAssembly.compile(fs.readFileSync(wasmPath)));
  client.sendApplication(socket, 7, 101, 100_000);
  const payload = Buffer.from([0, 11, 22, 33]).subarray(1);
  client.sendVariableApplication(socket, 8, payload, 110_000);
  payload.fill(99);
  client.sendApplication(socket, 7, 102, 120_000, 1);
  client.sendApplication(socket, 7, 102, 130_000, 2);
  client.sendApplication(socket, 7, 102, 140_000, 2);
  client.receive(buildAppReply(1n, 1n), 150_000);
  client.flushApplicationQueue(socket, 160_000);
  assert.deepEqual([...sent[1].subarray(32)], [11, 22, 33]);
  assert.deepEqual(client.applicationQueue.map(q => q.extra), [1, 2]);
});

test('BattlePanel coalesces ITB2 receiveBatch, keeps non-combat NPCs & Appearing summons, arbitrates 5-stage primary click, and renders owner HP/damage', t => {
  const prevDoc = Object.getOwnPropertyDescriptor(globalThis, 'document');
  const prevPerf = Object.getOwnPropertyDescriptor(globalThis, 'performance');
  let mockNow = 1000;
  const mockDoc = {
    title: '',
    head: makeDomNode('head'),
    body: makeDomNode('body'),
    createElement: tag => makeDomNode(tag),
    querySelector: () => null,
  };
  Object.defineProperty(globalThis, 'document', { value: mockDoc, configurable: true, writable: true });
  Object.defineProperty(globalThis, 'performance', { value: { now: () => mockNow }, configurable: true, writable: true });
  t.after(() => {
    if (prevDoc) Object.defineProperty(globalThis, 'document', prevDoc);
    else delete globalThis.document;
    if (prevPerf) Object.defineProperty(globalThis, 'performance', prevPerf);
    else delete globalThis.performance;
  });

  const mockComponentData = {
    sampleMs: 1_700_000_000,
    actors: [
      { entity: '1:1', kind: 'player', online: true },
      { entity: '2:1', kind: 'npc', species: 10 }, // Service NPC without health!
      { entity: '3:1', kind: 'summon', phase: 'appearing' }, // 5s Appearing summon!
      { entity: '4:1', kind: 'monster', ordinal: 0 },
      { entity: '5:1', kind: 'player', online: true }, // Peaceful player
      { entity: '6:1', kind: 'player', online: false }, // Offline player -> hidden!
    ],
    rows: [
      { entity: '1:1', kind: 3, instance: 1, scope: 1, words: new Array(16).fill(0) },
      { entity: '1:1', kind: 3, instance: 5, scope: 1, words: new Array(16).fill(0) },
      {
        entity: '9:1',
        kind: 4,
        instance: 88,
        scope: 3,
        words: [0, 500, 260 * 16, 100 * 16, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
      },
    ],
  };

  const mockState = {
    phase: 0,
    received: 10n,
    retired: 9n,
    owner: { id: '1:1' },
    targets: [
      { id: '4:1', index: 4, generation: 1 },
      { id: '5:1', index: 5, generation: 1 },
    ],
    vitals: [
      { id: '1:1', health: { current: 72, maximum: 100 } },
      { id: '2:1', health: null }, // Non-combat NPC entry in IC without health
      { id: '4:1', health: { current: 60, maximum: 80 } },
      { id: '5:1', health: { current: 100, maximum: 100 } },
    ],
  };

  const attacked = [];
  const controls = [];
  const routes = [];
  const appReqs = [];
  const whispers = [];
  const interacts = [];

  const mockClient = {
    ready: true,
    components: () => mockComponentData,
    battleState: () => mockState,
  };

  const scene = {
    abilities: true,
    ordnance: true,
    stalls: [{ id: 'stall-9', x: 130, y: 124 }],
    portals: [{ id: 'portal-north', x: 400, y: 100, hitRadiusPx: 36, triggerRadiusPx: 60 }],
    onWhisperTarget: id => whispers.push(id),
    onInteract: info => interacts.push(info),
  };

  const panel = new BattlePanel(
    mockClient,
    target => {
      attacked.push(target.id);
      return true;
    },
    () => {},
    scene,
    (kind, a, b) => {
      controls.push([kind, a, b]);
      return true;
    },
    goal => {
      routes.push(goal);
      return true;
    },
    (kind, arg) => {
      appReqs.push([kind, arg]);
      return true;
    },
  );

  // 1. Coalesced ITB2 receiveBatch: 4 updates ([Owner(2), IS(3), Components(11), IC(9)]) -> ONLY 1 battleState() call!
  panel.receiveBatch([
    { result: 2 },
    { result: 3 },
    { result: 11 },
    {
      result: 9,
      events: [
        { kind: 3, target: '1:1', a: 28, b: 72, ms: 500 },
        { kind: 8, target: '1:1', a: 15, b: 87, ms: 550 },
        { kind: 6, target: '1:1', controlKind: 2, ms: 550 },
      ],
    },
  ]);
  assert.equal(panel.battleStateCalls, 1);
  assert.equal(panel.personalWindup,false);
  // A state-only snapshot can announce an incoming attack before any hit.
  const attacker=mockState.vitals[2];
  attacker.windup={target:'1:1',startMs:600,hitMs:960};
  panel.receive({result:3});
  assert.equal(panel.personalWindup,true);
  attacker.windup={target:'5:1',startMs:610,hitMs:970};
  panel.receive({result:3});
  assert.equal(panel.personalWindup,false);
  delete attacker.windup;
  panel.receive({result:3});

  // 2. remoteVisible preserves healthless NPC ('2:1') and Appearing summon ('3:1', opacity 0.4), hides offline player ('6:1')!
  const remotes = [
    { id: '2:1', x: 320, y: 120 },
    { id: '3:1', x: 160, y: 100 },
    { id: '4:1', x: 220, y: 120 },
    { id: '5:1', x: 130, y: 120 },
    { id: '6:1', x: 180, y: 120 },
  ];
  const visible = remotes.filter(r => panel.remoteVisible(r));
  assert.deepEqual(visible.map(r => r.id), ['2:1', '3:1', '4:1', '5:1']);
  panel.prepareRemotes(visible);
  assert.equal(visible.find(r => r.id === '3:1')?.opacity, 0.4);

  // 3. 5-stage Primary Click Arbitration:
  const ownerAtOrigin = { authority: { x: 100 * 16, y: 100 * 16 }, presentation: { x: 100 * 16, y: 100 * 16 } };

  // Stage 1 beats Stage 2 at (130, 100): Stall wins over peaceful player standing right behind it!
  const d1 = panel.pick({ x: 130, y: 100 }, visible, ownerAtOrigin, { ctrlHeld: false });
  assert.equal(d1.kind, 'stall');
  assert.equal(interacts.at(-1)?.kind, 'stall');

  // A frontmost 3D mesh overrides overlapping planar player and stall hitboxes.
  const meshHit = panel.pick({x:130,y:100,surface:7,kind:'actor',id:'4:1'},visible,ownerAtOrigin);
  assert.equal(meshHit.kind,'attack');
  assert.equal(attacked.at(-1),'4:1');

  // Stage 2: Peaceful player click opens whisper (unless Ctrl force-attack is held!)
  scene.stalls = [];
  const d2 = panel.pick({ x: 130, y: 100 }, visible, ownerAtOrigin, { ctrlHeld: false });
  assert.equal(d2.kind, 'whisper');
  assert.deepEqual(whispers, ['5:1']);

  // Holding Ctrl overrides peaceful player whisper into force-attack!
  attacked.length = 0;
  const dCtrl = panel.pick({ x: 130, y: 100 }, visible, ownerAtOrigin, { ctrlHeld: true });
  assert.equal(dCtrl.kind, 'attack');
  assert.deepEqual(attacked, ['5:1']);

  // Stage 3: Distant ground drop at (260, 100) walks toward drop, then auto-pickups (kind=7, dropId=88) upon arrival!
  const d3 = panel.pick({ x: 260, y: 92 }, visible, ownerAtOrigin, { ctrlHeld: false });
  assert.equal(d3.kind, 'pickup');
  assert.deepEqual(routes.at(-1), { x: 260 * 16, y: 100 * 16 });
  assert.equal(appReqs.length, 0);
  assert.equal(panel.tickApproach({ authority: { x: 240 * 16, y: 100 * 16 } }), true);
  assert.deepEqual(appReqs, [[7, 88]]);

  // Stage 4: Distant service NPC ('2:1' at 320, 120) walks toward NPC and fires onInteract on arrival!
  const d4 = panel.pick({ x: 320, y: 100 }, visible, ownerAtOrigin, { ctrlHeld: false });
  assert.equal(d4.kind, 'npc');
  assert.equal(panel.tickApproach({ authority: { x: 300 * 16, y: 120 * 16 } }), true);
  assert.equal(interacts.at(-1)?.kind, 'npc');
  assert.equal(interacts.at(-1)?.id, '2:1');

  // Stage 5: Hostile monster click ('4:1' at 220, 120) locks target!
  attacked.length = 0;
  const d5 = panel.pick({ x: 220, y: 100 }, visible, ownerAtOrigin, { ctrlHeld: false });
  assert.equal(d5.kind, 'attack');
  assert.deepEqual(attacked, ['4:1']);

  // 4. Zero-DOM world overlay emits owner HP bar, floating damage (−28), heal (+15), and control notice (眩晕生效)!
  mockNow = 1100;
  panel.render(
    { left: 0, top: 0, width: 800, height: 600, zoom: 1.0 },
    visible,
    ownerAtOrigin,
    mockNow,
  );
  assert.equal(panel.overlay.children.length, 0, 'zero world-space DOM nodes');
  const ownerBars = panel.worldOverlay.bars.filter(b => b.entityId === '1:1');
  const ownerTexts = panel.worldOverlay.labels.filter(l => l.entityId === '1:1').map(l => l.text);
  assert.equal(ownerBars.length, 1);
  assert.ok(ownerTexts.includes('−28'));
  assert.ok(ownerTexts.includes('+15'));
  assert.ok(ownerTexts.includes('眩晕生效'));

  // Distinct attackers address the same target within one network batch.
  scene.statuses = scene.controls = true;
  mockComponentData.rows.push(
    {entity:'4:1',kind:2,words:[11,0,0,0,1700005000,0,1]},
    {entity:'5:1',kind:2,words:[0,0,0,0,1700005000,0,7]},
  );
  panel.receiveBatch([{result:11},{result:9,events:[
    {kind:3,attacker:'1:1',target:'4:1',a:23,b:37,ms:600},
    {kind:3,attacker:'5:1',target:'4:1',a:8,b:29,ms:601},
  ]}]);
  panel.render({left:0,top:0,width:800,height:600,zoom:1},visible,ownerAtOrigin,mockNow);
  const label = (id,kind) => panel.worldOverlay.labels.find(l=>l.entityId===id && l.kind===kind);
  assert.equal(label('4:1','damage').sourceId,'1:1');
  assert.equal(label('4:1','damage').text,'−23');
  assert.match(label('4:1','actor').text,/灼烧/);
  assert.doesNotMatch(label('4:1','actor').text,/眩晕/);
  assert.match(label('5:1','actor').text,/眩晕/);

  // Only passive timer text is eligible for short reuse. A changed vital,
  // selection or fresh component snapshot is visible immediately.
  const limited={cpuLimited:true,left:0,top:0,width:800,height:600,zoom:1};
  const passive=label('5:1','actor').text;
  panel.selected='4:1';
  mockNow+=90;
  panel.render(limited,visible,ownerAtOrigin,mockNow);
  assert.equal(label('5:1','actor').text,passive);
  panel.vitalById.get('5:1').health.current=81;
  panel.render(limited,visible,ownerAtOrigin,mockNow);
  assert.match(label('5:1','actor').text,/81\/100/);
  panel.selected='5:1';
  panel.render(limited,visible,ownerAtOrigin,mockNow);
  assert.notEqual(label('5:1','actor').text.split('\n')[1],passive.split('\n')[1]);
  panel.selected='4:1';

  // An in-place replacement with the same sample time and row count must
  // invalidate the grouping. Timer text still advances between snapshots.
  const render = () => panel.render(limited,visible,ownerAtOrigin,mockNow);
  const first = label('4:1','actor').text;
  mockNow += 200;
  render();
  assert.notEqual(label('4:1','actor').text,first);
  mockComponentData.rows[mockComponentData.rows.length-2] =
    {entity:'5:1',kind:2,words:[12,0,0,0,1700005000,0,1]};
  panel.receive({result:11});
  render();
  assert.doesNotMatch(label('4:1','actor').text,/灼烧/);
  assert.match(label('5:1','actor').text,/中毒/);
  panel.receive({result:1});
  render();
  assert.doesNotMatch(label('5:1','actor').text,/中毒|眩晕/);
});

test('Classic desktop mouse + keyboard controls: 1-packet right-click route, context menu, Q~Y SmartCast, IME guard, and optional WASD recovery', () => {
  const events = [];
  let repeatCount = 0;
  const hold = new WorldPrimaryHold();
  const ctrl = new PointerGestureController({
    dragIntervalMs: 80,
    onUnlockAudio: () => {},
    onSecondaryContext: (x, y) => {
      if (x === 50 && y === 50) {
        events.push(`menu:${x},${y}`);
        return true;
      }
      return false;
    },
    onTapPrimary: (x, y) => {
      events.push(`left:${x},${y}`);
      hold.begin({ epoch: 1, selectedSkill: null }, true, { id: '4:1', generation: 1 }, false);
      return { combat: true };
    },
    onPrimaryRepeatPlan: () => {
      const plan = hold.repeatPlan(
        { epoch: 1, selectedSkill: null },
        true,
        2.0,
        false,
        () => ({ id: '4:1', generation: 1 }),
      );
      return plan
        ? {
            ...plan,
            repeat: (rx, ry) => {
              repeatCount++;
              events.push(`repeat:${rx},${ry}`);
              return true;
            },
          }
        : null;
    },
    onCommitRoute: (x, y) => events.push(`commit:${x},${y}`),
    onDragStep: (x, y) => events.push(`step:${x},${y}`),
    onReleaseRoute: (x, y) => events.push(`release:${x},${y}`),
  });

  // 1a. Right-clicking a player at (50, 50) opens context menu and sends ZERO movement packets!
  ctrl.pointerDown({ pointerId: 1, pointerType: 'mouse', button: 2, clientX: 50, clientY: 50, timeStamp: 10 }, 1.0);
  ctrl.pointerUp({ pointerId: 1, pointerType: 'mouse', button: 2, clientX: 50, clientY: 50, timeStamp: 40 });
  assert.deepEqual(events, ['menu:50,50']);

  // 1b. Single right-click on ground sends ONLY 1 persistent RouteGoal (`commit:200,300`), ZERO duplicate on release!
  events.length = 0;
  ctrl.pointerDown({ pointerId: 2, pointerType: 'mouse', button: 2, clientX: 200, clientY: 300, timeStamp: 100 }, 1.0);
  ctrl.pointerUp({ pointerId: 2, pointerType: 'mouse', button: 2, clientX: 202, clientY: 301, timeStamp: 140 });
  assert.deepEqual(events, ['commit:200,300']);

  // 1c. Holding & dragging right-click streams continuous steering steps (`step`) and commits final route (`release`)!
  events.length = 0;
  ctrl.pointerDown({ pointerId: 3, pointerType: 'mouse', button: 2, clientX: 200, clientY: 300, timeStamp: 200 }, 1.0);
  ctrl.pointerMove({ pointerId: 3, pointerType: 'mouse', clientX: 240, clientY: 320, timeStamp: 250 });
  ctrl.tick(300);
  ctrl.pointerUp({ pointerId: 3, pointerType: 'mouse', button: 2, clientX: 240, clientY: 320, timeStamp: 320 });
  assert.deepEqual(events, ['commit:200,300', 'step:240,320', 'release:240,320']);

  // 2. Left-click hold repeats basic attack via WorldPrimaryHold
  events.length = 0;
  ctrl.pointerDown({ pointerId: 4, pointerType: 'mouse', button: 0, clientX: 310, clientY: 220, timeStamp: 500 }, 1.0);
  ctrl.pointerMove({ pointerId: 4, pointerType: 'mouse', clientX: 315, clientY: 225, timeStamp: 600 });
  ctrl.tick(760); // 500 + 250ms firstDelayMs
  ctrl.pointerUp({ pointerId: 4, pointerType: 'mouse', button: 0, clientX: 315, clientY: 225, timeStamp: 780 });
  assert.equal(repeatCount, 1);
  assert.deepEqual(events, ['left:310,220', 'repeat:315,225']);

  // 3. ClassicKeyboardController + SmartCastCursor + IME/Input guard + optional WASD recovery
  const kbLog = [];
  const smart = new SmartCastCursor();
  smart.remember({ x: 410, y: 520 });
  const kb = new ClassicKeyboardController({
    wasdEnabled: false, // Default OFF: W must trigger Skill Slot 1!
    smartCastEnabled: true,
    onSkillSlot: (slot, opts) => {
      const pt = smart.project(p => ({ x: p.x + 10, y: p.y + 20 }));
      kbLog.push(`skill:${slot}:smart=${opts.smartCast}@${pt.x},${pt.y}`);
    },
    onQuickItem: slot => kbLog.push(`item:${slot}`),
    onToggleMoveMode: run => kbLog.push(`run:${run}`),
    onDirection: (dx, dy) => {
      kbLog.push(`dir:${dx},${dy}`);
      return true;
    },
    onStop: () => kbLog.push('stop'),
  });

  // Default mode: 'KeyW' casts Skill Slot 1 at SmartCast cursor!
  kb.keyDown({ code: 'KeyW' }, null, 100);
  kb.keyUp({ code: 'KeyW' });
  kb.keyDown({ code: 'Digit3' }, null, 110);
  kb.keyUp({ code: 'Digit3' });
  kb.keyDown({ code: 'ShiftLeft' }, null, 120);
  kb.keyUp({ code: 'ShiftLeft' });
  assert.deepEqual(kbLog, ['skill:1:smart=true@420,540', 'item:2', 'run:false']);

  // IME composition (`isComposing` or `keyCode === 229`) and `<input>` focus MUST NOT trigger skills!
  kbLog.length = 0;
  kb.keyDown({ code: 'KeyQ', isComposing: true }, null, 200);
  kb.keyDown({ code: 'KeyE', keyCode: 229 }, null, 210);
  kb.keyDown({ code: 'KeyR', target: { tagName: 'INPUT' } }, null, 220);
  assert.deepEqual(kbLog, []);

  // Optional WASD mode ON: 8-way diagonal vector + automatic recovery after Relocated (`noteInterrupted`)!
  kb.setWasdEnabled(true);
  kb.keyDown({ code: 'KeyW' }, null, 300);
  kb.keyDown({ code: 'KeyD' }, null, 310);
  assert.equal(kbLog.at(-1), 'dir:23169,-23169');

  // Server sends Relocated / stun ends -> held W+D automatically re-emits direction on syncHeldDirection!
  kbLog.length = 0;
  kb.noteInterrupted();
  assert.equal(
    kb.syncHeldDirection({ pending: 0, motion: { moving: false }, phase: 0 }),
    true,
  );
  assert.deepEqual(kbLog, ['dir:23169,-23169']);
});

test('Mobile touch controls: iPadOS negative pointerId guard, 500ms long-press menu, VirtualJoystick, and MobileSkillPad cancel', () => {
  const touchLog = [];
  const ctrl = new PointerGestureController({
    longPressMs: 500,
    onUnlockAudio: () => touchLog.push('unlock'),
    onTapPrimary: (x, y) => {
      touchLog.push(`tap:${x},${y}`);
      return true;
    },
    onLongPress: (x, y) => {
      touchLog.push(`longmenu:${x},${y}`);
      return true;
    },
  });

  // 1. iPadOS Scribble/system negative pointerId (< -1) is ignored completely
  assert.equal(
    ctrl.pointerDown({ pointerId: -2, pointerType: 'touch', clientX: 100, clientY: 100, timeStamp: 10 }, 1.0),
    false,
  );
  assert.deepEqual(touchLog, []);

  // 2. Stationary 500ms touch fires long-press context menu and suppresses tap on finger release
  ctrl.pointerDown({ pointerId: 5, pointerType: 'touch', clientX: 140, clientY: 180, timeStamp: 100 }, 1.0);
  ctrl.tick(610);
  ctrl.pointerUp({ pointerId: 5, pointerType: 'touch', clientX: 142, clientY: 181, timeStamp: 650 });
  assert.deepEqual(touchLog, ['unlock', 'longmenu:140,180']);

  // 3. VirtualJoystick floating base + clamped 32767 vector + clean release
  const joyVecs = [];
  const joy = new VirtualJoystick({
    radius: 50,
    deadzone: 8,
    onMove: (vx, vy, moving) => joyVecs.push([vx, vy, moving]),
  });
  assert.equal(joy.pointerDown({ pointerId: 7, pointerType: 'touch', clientX: 120, clientY: 400 }), true);
  joy.pointerMove({ pointerId: 7, clientX: 220, clientY: 400 }); // Pulls base +50px along with thumb!
  assert.equal(joy.baseOffset.x, 50);
  joy.pointerUp({ pointerId: 7 });
  assert.deepEqual(joyVecs, [
    [32767, 0, true],
    [0, 0, false],
  ]);

  // 4. MobileSkillPad drag-aim + swipe-up (-125px) and pull-out (190px) cancel (including charge latch)
  const padEvents = [];
  const pad = new MobileSkillPad({
    maxAimRadiusPx: 60,
    cancelUpPx: -125,
    cancelRadiusPx: 190,
    isChargeSlot: s => s === 2,
    onAimChange: s => padEvents.push(`aim:${s.slot}:cancel=${s.canceled}`),
    onCast: (slot, aim) => padEvents.push(`cast:${slot}:ratio=${aim.dragRatio.toFixed(1)}`),
    onChargePhase: (slot, phase) => padEvents.push(`charge:${slot}:${phase}`),
  });

  // Normal drag-aim release casts skill
  pad.pointerDown(1, { pointerId: 10, clientX: 700, clientY: 500 }, 100);
  pad.pointerMove({ pointerId: 10, clientX: 730, clientY: 500 }, 130);
  pad.pointerUp({ pointerId: 10, clientX: 730, clientY: 500 }, 160);
  assert.deepEqual(padEvents, ['aim:1:cancel=false', 'cast:1:ratio=0.5']);

  // Swipe-up < -125px latches cancel on charge skill even if thumb returns before release!
  padEvents.length = 0;
  pad.pointerDown(2, { pointerId: 11, clientX: 700, clientY: 500 }, 200);
  pad.pointerMove({ pointerId: 11, clientX: 700, clientY: 370 }, 240); // dy = -130 < -125 -> latches cancel!
  pad.pointerMove({ pointerId: 11, clientX: 700, clientY: 490 }, 270); // returns near center -> stays canceled!
  pad.pointerUp({ pointerId: 11, clientX: 700, clientY: 490 }, 300);
  assert.deepEqual(padEvents, [
    'charge:2:start',
    'charge:2:cancel',
    'aim:2:cancel=true',
    'aim:2:cancel=true',
  ]);
});

test('PerformanceWindow 25us linear bins report exact <= 16.7ms P95 at 60Hz, BoundedTextureCache retries transient failures, and SpriteView uses serverNowMs for drop rings', async () => {
  // 1. 60Hz steady 16.6667ms frames -> P95 upper bound MUST be <= 16.7ms with 0 budget false-positives!
  let now = 0;
  const perf = new PerformanceWindow({
    warmupMs: 1000,
    durationMs: 5000,
    clock: () => now,
  });
  perf.start(0);
  const idleSample = {
    pending: 0,
    intent: 0n,
    motion: { moving: false },
    phase: 0,
    authorityPhase: 0,
    presentation: { x: 0, y: 0 },
  };
  for (let i = 0; i < 300; i++) {
    const gap = 1000 / 60;
    now += gap;
    perf.frame({
      at: now,
      gap,
      continuous: true,
      sample: idleSample,
      connection: 1,
      costs: { sampleMs: 0.15, renderMs: 0.35 },
      drawCalls: 3,
      visibleActors: 12,
      wasmBytes: 1024 * 1024,
      textureBytes: 4 * 1024 * 1024,
      queuedResources: 0,
    });
  }
  const snap60 = perf.snapshot(now);
  const measGap = snap60.buckets.measurement.metrics.frameGapMs;
  assert.ok(measGap.p95Upper <= 16.7, `expected <= 16.7ms, got ${measGap.p95Upper}`);
  assert.equal(snap60.buckets.measurement.budgets['frameGapMs:16.7'].exceeded, 0);

  // Real frame drops (19.0ms on 10% of frames) are still caught accurately!
  const histDrop = new Histogram();
  for (let i = 0; i < 200; i++) {
    histDrop.add(i % 10 === 0 ? 19.0 : 16.6);
  }
  assert.ok(histDrop.summary().p95Upper >= 18.9);

  // 2. BoundedTextureCache retries transient network failure after 120-frame cooldown instead of permanent blackhole
  let loadAttempts = 0;
  const cache = new BoundedTextureCache({
    maxBytes: 8 * 1024 * 1024,
    uploadTexture: bmp => ({
      texture: { id: 1 },
      width: bmp.width,
      height: bmp.height,
      bytes: bmp.width * bmp.height * 4,
    }),
    deleteTexture: () => {},
    fetchBitmap: async () => {
      if (++loadAttempts === 1) throw new Error('transient CDN 502');
      return { width: 64, height: 64, close() {} };
    },
  });
  cache.beginFrame(1);
  assert.equal(cache.request('/atlas-transient.png', true), null);
  await new Promise(r => setImmediate(r));
  await new Promise(r => setImmediate(r));
  assert.equal(loadAttempts, 1);

  // Before 120 frames: suppressed; after 120 frames (frame 125): retries and uploads cleanly!
  cache.beginFrame(50);
  assert.equal(cache.request('/atlas-transient.png', true), null);
  assert.equal(loadAttempts, 1);

  cache.beginFrame(125);
  cache.request('/atlas-transient.png', true);
  await new Promise(r => setImmediate(r));
  await new Promise(r => setImmediate(r));
  assert.equal(loadAttempts, 2);
  assert.ok(cache.request('/atlas-transient.png', true) !== null);

  // 3. SpriteView ground drop exclusive ring compares serverNowMs (epoch ms) instead of performance.now()
  const drawCalls = [];
  const gl2 = {
    VERTEX_SHADER: 1, FRAGMENT_SHADER: 2, COMPILE_STATUS: 3, LINK_STATUS: 4,
    ARRAY_BUFFER: 5, FLOAT: 6, BLEND: 7, SRC_ALPHA: 8, ONE_MINUS_SRC_ALPHA: 9,
    UNPACK_PREMULTIPLY_ALPHA_WEBGL: 10, TEXTURE_2D: 11, TEXTURE_MIN_FILTER: 12,
    TEXTURE_MAG_FILTER: 13, NEAREST: 14, TEXTURE_WRAP_S: 15, TEXTURE_WRAP_T: 16,
    CLAMP_TO_EDGE: 17, RGBA: 18, UNSIGNED_BYTE: 19, DYNAMIC_DRAW: 20,
    TRIANGLES: 21, COLOR_BUFFER_BIT: 22,
    createShader: () => ({}), shaderSource() {}, compileShader() {}, getShaderParameter: () => true,
    getShaderInfoLog: () => '', createProgram: () => ({}), attachShader() {}, linkProgram() {},
    getProgramParameter: () => true, getProgramInfoLog: () => '', useProgram() {},
    getUniformLocation: () => ({}), uniform1i() {}, uniform4f() {}, createBuffer: () => ({}),
    bindBuffer() {}, getAttribLocation: () => 0, enableVertexAttribArray() {}, vertexAttribPointer() {},
    enable() {}, blendFunc() {}, pixelStorei() {}, createTexture: () => ({}), bindTexture() {},
    texParameteri() {}, texImage2D() {}, deleteTexture() {}, viewport() {}, clearColor() {}, clear() {},
    bufferData() {},
    drawArrays: (_m, _f, count) => { drawCalls.push(count); },
  };
  const canvas = {
    clientWidth: 800, clientHeight: 600, width: 800, height: 600,
    getContext: kind => (kind === 'webgl2' ? gl2 : null),
  };
  const makeClip = tex => ({
    texture: tex,
    frameMs: 100,
    framesPerDirection: 1,
    directionAngles: [0],
    frames: [{ x: 0, y: 0, w: 32, h: 48, pixelScale: 1, offX: -16, offY: -44 }],
  });
  const view = new SpriteView(
    canvas,
    {
      mode: 'battle',
      spawn: { x: 200, y: 200 },
      gridWidth: 8,
      gridHeight: 8,
      tileIds: new Array(64).fill(0),
      tiles: {},
      decorAssets: {},
      decor: [],
      player: { idle: makeClip('/p.png'), walk: makeClip('/p.png'), attack: makeClip('/p.png'), dead: makeClip('/p.png') },
      navigation: { columnWidth: 48, rowHeight: 12, blocked: new Array(64).fill(0) },
    },
    null,
    { fetchBitmap: async () => ({ width: 32, height: 48, close() {} }) },
  );

  const drop = {
    dropId: 1,
    definition: 0,
    height: 0,
    x: 200,
    y: 200,
    exclusiveOwner: 7n,
    exclusiveUntilMs: 1_700_005_000,
  };

  // While serverNowMs (1_700_002_000) < exclusiveUntilMs (1_700_005_000): renders lootProtected quad (+6 vertices)!
  drawCalls.length = 0;
  view.draw({ x: 200, y: 200 }, 4500, {
    groundDrops: [drop],
    serverNowMs: 1_700_002_000,
  });
  const vertsProtected = drawCalls.reduce((s, c) => s + c, 0);

  // Once serverNowMs (1_700_006_000) >= exclusiveUntilMs: protection bar disappears (-6 vertices)!
  drawCalls.length = 0;
  view.draw({ x: 200, y: 200 }, 4600, {
    groundDrops: [drop],
    serverNowMs: 1_700_006_000,
  });
  const vertsExpired = drawCalls.reduce((s, c) => s + c, 0);
  assert.equal(vertsProtected - vertsExpired, 6);
});

test('application backpressure reserves room for combat and resumes the FIFO in order',async()=>{
  const {instance}=await WebAssembly.instantiate(fs.readFileSync(wasmPath),{});
  const map=buildMapBin(8,8);
  const client=new NativeBattleClient(instance,map);
  client.receive(buildWelcome(map,1n),1000);
  client.receive(buildOwnerState(1n,1n),50_000);
  const packets=[];
  const socket={readyState:1,bufferedAmount:3800,send:packet=>packets.push(packet)};
  assert.equal(client.sendApplication(socket,7,101,110_000),1);
  assert.equal(client.flushApplicationQueue(socket,111_000),0);
  assert.equal(packets.length,0);
  assert.equal(client.cancelAttack(socket,112_000),true);
  assert.equal(packets.length,1);
  socket.bufferedAmount=0;
  assert.equal(client.sendApplication(socket,7,102,115_000),1);
  assert.deepEqual(client.applicationQueue.map(q=>q.argument),[101,102]);
  assert.ok(client.flushApplicationQueue(socket,120_000)>1);
  assert.equal(new DataView(packets[1].buffer).getUint32(28,true),101);
  socket.bufferedAmount=3550;
  assert.equal(client.retryApplication(socket,1_130_000),0);
  assert.equal(packets.length,2);
  socket.bufferedAmount=0;
  assert.ok(client.retryApplication(socket,1_150_000)>0);
  assert.deepEqual(packets[1],packets[2]);
});

test('real Pong timestamps protect combat without starving ordered application traffic',async t=>{
  const {AdaptiveTransport}=await import('../battle-client.mjs');
  const {instance}=await WebAssembly.instantiate(fs.readFileSync(wasmPath),{});
  const map=buildMapBin(8,8);
  const client=new NativeBattleClient(instance,map);
  client.receive(buildWelcome(map,1n),1000);
  client.receive(buildOwnerState(1n,1n),50_000);
  const original=globalThis.WebSocket,packets=[];
  t.after(()=>{if(original===undefined) delete globalThis.WebSocket; else globalThis.WebSocket=original});
  globalThis.WebSocket=class {
    readyState=1;
    bufferedAmount=0;
    send(packet){packets.push(packet)}
  };
  const transport=new AdaptiveTransport(),socket=transport.open({ws:'wss://example.test/play'});
  let now=100;
  t.mock.method(performance,'now',()=>now);
  function sample(up) {
    now+=500;
    const pong=new Uint8Array(24),data=new DataView(pong.buffer);
    pong.set(client.ping((now-up-25)*1000));
    pong[4]=130;
    data.setBigUint64(16,BigInt(now-25+8000)*1000n,true);
    const reply=client.receive(pong,now*1000);
    assert.equal(reply.edgeMs,now-25+8000);
    transport.observe(socket,reply,true);
  }
  for(const up of [15,15,15,85]) sample(up);
  assert.equal(transport.diagnostics(socket).uplinkExtraMs,70);
  assert.equal(client.cancelAttack(socket,now*1000),true);
  assert.equal(client.sendApplication(socket,7,101,now*1000),1);
  assert.equal(client.flushApplicationQueue(socket,now*1000),0);
  assert.equal(packets.length,1);
  now+=120;
  socket.bufferedAmount=300;
  assert.equal(client.flushApplicationQueue(socket,now*1000),0);
  assert.equal(client.cancelAttack(socket,now*1000),true);
  assert.equal(packets.length,2);
  now+=130;
  socket.bufferedAmount=3500;
  assert.equal(client.flushApplicationQueue(socket,now*1000),0);
  socket.bufferedAmount=300;
  assert.ok(client.flushApplicationQueue(socket,now*1000)>1);
  assert.equal(new DataView(packets[2].buffer).getUint32(28,true),101);
  assert.equal(client.applicationQueue.length,0);
  assert.equal(client.seq,2n);
});

test('slow return traffic lets a new goal reach the wire before a queued application request', async t=>{
  const {AdaptiveTransport}=await import('../battle-client.mjs');
  const {instance}=await WebAssembly.instantiate(fs.readFileSync(wasmPath),{});
  const map=buildMapBin(8,8);
  const client=new NativeBattleClient(instance,map);
  client.receive(buildWelcome(map,1n),1000);
  client.receive(buildOwnerState(1n,1n),50_000);
  const original=globalThis.WebSocket,packets=[];
  t.after(()=>{if(original===undefined) delete globalThis.WebSocket; else globalThis.WebSocket=original});
  globalThis.WebSocket=class {
    readyState=1;
    bufferedAmount=0;
    send(packet){packets.push(packet)}
  };
  const transport=new AdaptiveTransport(),socket=transport.open({ws:'wss://example.test/play'});
  let now=100;
  t.mock.method(performance,'now',()=>now);
  for (const down of [25,25,25,90,90]) {
    now+=500;
    transport.observe(socket,{result:5,echoMs:now-15-down,edgeMs:now-down+8000},true);
  }
  assert.equal(transport.diagnostics(socket).connectionBusy,true);
  assert.equal(transport.diagnostics(socket).uplinkBusy,false);
  assert.ok(client.send(socket,2,300,300,now*1000));
  assert.equal(client.sendApplication(socket,7,101,now*1000),1);
  assert.equal(packets.length,1);
  now+=119;
  assert.equal(client.flushApplicationQueue(socket,now*1000),0);
  now++;
  assert.ok(client.flushApplicationQueue(socket,now*1000)>1);
  assert.equal(packets.length,2);
  assert.equal(client.seq,1n);
});

test('edge receipts defer sealing until after an attack and stop, and never cross a reconnect', async t => {
  const {AdaptiveTransport} = await import('../battle-client.mjs');
  const {instance} = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const map = buildMapBin(), client = new NativeBattleClient(instance, map);
  const ticket = Buffer.alloc(83);
  ticket.write('NC01'); ticket[4] = 6;
  ticket.writeBigUInt64LE(111n,5); ticket.writeBigUInt64LE(42n,17);
  client.hello(ticket);
  client.receive(buildWelcome(map),1000);
  const socket = {readyState:1, bufferedAmount:0, send:bytes => writes.push(bytes)};
  const original = globalThis.WebSocket;
  t.after(() => { if (original === undefined) delete globalThis.WebSocket; else globalThis.WebSocket = original; });
  globalThis.WebSocket = class { constructor() { return socket; } };
  const transport = new AdaptiveTransport(), writes = [];
  transport.open({ws:'wss://example.test/play'});
  let now = 100;
  t.mock.method(performance,'now',()=>now);
  t.mock.timers.enable({apis:['setTimeout']});
  for (const down of [25,25,25,90,90]) {
    now += 500;
    transport.observe(socket,{result:5,echoMs:now-15-down,edgeMs:now-down+8000},true);
  }
  let sent = 0;
  const options = {ackSocket:socket, onAckSent:n => { sent += n; }};
  const owner = client.receive(buildOwnerState(),50000,options);
  assert.deepEqual([...owner.ack],[73,65,67,75,8,1,1,0]);
  const combat = Buffer.alloc(49);
  combat.write('IC'); combat[2]=9; combat[3]=1;
  combat.writeBigUInt64LE(1n,4); combat.writeBigUInt64LE(1n,12);
  combat.writeUInt16LE(1,38); combat.set([2,0,1,1,2,1,7,93],41);
  // Supply a decoded inbound fixture, keep the actual WASM outbound sealer.
  client.configureSecurity(new Uint8Array(112).fill(9));
  client.openWire = bytes => bytes;
  const update = client.receive(combat,60000,options);
  assert.equal(update.events.length,1);
  assert.equal(update.ack,null);
  assert.ok(client.attack(socket,{index:2,generation:1},now*1000));
  assert.ok(client.send(socket,0,0,0,now*1000+1));
  assert.equal(writes.length,2);
  t.mock.timers.tick(65);
  assert.equal(writes.length,3);
  assert.equal(sent,28+7);
  assert.equal(writes[2].length,sent);
  const ids = writes.map(b => new DataView(b.buffer,b.byteOffset).getBigUint64(8,true));
  assert.deepEqual(ids,[ids[0],ids[0]+1n,ids[0]+2n]);
  assert.equal(client.receive(combat,70000,options).ack,null);
  client.disconnect();
  t.mock.timers.tick(100);
  assert.equal(writes.length,3);
});
