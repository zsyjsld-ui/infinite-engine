import test from 'node:test';
import assert from 'node:assert/strict';
import { AdaptiveTransport } from '../battle-client.mjs';

const session = {
  ws: 'wss://example.test/game',
  wt: 'https://node.test/wt',
  wtCertHashSha256: btoa('x'.repeat(32)),
};

function setup(t, handshake = true, chunks = null) {
  let now = 0;
  t.mock.method(performance, 'now', () => now);
  t.mock.timers.enable({ apis: ['setInterval'] });
  const original = { WebTransport: globalThis.WebTransport, WebSocket: globalThis.WebSocket };
  t.after(() => {
    for (const [key, value] of Object.entries(original)) {
      if (value === undefined) delete globalThis[key];
      else globalThis[key] = value;
    }
  });
  globalThis.WebSocket = class {
    constructor(url) { this.url = url; }
  };
  const pipe = () => ({ readable: new ReadableStream(), writable: new WritableStream() });
  globalThis.WebTransport = class {
    ready = handshake ? Promise.resolve() : new Promise(() => {});
    closed = new Promise(() => {});
    datagrams = pipe();
    async createBidirectionalStream() {
      const bi = pipe();
      if (chunks) {
        bi.readable = new ReadableStream({
          start(controller) {
            for (const chunk of chunks) controller.enqueue(chunk);
            controller.close();
          },
        });
      }
      return bi;
    }
    close() {}
  };
  return {
    policy: new AdaptiveTransport(),
    advance(ms) {
      for (let i = 0; i < ms; i += 250) {
        now += 250;
        t.mock.timers.tick(250);
      }
    },
    resumeAfterSleep() {
      now += 60_000;
      t.mock.timers.tick(250);
    },
  };
}

test('stalled WT handshake requests TCP on the next grant and penalizes only that origin', t => {
  const { policy, advance } = setup(t, false);
  const socket = policy.open(session);
  let closed = 0;
  socket.onclose = () => { closed++; assert.equal(socket.retryViaWebSocket, true); };
  advance(3000);
  assert.equal(closed, 1);
  const other = { ...session, wt: 'https://other.test/wt', ws: 'wss://other.test/ws' };
  assert.equal(policy.open(other).url, other.ws);
  assert.equal(policy.open({ ...session, wt: session.wt + '?new' }).url, session.ws);
  const available = policy.open(other);
  assert.ok(available.isWebTransport);
  available.close();
  advance(60_000);
  const recovered = policy.open(session);
  assert.ok(recovered.isWebTransport);
  recovered.close();
  assert.equal(closed, 1);
});

test('a connected QUIC stream without initial authoritative state times out', async t => {
  const { policy, advance } = setup(t);
  const socket = policy.open(session);
  await new Promise(resolve => { socket.onopen = resolve; });
  policy.observe(socket, { result: 1 }, false);
  advance(5000);
  assert.ok(socket.retryViaWebSocket);
  assert.equal(policy.open(session).url, session.ws);
});

test('only reliable clock receipts refresh a ready session and sleep grants a fresh window', async t => {
  const { policy, advance, resumeAfterSleep } = setup(t);
  const socket = policy.open(session);
  await new Promise(resolve => { socket.onopen = resolve; });
  policy.observe(socket, { result: 2 }, true, true);
  for (let i = 0; i < 10; i++) {
    advance(750);
    policy.observe(socket, { updates: [{ result: 5 }] }, true);
  }
  resumeAfterSleep();
  advance(3750);
  assert.equal(socket.readyState, 1);
  policy.observe(socket, { result: 5 }, true, true);
  policy.observe(socket, { result: 3 }, true);
  advance(250);
  assert.ok(socket.retryViaWebSocket);
  assert.equal(policy.open(session).url, session.ws);
});

test('missing pin uses WS, deliberate shutdown leaves a healthy endpoint eligible', async t => {
  const { policy, advance } = setup(t);
  assert.equal(policy.open({ ...session, wtCertHashSha256: 'invalid' }).url, session.ws);
  const socket = policy.open(session);
  await new Promise(resolve => { socket.onopen = resolve; });
  socket.close();
  advance(10_000);
  assert.equal(socket.retryViaWebSocket, false);
  const next = policy.open(session);
  assert.ok(next.isWebTransport);
  next.close();
});

function readFrames(t, chunks) {
  const { policy } = setup(t, true, chunks);
  const socket = policy.open(session);
  const frames = [];
  socket.onmessage = ev => frames.push(new Uint8Array(ev.data));
  return new Promise(resolve => {
    socket.onclose = ev => resolve({ frames, code: ev.code, retry: socket.retryViaWebSocket });
  });
}

test('fragmented WT stream delivers a maximum frame and adjacent frames exactly once', async t => {
  const large = Uint8Array.from({length: 262144}, (_, i) => i % 251);
  const wire = new Uint8Array(4 + large.length + 11);
  new DataView(wire.buffer).setUint32(0, large.length, true);
  wire.set(large, 4);
  wire.set([1, 0, 0, 0, 7, 2, 0, 0, 0, 8, 9], 4 + large.length);
  const chunks = [wire.subarray(0, 1), wire.subarray(1, 3), wire.subarray(3, 4)];
  for (let i = 4; i < wire.length; i += 257) chunks.push(wire.subarray(i, i + 257));
  const { frames, code } = await readFrames(t, chunks);
  wire.fill(0);
  assert.equal(code, 1000);
  assert.deepEqual(frames, [large, Uint8Array.of(7), Uint8Array.of(8, 9)]);
});

for (const [label, bytes] of [['header', [2, 0]], ['payload', [2, 0, 0, 0, 9]]]) {
  test('WT EOF inside a ' + label + ' discards partial bytes and requests fallback', async t => {
    const result = await readFrames(t, [Uint8Array.from(bytes)]);
    assert.deepEqual(result, { frames: [], code: 1006, retry: true });
  });
}

test('oversized WT length closes the stream before processing further frames', async t => {
  const result = await readFrames(t, [Uint8Array.of(1, 0, 4, 0, 1, 0, 0, 0, 7)]);
  assert.equal(result.code, 1002);
  assert.deepEqual(result.frames, []);
});
