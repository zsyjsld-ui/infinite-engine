import { BattleReceipts } from './battle-ack.mjs';
import { NativeClient, connectionBusy } from './client.mjs';
import { CombatTiming } from './combat-timing.mjs';
export { AdaptiveTransport, HybridWebTransportSocket, connectWebTransportSocket } from './client.mjs';
// Socket/presentation bridge. Rust owns command validation, state replication,
// event deduplication, IB01 reliable private delta ordering, variable NA01 framing,
// 40B NB01 extended cast/charge encoding, and all movement prediction.

export function decodeMapDeltaPayload(bytes) {
  if (!bytes || bytes.byteLength < 12) throw new Error('MapDelta ABI length');
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const geometryEpoch = view.getBigUint64(0, true);
  const count = view.getUint32(8, true);
  if (bytes.byteLength !== 12 + count * 12) throw new Error('MapDelta ABI count');
  const changes = [];
  for (let i = 0; i < count; i++) {
    const at = 12 + i * 12;
    changes.push({
      x: view.getUint32(at, true),
      y: view.getUint32(at + 4, true),
      blocked: Boolean(view.getUint32(at + 8, true)),
    });
  }
  return { geometryEpoch, changes };
}

export function decodePrivateDeltaPayload(bytes) {
  if (!bytes || bytes.byteLength < 32) throw new Error('PrivateDelta IB01 ABI length');
  if (bytes[0] !== 73 || bytes[1] !== 66 || bytes[2] !== 48 || bytes[3] !== 49) {
    throw new Error('PrivateDelta IB01 magic');
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const channel = bytes[4];
  const flags = bytes[5];
  const payload = bytes.slice(32);
  let json = null;
  if (channel >= 5 && payload.byteLength >= 2 && payload[0] === 0x7b) {
    try {
      json = JSON.parse(new TextDecoder().decode(payload));
    } catch {
      json = null;
    }
  }
  return {
    channel,
    flags,
    snapshot: Boolean(flags & 0x01),
    epoch: view.getBigUint64(8, true),
    streamId: view.getBigUint64(16, true),
    sequence: view.getBigUint64(24, true),
    payload,
    ...(json !== null ? { json } : {}),
  };
}

export function applyMapDeltaToScene(scene, bytes = null, resetToBaseline = false) {
  const nav = scene?.navigation;
  if (!nav?.blocked || !Number.isInteger(scene?.gridWidth)) return null;
  if (!nav._initialBlocked) {
    nav._initialBlocked = Uint8Array.from(nav.blocked);
  }
  if (resetToBaseline) {
    for (let i = 0; i < nav._initialBlocked.length; i++) {
      nav.blocked[i] = nav._initialBlocked[i];
    }
    nav.geometryEpoch = 1n;
    nav._shorelineCache = null;
    return { geometryEpoch: 1n, changes: [] };
  }
  if (!bytes) return null;
  const decoded = decodeMapDeltaPayload(bytes);
  if (decoded.geometryEpoch < nav.geometryEpoch) return null;
  const width = scene.gridWidth;
  const height = scene.gridHeight ?? Math.floor(nav.blocked.length / width);
  for (const c of decoded.changes) {
    if (c.x < width && c.y < height) {
      nav.blocked[c.y * width + c.x] = c.blocked ? 1 : 0;
    }
  }
  nav.geometryEpoch = decoded.geometryEpoch;
  nav._shorelineCache = null;
  return decoded;
}

const CHARGE_PHASE_CODES = {
  start: 12,
  cancel: 13,
  fire: 14,
};

// Preserve headroom for ordered movement and combat on the same socket.
// Queue application requests before sealing so reliable sequence numbers
// still follow actual wire order. Never defer player input behind this FIFO.
const APPLICATION_WATERMARK = 3072;

export class NativeBattleClient extends NativeClient {
  constructor(instance, map) {
    super(instance, map, 'battle');
    this.receipts = new BattleReceipts();
    this.applicationSeq = 0n;
    this.applicationPending = false;
    this.applicationSentAt = 0;
    this.applicationQueue = [];
  }

  resetMap(mapBytes) {
    this.receipts?.reset();
    this.combatTiming?.suspend();
    this.combatTiming = new CombatTiming();
    this.bootstrap = null;
    this.edgeAccount = undefined;
    this.edgeLease = undefined;
    this.edgeRealm = undefined;
    this.applicationSeq = 0n;
    this.applicationPending = false;
    this.applicationSentAt = 0;
    this.applicationQueue = [];
    super.resetMap(mapBytes, 'battle');
  }

  static async create(url, map) {
    const response = await fetch(url, { cache: 'no-cache' });
    if (!response.ok) throw new Error(`WASM HTTP ${response.status}`);
    const { instance } = await WebAssembly.instantiate(await response.arrayBuffer(), {});
    return new NativeBattleClient(instance, map);
  }

  configureSecurity(bootstrap) {
    this.receipts.reset();
    this.bootstrap = bootstrap;
    return super.configureSecurity(bootstrap);
  }

  hello(token) {
    this.receipts.reset();
    if (token.length === 32) {
      this.edgeAccount = this.edgeLease = this.edgeRealm = undefined;
      return super.hello(token);
    }
    const keyLength = this.bootstrap?.length ?? 0;
    const input = new Uint8Array(token.length + keyLength);
    input.set(token);
    if (keyLength) input.set(this.bootstrap, token.length);
    this.load(input);
    const fields = new DataView(this.output(this.e.prepare_edge_hello(token.length, keyLength)).buffer);
    this.edgeAccount = fields.getBigUint64(0, true);
    this.edgeLease = fields.getBigUint64(8, true);
    this.edgeRealm = fields.byteLength === 20 ? fields.getUint32(16, true) : undefined;
    this.wireSealed = keyLength > 0;
    return token;
  }

  takeRedirect() {
    if (this.edgeAccount === undefined) return null;
    const data = this.output(
      this.edgeRealm === undefined
        ? this.e.take_edge_redirect(this.edgeAccount, this.edgeLease)
        : this.e.take_guest_redirect(this.edgeAccount, this.edgeLease, this.edgeRealm),
    );
    if (!data.length) return null;
    const end = 4 + new DataView(data.buffer).getUint32(0, true);
    const hello = data.slice(4, end);
    const mapId = hello[5] === 1 ? new DataView(hello.buffer).getUint32(40, true) : undefined;
    return { hello, ws: new TextDecoder().decode(data.subarray(end)), mapId };
  }

  // With an edge socket, side-channel ACKs may be sent by a bounded timer.
  // Callers without one retain the synchronous packet.ack contract.
  receive(bytes, nowUs, { isDatagram = false, ackSocket, onAckSent } = {}) {
    let plain;
    try {
      if (isDatagram) this.setDatagramMode(true);
      plain = this.openWire(bytes, isDatagram);
    } catch (err) {
      if (isDatagram) return null;
      throw err;
    }
    const sealAck = pkt => {
      if (ackSocket && this.edgeAccount !== undefined) {
        const busy = !isDatagram && connectionBusy(ackSocket);
        const wait = busy ? (this.seq > this.lastAckedServerSeq ? 90 : 65) : 0;
        pkt = this.receipts.prepare(pkt, ackSocket, isDatagram, wait, plainAck => {
          let wire;
          try {
            wire = this.sealWire(plainAck);
            ackSocket.send(wire);
          } catch {
            // A sealed sequence cannot be skipped on a live stream.
            ackSocket.close();
            return;
          }
          onAckSent?.(wire.length);
        });
        if (!pkt) return null;
      }
      return isDatagram ? this.sealDatagram(pkt) : this.sealWire(pkt);
    };
    if (
      plain[0] === 73 &&
      plain[1] === 84 &&
      plain[2] === 66 &&
      (plain[3] === 49 || plain[3] === 50)
    ) {
      this.load(plain);
      let batch;
      try {
        batch = this.output(this.e.receive_battle_bundle(plain.length, BigInt(nowUs)));
      } catch (err) {
        if (isDatagram) return null;
        throw err;
      }
      const view = new DataView(batch.buffer);
      const ackLength = view.getUint32(0, true);
      const ack = ackLength ? sealAck(batch.slice(4, 4 + ackLength)) : null;
      const updates = [];
      for (let at = 4 + ackLength; at < batch.length; ) {
        const result = batch[at];
        const size = view.getUint32(at + 1, true);
        at += 5;
        if (result === 1) this._resetSessionInput();
        if ([2, 3, 8].includes(result)) this.ready = true;
        updates.push(this.decorate({ result, ack: null, ackUnreliable: isDatagram }, batch.slice(at, at + size), isDatagram));
        at += size;
      }
      if (this.ready) this._observeInputAck();
      return { ...updates.at(-1), updates, ack, ackUnreliable: isDatagram };
    }
    try {
      const update = this.decorate(super.receivePlain(plain, nowUs, isDatagram, sealAck), undefined, isDatagram, sealAck);
      // The multi-room Welcome arrives alone on the reliable stream. Only
      // advertise a decoder that is actually present in the loaded WASM.
      if (update.result === 1 && !isDatagram && this.edgeAccount !== undefined &&
          this.e.make_edge_packed_records_ack) {
        update.ack = this.sealWire(this.output(this.e.make_edge_packed_records_ack()));
      }
      return update;
    } catch (err) {
      if (isDatagram) return null;
      throw err;
    }
  }

  decorate(update, data, isDatagram = false, receipt = null) {
    const sealAck = receipt ?? (pkt => (isDatagram ? this.sealDatagram(pkt) : this.sealWire(pkt)));
    if (update.result === 1) {
      this.receipts.reset();
      this.combatTiming?.suspend();
      this.applicationYieldAt = null;
      this.applicationSeq = 0n;
      this.applicationPending = false;
      this.applicationSentAt = 0;
      this.applicationQueue.length = 0;
    }
    // WASM matched the previous reply. A newer request can still be in flight.
    if (update.result === 13) return update;
    if (update.result === 12) {
      const b = data ?? this.output(this.e.output_len ? this.e.output_len() : update.payloadLength);
      const d = new DataView(b.buffer, b.byteOffset, b.byteLength);
      this.applicationPending = false;
      return {
        ...update,
        application: {
          epoch: d.getBigUint64(8, true),
          sequence: d.getBigUint64(16, true),
          status: d.getUint16(24, true),
          words: Array.from({ length: d.getUint16(26, true) }, (_, i) => d.getUint32(32 + i * 4, true)),
        },
      };
    }
    if (update.result === 11 && !data) {
      return { ...update, ack: sealAck(this.output(20)), ackUnreliable: isDatagram };
    }
    if (update.result === 9) {
      const events = this.readEvents(data);
      return {
        ...update,
        events,
        ack: data ? null : sealAck(this.output(this.e.make_combat_ack())),
        ackUnreliable: isDatagram,
      };
    }
    if (update.result === 10) {
      const b = data ?? this.output(9);
      const d = new DataView(b.buffer, b.byteOffset, b.byteLength);
      const sequence = d.getBigUint64(0, true);
      if (this._attack && sequence >= this._attack.seq) this._clearAttack();
      this.combatTiming?.reject(sequence);
      if (sequence > this.lastAckedServerSeq) this.lastAckedServerSeq = sequence;
      return { ...update, rejected: { sequence, reason: b[8] } };
    }
    if (update.result === 14) {
      const b = data ?? (this.e.output_len ? this.output(this.e.output_len()) : null);
      return b?.length ? { ...update, redirect: b } : update;
    }
    if (update.result === 15) {
      const b = data ?? (this.e.output_len ? this.output(this.e.output_len()) : null);
      return b?.length ? { ...update, mapDelta: b } : update;
    }
    if (update.result === 16) {
      const b = data ?? (this.e.output_len ? this.output(this.e.output_len()) : null);
      const privateDelta = b?.length ? decodePrivateDeltaPayload(b) : null;
      const ack =
        !data && this.e.make_private_ack
          ? this.sealWire(this.output(this.e.make_private_ack()))
          : null;
      return { ...update, privateDelta, ack: data ? update.ack : ack };
    }
    if (update.result === 17) {
      const ack =
        !data && this.e.make_private_ack
          ? this.sealWire(this.output(this.e.make_private_ack()))
          : null;
      return { ...update, duplicatePrivateDelta: true, ack: data ? update.ack : ack };
    }
    return update;
  }

  readEvents(b = this.output(this.e.drain_battle_events())) {
    const d = new DataView(b.buffer);
    const out = [];
    if (
      b.length < 8 ||
      b[0] !== 66 ||
      b[1] !== 69 ||
      ![2, 3].includes(b[2]) ||
      b[3] !== 0 ||
      b.length !== 8 + d.getUint32(4, true) * 64
    ) {
      throw new Error('Battle event ABI mismatch');
    }
    const id = at => `${d.getUint32(at, true)}:${d.getUint32(at + 4, true)}`;
    for (let i = 0; i < d.getUint32(4, true); i++) {
      const at = 8 + i * 64;
      const kind = d.getUint32(at + 24, true);
      const skill = d.getUint32(at + 44, true);
      if (kind < 1 || kind > (b[2] === 3 ? 8 : 7)) throw new Error('Battle event kind mismatch');
      if (
        kind === 8 &&
        (skill > 65535 ||
          d.getBigUint64(at + 36, true) === 0n ||
          d.getBigUint64(at + 28, true) > d.getBigUint64(at + 36, true))
      ) {
        throw new Error('Invalid treatment event');
      }
      out.push({
        ms: Number(d.getBigUint64(at, true)),
        attacker: id(at + 8),
        target: id(at + 16),
        kind: d.getUint32(at + 24, true),
        a: Number(d.getBigUint64(at + 28, true)),
        b: Number(d.getBigUint64(at + 36, true)),
        effect: id(at + 44),
        controlKind: d.getUint32(at + 52, true),
        ...(kind === 8 ? { skill } : {}),
      });
    }
    return out;
  }

  battleState() {
    const b = this.output(this.e.battle_state());
    const d = new DataView(b.buffer);
    const entity = at => ({
      index: d.getUint32(at, true),
      generation: d.getUint32(at + 4, true),
      id: `${d.getUint32(at, true)}:${d.getUint32(at + 4, true)}`,
    });
    const count = d.getUint32(8, true);
    const targets = Array.from({ length: count }, (_, i) => entity(48 + i * 8));
    const statesAt = 48 + count * 8;
    const vitals = [];
    for (let i = 0; i < d.getUint32(statesAt, true); i++) {
      const at = statesAt + 4 + i * 48;
      vitals.push({
        ...entity(at),
        health: d.getUint32(at + 8, true)
          ? { current: d.getUint32(at + 12, true), maximum: d.getUint32(at + 16, true) }
          : null,
        windup: d.getUint32(at + 20, true)
          ? {
              target: entity(at + 24).id,
              startMs: Number(d.getBigUint64(at + 32, true)),
              hitMs: Number(d.getBigUint64(at + 40, true)),
            }
          : null,
      });
    }
    const received = d.getBigUint64(32, true);
    if (received > this.lastAckedServerSeq) {
      this.lastAckedServerSeq = received;
    }
    return {
      owner: entity(0),
      targets,
      phase: d.getUint32(12, true),
      target: d.getUint32(16, true) ? entity(20) : null,
      received,
      retired: d.getBigUint64(40, true),
      vitals,
    };
  }

  components() {
    const b = this.output(this.e.battle_components());
    const d = new DataView(b.buffer);
    const rows = [];
    for (let i = 0; i < d.getUint32(0, true); i++) {
      const at = 12 + i * 88;
      rows.push({
        entity: d.getUint32(at, true) + ':' + d.getUint32(at + 4, true),
        kind: d.getUint32(at + 8, true),
        instance: d.getUint32(at + 12, true),
        scope: d.getUint32(at + 16, true),
        mask: d.getUint32(at + 20, true),
        words: Array.from({ length: 16 }, (_, f) => d.getUint32(at + 24 + f * 4, true)),
      });
    }
    const sampleMs = Number(d.getBigUint64(4, true));
    return { sampleMs, rows, actors: this.actors() };
  }

  actors() {
    const b = this.output(this.e.battle_actors());
    const d = new DataView(b.buffer);
    const actors = [];
    if (b.length < 8 || d.getUint32(0, true) !== 0x00014142) throw Error('Actor presentation ABI');
    const count = d.getUint32(4, true);
    if (count > 16384 || b.length !== 8 + count * 36) throw Error('Actor presentation length');
    for (let i = 0; i < count; i++) {
      const at = 8 + i * 36;
      const kind = ['', 'npc', 'player', 'summon'][d.getUint32(at + 8, true)];
      const phase = ['', 'appearing', 'active'][d.getUint32(at + 12, true)];
      if (!kind || !phase || d.getUint32(at + 16, true) > 1) throw Error('Actor presentation value');
      actors.push({
        entity: d.getUint32(at, true) + ':' + d.getUint32(at + 4, true),
        kind,
        phase,
        online: !!d.getUint32(at + 16, true),
        species: d.getUint32(at + 20, true),
        ordinal: d.getUint32(at + 24, true),
        group: d.getBigUint64(at + 28, true).toString(),
      });
    }
    return actors;
  }

  attack(socket, target, nowUs) {
    return this.send(socket, 5, target.index, target.generation, nowUs);
  }

  cancelAttack(socket, nowUs) {
    return this.send(socket, 6, 0, 0, nowUs);
  }

  // Extended 40B `NB01` Cast & Charge primitives (`subkind` `9..=14`)
  #sendExtendedCast(socket, subkind, skillId, flags, a, b, nowUs) {
    if (!this.ready || socket?.readyState !== 1 || socket.bufferedAmount > 4096) return false;
    if (!Number.isInteger(skillId) || skillId < 0 || skillId > 65535) {
      throw new Error('Extended cast skillId');
    }
    const seq = this.seq + 1n;
    const packet = this.output(
      this.e.make_cast_input(seq, subkind, skillId, flags & 0xff, a | 0, b | 0),
    );
    this._dispatchInput(socket, seq, subkind, packet);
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

  castPoint(socket, skillId, aimX, aimY, nowUs, flags = 0) {
    return this.#sendExtendedCast(socket, 9, skillId, flags, aimX, aimY, nowUs);
  }

  castDirection(socket, skillId, dx, dy, nowUs, flags = 0) {
    return this.#sendExtendedCast(socket, 10, skillId, flags, dx, dy, nowUs);
  }

  castEntity(socket, skillId, target, nowUs, flags = 0) {
    if (!target || !Number.isInteger(target.index) || !Number.isInteger(target.generation)) {
      throw new Error('Extended cast target');
    }
    return this.#sendExtendedCast(
      socket,
      11,
      skillId,
      flags,
      target.index,
      target.generation,
      nowUs,
    );
  }

  chargeSkill(socket, skillId, phase, aimX, aimY, nowUs, flags = 0) {
    const code = typeof phase === 'string' ? CHARGE_PHASE_CODES[phase] : phase;
    if (![12, 13, 14].includes(code)) throw new Error('Invalid charge phase');
    return this.#sendExtendedCast(socket, code, skillId, flags, aimX, aimY, nowUs);
  }

  #dispatchApplicationEntry(socket, entry, nowUs) {
    const seq = this.applicationSeq + 1n;
    let packet;
    if (entry.variable) {
      this.load(entry.payload);
      const hasTarget = entry.target ? 1 : 0;
      const tIdx = entry.target ? entry.target.index >>> 0 : 0;
      const tGen = entry.target ? entry.target.generation >>> 0 : 0;
      packet = this.output(
        this.e.make_variable_application_input(
          seq,
          entry.kind,
          entry.flags ?? 0,
          hasTarget,
          tIdx,
          tGen,
          entry.payload.byteLength,
        ),
      );
    } else {
      const result =
        entry.extra === undefined
          ? this.e.make_application_input(seq, entry.kind, entry.argument)
          : this.e.make_extended_application_input(seq, entry.kind, entry.argument, entry.extra);
      packet = this.output(result);
    }
    const wirePacket = this.sealWire(packet);
    socket.send(wirePacket);
    this.load(packet);
    try {
      this.checked(this.e.commit_application_input(packet.length));
    } catch (error) {
      this.disconnect();
      socket.close();
      throw error;
    }
    this.applicationSeq = seq;
    this.applicationPending = true;
    this.applicationSentAt = nowUs;
    return wirePacket.length;
  }

  #yieldApplication(socket) {
    if (socket.bufferedAmount > APPLICATION_WATERMARK) return true;
    const now=performance.now();
    const moving = this.lastMovementSeq > this.lastAckedServerSeq && now-this.lastMovementAt < 120;
    if (connectionBusy(socket,now) && (socket.bufferedAmount > 256 || moving || this.combatTiming?.yielding(now))) {
      // Keep the old hard stop. Even in sustained combat, yield at most
      // one retry interval for the request at the head of the FIFO.
      this.applicationYieldAt ??= now;
      if (now-this.applicationYieldAt < 250) return true;
    }
    this.applicationYieldAt = null;
    return false;
  }

  sendApplication(socket, kind, argument, nowUs, extra) {
    if (
      !Number.isInteger(kind) ||
      kind < 0 ||
      kind > 65535 ||
      !Number.isInteger(argument) ||
      argument < 0 ||
      argument > 4294967295
    ) {
      throw new Error('Application argument');
    }
    if (extra !== undefined && (!Number.isInteger(extra) || extra < 0 || extra > 65535)) {
      throw new Error('Application extra word');
    }
    if (!this.ready || socket?.readyState !== 1 || socket.bufferedAmount > 4096) return 0;
    const entry = { variable: false, kind, argument, extra };
    if (this.applicationPending || this.applicationQueue.length || this.#yieldApplication(socket)) {
      if (kind === 7 && this.applicationQueue.some(q =>
        !q.variable && q.kind === kind && q.argument === argument && q.extra === extra
      )) {
        return 1;
      }
      if (this.applicationQueue.length >= 32) return 0;
      this.applicationQueue.push(entry);
      return 1;
    }
    return this.#dispatchApplicationEntry(socket, entry, nowUs);
  }

  // Variable-length `NA01 (kind = 3)` request with optional wire `target` (`{ index, generation }` or `'idx:gen'`)!
  // Accepts `Uint8Array`, UTF-8 `string`, or plain JSON-serializable object as `payloadBytes`.
  sendVariableApplication(socket, kind, payloadBytes, nowUs, { target = null, flags = 0 } = {}) {
    if (!Number.isInteger(kind) || kind < 0 || kind > 65535) {
      throw new Error('Application kind');
    }
    const payload =
      payloadBytes instanceof Uint8Array
        ? payloadBytes
        : typeof payloadBytes === 'string'
          ? new TextEncoder().encode(payloadBytes)
          : payloadBytes &&
              typeof payloadBytes === 'object' &&
              !(payloadBytes instanceof ArrayBuffer) &&
              !ArrayBuffer.isView(payloadBytes)
            ? new TextEncoder().encode(JSON.stringify(payloadBytes))
            : payloadBytes
              ? new Uint8Array(payloadBytes.buffer ?? payloadBytes, payloadBytes.byteOffset ?? 0, payloadBytes.byteLength)
              : new Uint8Array(0);
    let parsedTarget = null;
    if (typeof target === 'string') {
      const [idxStr, genStr] = target.split(':');
      parsedTarget = { index: Number(idxStr) >>> 0, generation: Number(genStr) >>> 0 };
    } else if (target && Number.isInteger(target.index) && Number.isInteger(target.generation)) {
      parsedTarget = { index: target.index >>> 0, generation: target.generation >>> 0 };
    }
    const maxLen = parsedTarget ? 472 : 480;
    if (payload.byteLength > maxLen) {
      throw new Error('Variable application payload exceeds NA01 limit');
    }
    if (!this.ready || socket?.readyState !== 1 || socket.bufferedAmount > 4096) return 0;
    const entry = {
      variable: true,
      kind,
      flags: flags & 0xff,
      target: parsedTarget,
      // Buffer.slice() aliases its source in some hosts. Own the queued bytes.
      payload: new Uint8Array(payload),
    };
    if (this.applicationPending || this.applicationQueue.length || this.#yieldApplication(socket)) {
      if (this.applicationQueue.length >= 32) return 0;
      this.applicationQueue.push(entry);
      return 1;
    }
    return this.#dispatchApplicationEntry(socket, entry, nowUs);
  }

  flushApplicationQueue(socket, nowUs) {
    if (
      !this.ready ||
      this.applicationPending ||
      !this.applicationQueue.length ||
      socket?.readyState !== 1 ||
      this.#yieldApplication(socket)
    ) {
      return 0;
    }
    const next = this.applicationQueue.shift();
    return this.#dispatchApplicationEntry(socket, next, nowUs);
  }

  retryApplication(socket, nowUs) {
    if (!this.applicationPending && this.applicationQueue.length) {
      return this.flushApplicationQueue(socket, nowUs);
    }
    if (
      !this.ready ||
      !this.applicationPending ||
      nowUs - this.applicationSentAt < 1000000 ||
      socket?.readyState !== 1 ||
      this.#yieldApplication(socket)
    ) {
      return 0;
    }
    const packet = this.output(this.e.retry_application_input());
    if (!packet.length) return 0;
    const wirePacket = this.sealWire(packet);
    socket.send(wirePacket);
    this.applicationSentAt = nowUs;
    return wirePacket.length;
  }

  disconnect() {
    this.receipts.reset();
    super.disconnect();
    this.applicationYieldAt = null;
    this.bootstrap = null;
    this.edgeAccount = undefined;
    this.edgeRealm = undefined;
    this.edgeLease = undefined;
    this.applicationPending = false;
    this.applicationSeq = 0n;
    this.applicationSentAt = 0;
    this.applicationQueue = [];
  }
}
