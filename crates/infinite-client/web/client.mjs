// Browser boundary only: sockets (WebTransport QUIC BiStream + UDP Datagrams & WebSocket fallback),
// buffers and render samples. All authoritative decoding, collision, planning and prediction execute in shared Rust/WASM.

import { CommandAssist } from './command-assist.mjs';
import { EchoWindow } from './session.mjs';

// Keep transport timing per connection. Only a matching movement receipt
// can clear an input cooldown. A clock echo tunes retries, not delivery.
const routes = new WeakMap();
function route(socket) {
  let path = routes.get(socket);
  if (!path) {
    path = { pause: 0, misses: 0, lastMiss: -Infinity, lastMove: -Infinity,
      clockAt: -Infinity, echo: -1, mean: 0, jitter: 0, samples: 0, count: 0 };
    routes.set(socket, path);
  }
  return path;
}

function coolDown(socket, now) {
  const path = route(socket);
  if (now < (socket.preferStreamUntil ?? 0)) return;
  path.pause = Math.min(60_000, Math.max(8000, 2 * path.pause));
  path.count++;
  path.misses = 0;
  socket.preferStreamUntil = now + path.pause;
}

// The edge stamps Pong on read, before the simulation queue. Compare
// each direction against its own recent floor. An unknown fixed clock
// offset cancels out. These are delay variations, not one-way latencies.
function observeDirections(path, sent, edge, now) {
  let d = path.directions;
  if (!Number.isFinite(edge) || edge < 0 || !Number.isSafeInteger(Math.round(edge*1000))) {
    path.directions = null;
    return;
  }
  const up = edge-sent, down = now-edge, rtt = now-sent;
  if (!d || now-path.clockAt > 1500 || edge <= d.edge ||
      Math.abs(up-d.lastUp) > 4000 || Math.abs(down-d.lastDown) > 4000) {
    d = path.directions = { samples:[], until:0, rising:false };
  }
  d.edge = edge;
  d.lastUp = up;
  d.lastDown = down;
  const samples = d.samples;
  while (samples.length && now-samples[0].at > 12000) samples.shift();
  d.up = d.down = null;
  if (samples.length >= 3) {
    let minUp=up, minDown=down, minRtt=rtt;
    for (const s of samples) {
      minUp=Math.min(s.up,minUp);
      minDown=Math.min(s.down,minDown);
      minRtt=Math.min(s.rtt,minRtt);
    }
    d.up = Math.round(up-minUp);
    d.down = Math.round(down-minDown);
    // A clock correction can raise one direction while lowering the
    // other. Require an increase in the actual round trip as well.
    const extra = Math.min(d.up,rtt-minRtt);
    const rising = extra >= 20;
    if (extra >= 50 || (rising && d.rising)) d.until = now+1200;
    d.rising = rising;
    // Shared congestion affects a whole game connection. A slow download
    // alone is not evidence that this player's upload capacity has shrunk.
    const queued = rtt - minRtt >= 55;
    if (rtt - minRtt >= 120 || (queued && d.queued)) d.busyUntil = now + 1500;
    d.queued = queued;
  }
  if (samples.length === 24) samples.shift();
  samples.push({at:now,up,down,rtt});
}

export function uplinkBusy(socket, now=performance.now()) {
  const path = routes.get(socket);
  return !!path?.directions && now-path.clockAt <= 1100 && now < path.directions.until;
}

export function connectionBusy(socket, now=performance.now()) {
  const path = routes.get(socket);
  return uplinkBusy(socket,now) ||
    (!!path?.directions && now-path.clockAt <= 1100 && now < (path.directions.busyUntil ?? 0));
}

function observeClock(path, now, receipt) {
  const sent = receipt.echoMs;
  const age = now - sent;
  if (!Number.isFinite(sent) || sent <= path.echo || age < 0 || age > 4000) return false;
  observeDirections(path, sent, receipt.edgeMs, now);
  if (now - path.clockAt > 3000) {
    path.mean = age;
    path.jitter = 0;
    path.samples = 1;
  } else {
    path.jitter += (Math.abs(age - path.mean) - path.jitter) / 4;
    path.mean += (age - path.mean) / 8;
    path.samples++;
  }
  path.latest = age;
  path.clockAt = now;
  path.echo = sent;
  return true;
}

function retryDelay(socket, now, base) {
  const path = route(socket);
  if (path.samples < 3 || now - path.clockAt > 3000) return base;
  // Allow a server tick for the receipt. Never extend the stream deadline.
  const normal = Math.max(base, Math.min(220, Math.ceil(path.mean + 2 * path.jitter + 25)));
  // A recent upstream queue can exceed the smoothed RTT. Avoid sending a
  // second move before the first can be acknowledged. Leave the ordered
  // fallback deadline intact even if the most recent echo was very late.
  return uplinkBusy(socket, now) ? Math.max(normal, Math.min(260, Math.ceil(path.latest + 50))) : normal;
}

/**
 * Drop-in WebSocket-compatible Hybrid HTTP/3 WebTransport wrapper:
 * - `send(bytes)` -> Length-prefixed `[u32_le][ISG1]` over QUIC Reliable Bidirectional Stream
 * - `sendUnreliable(bytes)` -> Raw `ISD1` over QUIC Unreliable UDP Datagrams
 */
