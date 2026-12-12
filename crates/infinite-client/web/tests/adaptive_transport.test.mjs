import test from 'node:test';
import assert from 'node:assert/strict';
import { AdaptiveTransport } from '../battle-client.mjs';

const session = {
  ws: 'wss://example.test/game',
  wt: 'https://node.test/wt',
  wtCertHashSha256: btoa('x'.repeat(32)),
};

function setup(t, handshake = true) {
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
    async createBidirectionalStream() { return pipe(); }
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
