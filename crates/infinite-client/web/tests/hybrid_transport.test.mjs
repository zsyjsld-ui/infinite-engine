import test from 'node:test';
import assert from 'node:assert/strict';
import { NativeBattleClient, connectWebTransportSocket } from '../battle-client.mjs';

// Model the WASM byte boundary, leaving all transport scheduling in the real client.
function createPair() {
  const memory = new WebAssembly.Memory({ initial: 1 });
  const encode = (seq, kind) => {
    new Uint8Array(memory.buffer, 0, 2).set([Number(seq), kind]);
    return 2;
  };
  const client = new NativeBattleClient({
    exports: {
      memory,
      input_capacity: () => 512,
      input_ptr: () => 512,
      output_ptr: () => 0,
      init_battle_map: () => 0,
      set_datagram_mode: () => 0,
      make_input_at: encode,
      make_cast_input: encode,
      commit_input: () => 0,
      disconnect: () => 0,
    },
  }, new Uint8Array());
  client.ready = true;
  const writes = [];
  const socket = {
    readyState: 1, isWebTransport: true, bufferedAmount: 0,
    send(packet) { writes.push(['stream', ...packet]); },
    sendUnreliable(packet) { writes.push(['udp', ...packet]); return true; },
  };
  return { client, socket, writes };
}

test('later casts and moves cannot overtake an unconfirmed reliable action', () => {
  const { client, socket, writes } = createPair();
  client.attack(socket, { index: 1, generation: 1 }, 10);
  client.castPoint(socket, 3, 16, 16, 20);
  client.send(socket, 1, 32767, 0, 30);
  assert.deepEqual(writes, [
    ['udp', 1, 5], ['stream', 1, 5], ['stream', 2, 9], ['stream', 3, 1],
  ]);
  const rejection = new Uint8Array(9);
  new DataView(rejection.buffer).setBigUint64(0, 3n, true);
  client.decorate({ result: 10 }, rejection);
  client.cancelAttack(socket, 40);
  assert.deepEqual(writes.slice(-2), [['udp', 4, 6], ['stream', 4, 6]]);
});

test('KeepAlive and casts preserve an unconfirmed direction on the ordered stream', () => {
  for (const nextKind of [3, 5]) {
    const { client, socket, writes } = createPair();
    client.send(socket, 1, 32767, 0, 10);
    client.send(socket, nextKind, 0, 0, 20);
    assert.deepEqual(writes, [['udp', 1, 1], ['stream', 1, 1], ['stream', 2, nextKind]]);
    assert.equal(client.unackedMove, null);
  }
});

test('superseding movement keeps only the latest tail and disconnect cancels it', () => {
  const { client, socket, writes } = createPair();
  client.send(socket, 1, 32767, 0, 10);
  client.send(socket, 0, 0, 0, 20);
  assert.deepEqual(writes, [['udp', 1, 1], ['udp', 2, 0]]);
  assert.equal(client.unackedMove.seq, 2n);
  client.disconnect();
  assert.equal(client.unackedMove, null);
});

test('synchronous handshake errors reach listeners and invalid pins never open a socket', async t => {
  const original = globalThis.WebTransport;
  t.after(() => {
    if (original === undefined) delete globalThis.WebTransport;
    else globalThis.WebTransport = original;
  });
  let attempts = 0;
  globalThis.WebTransport = class {
    constructor() { attempts++; throw new Error('no transport'); }
  };
  for (const length of [31, 32]) {
    const socket = connectWebTransportSocket('https://localhost/wt', new Uint8Array(length));
    const events = [];
    socket.addEventListener('error', () => events.push('error'));
    socket.addEventListener('close', () => events.push('close'));
    await Promise.resolve();
    assert.equal(socket.readyState, 3);
    assert.deepEqual(events, ['error', 'close']);
    assert.equal(attempts, length === 31 ? 0 : 1);
  }
});