export class HybridWebTransportSocket {
  constructor(wtUrl, certHashBytes = null) {
    this.url = wtUrl;
    this.binaryType = 'arraybuffer';
    this.isWebTransport = true;
    this.transportKind = 'webtransport';
    this.preferStreamUntil = 0;
    this.retryViaWebSocket = false;
    this.readyState = 0; // CONNECTING
    this.bufferedAmount = 0;
    this.maxDatagramSize = 1120;
    this._listeners = { open: [], message: [], error: [], close: [] };
    this._wt = null;
    this._biWriter = null;
    this._biReader = null;
    this._dgramWriter = null;
    this._dgramReader = null;
    this._reliableChain = Promise.resolve();
    this._closed = false;

    // Let callers register error/close handlers before a synchronous failure.
    queueMicrotask(() => {
      if (!this._closed) void this._connect(wtUrl, certHashBytes);
    });
  }

  addEventListener(type, fn) {
    if (this._listeners[type] && typeof fn === 'function') {
      this._listeners[type].push(fn);
    }
  }

  removeEventListener(type, fn) {
    const arr = this._listeners[type];
    if (!arr) return;
    const idx = arr.indexOf(fn);
    if (idx >= 0) arr.splice(idx, 1);
  }

  _emit(type, ev) {
    const arr = this._listeners[type];
    if (!arr) return;
    const handlers = arr.slice();
    if (typeof this['on' + type] === 'function') handlers.push(this['on' + type]);
    for (const fn of handlers) {
      try {
        fn(ev);
      } catch {
        /* isolate listener errors */
      }
    }
  }

  _deliverInbound(u8, isDatagram) {
    if (this._closed || this.readyState !== 1) return;
    const copy = u8.byteOffset === 0 && u8.byteLength === u8.buffer.byteLength
      ? u8.buffer
      : u8.slice().buffer;
    this._emit('message', { data: copy, isDatagram });
  }

  async _connect(wtUrl, certHashBytes) {
    try {
      const opts = { congestionControl: 'low-latency' };
      if (certHashBytes != null) {
        if (certHashBytes.byteLength !== 32) throw new RangeError('Expected a 32-byte certificate hash');
        const hashBuf = ArrayBuffer.isView(certHashBytes)
          ? new Uint8Array(certHashBytes.buffer, certHashBytes.byteOffset, 32).slice().buffer
          : new Uint8Array(certHashBytes).slice().buffer;
        opts.serverCertificateHashes = [{ algorithm: 'sha-256', value: hashBuf }];
      }
      const wt = new WebTransport(wtUrl, opts);
      this._wt = wt;
      // A failed handshake can reject both promises. Observe closed immediately.
      wt.closed
        .then(info => {
          this._finalizeClose(info?.closeCode ?? 1000, info?.reason ?? 'wt-closed');
        })
        .catch(() => {
          this._finalizeClose(1006, 'wt-aborted');
        });
      await wt.ready;
      if (this._closed) {
        try { wt.close(); } catch { /* ignore */ }
        return;
      }
      if (typeof wt.datagrams?.maxDatagramSize === 'number' && wt.datagrams.maxDatagramSize > 128) {
        this.maxDatagramSize = Math.min(1120, wt.datagrams.maxDatagramSize - 16);
      }
      const bi = await wt.createBidirectionalStream();
      if (this._closed) {
        try { wt.close(); } catch { /* ignore */ }
        return;
      }
      this._biWriter = bi.writable.getWriter();
      this._biReader = bi.readable.getReader();
      this._dgramWriter = wt.datagrams.writable.getWriter();
      this._dgramReader = wt.datagrams.readable.getReader();

      this.readyState = 1; // OPEN
      this._emit('open', {});

      void this._pumpBiStream();
      void this._pumpDatagrams();
    } catch (err) {
      if (!this._closed) {
        this._emit('error', { error: err });
        this._finalizeClose(1006, err instanceof Error ? err.message : 'wt-connect-failed');
      }
    }
  }

  async _pumpBiStream() {
    // A stream read may split the length prefix, the body, or both. Copy
    // each byte once, even when a large snapshot arrives in tiny fragments.
    const prefix = new Uint8Array(4);
    const view = new DataView(prefix.buffer);
    let frame = null;
    let used = 0;
    try {
      while (!this._closed && this._biReader) {
        const { value, done } = await this._biReader.read();
        if (done || !value) break;
        let offset = 0;
        while (offset < value.byteLength && !this._closed) {
          if (frame === null) {
            const n = Math.min(4 - used, value.byteLength - offset);
            prefix.set(value.subarray(offset, offset + n), used);
            used += n;
            offset += n;
            if (used < 4) break;
            const length = view.getUint32(0, true);
            if (length === 0 || length > 262144) {
              this.close(1002, 'wt-bistream-frame-bounds');
              return;
            }
            frame = new Uint8Array(length);
            used = 0;
          }
          const n = Math.min(frame.length - used, value.byteLength - offset);
          frame.set(value.subarray(offset, offset + n), used);
          used += n;
          offset += n;
          if (used === frame.length) {
            this._deliverInbound(frame, false);
            frame = null;
            used = 0;
          }
        }
      }
      if (frame !== null || used !== 0) {
        this._finalizeClose(1006, 'wt-stream-truncated');
        return;
      }
    } catch {
      this._finalizeClose(1006, 'wt-stream-aborted');
      return;
    }
    this._finalizeClose(1000, 'wt-bistream-eof');
  }

  async _pumpDatagrams() {
    try {
      while (!this._closed && this._dgramReader) {
        const { value, done } = await this._dgramReader.read();
        if (done || !value) break;
        this._deliverInbound(value, true);
      }
    } catch {
      /* datagram stream ended with session */
    }
  }

