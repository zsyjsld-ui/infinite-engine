import test from 'node:test';
import assert from 'node:assert/strict';
import { SessionPool, watchSocket } from '../session.mjs';

const page = 'https://play.test/game/';
const paths = ['/session', 'https://backup.test/session'];
const ok = (mapEpoch, channelId = 1) => ({
  ok:true, json:async () => ({ws:'wss://edge.test/ws', token:btoa('demo'), mapId:8, channelId, mapEpoch}),
});

test('rotate on outage, stick to healthy entry and never leak queries to another origin', async t => {
  const pool = new SessionPool(paths,page);
  const calls = [];
  t.mock.method(globalThis,'fetch',async (url, opts) => {
    assert.equal(opts.redirect,'error');
    assert.equal(opts.credentials,'include');
    assert.equal(opts.cache,'no-store');
    assert.equal(opts.referrerPolicy,'no-referrer');
    calls.push(url);
    if (calls.length === 1) throw Error('offline');
    return ok('9');
  });
  await pool.fresh('?local=1');
  await pool.fresh('?local=1');
  pool.rotate();
  await pool.fresh();
  assert.deepEqual(calls,['https://play.test/session?local=1',paths[1],paths[1],'https://play.test/session']);
  assert.throws(() => new SessionPool(['http://backup.test/session'],page));
  assert.throws(() => new SessionPool(['https://user@backup.test/session'],page));
});

test('never bypass denied authentication or a rate limit by hunting other entries',async t => {
  for (const status of [400,401,403,429]) {
    const fetch = t.mock.method(globalThis,'fetch',async () => ({ok:false,status}));
    await assert.rejects(new SessionPool(paths,page).fresh(),error =>
      status === 429 ? error.busy : error.terminal);
    assert.equal(fetch.mock.callCount(),1);
    fetch.mock.restore();
  }
});

test('u64 map epoch cannot regress, different channels advance independently',async t => {
  const pool = new SessionPool(paths,page);
  const values = [ok('9007199254740993'),ok('1',2),ok('9007199254740992'),
    ok('9007199254740994'),ok(undefined),ok('18446744073709551616')];
  t.mock.method(globalThis,'fetch',async () => values.shift());
  await pool.fresh();
  assert.equal((await pool.fresh()).mapEpoch,'1');
  assert.equal((await pool.fresh()).mapEpoch,'9007199254740994');
  await assert.rejects(pool.fresh(),/代次/);
});

test('stalled fetch aborts and a late response cannot replace the winning session',async t => {
  t.mock.timers.enable({apis:['setTimeout']});
  const pool = new SessionPool(paths,page);
  let calls = 0, release;
  t.mock.method(globalThis,'fetch',async (_,opts) => {
    if (++calls === 1) return new Promise((_,reject) => {
      opts.signal.addEventListener('abort',()=>reject(Error('timeout')));
    });
    if (calls === 3) return new Promise(resolve=>{release=resolve;});
    return ok('4');
  });
  const work=pool.fresh();
  t.mock.timers.tick(3500);
  assert.equal((await work).mapEpoch,'4');
  const old=pool.fresh();
  await pool.fresh();
  release(ok('99'));
  await assert.rejects(old);
  assert.equal((await pool.fresh()).mapEpoch,'4');
});

test('lost WS welcome or reliable clock triggers exactly one reconnect even with datagrams',t => {
  let now = 0, expired = 0;
  t.mock.method(performance,'now',()=>now);
  t.mock.timers.enable({apis:['setInterval']});
  const tick = n => { for (let i=0;i<n;i++) { now+=500; t.mock.timers.tick(500); } };
  watchSocket(()=>expired++);
  tick(15);
  assert.equal(expired,1);
  const monitor = watchSocket(()=>expired++);
  monitor.observe({result:1},true,false);
  tick(12);
  monitor.observe({updates:[{result:5}]},true,false);
  tick(10);
  monitor.observe({result:5},true,true);
  assert.equal(expired,1);
  tick(10);
  assert.equal(expired,2);
  const stopped = watchSocket(()=>expired++);
  stopped.stop();
  tick(20);
  assert.equal(expired,2);
});