test('continuous superseding movement still detects a silent uplink and probes after cooldown', t => {
  let now = 0;
  t.mock.method(performance, 'now', () => now);
  const { client, socket, writes } = createPair();
  for (now = 0; now <= 1000; now += 100) client.send(socket, 1, 32767, 0, now * 1000);
  assert.equal(writes.length, 11);
  assert.deepEqual(writes.at(-1), ['stream', 11, 1]);
  client.lastAckedServerSeq = 11n;
  client.send(socket, 0, 0, 0, 1100000);
  assert.deepEqual(writes.at(-1), ['stream', 12, 0]);
  client.lastAckedServerSeq = 12n;
  now = 9001;
  client.send(socket, 1, 32767, 0, now * 1000);
  assert.deepEqual(writes.at(-1), ['udp', 13, 1]);
  client.disconnect();
});

test('a refused tail retry immediately reseals on the stream and resets WASM mode on disconnect', t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { client, socket, writes } = createPair();
  const modes = [];
  client.e.set_datagram_mode = mode => { modes.push(mode); return 0; };
  client.send(socket, 0, 0, 0, 100);
  socket.sendUnreliable = () => false;
  t.mock.timers.tick(40);
  assert.deepEqual(writes, [['udp', 1, 0], ['stream', 1, 0]]);
  client.disconnect();
  assert.deepEqual(modes, [1, 0]);
});

test('a silent datagram path cannot erase a held direction when stop supersedes it', t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { client, socket, writes } = createPair();
  client.send(socket, 1, 32767, 0, 10);
  t.mock.timers.tick(95);
  for (let i = 0; i < 6; i++) t.mock.timers.tick(90);
  client.send(socket, 0, 0, 0, 700010);
  assert.deepEqual(writes.filter(([path]) => path === 'stream'), [
    ['stream', 1, 1], ['stream', 2, 0],
  ]);
  t.mock.timers.tick(2000);
  assert.equal(writes.filter(([path]) => path === 'stream').length, 2);
  client.disconnect();
});

test('timely motion acknowledgements prevent extra stream traffic', t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { client, socket, writes } = createPair();
  client.send(socket, 1, 32767, 0, 10);
  t.mock.timers.tick(95);
  client.lastAckedServerSeq = 1n;
  t.mock.timers.tick(90);
  t.mock.timers.tick(2000);
  assert.deepEqual(writes, [['udp', 1, 1], ['udp', 1, 1]]);
  assert.equal(client.unackedMove, null);
  client.disconnect();
});

test('repeated lost tails back off until a real movement receipt arrives', t => {
  let now = 0;
  t.mock.method(performance, 'now', () => now);
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { client, socket, writes } = createPair();
  const expire = () => {
    for (const dt of [95, 90, 90, 90]) {
      now += dt;
      t.mock.timers.tick(dt);
    }
    client.lastAckedServerSeq = client.seq;
  };
  client.send(socket, 1, 1, 0, 0);
  expire();
  assert.equal(socket.preferStreamUntil, undefined);
  client.send(socket, 1, 1, 0, now*1000);
  expire();
  assert.equal(socket.preferStreamUntil, now + 8000);
  client.send(socket, 1, 1, 0, now*1000);
  assert.deepEqual(writes.at(-1), ['stream', 3, 1]);
  client.lastAckedServerSeq = 3n;
  now = socket.preferStreamUntil;
  client.send(socket, 1, 1, 0, now*1000);
  assert.deepEqual(writes.at(-1), ['udp', 4, 1]);
  expire();
  assert.equal(socket.preferStreamUntil, now + 16000);
  now = socket.preferStreamUntil;
  client.send(socket, 1, 1, 0, now*1000);
  client.e.received_sequence = () => 4n;
  client._observeInputAck();
  assert.equal(client.unackedMove.seq, 5n);
  client.e.received_sequence = () => 5n;
  client._observeInputAck();
  assert.equal(client.unackedMove, null);
  client.attack(socket, {index: 1, generation: 1}, now*1000);
  assert.deepEqual(writes.slice(-2), [['udp', 6, 5], ['stream', 6, 5]]);
  client.disconnect();
});

test('a refused initial movement uses the stream and prevents unconfirmed overtakes', t => {
  t.mock.method(performance, 'now', () => 20);
  const { client, socket, writes } = createPair();
  socket.sendUnreliable = () => false;
  client.send(socket, 1, 1, 0, 20000);
  assert.equal(socket.preferStreamUntil, 8020);
  client.send(socket, 0, 0, 0, 21000);
  assert.deepEqual(writes, [['stream', 1, 1], ['stream', 2, 0]]);
  client.disconnect();
});