  send(data) {
    if (this._closed || this.readyState !== 1 || !this._biWriter) return;
    const payload =
      data instanceof Uint8Array
        ? data
        : data instanceof ArrayBuffer
          ? new Uint8Array(data)
          : new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    const framed = new Uint8Array(4 + payload.byteLength);
    new DataView(framed.buffer).setUint32(0, payload.byteLength, true);
    framed.set(payload, 4);
    this._writeStream(framed);
  }

  // Preserve both lengths, signatures and sequence numbers. One stream
  // write avoids waiting for a separate movement write to resolve first.
  sendOrderedPair(move, action) {
    if (this._closed || this.readyState !== 1 || !this._biWriter) return;
    const framed = new Uint8Array(8 + move.byteLength + action.byteLength);
    const view = new DataView(framed.buffer);
    view.setUint32(0, move.byteLength, true);
    framed.set(move, 4);
    view.setUint32(4 + move.byteLength, action.byteLength, true);
    framed.set(action, 8 + move.byteLength);
    this._writeStream(framed);
  }

  _writeStream(framed) {
    this.bufferedAmount += framed.byteLength;
    const writer = this._biWriter;
    this._reliableChain = this._reliableChain
      .then(() => (this._closed ? undefined : writer.write(framed)))
      .catch(error => {
        if (this._closed) return;
        this._emit('error', { error });
        this._finalizeClose(1006, 'wt-write-failed');
      })
      .finally(() => {
        this.bufferedAmount = Math.max(0, this.bufferedAmount - framed.byteLength);
      });
  }

  sendUnreliable(data) {
    if (this._closed || this.readyState !== 1 || !this._dgramWriter) return false;
    const payload =
      data instanceof Uint8Array
        ? data
        : data instanceof ArrayBuffer
          ? new Uint8Array(data)
          : new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    if (payload.byteLength === 0 || payload.byteLength > this.maxDatagramSize) {
      return false;
    }
    try {
      void this._dgramWriter.write(payload.slice()).catch(() => {
        if (!this._closed) coolDown(this, performance.now());
      });
      return true;
    } catch {
      return false;
    }
  }

  _finalizeClose(code = 1000, reason = '') {
    if (this._closed) return;
    this._closed = true;
    this.readyState = 3; // CLOSED
    try { this._biReader?.cancel().catch(() => {}); } catch { /* ignore */ }
    try { this._dgramReader?.cancel().catch(() => {}); } catch { /* ignore */ }
    try { this._biWriter?.close().catch(() => {}); } catch { /* ignore */ }
    try { this._dgramWriter?.close().catch(() => {}); } catch { /* ignore */ }
    try { this._wt?.close({ closeCode: code >= 1000 ? 0 : code, reason: String(reason).slice(0, 64) }); } catch { /* ignore */ }
    this._emit('close', { code, reason });
  }

  close(code = 1000, reason = '') {
    this.closedByCaller = true;
    this._finalizeClose(code, reason);
  }
}

export function connectWebTransportSocket(wtUrl, certHashBytes = null) {
  if (typeof globalThis.WebTransport !== 'function') {
    return null;
  }
  return new HybridWebTransportSocket(wtUrl, certHashBytes);
}

/**
 * Keep one policy across reconnects. Each call to open needs a fresh session.
 * The host supplies a trusted WS endpoint and may also advertise a pinned WT
 * endpoint. Never replay a hello or share crypto state between connections.
 */
export class AdaptiveTransport {
  #blocked = new Map();
  #forceWebSocket = false;
  #progress = new WeakMap();
  #tcp = new Map();
  #preferTcp = new Map();
  #tcpAttacks = new Map();
  #slowAttacks = new Map();

