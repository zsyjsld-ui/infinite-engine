import test from 'node:test';
import assert from 'node:assert/strict';
import { SessionPool, watchSocket } from '../session.mjs';

const page = 'https://play.test/game/';
const paths = ['/session', 'https://backup.test/session'];
const ok = (mapEpoch, channelId = 1) => ({
  ok:true, json:async () => ({ws:'wss://edge.test/ws', token:btoa('demo'), mapId:8, channelId, mapEpoch}),
});

test('slow scene changes renew only the affected entry, including time spent fetching it',async t => {
  const pool = new SessionPool(paths,page);
  let now = 200, wall = 10000, count = 0;
  t.mock.method(performance,'now',()=>now);
  t.mock.method(Date,'now',()=>wall);
  t.mock.method(globalThis,'fetch',async () => {
    now += 1200;
    return {ok:true, json:async()=>({...await ok('1').json(),token:btoa(String(++count)),ticketTtlMs:10000})};
  });
  const first = await pool.fresh();
  now += 6799;
  assert.equal(pool.needsRenewal(first),false);
  now++;
  assert.equal(pool.needsRenewal(first),true);
  const next = await pool.fresh();
  assert.notEqual(next.token,first.token);
  assert.equal(pool.needsRenewal(next),false);
  assert.equal(pool.needsRenewal(first),true);
  wall += 8001; // Sleep on systems where the monotonic clock pauses.
  assert.equal(pool.needsRenewal(next),true);
});