test('read recovery hints, spread clients and keep the active origin on 429', async t => {
  const pool = new SessionPool(paths,page);
  const urls = [];
  const headers = new Headers({'Retry-After':'3', 'X-Reconnect-Ms':'2300', 'X-Reconnect-Queue':'32'});
  t.mock.method(globalThis, 'fetch', async url => {
    urls.push(url);
    return urls.length === 1 ? {ok:false,status:429,headers} : ok('3');
  });
  const error = await pool.fresh().catch(e => e);
  assert.equal(error.busy,true);
  assert.equal(error.waiting,32);
  assert.equal(error.retryMs,3000);
  const jitter = t.mock.method(Math,'random',()=>0);
  assert.equal(pool.retryDelay(error,0),3000);
  jitter.mock.mockImplementation(()=>0.9);
  assert.equal(pool.retryDelay(error,0),4350);
  assert.ok(pool.retryDelay(error,5)>=8000);
  await pool.fresh();
  assert.deepEqual(urls,['https://play.test/session','https://play.test/session']);
});

test('missing or malformed retry headers retain a bounded fallback', async t => {
  const pool = new SessionPool([],page);
  t.mock.method(globalThis,'fetch',async()=>({ok:false,status:429,
    headers:new Headers({'Retry-After':'-10','X-Reconnect-Ms':'Infinity','X-Reconnect-Queue':'abc'})}));
  const error = await pool.fresh().catch(e=>e);
  const delay = pool.retryDelay(error,0);
  assert.equal(error.waiting,undefined);
  assert.ok(delay>=5000 && delay<7500);
});

test('single origin transport failures also disperse retries before HTTP becomes reachable', t => {
  const pool = new SessionPool([], page);
  const jitter = t.mock.method(Math, 'random', () => 0);
  assert.equal(pool.delay(0), 1500);
  jitter.mock.mockImplementation(() => 0.8);
  assert.equal(pool.retryDelay({}, 0), 2100);
  assert.equal(pool.delay(8), 32400);
});

test('planned maintenance pauses the pool without probing standbys',async t=>{
  const pool=new SessionPool(paths,page);
  const fetch=t.mock.method(globalThis,'fetch',async()=>({ok:false,status:503,
    headers:new Headers({'X-World-Maintenance':'1','Retry-After':'1'})}));
  await assert.rejects(pool.fresh(),e=>e.maintenance && e.busy && pool.retryDelay(e,0)>=15000);
  assert.equal(fetch.mock.callCount(),1);
  assert.equal(pool.index,0);
});

test('maintenance checks follow only the active session and discard stale or cancelled results',async t=>{
  const pool=new SessionPool(paths,page), changes=[], calls=[];
  const replies=[['9',true],['10',true],['10',true],['10',false],['10',true]];
  let tick;
  t.mock.method(globalThis,'setTimeout',fn=>{tick=fn});
  t.mock.method(globalThis,'fetch',async(url,opts)=>{
    calls.push([url,opts.redirect]);
    const [epoch,maintenance]=replies.shift();
    return {ok:true,json:async()=>({epoch,maintenance})};
  });
  assert.equal(pool.watchMaintenance({},()=>{}),undefined);
  const stop=pool.watchMaintenance({mapEpoch:'10',maintenanceCheck:true},v=>changes.push(v));
  for(let i=0;i<4;i++) await tick();
  const pending=tick();
  stop();
  await pending;
  assert.deepEqual(changes,[true,false]);
  assert.equal(calls.length,5);
  assert.ok(calls.every(([url,redirect])=>url==='https://play.test/session/maintenance' && redirect==='error'));
});
