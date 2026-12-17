// A stalled WSS command may take an additional path, never a second turn
// through prediction or a second login. The server binds both sockets.
const hello = Uint8Array.of(87, 84, 65, 49); // WTA1
const foreground = () => !globalThis.document?.hidden;

export class CommandAssist {
  #ws;
  #dial;
  #side;
  #timer;
  #deadline;
  #blocked = 0;
  #copies = 0;
  #secondAt = -Infinity;
  #state = 'idle';

  constructor(ws, dial) {
    this.#ws = ws;
    this.#dial = dial;
    ws.addEventListener?.('close', () => this.close());
  }

  diagnostics() {
    return { state:this.#blocked > performance.now() ? 'cooldown' : this.#state, copies:this.#copies };
  }

  cancel() {
    clearTimeout(this.#timer);
    this.#timer = null;
  }

  close(failed = false) {
    this.cancel();
    clearTimeout(this.#deadline);
    const side = this.#side;
    this.#side = null;
    this.#state = 'idle';
    if (failed) this.#blocked = performance.now() + 30_000;
    side?.close();
  }

  #expire(ms, failed) {
    clearTimeout(this.#deadline);
    this.#deadline = setTimeout(() => this.close(failed), ms);
  }

  #connect(client) {
    const side = this.#side = this.#dial();
    this.#state = 'connecting';
    this.#expire(4000, true);
    side.onclose = () => {
      if (this.#side === side) this.close(true);
    };
    side.onopen = () => {
      if (this.#side !== side) return;
      try { side.send(hello); } catch { this.close(true); }
    };
    side.onmessage = e => {
      if (this.#side !== side) return;
      if (!foreground() || !client.ready || this.#ws.readyState !== 1) return this.close();
      const raw = new Uint8Array(e.data);
      if (e.isDatagram || raw[0] !== 87 || raw[1] !== 84 || raw[2] !== 65) return this.close(true);
      if (this.#state === 'connecting' && raw.length === 36 && raw[3] === 49) {
        this.#state = 'binding';
        const bind = Uint8Array.of(73, 65, 67, 75, 64, ...raw.subarray(4));
        try { this.#ws.send(client.sealWire(bind)); }
        catch {
          // A consumed reliable nonce cannot be skipped.
          this.close(true);
          this.#ws.close();
        }
      } else if (this.#state === 'binding' && raw.length === 4 && raw[3] === 50) {
        this.#state = 'ready';
        this.#expire(25_000, false);
      } else this.close(true);
    };
  }

  watch(client, path, seq, kind, packet) {
    this.cancel();
    const now = performance.now();
    if (now < this.#blocked || !foreground() || path.samples < 3 || now - path.clockAt > 1500 ||
        client.lastAckedServerSeq + 1n !== seq || packet.length !== 40 ||
        !(kind >= 0 && kind <= 6 && kind !== 3) ||
        (client.wireSealed && !client.e.seal_wire_datagram)) return;
    // Use a recent RTT floor. A burst of retransmits must not shift the
    // deadline past the TCP retransmission it was meant to race.
    let floor = path.mean;
    for (const sample of path.directions?.samples ?? []) floor = Math.min(floor, sample.rtt);
    // Avoid opening another socket for a single delayed simulation tick.
    if (floor > 156) return;
    const delay = Math.ceil(Math.max(this.#side ? 110 : 165, floor + 64));
    const original = packet.slice();
    const retry = (due, second) => {
      this.#timer = null;
      const at = performance.now();
      if (!client.ready || client.seq !== seq || this.#ws.readyState !== 1 ||
          client.lastAckedServerSeq + 1n !== seq || !foreground() ||
          at - now > due + 50) return;
      try {
        if (!this.#side) return this.#connect(client);
        if (this.#state !== 'ready') return;
        if (at < this.#side.preferStreamUntil ||
            !this.#side.sendUnreliable(client.sealDatagram(original))) return this.close(true);
        this.#copies++;
        this.#expire(25_000, false);
        if (second) {
          this.#secondAt = at;
        } else if (at - this.#secondAt >= 750) {
          // A single burst may have covered the first datagram too. Leave
          // time for its normal ACK, then allow just one final, spaced copy.
          const next = Math.ceil(Math.max(225, delay + floor + 65));
          this.#timer = setTimeout(() => retry(next, true), next - delay);
        }
      } catch { this.close(true); }
    };
    this.#timer = setTimeout(() => retry(delay, false), delay);
  }
}
