// Run with Node after building the release WASM client. Synthetic IMAP only.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { NativeBattleClient, applyMapDeltaToScene } from '../web/battle-client.mjs';

const path = process.argv[2] ?? new URL('../../../target/wasm32-unknown-unknown/release/infinite_client.wasm', import.meta.url);
const module = await WebAssembly.compile(readFileSync(path));
const side = 1024, mid = side / 2;
const map = Buffer.alloc(32 + side * side / 8);
map.write('IMAP');
map[4] = 1;
map[6] = 3;
[side, side, 768, 192].forEach((v, i) => map.writeUInt32LE(v, 8 + i * 4));

function connect(client) {
  const welcome = Buffer.alloc(96);
  welcome.write('NB01');
  welcome[4] = 128;
  for (const at of [8, 16, 24, 72]) welcome.writeBigUInt64LE(1n, at);
  welcome.writeUInt32LE(50, 32);
  welcome.writeUInt32LE(16, 36);
  createHash('sha256').update(map).digest().copy(welcome, 40);
  welcome.writeUInt32LE(1, 84);
  client.receive(welcome, 1000);
  const owner = Buffer.alloc(48 + 116);
  owner.write('NB01');
  owner[4] = 129;
  owner.writeUInt32LE(116, 44);
  const state = owner.subarray(48);
  state.write('NM04');
  state[4] = 129;
  state.writeBigUInt64LE(1n, 8);
  state.writeBigUInt64LE(1n, 16);
  state.writeInt32LE(8 * 768, 48);
  state.writeInt32LE(mid * 192, 52);
  state.writeUInt16LE(120, 56);
  client.receive(owner, 1100);
}

function packet(cells, epoch, closed) {
  const bytes = [73, 77, 1, 0];
  function put(n) {
    while (n >= 128) { bytes.push((n & 127) | 128); n >>>= 7; }
    bytes.push(n);
  }
  put(epoch);
  put(side);
  put(cells.length);
  for (const cell of cells) put(cell * 2 + Number(closed));
  return Uint8Array.from(bytes);
}

const goal = { x: (side - 8) * 768, y: mid * 192 };
function footprint(layout) {
  if (layout === 'random') {
    const picks = new Set();
    let seed = 42;
    while (picks.size < 16384) {
      seed = (Math.imul(1664525, seed) + 1013904223) >>> 0;
      const index = Math.floor(seed / 2 ** 32 * side * side);
      // Keep the owner's row open so the exact goal remains reachable.
      if (Math.floor(index / side) !== mid) picks.add(index);
    }
    return Array.from(picks).sort((a, b) => a - b);
  }
  const cells = [];
  for (let y = 0; y < side; y++) {
    if (layout === 'gate' && y !== mid) continue;
    const stride = layout === 'scattered' ? 64 : 1;
    const first = layout === 'scattered' ? (y * 29 + 3) % 64 : mid;
    for (let i = 0; i < (layout === 'gate' ? 1 : 16); i++) cells.push(y * side + first + stride * i);
  }
  return cells;
}

for (const layout of ['gate', 'wall', 'scattered', 'random']) {
  const cells = footprint(layout);
  const instance = await WebAssembly.instantiate(module);
  const scene = { gridWidth: side, gridHeight: side, navigation: { blocked: new Uint8Array(side * side) } };
  applyMapDeltaToScene(scene, null, true);
  const start = performance.now();
  const client = new NativeBattleClient(instance, map);
  const initMs = performance.now() - start;
  connect(client);
  const receive = [], total = [];
  for (let i = 0; i < 40; i++) {
    const closed = i % 2 === 0;
    const bytes = packet(cells, i + 2, closed);
    const t = performance.now();
    const update = client.receive(bytes, 1200 + i * 100);
    const elapsed = performance.now() - t;
    applyMapDeltaToScene(scene, update.mapDelta);
    const target = client.selectGoal(goal, 24, true);
    const end = performance.now();
    if (i >= 8) {
      receive.push(elapsed);
      total.push(end - t);
    }
    assert.equal(scene.navigation.geometryEpoch, BigInt(i + 2));
    for (const cell of cells) assert.equal(scene.navigation.blocked[cell], Number(closed));
    if (closed && layout === 'wall') assert.ok(target && target.x < mid * 768);
    else assert.deepEqual(target, goal);
  }
  const ms = n => +n.toFixed(3);
  for (const samples of [receive, total]) samples.sort((a, b) => a - b);
  console.log({ layout, cells: cells.length, initMs: ms(initMs), receiveP50: ms(receive[15]),
    totalP50: ms(total[15]), totalP95: ms(total[30]) });
}
