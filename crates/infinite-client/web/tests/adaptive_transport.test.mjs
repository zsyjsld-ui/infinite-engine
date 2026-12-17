import test from 'node:test';
import assert from 'node:assert/strict';
import { AdaptiveTransport } from '../battle-client.mjs';
import { NativeClient } from '../client.mjs';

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

test('persistent slow reliable WT echoes require a proven faster TCP route and a new grant', async t => {
  const { policy, advance } = setup(t);
  const slow = async () => {
    const wt = policy.open(session);
    await new Promise(resolve => { wt.onopen = resolve; });
    policy.observe(wt, { result: 2 }, true);
    return wt;
  };
  const echo = (socket, delay) => {
    advance(500);
    policy.observe(socket, { result: 5, echoMs: performance.now() - delay }, true);
  };
  const first = await slow();
  for (let i = 0; i < 12; i++) echo(first, 1400);
  assert.equal(first.readyState, 1); // No measured alternative.
  first.close();
  const ws = policy.open({ ws: session.ws });
  for (let i = 0; i < 5; i++) echo(ws, 80);
  const wt = await slow();
  for (let i = 0; i < 5; i++) echo(wt, 1400);
  echo(wt, 80); // Break the streak.
  advance(1000); // A slower reply must still echo a newer ping.
  for (let i = 0; i < 6; i++) echo(wt, 1400);
  assert.equal(wt.readyState, 1);
  echo(wt, 1400);
  assert.equal(wt.retryViaWebSocket, true);
  assert.equal(policy.open(session).url, session.ws);
  advance(60_000);
  const recovered = await slow();
  assert.equal(recovered.readyState, 1);
  recovered.close();
});

test('a stable high RTT avoids premature retries without deferring the stream deadline', async t => {
  const { policy, advance } = setup(t);
  const socket = policy.open(session);
  await new Promise(resolve => { socket.onopen = resolve; });
  for (let i = 0; i < 4; i++) {
    advance(500);
    policy.observe(socket, { result: 5, echoMs: performance.now() - 180 }, true);
  }
  assert.equal(policy.diagnostics(socket).clockMs, 180);
  policy.observe(socket, { result: 5, echoMs: performance.now() - 5 }, true, true);
  assert.equal(policy.diagnostics(socket).clockMs, 180);
  const { NativeClient } = await import('../client.mjs');
  const client = Object.create(NativeClient.prototype);
  Object.assign(client, { ready: true, seq: 1n, lastAckedServerSeq: 0n, _unackedMoveTimer: null });
  const writes = [];
  socket.sendUnreliable = () => { writes.push('udp'); return true; };
  socket.send = () => writes.push('stream');
  const timers = [];
  t.mock.method(globalThis, 'setTimeout', (cb, delay) => { timers.push([cb, delay]); return 1; });
  client._scheduleUnackedMoveHeartbeat(1n, 1, new Uint8Array([1]), socket);
  const [retry, delay] = timers.shift();
  assert.equal(delay, 205);
  advance(250);
  retry();
  assert.equal(timers[0][1], 90);
  advance(250);
  timers.shift()[0]();
  assert.deepEqual(writes, ['udp', 'stream']);
  socket.close();
});

test('recent timely movement blocks a latency-driven reconnect and stale TCP evidence expires', async t => {
  const { policy, advance } = setup(t);
  const tcp = policy.open({ ws: session.ws });
  for (let i = 0; i < 5; i++) {
    advance(500);
    policy.observe(tcp, { result: 5, echoMs: performance.now() - 60 }, true);
  }
  const { NativeClient } = await import('../client.mjs');
  const native = Object.create(NativeClient.prototype);
  const bytes = new Uint8Array(27).subarray(3);
  bytes.set([78,77,48,52,130]);
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const socket = policy.open(session);
  await new Promise(resolve => { socket.onopen = resolve; });
  Object.assign(native, { ready: true, seq: 0n, lastAckedServerSeq: 0n, _unackedMoveTimer: null,
    load() {}, e: { receive_frame: () => 5, received_sequence: () => native.seq } });
  const slow = () => {
    advance(500);
    view.setBigUint64(8, BigInt((performance.now() - 1300) * 1000), true);
    const receipt = native.receivePlain(bytes, performance.now() * 1000);
    policy.observe(socket, receipt, true);
  };
  for (let i = 0; i < 12; i++) {
    if (i % 4 === 0) {
      native.unackedMove = { socket, seq: ++native.seq, sent: performance.now() - 100 };
      native._observeInputAck();
    }
    slow();
  }
  assert.equal(policy.diagnostics(socket).clockMs, 1300);
  assert.equal(socket.readyState, 1);
  socket.close();
  advance(301_000);
  const next = policy.open(session);
  await new Promise(resolve => { next.onopen = resolve; });
  for (let i = 0; i < 12; i++) {
    advance(500);
    policy.observe(next, { result: 5, echoMs: performance.now() - 1300 }, true);
  }
  assert.equal(next.readyState, 1);
  next.close();
});

