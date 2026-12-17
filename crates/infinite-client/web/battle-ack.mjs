// Only consume plaintext receipts produced by the battle WASM. Keep the
// existing CombinedAck wire layout (infinite-protocol/src/bundle.rs).
const MOTION = 1, COMBAT = 2, COMPONENT = 4, OWNER = 8, PRIVATE = 16;
const STREAM = MOTION | COMBAT | COMPONENT | PRIVATE;
const NB01 = 0x4e423031, IACK = 0x4941434b;
const IA = 0x49410100, CA = 0x43410100, IQ = 0x49510200;

function readReceipt(bytes) {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.length);
  const word = at => view.getBigUint64(at, true);
  if (bytes.length === 32 && view.getUint32(0) === NB01 && bytes[4] === 3) {
    return { mask:OWNER, epoch:word(8), tick:word(16), received:word(24) };
  }
  if (bytes.length < 6) return null;
  const prefix = view.getUint32(0);
  if (prefix !== IACK) {
    if (bytes.length !== 20) return null;
    const mask = prefix === IA ? MOTION : prefix === CA ? COMBAT :
      prefix === IQ ? COMPONENT : 0;
    return mask ? { mask, stream:word(4), [mask]:word(12) } : null;
  }
  const mask = bytes[4];
  if (!mask || mask > 31) return null; // includes the standalone capability ACK
  const ack = { mask };
  let at = 5;
  function next() {
    let value = 0n;
    for (let shift = 0n; at < bytes.length && shift <= 63n; shift += 7n) {
      const b = bytes[at++];
      if (shift === 63n && b > 1) break;
      value |= BigInt(b & 127) << shift;
      if (b < 128) return value;
    }
    at = bytes.length + 1;
  }
  if (mask & STREAM) ack.stream = next();
  for (let bit = 1; bit <= COMPONENT; bit *= 2) if (mask & bit) ack[bit] = next();
  if (mask & OWNER) {
    ack.epoch = next();
    ack.tick = next();
    ack.received = next();
  }
  if (mask & PRIVATE) ack.private = next();
  return at === bytes.length ? ack : null;
}

function compact(ack) {
  const out = [73,65,67,75,ack.mask];
  function put(value) {
    while (value >= 128n) {
      out.push(Number(value & 127n) | 128);
      value >>= 7n;
    }
    out.push(Number(value));
  }
  if (ack.mask & STREAM) put(ack.stream);
  for (let bit = 1; bit <= COMPONENT; bit *= 2) if (ack.mask & bit) put(ack[bit]);
  if (ack.mask & OWNER) {
    put(ack.epoch);
    put(ack.tick);
    put(ack.received);
  }
  if (ack.mask & PRIVATE) put(ack.private);
  return Uint8Array.from(out);
}

// One reliable slot per session. Never hold a signed packet, a datagram,
// an owner sample or a private delta. New input can always seal and send
// before an outstanding visibility receipt.
export class BattleReceipts {
  reset() {
    if (this.pending) clearTimeout(this.pending.timer);
    this.pending = null;
  }

  prepare(bytes, socket, datagram, waitMs, flush) {
    const pending = this.pending;
    if (pending && pending.socket !== socket) this.reset();
    // Already compact. Don't decode it unless it could be held or merged.
    if (bytes[2] === 67 && bytes[3] === 75 && (datagram ||
        (!this.pending && (!waitMs || (bytes[4] & (OWNER | PRIVATE)))))) return bytes;
    const ack = readReceipt(bytes);
    if (!ack) return bytes;
    if (datagram) return compact(ack);

    if (this.pending) {
      if (performance.now() >= this.pending.deadline) waitMs = 0;
      const older = this.pending.ack;
      if (ack.stream !== undefined && ack.stream !== older.stream) {
        this.reset();
        flush(compact(older));
      } else {
        ack.stream = older.stream;
        for (let bit = 1; bit <= COMPONENT; bit *= 2) {
          if (older[bit] !== undefined && (ack[bit] === undefined || older[bit] > ack[bit])) {
            ack[bit] = older[bit];
          }
        }
        ack.mask |= older.mask;
      }
    }
    if (!waitMs || (ack.mask & (OWNER | PRIVATE))) {
      this.reset();
      return compact(ack);
    }
    if (this.pending) {
      this.pending.ack = ack; // Do not slide the deadline.
    } else {
      const slot = this.pending = { socket, ack, deadline:performance.now() + waitMs };
      slot.timer = setTimeout(() => {
        if (this.pending !== slot) return;
        this.pending = null;
        if (socket.readyState === 1) flush(compact(slot.ack));
      }, waitMs);
      slot.timer.unref?.();
    }
    return null;
  }
}
