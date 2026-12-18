import test from 'node:test';
import assert from 'node:assert/strict';
import {AssetCache} from '../asset-cache.mjs';

const turn = () => new Promise(resolve => setImmediate(resolve));

test('a silent storage estimate cannot block boot', async t => {
  t.mock.timers.enable({apis:['setTimeout']});
  const previous = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
  Object.defineProperty(globalThis, 'navigator', {
    configurable:true, value:{storage:{estimate:()=>new Promise(()=>{})}},
  });
  t.after(() => {
    if (previous) Object.defineProperty(globalThis, 'navigator', previous);
    else delete globalThis.navigator;
  });
  const cache = new AssetCache();
  const data = new Uint8Array([7]);
  let finished = false;
  const save = cache.put('key',data).then(() => { finished = true; });
  await turn();
  t.mock.timers.tick(2100);
  await turn();
  assert.ok(finished);
  await save;
  assert.deepEqual(await cache.get('key'), data);
});

function fakeDatabase(cache, onStart) {
  const stats = {closed:0, aborted:0, started:0};
  cache.persistent = true;
  cache.db = {
    close() { stats.closed++; },
    transaction() {
      stats.started++;
      const tx = {
        objectStore() { return { get: () => ({}) }; },
        abort() { stats.aborted++; },
      };
      onStart?.(tx);
      return tx;
    },
  };
  return stats;
}

for (const action of ['get','put']) {
  test(`a stalled persistent ${action} yields to memory for this page`, async t => {
    const cache = new AssetCache();
    await cache.ready;
    const stats = fakeDatabase(cache);
    t.mock.timers.enable({apis:['setTimeout']});
    const data = new Uint8Array([3, 4]);
    let finished = false;
    const work = cache[action]('key',data).then(() => { finished = true; });
    await turn();
    t.mock.timers.tick(2100);
    await turn();
    assert.ok(finished);
    await work;
    assert.equal(cache.persistent,false);
    if (action === 'get') await cache.put('key',data);
    assert.deepEqual(await cache.get('key'), data);
    assert.equal(await cache.get('absent'), undefined);
    assert.deepEqual(stats, {closed:1, aborted:1, started:1});
  });
}

test('an ordinary storage quota abort keeps older persistent reads available', async t => {
  const cache = new AssetCache();
  await cache.ready;
  t.mock.timers.enable({apis:['setTimeout']});
  const stats = fakeDatabase(cache, tx => queueMicrotask(() => tx.onabort()));
  await cache.put('new', new Uint8Array([8]));
  assert.equal(cache.persistent, false);
  await cache.get('old');
  t.mock.timers.tick(2100);
  assert.deepEqual(stats, {closed:0, aborted:0, started:2});
});