test('a stable WT path tolerates short loss but detects complete silence sooner', async t => {
  const { policy, advance } = setup(t);
  const socket = policy.open(session);
  await new Promise(resolve => { socket.onopen = resolve; });
  for (let i = 0; i < 5; i++) {
    advance(500);
    policy.observe(socket, { result: 5, echoMs: performance.now()-40 }, true);
  }
  advance(1750);
  assert.equal(socket.readyState, 1);
  policy.observe(socket, { result: 2 }, true, true);
  advance(1750);
  assert.equal(socket.readyState, 1); // State still arrived during the stall.
  advance(250);
  assert.ok(socket.retryViaWebSocket);
  assert.equal(policy.open(session).url, session.ws);
});

test('a fast WT timeout needs four timely echoes and resets on late replies and sleep', async t => {
  const { policy, advance, resumeAfterSleep } = setup(t);
  for (const condition of ['new', 'slow', 'late', 'resume', 'healthy']) {
    const socket = policy.open({ ...session, wt:'https://' + condition + '.test/wt' });
    await new Promise(resolve => { socket.onopen = resolve; });
    const echo = ms => {
      advance(500);
      policy.observe(socket, { result:5, echoMs:performance.now()-ms }, true);
    };
    for (let i=0; i<(condition==='new'?3:6); i++) echo(condition==='slow'?650:40);
    if (condition==='late') {
      advance(750);
      echo(800);
    }
    if (condition==='resume') resumeAfterSleep();
    if (condition==='healthy') {
      advance(2000);
      assert.equal(socket.retryViaWebSocket,true);
    } else {
      advance(3750);
      assert.equal(socket.readyState,1,condition);
      socket.close();
    }
  }
});

test('ingress feedback uses only fresh reliable WSS clock receipts', async t => {
  const { policy, advance } = setup(t);
  const tcp = policy.open({ws:session.ws});
  advance(500);
  const echo = {updates:[{result:5,echoMs:225}]};
  assert.equal(policy.observe(tcp,echo,true,true),undefined);
  assert.equal(policy.observe(tcp,echo,false),undefined);
  assert.equal(policy.observe(tcp,echo,true),275);
  assert.equal(policy.observe(tcp,echo,true),undefined);
  assert.equal(policy.observe(tcp,{result:5,echoMs:501},true),undefined);
  const wt = policy.open(session);
  await new Promise(resolve => {wt.onopen=resolve});
  assert.equal(policy.observe(wt,echo,true),undefined);
  wt.close();
});

test('intermittent WT delay prefers a proven WSS lane only on the next grant', async t=>{
  const {policy,advance}=setup(t);
  const echo=(socket,ms,blocked=false)=>{
    advance(500);
    return policy.observe(socket,{result:5,echoMs:performance.now()-ms},true,false,blocked);
  };
  const open=async()=>{
    const wt=policy.open(session);
    assert.ok(wt.isWebTransport);
    await new Promise(resolve=>{wt.onopen=resolve});
    return wt;
  };
  const spikes=[240,45,260,42,245,50];
  const unknown=await open();
  for (const ms of spikes) echo(unknown,ms);
  unknown.close();
  const tcp=policy.open({ws:session.ws});
  for (let i=0;i<6;i++) echo(tcp,42);
  const wt=await open();
  for (const ms of spikes) echo(wt,ms,true);
  const unpenalized=await open();
  unpenalized.close();
  for (const ms of spikes) echo(wt,ms);
  assert.equal(wt.readyState,1);
  assert.equal(wt.retryViaWebSocket,false);
  assert.equal(policy.diagnostics(wt).latestMs,50);
  wt.close();
  const adjacent=policy.open({...session,ws:session.ws+'/other'});
  assert.ok(adjacent.isWebTransport);
  adjacent.close();
  const otherPath=policy.open({...session,wt:session.wt+'/other'});
  assert.ok(otherPath.isWebTransport);
  otherPath.close();
  const preferred=policy.open({...session,wt:session.wt+'?fresh'});
  assert.equal(preferred.url,session.ws);
  for(let i=0;i<5;i++) echo(preferred,290);
  const changed=await open();
  changed.close();
});

