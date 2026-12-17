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

test('a delayed attack copy uses a fresh seal, one commit and the same inner sequence', async t => {
  let now = 2000;
  t.mock.method(performance, 'now', () => now);
  t.mock.timers.enable({ apis:['setTimeout'] });
  const { AdaptiveTransport } = await import('../client.mjs');
  const original = globalThis.WebSocket;
  t.after(() => { globalThis.WebSocket = original; });
  const policy = new AdaptiveTransport();
  function setupAttack() {
    const {client, socket, writes} = createPair();
    globalThis.WebSocket = class { constructor() { return socket; } };
    policy.open({ws:'ws://localhost'});
    for (const age of [1000,500,0]) {
      const at = now;
      now -= age;
      policy.observe(socket,{result:5,echoMs:now-40},true);
      now = at;
    }
    let seals = 0, commits = 0;
    client.sealDatagram = packet => [...packet, ++seals];
    client.e.commit_input = () => { commits++; return 0; };
    const attack = () => client.attack(socket, {index:2,generation:1}, now*1000);
    const ack = n => { client.e.received_sequence = () => n; client._observeInputAck(); };
    attack();
    return { client, socket, writes, ack, attack, commits:()=>commits };
  }
  const tick = ms => { now += ms; t.mock.timers.tick(ms); };
  const one = setupAttack();
  tick(89);
  assert.equal(one.writes.length,2);
  tick(1);
  assert.deepEqual(one.writes,[['udp',1,5,1],['stream',1,5],['udp',1,5,2]]);
  assert.equal(one.commits(),1);
  assert.equal(one.client.seq,1n);
  assert.equal(one.client.combatTiming.pending.size,1);
  one.ack(1n);
  one.attack();
  tick(200);
  assert.equal(one.writes.length,5);
  assert.equal(policy.diagnostics(one.socket).attackRetries,1);
  for (const interrupt of [
    p => p.ack(1n), p => p.ack(2n), p => p.client.disconnect(),
    p => p.client.resetMap(new Uint8Array()), p => p.client.combatTiming.suspend(),
    p => { p.socket.bufferedAmount = 12; }, p => { p.socket.readyState = 3; },
    p => { p.socket.preferStreamUntil = now+500; },
    p => p.client.cancelAttack(p.socket, now*1000),
    p => { const data=new Uint8Array(9); data[0]=1; p.client.decorate({result:10},data); },
  ]) {
    const p = setupAttack();
    interrupt(p);
    const count = p.writes.length;
    tick(90);
    assert.equal(p.writes.length,count);
  }
  const late = setupAttack();
  tick(500);
  assert.equal(late.writes.length,2);
});

test('a recent upstream stall suppresses premature move copies without delaying ordered fallback', async t => {
  let now = 2000;
  t.mock.method(performance,'now',()=>now);
  t.mock.timers.enable({apis:['setTimeout']});
  const {AdaptiveTransport} = await import('../client.mjs');
  const original = globalThis.WebSocket;
  t.after(()=>{ if (original === undefined) delete globalThis.WebSocket; else globalThis.WebSocket = original; });
  const {client,socket,writes} = createPair();
  globalThis.WebSocket = class { constructor() { return socket; } };
  const policy = new AdaptiveTransport();
  policy.open({ws:'ws://localhost'});
  for (const up of [20,20,20,245]) {
    now += 500;
    policy.observe(socket,{result:5,echoMs:now-up-20,edgeMs:now-20+1000},true);
  }
  assert.equal(policy.diagnostics(socket).uplinkBusy,true);
  function tick(ms) { now += ms; t.mock.timers.tick(ms); }
  client.send(socket,0,0,0,now*1000);
  tick(259);
  assert.deepEqual(writes,[['udp',1,0]]);
  tick(1);
  assert.deepEqual(writes.at(-1),['udp',1,0]);
  assert.equal(writes.length,2);
  tick(50);
  assert.deepEqual(writes.at(-1),['stream',1,0]);
  assert.equal(writes.length,3);
  client.disconnect();
});