  // Only compare real, exact attack confirmations on matching paths. A single
  // late receipt, a background tab or a slow render turn cannot move a player.
  #observeAttack(state, path, now, stalled) {
    const sample = path.receipt;
    path.receipt = null;
    if (stalled) {
      state.attacks?.reset();
      return;
    }
    if (!sample || !state.tcpPath || now - sample.at > 50 || now - path.clockAt > 1500) return;
    const recent = (state.attacks ??= new EchoWindow()).add(now, sample.ms);
    if (!recent) return;
    const key = state.tcp ? state.tcpPath : state.pair;
    const table = state.tcp ? this.#tcpAttacks : this.#slowAttacks;
    table.delete(key);
    if (!state.tcp && (recent.repeated < 180 || !(this.#tcpAttacks.get(state.tcpPath)?.until > now))) return;
    if (table.size >= 32) table.delete(table.keys().next().value);
    table.set(key, { delay:recent.repeated, until:now + (state.tcp ? 60_000 : 30_000) });
  }

  diagnostics(socket) {
    const path = socket && routes.get(socket);
    if (!path) return null;
    const now = performance.now();
    return {
      latestMs: now - path.clockAt <= 1100 ? Math.round(path.latest) : null,
      uplinkExtraMs: now-path.clockAt <= 1100 ? path.directions?.up ?? null : null,
      returnExtraMs: now-path.clockAt <= 1100 ? path.directions?.down ?? null : null,
      uplinkBusy: uplinkBusy(socket, now),
      connectionBusy: connectionBusy(socket, now),
      clockMs: now - path.clockAt <= 3000 ? Math.round(path.mean) : null,
      jitterMs: now - path.clockAt <= 3000 && path.samples >= 3 ? Math.round(path.jitter) : null,
      samples: now - path.clockAt <= 3000 ? path.samples : 0,
      echo: path.echo,
      buffered: socket.bufferedAmount ?? 0,
      input: !socket.isWebTransport ? 'websocket' :
        now < (socket.preferStreamUntil ?? 0) ? 'stream' : path.pause ? 'probing' : 'datagram',
      inputFallbacks: path.count,
      ...(path.assist && { assist:path.assist.diagnostics() }),
      attackRetries: path.attackRetries ?? 0,
      attackMs: now - path.attackAt <= 3000 ? Math.round(path.attackMs) : null,
    };
  }

  open({ ws, wt, wtCertHashSha256, wtCommandAssist }) {
    const now = performance.now();
    for (const [key, expiry] of this.#blocked) {
      if (expiry <= now) this.#blocked.delete(key);
    }
    let origin, wtPath;
    let pin;
    const forced = this.#forceWebSocket;
    if (wt && typeof globalThis.WebTransport === 'function') {
      try {
        const url = new URL(wt);
        if (url.protocol === 'https:') {
          origin = url.origin;
          wtPath = origin + url.pathname;
        }
        pin = typeof wtCertHashSha256 === 'string'
          ? Uint8Array.from(atob(wtCertHashSha256), c => c.charCodeAt(0))
          : wtCertHashSha256;
      } catch { /* unusable optional endpoint */ }
    }
    this.#forceWebSocket = false;
    let tcpPath;
    try {
      const url = new URL(ws);
      // Never store ticket parameters. A different lane on the same
      // host must establish its own TCP reference.
      if (url.protocol === 'wss:') tcpPath = url.origin + url.pathname;
    } catch { /* keep relative WS endpoints usable */ }
    const pair = tcpPath && wtPath && JSON.stringify([wtPath,tcpPath]);
    const preference = this.#preferTcp.get(pair);
    const tcp = this.#tcp.get(tcpPath);
    const reference = this.#tcpAttacks.get(tcpPath);
    const combat = this.#slowAttacks.get(pair);
    const proven = reference?.until > now;
    const cost = Math.max(tcp?.cost ?? 0, proven ? reference.delay : 0);
    const threshold = Math.max(150, cost * 2, cost + 80);
    const better = tcp && now - tcp.at <= 60_000 && (
      (preference?.until > now && preference.delay >= threshold) ||
      (proven && combat?.until > now && combat.delay >= threshold)
    );
    if (forced || !origin || pin?.byteLength !== 32 || this.#blocked.has(origin) || better) {
      const socket = new WebSocket(ws);
      this.#progress.set(socket, { tcp: true, tcpPath });
      if (tcpPath && origin && wtCommandAssist === 1 && pin?.byteLength === 32) {
        route(socket).assist = new CommandAssist(socket, () => connectWebTransportSocket(wt, pin));
      }
      return socket;
    }
    const socket = connectWebTransportSocket(wt, pin);
    const state = { ready: false, progress: now, lastCheck: now, tcpPath, pair, window:new EchoWindow(), slow: 0, since: now,
      timely: 0, silence: 4000, lastPacket: now };
    this.#progress.set(socket, state);
    socket.addEventListener('open', () => { state.progress = performance.now(); });
    const watch = setInterval(() => {
      const time = performance.now();
      // Background timer throttling and laptop suspension do not describe the network.
      if (globalThis.document?.hidden || time - state.lastCheck > 1500) {
        state.progress = time;
        state.slow = state.timely = 0;
        state.window.reset();
        state.silence = 4000;
        const path = routes.get(socket);
        if (path) {
          path.clockAt = -Infinity;
          path.lastMove = -Infinity;
        }
      }
      state.lastCheck = time;
      // Accelerate only total outages. A busy server can still deliver
      // game packets while its reliable clock stream is delayed.
      const timeout = socket.readyState === 0 ? 3000 : state.ready ? 4000 : 5000;
      const silent = state.ready && time - Math.max(state.progress, state.lastPacket) >= state.silence;
      if (silent || time - state.progress >= timeout) {
        socket._finalizeClose(1006, state.ready ? 'wt-pong-timeout' : 'wt-start-timeout');
      }
    }, 250);
    socket.addEventListener('close', event => {
      clearInterval(watch);
      this.#progress.delete(socket);
      if (socket.closedByCaller || event.code === 1013) return;
      if (event.code === 1006 || !state.ready) {
        this.#blocked.set(origin, performance.now() + 60_000);
        if (this.#blocked.size > 32) this.#blocked.delete(this.#blocked.keys().next().value);
        this.#forceWebSocket = true;
        socket.retryViaWebSocket = true;
      }
    });
    return socket;
  }

  // Call after successful decoding. Send the usual reliable ping every 500 ms.
  observe(socket, packet, ready, isDatagram = false, localStall = false) {
    const state = this.#progress.get(socket);
    if (!state || !ready || !packet) return;
    const now = performance.now();
    const clock = !isDatagram && (packet.result === 5 ? packet : packet.updates?.find(u => u.result === 5));
    state.lastPacket = now;
    if (!state.ready || clock) state.progress = now;
    state.ready = true;
    const stalled = globalThis.document?.hidden || localStall;
    const link = routes.get(socket);
    if (link && (link.receipt || stalled)) this.#observeAttack(state, link, now, stalled);
    if (stalled && link) link.typical = undefined;
    if (!clock) return;
    if (stalled) {
      const path = routes.get(socket);
      if (path) path.directions = null;
      state.window?.reset();
      state.slow = state.timely = 0;
      state.silence = 4000;
      return;
    }
    const path = route(socket);
    const gap = now - path.clockAt;
    if (!observeClock(path, now, clock)) return;
    if (gap > 1500) state.slow = 0;
    if (state.tcp) {
      // Local WS previews still need game clocks for upload protection.
      if (!state.tcpPath) return;
      if (path.samples >= 4 && gap <= 1500) {
        this.#tcp.set(state.tcpPath, { at: now, cost: path.mean + 2 * path.jitter });
        if (this.#tcp.size > 32) this.#tcp.delete(this.#tcp.keys().next().value);
      }
      // Only validated, foreground, strictly newer WSS clock replies
      // can inform ingress choice on a subsequent grant.
      return now - clock.echoMs;
    }

    // Four consecutive 500 ms clock samples qualify a healthy path.
    // Leave at least three missed probes plus a round-trip margin.
    // A late reply, timer stall or suspension restores the full grace.
    const rtt = now - clock.echoMs;
    state.timely = rtt > 500 || path.jitter > 100 ? 0 : gap > 850 ? 1 : state.timely + 1;
    state.silence = state.timely >= 4
      ? Math.min(4000, Math.max(2000, 1500 + 2 * (path.mean + 4 * path.jitter)))
      : 4000;

    // Streams and datagrams share QUIC congestion control. Do not tear down
    // a session for high RTT alone. Require a recent, materially faster TCP
    // alternative, sustained slow echoes and no timely movement progress.
    const tcp = this.#tcp.get(state.tcpPath);
    // Intermittent QUIC latency only affects a future grant. Require
    // a recent faster WSS measurement for this exact pair of endpoints.
    const recent = state.window.add(now, rtt);
    path.typical = recent?.repeated;
    if (recent && tcp && now - tcp.at <= 60_000) {
      const slow = Math.max(150, tcp.cost * 2, tcp.cost + 80);
      if (recent.repeated >= slow) {
        this.#preferTcp.delete(state.pair);
        if (this.#preferTcp.size >= 32) this.#preferTcp.delete(this.#preferTcp.keys().next().value);
        this.#preferTcp.set(state.pair, {
          delay:recent.repeated, until:Math.min(tcp.at+60_000, now+30_000),
        });
      } else if (recent.peak < slow) this.#preferTcp.delete(state.pair);
    }
    if (!tcp || now - tcp.at > 300_000 || now - path.lastMove < 3000 ||
        now - clock.echoMs < Math.max(1200, 3 * tcp.cost) || now - state.lastCheck > 1500) {
      state.slow = 0;
      return;
    }
    if (state.slow++ === 0) state.since = now;
    if (state.slow >= 6 && now - state.since >= 3000 && socket.readyState === 1) {
      this.#tcp.delete(state.tcpPath);
      socket._finalizeClose(1006, 'wt-sustained-latency');
    }
  }
}

// Radius counts navigation cells, independently of interaction distances.
export function targetRadius(value) {
  return Number.isFinite(value) ? Math.max(0, Math.min(32, Math.trunc(value))) : 24;
}

export class NativeClient {
  constructor(instance, mapBytes, mode = 'movement') {
    this.e = instance.exports;
    this.mode = mode;
    this.seq = 0n;
    this.lastOrderedSeq = 0n;
    this.lastAckedServerSeq = 0n;
    this.unackedMove = null;
    this._unackedMoveTimer = null;
    this.datagramModeEnabled = false;
    this.ready = false;
    this.wireSealed = false;
    this.resetMap(mapBytes, mode);
  }
  _clearUnackedMove() {
    if (this._unackedMoveTimer !== null) {
      clearTimeout(this._unackedMoveTimer);
      this._unackedMoveTimer = null;
    }
    this.unackedMove = null;
  }
  _clearAttack() {
    if (this._attack?.timer != null) clearTimeout(this._attack.timer);
    this._attack = null;
  }
  _trackAttack(socket, seq, packet, mirrored) {
    const row = this.combatTiming?.pending.get(seq);
    if (!row || row.queuedBytes || globalThis.document?.hidden) return;
    const state = this._attack = { socket, seq, row };
    const path = route(socket);
    if (!mirrored || path.samples < 3 || row.at - path.clockAt > 1500 ||
        row.at - (path.retryAt ?? -Infinity) < 750) return;
    // Wait one normal RTT plus jitter and one server tick. Do not push
    // more traffic into a persistently slow link or chase a stale attack.
    // A delayed stream Pong can inflate the moving average for seconds.
    // Cap that effect using the third slowest of six fresh clock receipts.
    const budget = Math.min(path.mean + 2 * path.jitter, (path.typical ?? Infinity) + 10);
    const delay = Math.max(70, Math.ceil(budget + 50));
    if (delay > 180) return;
    const original = packet.slice();
    state.timer = setTimeout(() => {
      const now = performance.now();
      if (this._attack !== state || !this.ready || this.seq !== seq || this.lastAckedServerSeq >= seq ||
          this.combatTiming?.pending.get(seq) !== row || globalThis.document?.hidden ||
          socket.readyState !== 1 || socket.bufferedAmount || path.pause ||
          now < (socket.preferStreamUntil ?? 0) || now - row.at > delay + 40 ||
          now - path.clockAt > 1500 || socket._dgramWriter?.desiredSize < 0) return;
      // Re-seal the original command with a fresh transport nonce. Never
      // create another gameplay input, advance prediction or touch the stream.
      path.retryAt = now;
      try {
        if (socket.sendUnreliable(this.sealDatagram(original))) {
          path.attackRetries = (path.attackRetries ?? 0) + 1;
        }
      } catch { coolDown(socket, now); }
    }, delay);
    state.timer.unref?.();
  }
  _observeInputAck() {
    if (!this.e.received_sequence) return;
    const received = BigInt.asUintN(64, this.e.received_sequence());
    const attack = this._attack;
    if (attack && received >= attack.seq) {
      if (received === attack.seq && this.combatTiming?.pending.get(received) === attack.row) {
        const path = route(attack.socket);
        path.attackAt = performance.now();
        path.attackMs = path.attackAt - attack.row.at;
        path.receipt = { at:path.attackAt, ms:path.attackMs };
      }
      this._clearAttack();
    }
    if (this.combatTiming?.pending.size) {
      const exact=this.combatTiming.confirm(received,performance.now());
      if (exact) this.onCombatConfirm?.(exact);
    }
    if (received >= this.seq) this._assist?.cancel();
    if (received > this.lastAckedServerSeq) this.lastAckedServerSeq = received;
    const state = this.unackedMove;
    if (!state || received < state.seq) return;
    if (received === state.seq) {
      const path = route(state.socket);
      const now = performance.now();
      if (now >= (state.socket.preferStreamUntil ?? 0)) {
        path.misses = 0;
        path.pause = 0;
        if (now - state.sent <= 300) path.lastMove = now;
      }
    }
    this._clearUnackedMove();
  }
  _scheduleUnackedMoveHeartbeat(seq, kind, packetCopy, socket, pending) {
    this._clearUnackedMove();
    const state = {
      seq, kind, packet: packetCopy, socket, retries: 0,
      firstSeq: pending?.firstSeq ?? seq,
      started: pending?.started ?? performance.now(), sent: performance.now(),
    };
    this.unackedMove = state;
    const base = kind === 0 || kind === 4 ? 40 : 95;
    const initialDelayMs = retryDelay(socket, state.sent, base);
    const deadline = state.sent + base + 270;
    const pulse = () => {
      this._unackedMoveTimer = null;
      if (
        !this.ready ||
        !this.unackedMove ||
        this.unackedMove !== state ||
        this.seq !== seq ||
        this.lastAckedServerSeq >= seq ||
        socket.readyState !== 1
      ) {
        if (this.unackedMove === state && this.lastAckedServerSeq >= seq) {
          this.unackedMove = null;
        }
        return;
      }
      // A held direction must reach the server before a later stop replaces it.
      // After up to three retries, order the tail on the stream (310–365 ms). A
      // single delayed ACK need not penalize a healthy high-RTT path for 8 s.
      const now = performance.now();
      const stalled = now - state.started >= 1000;
      const retryDatagram = ++state.retries <= 3 && !stalled && now < deadline;
      if (retryDatagram && typeof socket.sendUnreliable === 'function' &&
          now >= (socket.preferStreamUntil ?? 0) &&
          socket.sendUnreliable(this.sealDatagram(state.packet))) {
        this._unackedMoveTimer = setTimeout(pulse, Math.min(90, deadline - now));
      } else {
        // Once queued on the stream, later datagrams must not overtake this input.
        const path = route(socket);
        path.misses = now - path.lastMiss < 3000 ? path.misses + 1 : 1;
        path.lastMiss = now;
        if (retryDatagram || stalled || path.misses >= 2 || path.pause > 0) coolDown(socket, now);
        this.lastOrderedSeq = seq;
        socket.send(this.sealWire(state.packet));
        this.unackedMove = null;
      }
    };
    this._unackedMoveTimer = setTimeout(pulse, initialDelayMs);
  }
  _resetSessionInput() {
    this._clearAttack();
    this._clearUnackedMove();
    this.seq = 0n;
    this.lastOrderedSeq = 0n;
    this.lastAckedServerSeq = 0n;
    this.lastMovementSeq = 0n;
    this.ready = false;
  }
  resetMap(mapBytes, mode = this.mode) {
    this._assist?.close();
    this._assist = null;
    this._resetSessionInput();
    this.mode = mode;
    this.datagramModeEnabled = false;
    this.wireSealed = false;
    this.load(mapBytes);
    this.checked(mode === 'battle' ? this.e.init_battle_map(mapBytes.byteLength) : this.e.init_map(mapBytes.byteLength));
  }
  static async create(wasmUrl, mapBytes) {
    const response = await fetch(wasmUrl, { cache: 'no-cache' });
    if (!response.ok) throw new Error(`WASM HTTP ${response.status}`);
    const { instance } = await WebAssembly.instantiate(await response.arrayBuffer(), {});
    return new NativeClient(instance, mapBytes);
  }
  load(bytes) {
    const data = new Uint8Array(bytes.buffer ?? bytes, bytes.byteOffset ?? 0, bytes.byteLength);
    if (data.byteLength > this.e.input_capacity()) throw new Error('Input exceeds WASM capacity');
    const pointer = this.e.reserve_input ? this.e.reserve_input(data.byteLength) : this.e.input_ptr();
    new Uint8Array(this.e.memory.buffer, pointer, data.length).set(data);
  }
  checked(result) {
    if (result >= 0) return result;
    const len = this.e.last_error();
    throw new Error(new TextDecoder().decode(new Uint8Array(this.e.memory.buffer, this.e.output_ptr(), len)));
  }
  output(length) {
    this.checked(length);
    return new Uint8Array(this.e.memory.buffer, this.e.output_ptr(), length).slice();
  }
  configureSecurity(bootstrapBytes = null) {
    if (!this.e.configure_wire_security) {
      this.wireSealed = false;
      return false;
    }
    if (!bootstrapBytes) {
      this.checked(this.e.configure_wire_security(0, 0));
      this.wireSealed = false;
      return false;
    }
    this.load(bootstrapBytes);
    this.checked(this.e.configure_wire_security(1, bootstrapBytes.byteLength));
    this.wireSealed = true;
    return true;
  }
  sealWire(packet) {
    if (!this.wireSealed) return packet;
    if (!this.e.seal_wire_packet) throw new Error('Missing WASM stream encoder');
    this.load(packet);
    return this.output(this.e.seal_wire_packet(packet.byteLength));
  }
  sealDatagram(packet) {
    if (!this.wireSealed) return packet;
    if (!this.e.seal_wire_datagram) throw new Error('Missing WASM datagram encoder');
    this.load(packet);
    return this.output(this.e.seal_wire_datagram(packet.byteLength));
  }
  openWire(wirePacket, isDatagram = false) {
    if (!this.wireSealed) return wirePacket;
    const open = isDatagram ? this.e.open_wire_datagram : this.e.open_wire_packet;
    if (!open) throw new Error('Missing WASM transport decoder');
    this.load(wirePacket);
    return this.output(open(wirePacket.byteLength));
  }
  setDatagramMode(enabled) {
    const want = Boolean(enabled);
    if (this.datagramModeEnabled === want) return true;
    if (!this.e.set_datagram_mode) return false;
    this.checked(this.e.set_datagram_mode(want ? 1 : 0));
    this.datagramModeEnabled = want;
    return true;
  }
  simulationWitness() {
    return this.e.simulation_witness ? this.e.simulation_witness() >>> 0 : 0;
  }
  hello(token) {
    if (token.byteLength !== 32) throw new Error('Demo token length');
    this.load(token);
    return this.sealWire(this.output(this.e.make_hello()));
  }
  receive(rawBytes, nowUs) {
    return this.receivePlain(this.openWire(rawBytes), nowUs);
  }
  receivePlain(bytes, nowUs, sealAckAsDatagram = false, receipt = null) {
    const payloadLength = bytes.byteLength;
    this.load(bytes);
    const result = this.checked(this.e.receive_frame(payloadLength, BigInt(nowUs)));
    if (result === 5 && !sealAckAsDatagram && payloadLength === 24) {
      const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
      return { result, payloadLength, ack: null, ackUnreliable: false,
        echoMs: Number(view.getBigUint64(8,true))/1000, edgeMs: Number(view.getBigUint64(16,true))/1000 };
    }
    // A datagram can precede its baseline. An ignored delta has no
    // authority to acknowledge until the first owner state was applied.
    if (result === 4 && !this.ready) {
      return { result, payloadLength, ack: null, ackUnreliable: false };
    }
    if ([2, 3, 4, 8].includes(result)) this._observeInputAck();
    if (result === 1) {
      this._resetSessionInput();
    }
    const sealAck = receipt ?? (pkt => (sealAckAsDatagram ? this.sealDatagram(pkt) : this.sealWire(pkt)));
    if (result === 7) {
      return {
        result,
        payloadLength,
        ack: sealAck(this.output(this.e.make_visibility_ack())),
        ackUnreliable: sealAckAsDatagram,
      };
    }
    if (result === 2 || result === 3 || result === 4 || result === 8) {
      this.ready = true;
      return {
        result,
        payloadLength,
        ack: sealAck(this.output(this.e.make_ack())),
        ackUnreliable: sealAckAsDatagram,
      };
    }
    return { result, payloadLength, ack: null, ackUnreliable: false };
  }
  setCatchupMode(enabled) {
    if (!this.e.set_catchup_mode) return false;
    this.checked(this.e.set_catchup_mode(enabled ? 1 : 0));
    return true;
  }
  catchupBacklogUs() {
    return this.e.catchup_backlog_us ? this.e.catchup_backlog_us() >>> 0 : 0;
  }
  _dispatchInput(socket, seq, kind, packet) {
    this._clearAttack();
    let mirrored = false;
    const hybrid = socket.isWebTransport && typeof socket.sendUnreliable === 'function';
    if (hybrid) this.setDatagramMode(true);
    const movement = kind >= 0 && kind <= 4;
    if (movement && kind !== 3) {
      this.lastMovementAt = performance.now();
      this.lastMovementSeq = seq;
    }
    if (!movement && this.combatTiming) {
      const now=performance.now();
      this.combatTiming.sent(seq,kind,now,socket.bufferedAmount ?? 0,uplinkBusy(socket,now));
    }
    const pending = this.unackedMove;
    const hasPending = pending && pending.seq > this.lastAckedServerSeq;
    const stalled = hasPending && pending.firstSeq > this.lastAckedServerSeq;
    if (stalled && performance.now() - pending.started >= 1000) {
      coolDown(socket, performance.now());
    }
    const canRace = hybrid && this.lastAckedServerSeq >= this.lastOrderedSeq &&
      performance.now() >= (socket.preferStreamUntil ?? 0);
    this._clearUnackedMove();

    // KeepAlive (3) only extends a lease. It cannot replace a lost direction.
    // Casts also depend on the last move, so replay it first on the same stream.
    if (hasPending && (!movement || kind === 3)) {
      if (!movement && hybrid && typeof socket.sendOrderedPair === 'function') {
        this.lastOrderedSeq = seq;
        socket.sendOrderedPair(this.sealWire(pending.packet), this.sealWire(packet));
        return;
      }
      socket.send(this.sealWire(pending.packet));
    } else if (canRace) {
      if (movement && socket.sendUnreliable(this.sealDatagram(packet))) {
        this._scheduleUnackedMoveHeartbeat(seq, kind, packet.slice(), socket, stalled ? pending : null);
        return;
      }
      // Only mirror a cast when all older ordered inputs have been confirmed.
      if (movement) coolDown(socket, performance.now());
      if (!movement && !route(socket).pause) mirrored = socket.sendUnreliable(this.sealDatagram(packet));
    }
    this.lastOrderedSeq = seq;
    socket.send(this.sealWire(packet));
    if (kind === 5) this._trackAttack(socket, seq, packet, mirrored);
    const path = routes.get(socket);
    if (!hybrid && path?.assist) {
      this._assist = path.assist;
      path.assist.watch(this, path, seq, kind, packet);
    }
  }
  send(socket, kind, x, y, nowUs) {
    if (!this.ready || socket.readyState !== 1 || socket.bufferedAmount > 4096) return false;
    const seq = this.seq + 1n;
    const packet = this.output(
      this.e.make_input_at
        ? this.e.make_input_at(seq, kind, x, y, BigInt(nowUs))
        : this.e.make_input(seq, kind, x, y),
    );
    this._dispatchInput(socket, seq, kind, packet);
    this.load(packet);
    try {
      this.checked(this.e.commit_input(packet.length, BigInt(nowUs)));
    } catch (error) {
      this.disconnect();
      socket.close();
      throw error;
    }
    this.seq = seq;
    return true;
  }
  ping(nowUs) {
    return this.sealWire(this.output(this.e.make_ping(BigInt(nowUs))));
  }
  disconnect() {
    this._assist?.close();
    this._assist = null;
    this._clearAttack();
    this.combatTiming?.suspend();
    this._clearUnackedMove();
    this.ready = false;
    this.wireSealed = false;
    this.setDatagramMode(false);
    if (this.e.configure_wire_security) this.e.configure_wire_security(0, 0);
    this.checked(this.e.disconnect());
  }
  sample(nowUs) {
    const length = this.checked(this.e.sample(BigInt(nowUs)));
    const d = new DataView(this.e.memory.buffer, this.e.output_ptr(), length);
    const p = at => ({ x: d.getInt32(at, true), y: d.getInt32(at + 4, true) });
    const u128 = at => Number(d.getBigUint64(at, true)) + Number(d.getBigUint64(at + 8, true)) * 2 ** 64;
    const catchupBacklogUs = this.e.catchup_backlog_us ? this.e.catchup_backlog_us() >>> 0 : 0;
    const out = {
      authority: p(0),
      logical: p(8),
      presentation: p(16),
      tick: d.getBigUint64(24, true),
      intent: d.getBigUint64(32, true),
      phase: d.getUint32(40, true),
      authorityPhase: d.getUint32(96, true),
      pending: d.getUint32(44, true),
      frozen: Boolean(d.getUint32(48, true)),
      navigationWork: d.getUint32(52, true),
      rawError: Math.sqrt(u128(56)),
      replayError: Math.sqrt(u128(72)),
      epoch: d.getBigUint64(88, true),
      predictedPresentation: p(100),
      displayWork: d.getUint32(108, true),
      displayWaiting: Boolean(d.getUint32(112, true)),
      displayFailures: d.getUint32(116, true),
      motion: { from: p(120), to: p(128), moving: Boolean(d.getUint32(136, true)) },
      catchupBacklogUs,
    };
    const authReceivedSeq = this.e.received_sequence
      ? BigInt.asUintN(64, this.e.received_sequence())
      : 0n;
    if (authReceivedSeq > this.lastAckedServerSeq) {
      this.lastAckedServerSeq = authReceivedSeq;
    } else if (!this.e.received_sequence) {
      if (out.pending === 0 && this.seq > this.lastAckedServerSeq) {
        this.lastAckedServerSeq = this.seq;
      } else if (out.intent > BigInt(out.pending) && out.intent - BigInt(out.pending) > this.lastAckedServerSeq) {
        this.lastAckedServerSeq = out.intent - BigInt(out.pending);
      }
    }
    if (
      this.unackedMove &&
      (authReceivedSeq >= this.unackedMove.seq || (!this.e.received_sequence && out.pending === 0))
    ) {
      this._clearUnackedMove();
    }
    return out;
  }
  segmentClear(a, b) {
    return Boolean(this.e.display_segment_clear(a.x, a.y, b.x, b.y));
  }
  remotes(nowUs) {
    const length = this.checked(this.e.sample_remotes(BigInt(nowUs)));
    const d = new DataView(this.e.memory.buffer, this.e.output_ptr(), length);
    const out = [];
    for (let i = 0; i < d.getUint32(0, true); i++) {
      const at = 4 + i * 40;
      out.push({
        id: `${d.getUint32(at, true)}:${d.getUint32(at + 4, true)}`,
        x: d.getInt32(at + 8, true) / 16,
        y: d.getInt32(at + 12, true) / 16,
        movement: d.getUint32(at + 16, true),
        failures: d.getUint32(at + 20, true),
        motion: {
          moving: d.getUint32(at + 16, true) === 1,
          from: { x: d.getInt32(at + 24, true), y: d.getInt32(at + 28, true) },
          to: { x: d.getInt32(at + 32, true), y: d.getInt32(at + 36, true) },
        },
      });
    }
    return out;
  }
  selectGoal(point, radius, shoreline = false) {
    if (![point?.x, point?.y].every(n => Number.isInteger(n) && n >= -2147483648 && n <= 2147483647)) return null;
    const query = shoreline && this.e.select_route_goal ? this.e.select_route_goal : this.e.select_goal;
    const len = this.checked(query(point.x, point.y, targetRadius(radius)));
    if (!len) return null;
    const d = new DataView(this.e.memory.buffer, this.e.output_ptr(), len);
    return { x: d.getInt32(0, true), y: d.getInt32(4, true) };
  }
}