test('a temporary WT preference expires and never masks fresh play on a different lane',async t=>{
  const {policy,advance}=setup(t);
  const echo=(socket,ms)=>{
    advance(500);
    policy.observe(socket,{result:5,echoMs:performance.now()-ms},true);
  };
  const ws=policy.open({ws:session.ws});
  for(let i=0;i<5;i++) echo(ws,48);
  const wt=policy.open(session);
  await new Promise(resolve=>{wt.onopen=resolve});
  for(const ms of [260,50,260,50,260,50]) echo(wt,ms);
  wt.close();
  assert.equal(policy.open(session).url,session.ws);
  advance(30_000);
  const next=policy.open(session);
  assert.ok(next.isWebTransport);
  next.close();
});

test('plain WS still informs upload protection without supplying an ingress reference',t=>{
  const {policy,advance}=setup(t);
  const local=policy.open({ws:'ws://localhost/game'});
  advance(500);
  assert.equal(policy.observe(local,{result:5,echoMs:455},true),undefined);
  assert.equal(policy.diagnostics(local).latestMs,45);
  advance(1101);
  assert.equal(policy.diagnostics(local).latestMs,null);
});

test('a cast behind unconfirmed movement uses one ordered WT write with two sealed frames',async t=>{
  const {policy}=setup(t);
  const wt=policy.open(session);
  await new Promise(resolve=>{wt.onopen=resolve});
  const writes=[];
  t.mock.method(wt._biWriter,'write',async bytes=>{writes.push(bytes)});
  const client=Object.create(NativeClient.prototype);
  let nonce=0;
  Object.assign(client,{
    setDatagramMode(){},lastAckedServerSeq:0n,lastOrderedSeq:0n,
    unackedMove:{firstSeq:1n,seq:1n,started:0,packet:Uint8Array.of(9)},
    sealWire:packet=>Uint8Array.of(++nonce,...packet),
  });
  client._dispatchInput(wt,2n,5,Uint8Array.of(7,8));
  assert.equal(wt.bufferedAmount,13);
  await wt._reliableChain;
  assert.equal(writes.length,1);
  assert.deepEqual([...writes[0]],[2,0,0,0,1,9,3,0,0,0,2,7,8]);
  assert.equal(client.lastOrderedSeq,2n);
  assert.equal(client.unackedMove,null);
  assert.equal(wt.bufferedAmount,0);
  wt.close();
});

test('directional estimates remove clock offset and distinguish late WSS replies from a busy uplink',t=>{
  const {policy,advance}=setup(t);
  const tcp=policy.open({ws:session.ws});
  function tick(up=20,down=30,stall=false,offset=93220000) {
    advance(500);
    const sent=performance.now()-up-down;
    policy.observe(tcp,{result:5,echoMs:sent,edgeMs:sent+offset+up},true,false,stall);
    return policy.diagnostics(tcp);
  }
  for(let i=0;i<3;i++) assert.equal(tick().uplinkExtraMs,null);
  const response=tick(20,150);
  assert.equal(response.returnExtraMs,120);
  assert.equal(response.uplinkExtraMs,0);
  assert.equal(response.uplinkBusy,false);
  assert.equal(response.connectionBusy,true);
  assert.equal(tick(45).uplinkBusy,false);
  assert.equal(tick().uplinkBusy,false);
  assert.equal(tick(45).uplinkBusy,false);
  assert.equal(tick(45).uplinkBusy,true);
  assert.equal(tick().uplinkBusy,true);
  tick();
  assert.equal(tick().uplinkBusy,false);
  const late=tick(110);
  assert.equal(late.uplinkExtraMs,90);
  assert.equal(late.returnExtraMs,0);
  assert.equal(late.uplinkBusy,true);
  assert.equal(tick(80,30,true).uplinkBusy,false);
  assert.equal(policy.diagnostics(tcp).connectionBusy,false);
  assert.equal(tick().uplinkExtraMs,null);
  tick();tick();
  assert.equal(tick(20,30,false,93220100).uplinkBusy,false);
  assert.equal(tick(20,30,false,100).uplinkExtraMs,null);
  advance(2000);
  assert.equal(policy.diagnostics(tcp).uplinkExtraMs,null);
});