test('unmanaged grants and invalid lifetime hints never force a second admission',async t => {
  const pool = new SessionPool(paths,page);
  let now = 0;
  t.mock.method(performance,'now',()=>now);
  for (const ticketTtlMs of [undefined,null,'10000',0,-1,1.5,true,60001]) {
    const fetch = t.mock.method(globalThis,'fetch',async()=>({
      ok:true,json:async()=>({...await ok('1').json(),ticketTtlMs}),
    }));
    const grant = await pool.fresh();
    now += 120000;
    assert.equal(pool.needsRenewal(grant),false);
    fetch.mock.restore();
  }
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
  // Older mock timers reinsert an interval that clears itself inside the
  // callback. Drive the watchdog clock directly and verify cancellation.
  const intervals = new Set();
  t.mock.method(globalThis,'setInterval',(fn,period) => {
    assert.equal(period,500);
    intervals.add(fn);
    return fn;
  });
  t.mock.method(globalThis,'clearInterval',handle => assert.ok(intervals.delete(handle)));
  const tick = n => {
    for (let i=0;i<n;i++) {
      now+=500;
      for (const fn of [...intervals]) fn();
    }
  };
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
  assert.equal(intervals.size,0);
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

const routes = ['wss://direct.test','wss://alt.test'];
const grant = () => ({ws:routes[0]+'/line/2/ws', mapId:3, channelId:2, mapEpoch:'4',
  nodeId:6, token:btoa('once'), entryPaths:routes, wt:'https://direct.test/wt'});

test('edge probe uses no player credentials and preserves one grant per attempt', async t=>{
  const pool = new SessionPool([],page);
  let attempts=0, reports=0;
  const probes=[];
  t.mock.method(globalThis,'fetch',async (url,opt)=>{
    if(url==='/session') {attempts++;return {ok:true,json:grant};}
    if(url==='/session/quality') {
      reports++;
      assert.deepEqual(Object.keys(JSON.parse(opt.body)).sort(),['jitter','miss','ms','node']);
      return {ok:true};
    }
    probes.push([url,opt.credentials,opt.redirect,opt.referrerPolicy]);
    return {status:url.includes('alt.test') ? 204 : 503};
  });
  const first=await pool.fresh();
  assert.equal(first.ws,'wss://alt.test/line/2/ws');
  assert.equal(first.token,grant().token);
  assert.equal(first.wt,undefined);
  assert.equal((await pool.fresh()).ws,first.ws);
  assert.equal(reports,1);
  pool.failedPath(first);
  assert.equal((await pool.fresh()).ws,grant().ws);
  assert.equal(probes.length,6);
  for(const [url,...opts] of probes) {
    assert.match(url,/^https:\/\/(alt|direct)\.test\/entry-ping$/);
    assert.deepEqual(opts,['omit','error','no-referrer']);
  }
  assert.equal(attempts,3);
});

test('no viable probes, malformed sets and a different issuer leave the grant intact',async t=>{
  let paths=routes, requests=0;
  t.mock.method(globalThis,'fetch',async url=>{
    if(url.endsWith('/session')) return {ok:true,json:()=>({...grant(),entryPaths:paths})};
    if(!url.endsWith('/quality')) requests++;
    throw Error('no CORS support');
  });
  for(const input of [[...routes,'wss://credentials@bad.test'],routes.slice().reverse(),
        [...routes,...routes],['ws://direct.test'],['wss://direct.test/path']]) {
    paths=input;
    assert.equal((await new SessionPool([],page).fresh()).ws,grant().ws);
  }
  paths=routes;
  assert.equal((await new SessionPool(['https://backup.test/session'],page).fresh()).ws,grant().ws);
  assert.equal(requests,0);
  assert.deepEqual(await new SessionPool([],page).fresh(),grant());
  assert.equal(requests,6);
});

test('choice compares spare capacity and quality without spending a login ticket',async t=>{
  const pool = new SessionPool([],page);
  const permission='IEPICK1.12345.13.'+'a'.repeat(64);
  let used=95;
  t.mock.method(globalThis,'fetch',async (url,opts)=>{
    assert.equal(opts.credentials,'omit');
    if (url==='/session/choices') {
      assert.equal(opts.headers.Authorization,'Bearer '+permission);
      return {ok:true,json:()=>({choices:[
        {slot:1,paths:[routes[0]],compute:20,used},
        {slot:3,paths:[routes[1]],compute:50,used:5},
        {slot:2,paths:[],used:0,compute:0}]})};
    }
    assert.equal(opts.headers,undefined);
    return {status:204};
  });
  assert.equal((await pool.recommend(permission)).slot,3);
  used=5;
  assert.equal((await pool.recommend(permission)).slot,1);
  await assert.rejects(pool.recommend('bad'));
});

test('cancellation during edge probes never delivers a superseded ticket',async t=>{
  const pool = new SessionPool([],page);
  t.mock.method(globalThis,'fetch',async url=>{
    if(url==='/session') return {ok:true,json:grant};
    pool.cancel();
    return {status:204};
  });
  await assert.rejects(pool.fresh());
});

test('new role avoids paced lines, keeps a single eligible line and never selects a closed slot',async t=>{
  const pool=new SessionPool([],page);
  const permission='IEPICK1.12345.123.'+'a'.repeat(64);
  const choices=[{slot:1,slow:true,used:5,compute:1},{slot:2,compute:70,used:67},{slot:3,closed:true}];
  t.mock.method(globalThis,'fetch',async ()=>({ok:true,json:()=>({choices})}));
  assert.equal((await pool.recommend(permission)).slot,2);
  choices[1].maintenance=true;
  assert.equal((await pool.recommend(permission)).slot,1);
  choices[0].closed=true;
  assert.equal(await pool.recommend(permission),null);
});

test('sustained game delay behind a fast edge changes only the next matching grant', async t=>{
  const pool = new SessionPool([],page);
  let now=0, node=6, lane=2;
  t.mock.method(performance,'now',()=>now);
  t.mock.method(globalThis,'fetch',async url=>{
    if (url==='/session') return {ok:true,json:()=>({...grant(),nodeId:node,ws:routes[0]+'/line/'+lane+'/ws'})};
    return {status:204};
  });
  const first=await pool.fresh();
  const feed=(ms,count,step=500)=>{
    for (let i=0;i<count;i++) {
      now+=step;
      pool.observePath(first,ms);
    }
  };
  feed(290,2);
  feed(45,4);
  feed(290,2);
  assert.equal((await pool.fresh()).ws,first.ws);
  feed(290,1,2000);
  feed(290,4);
  assert.equal((await pool.fresh()).ws,first.ws);
  feed(290,1);
  assert.equal(first.ws,grant().ws);
  lane=3;
  assert.equal((await pool.fresh()).ws,routes[0]+'/line/3/ws');
  lane=2; node=7;
  assert.equal((await pool.fresh()).ws,first.ws);
  node=6;
  const next=await pool.fresh();
  assert.equal(next.ws,routes[1]+'/line/2/ws');
  assert.equal(next.wt,undefined);
  lane=3;
  assert.equal((await pool.fresh()).ws,routes[0]+'/line/3/ws');
  lane=2;
  feed(55,6);
  pool.preferred.clear();
  assert.equal((await pool.fresh()).ws,first.ws);
  feed(290,6);
  assert.equal((await pool.fresh()).ws,next.ws);
  now+=31000;
  pool.preferred.clear();
  assert.equal((await pool.fresh()).ws,first.ws);
});

test('a slow game upstream cannot authorize a route or promote an unreachable edge', async t=>{
  const pool = new SessionPool([],page);
  let now=0;
  t.mock.method(performance,'now',()=>now);
  t.mock.method(globalThis,'fetch',async url=>{
    if (url==='/session') return {ok:true,json:grant};
    return {status:url.includes('alt.test') ? 503 : 204};
  });
  const first=await pool.fresh();
  for (let i=0; i<6; i++) {
    now+=500;
    pool.observePath(first,1800);
    pool.observePath({...first},20);
  }
  assert.equal((await pool.fresh()).ws,first.ws);
});

test('recurrent latency behind a fast edge changes a later grant even with fast samples between spikes', async t=>{
  const pool=new SessionPool([],page);
  let now=0;
  t.mock.method(performance,'now',()=>now);
  t.mock.method(globalThis,'fetch',async url=>url==='/session'?{ok:true,json:grant}:{status:204});
  const first=await pool.fresh();
  for (const ms of [415,270,108,262,510,214,41]) {
    now+=500;
    pool.observePath(first,ms);
  }
  assert.equal(first.ws,grant().ws);
  const next=await pool.fresh();
  assert.equal(next.ws,routes[1]+'/line/2/ws');
  assert.equal(next.wt,undefined);
  assert.equal([...pool.gameCosts.values()][0].ms,262);
});

test('a batched clock burst or two isolated spikes cannot move an otherwise stable player',async t=>{
  const pool = new SessionPool([],page);
  let now=0;
  t.mock.method(performance,'now',()=>now);
  t.mock.method(globalThis,'fetch',async url=>url==='/session'?{ok:true,json:grant}:{status:204});
  const first=await pool.fresh();
  for (let i=0;i<6;i++) {
    now+=10;
    pool.observePath(first,300);
  }
  assert.equal((await pool.fresh()).ws,first.ws);
  now+=2000;
  for (const ms of [400,45,40,390,45,40]) {
    now+=500;
    pool.observePath(first,ms);
  }
  assert.equal((await pool.fresh()).ws,first.ws);
});

test('do not promote an alternate missing one probe based on a slow game upstream',async t=>{
  const pool=new SessionPool([],page);
  let now=0, probes=0;
  t.mock.method(performance,'now',()=>now);
  t.mock.method(globalThis,'fetch',async url=>{
    if (url==='/session') return {ok:true,json:grant};
    return {status:url.includes('alt.test') && ++probes===1 ? 503 : 204};
  });
  const first=await pool.fresh();
  for (const ms of [520,48,510,45,500,49]) {
    now+=500;
    pool.observePath(first,ms);
  }
  assert.equal(pool.gameCosts.size,1);
  assert.equal((await pool.fresh()).ws,grant().ws);
  assert.equal(probes,3);
});
