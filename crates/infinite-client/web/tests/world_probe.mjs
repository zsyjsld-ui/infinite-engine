// Launched by the ignored Rust world failover drill, not part of the demo.
import assert from 'node:assert/strict';
import { SessionPool } from '../session.mjs';
import { setTimeout as wait } from 'node:timers/promises';

const paths = process.argv.slice(2);
assert.equal(paths.length, 2);
for (const url of paths) assert.equal(new URL(url).hostname, '127.0.0.1');
const pool = new SessionPool(paths, paths[0]);
const request = globalThis.fetch;
globalThis.fetch = (url, init) => {
  assert.ok(paths.includes(url));
  return request(url, {...init, headers:{authorization:'Bearer local-drill'}});
};
const deadline = setTimeout(() => process.exit(9), 40000);
const previous = [];
while (previous.length < 2) {
  let grant;
  try { grant = await pool.fresh(); }
  catch (error) {
    if (error.terminal) throw error;
    await wait(pool.delay(0));
    continue;
  }
  assert.equal(grant.nodeId, previous.length + 1);
  assert.equal(grant.mapId, 18);
  if (previous.length) {
    assert.notEqual(grant.ws, previous[0].ws);
    assert.notEqual(grant.token, previous[0].token);
    assert.ok(BigInt(grant.mapEpoch) > BigInt(previous[0].mapEpoch));
  }
  const socket = new WebSocket(grant.ws);
  socket.binaryType = 'arraybuffer';
  const closed = new Promise(resolve => { socket.onclose = resolve; });
  await new Promise((resolve,reject) => {
    socket.onopen = () => socket.send(Buffer.from(grant.token,'base64'));
    socket.onmessage = ({data}) => {
      assert.ok(data.byteLength > 0);
      resolve();
    };
    socket.onerror = reject;
    closed.then(() => reject(Error('no welcome')));
  });
  console.log('world welcome from node', grant.nodeId, 'epoch', grant.mapEpoch);
  previous.push(grant);
  if (previous.length === 2) socket.close();
  await closed;
  pool.rotate();
}
clearTimeout(deadline);
