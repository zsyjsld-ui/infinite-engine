import test from 'node:test';
import assert from 'node:assert/strict';
import { BattleReceipts } from '../battle-ack.mjs';

function frame(kind, ...values) {
  const b = new Uint8Array(kind === 'NB' ? 32 : 20);
  b.set(kind === 'NB' ? [78,66,48,49,3] : [kind.charCodeAt(0),kind.charCodeAt(1),kind === 'IQ' ? 2 : 1]);
  const view = new DataView(b.buffer);
  values.forEach((x,i) => view.setBigUint64((kind === 'NB' ? 8 : 4) + i*8, BigInt(x), true));
  return b;
}

const combined = (...fields) => Uint8Array.of(73,65,67,75,...fields);

function setup(t) {
  t.mock.timers.enable({apis:['setTimeout']});
  let now = 0;
  t.mock.method(performance, 'now', () => now);
  const receipts = new BattleReceipts();
  const socket = {readyState:1};
  const sent = [];
  const put = (b, delay = 65, datagram = false, ws = socket) =>
    receipts.prepare(b, ws, datagram, delay, bytes => sent.push(bytes));
  return {put, receipts, sent, socket, tick(ms) { now += ms; t.mock.timers.tick(ms); }, stall(ms) { now += ms; }};
}

test('a reliable owner receipt immediately carries the newest independent watermarks', t => {
  const {put, sent, tick} = setup(t);
  assert.equal(put(frame('IA',5,128)), null);
  assert.equal(put(frame('CA',5,19)), null);
  assert.equal(put(combined(6,5,17,12)), null);
  assert.deepEqual(put(frame('NB',7,256,3)), combined(15,5,128,1,19,12,7,128,2,3));
  tick(500);
  assert.deepEqual(sent,[]);
});

test('an existing owner or private bundle keeps its fields and bypasses the timer', t => {
  const {put, sent, tick} = setup(t);
  put(frame('CA',9,5));
  assert.deepEqual(put(combined(25,9,1,2,3,4,5)), combined(27,9,1,5,2,3,4,5));
  put(frame('IQ',9,7));
  assert.deepEqual(put(combined(16,9,17)),combined(20,9,7,17));
  tick(500);
  assert.deepEqual(sent,[]);
});

test('a datagram never drains reliable work and continuous updates cannot postpone it', t => {
  const {put, sent, tick} = setup(t);
  put(frame('CA',1,1));
  tick(50);
  assert.deepEqual(put(frame('NB',10,2,3),0,true),combined(8,10,2,3));
  assert.deepEqual(put(frame('IA',1,4),90,true),combined(1,1,4));
  put(frame('CA',1,2),90);
  tick(14);
  assert.deepEqual(sent,[]);
  tick(1);
  assert.deepEqual(sent,[combined(2,1,2)]);
});

test('keep 64-bit identifiers and never coalesce across streams or connections', t => {
  const {put, sent, tick} = setup(t);
  const big = (1n<<64n)-1n;
  const full = [...Array(9).fill(255),1];
  put(frame('IA',big,big));
  put(combined(2,...full,6));
  put(frame('IQ',4,2));
  assert.deepEqual(sent,[combined(3,...full,...full,6)]);
  assert.deepEqual(put(frame('NB',1,1,1),0,false,{readyState:1}),combined(8,1,1,1));
  tick(100);
  assert.equal(sent.length,1);
});

test('stale callbacks cannot send after reset or close, and unrecognized frames pass through', t => {
  const {put, sent, tick, receipts, socket} = setup(t);
  for (const b of [combined(32,1),combined(2,127),combined(1,...Array(12).fill(255)),frame('BA',4,2)]) {
    assert.equal(put(b), b);
  }
  put(frame('IA',5,3));
  receipts.reset();
  tick(100);
  assert.equal(sent.length,0);
  put(frame('CA',5,4));
  socket.readyState = 3;
  tick(100);
  assert.equal(sent.length,0);
});

test('the first event after a blocked browser turn flushes an overdue receipt once', t => {
  const {put, sent, tick, stall} = setup(t);
  put(frame('IA',2,8));
  stall(101);
  assert.deepEqual(put(frame('CA',2,9)), combined(3,2,8,9));
  tick(100);
  assert.equal(sent.length,0);
});

test('an idle connection sends receipts immediately and can drain queued work on recovery', t => {
  const {put, sent, tick} = setup(t);
  assert.deepEqual(put(frame('IA',5,2),0),combined(1,5,2));
  put(frame('CA',5,7));
  assert.deepEqual(put(frame('IQ',5,22),0),combined(6,5,7,22));
  tick(100);
  assert.equal(sent.length,0);
});