test('WT directions require ordered, reliable, current clock replies and reset on a gap',async t=>{
  const {policy,advance}=setup(t);
  const socket=policy.open(session);
  await new Promise(resolve=>{socket.onopen=resolve});
  const reply=(up,isDatagram=false,edge=true)=>{
    advance(500);
    const echoMs=performance.now()-up-25;
    policy.observe(socket,{result:5,echoMs,edgeMs:edge?echoMs+up+200:undefined},true,isDatagram);
    return policy.diagnostics(socket);
  };
  for(let i=0;i<4;i++) reply(30);
  assert.equal(reply(120,true).uplinkBusy,false);
  assert.equal(reply(120).uplinkBusy,true);
  advance(1250);
  assert.equal(policy.diagnostics(socket).uplinkBusy,false);
  assert.equal(reply(100).uplinkExtraMs,null);
  assert.equal(reply(120,false,false).uplinkExtraMs,null);
  socket.close();
});

test('exact attack tails with fast clocks influence only the next matching grant', async t => {
  const { CombatTiming } = await import('../combat-timing.mjs');
  const {policy,advance} = setup(t);
  const play = (socket, delays, stalled=false, skip=false) => {
    const client = Object.create(NativeClient.prototype);
    client.combatTiming = new CombatTiming();
    client.e = {};
    let seq = 0n;
    for (const ms of delays) {
      advance(500);
      const now = performance.now();
      seq += 2n;
      client.combatTiming.sent(seq,5,now-ms);
      client._trackAttack(socket,seq,null,false);
      client.e.received_sequence = () => skip ? seq+1n : seq;
      client._observeInputAck();
      policy.observe(socket,{result:2},true,false,stalled);
      policy.observe(socket,{result:5,echoMs:now-42},true);
    }
  };
  const open = async () => {
    const socket = policy.open(session);
    assert.ok(socket.isWebTransport);
    await new Promise(resolve => { socket.onopen = resolve; });
    return socket;
  };
  const fast = [60,54,80,65,52,48,50];
  const slow = [55,260,62,310,55,275,48];
  const tcp = policy.open({ws:session.ws});
  play(tcp,fast);
  const wt = await open();
  play(wt,slow,true);
  play(wt,slow,false,true);
  play(wt,[65,60,290,40,44,62,57]);
  (await open()).close();
  play(wt,slow);
  assert.equal(wt.readyState,1);
  assert.equal(policy.diagnostics(wt).latestMs,42);
  const other = policy.open({...session,wt:session.wt+'/next'});
  assert.ok(other.isWebTransport);
  other.close();
  const selected = policy.open({...session,wt:session.wt+'?ticket=next'});
  assert.equal(selected.url,session.ws);
  wt.close();
  play(selected,slow);
  (await open()).close();
  play(selected,fast);
  advance(31000);
  (await open()).close();
});

test('temporary command assistance requires WSS and a pinned, explicitly capable WT peer', t => {
  const { policy } = setup(t);
  const capable = { ...session, wtCommandAssist:1 };
  const primary = policy.open(capable);
  assert.equal(primary.isWebTransport, true);
  primary._finalizeClose(1006, 'wt-start-timeout');
  for (const grant of [session, { ...capable, wtCommandAssist:true },
      { ...capable, ws:'ws://example.test/ws' }, { ...capable, wtCertHashSha256:null }]) {
    const ws = policy.open(grant);
    assert.equal(policy.diagnostics(ws)?.assist, undefined);
  }
  const ws = policy.open(capable);
  assert.equal(ws.url, session.ws);
  assert.deepEqual(policy.diagnostics(ws).assist, { state:'idle', copies:0 });
});
