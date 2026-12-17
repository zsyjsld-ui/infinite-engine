import test from 'node:test';
import assert from 'node:assert/strict';
import { CommandAssist } from '../command-assist.mjs';

function fixture(t) {
  let now = 0;
  t.mock.method(performance, 'now', () => now);
  t.mock.timers.enable({ apis:['setTimeout'] });
  const advance = ms => { now += ms; t.mock.timers.tick(ms); };
  const primary = [], copies = [], sides = [];
  const ws = { readyState:1, send:b => primary.push(b), close() { this.readyState = 3; } };
  const client = { seq:1n, lastAckedServerSeq:0n, ready:true,
    sealWire:b => b, sealDatagram:b => b };
  const assist = new CommandAssist(ws, () => {
    const side = { send:b => side.hello = b, close:() => side.onclose(),
      sendUnreliable:b => !!copies.push(b) };
    sides.push(side);
    return side;
  });
  const packet = new Uint8Array(40);
  const watch = (kind = 5, samples = 5) => assist.watch(client,
    { clockAt:now, samples, mean:40 }, client.seq, kind, packet);
  const connect = () => {
    watch();
    advance(165);
    const side = sides.at(-1);
    side.onopen();
    assert.deepEqual([...side.hello], [87,84,65,49]);
    side.onmessage({ data:[...side.hello, ...Array(32).fill(7)] });
    assert.deepEqual([...primary.at(-1)], [73,65,67,75,64,...Array(32).fill(7)]);
    side.onmessage({ data:[87,84,65,50] });
    assert.equal(assist.diagnostics().state, 'ready');
    return side;
  };
  return { assist, client, ws, sides, watch, connect, advance, copies, primary, packet };
}

test('healthy, unmeasured and superseded WSS inputs never start another connection', t => {
  const { watch, advance, client, sides } = fixture(t);
  watch(5,2); advance(165);
  watch(3); advance(165);
  watch(9); advance(165);
  watch(); client.lastAckedServerSeq = 1n; advance(165);
  client.seq = 2n;
  watch(); client.seq++; advance(165);
  watch(); advance(165);
  assert.equal(sides.length, 0);
});

test('copies match the exact pending input and stop on receipt, newer input or disconnect', t => {
  const { connect, primary, client, packet, watch, advance, copies, assist } = fixture(t);
  connect();
  assert.equal(copies.length, 0);
  packet[24] = 5;
  watch(); packet[24] = 2;
  advance(109);
  assert.equal(copies.length, 0);
  advance(1); client.lastAckedServerSeq++; advance(500);
  assert.equal(copies.length, 1);
  assert.equal(copies[0][24], 5);
  client.seq++;
  watch(2); advance(40);
  client.lastAckedServerSeq++; client.seq++;
  packet[24] = 0;
  watch(0); advance(110);
  assert.deepEqual(copies.map(b => b[24]), [5,0]);
  watch(); assist.cancel(); advance(110);
  watch(); assist.close(); advance(110);
  assert.equal(copies.length, 2);
  assert.equal(primary.length, 1);
  assert.equal(assist.diagnostics().state, 'idle');
});

test('failed or idle WT is bounded, never closes WSS or reuses an old challenge', t => {
  const { watch, advance, assist, sides, ws, connect, primary } = fixture(t);
  watch(); advance(165); advance(4000);
  assert.equal(assist.diagnostics().state, 'cooldown');
  watch(); advance(110);
  assert.equal(sides.length, 1);
  advance(30_000);
  const side = connect();
  advance(25_000);
  assert.equal(assist.diagnostics().state, 'idle');
  side.onmessage({ data:[87,84,65,49,...Array(32).fill(7)] });
  assert.equal(primary.length, 1);
  watch(); advance(165);
  sides.at(-1).onmessage({ isDatagram:true, data:[87,84,65,49,...Array(32).fill(7)] });
  assert.equal(assist.diagnostics().state, 'cooldown');
  assert.equal(ws.readyState, 1);
});

test('a longer burst allows one spaced second copy, with a per-connection cooldown', t => {
  const { connect, watch, advance, copies, client } = fixture(t);
  connect();
  watch(); advance(110); advance(114);
  assert.equal(copies.length, 1);
  advance(1); advance(200);
  assert.equal(copies.length, 2);
  client.lastAckedServerSeq++; client.seq++;
  watch(); advance(110); advance(115);
  assert.equal(copies.length, 3);
  advance(1000);
  assert.equal(copies.length, 3);
});
