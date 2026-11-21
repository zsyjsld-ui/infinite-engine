// Browser boundary only: sockets, buffers and render samples. All authoritative
// decoding, collision, planning and prediction execute in shared Rust/WASM.
export class NativeClient {
  constructor(instance, mapBytes, mode = 'movement') {
    this.e = instance.exports;
    this.mode = mode;
    this.seq = 0n;
    this.ready = false;
    this.wireSealed = false;
    this.resetMap(mapBytes, mode);
  }
  resetMap(mapBytes, mode = this.mode) {
    this.mode = mode;
    this.seq = 0n;
    this.ready = false;
    this.wireSealed = false;
    this.load(mapBytes);
    this.checked(mode === 'battle' ? this.e.init_battle_map(mapBytes.byteLength) : this.e.init_map(mapBytes.byteLength));
  }
  static async create(wasmUrl, mapBytes) {
    const response = await fetch(wasmUrl);
    if (!response.ok) throw new Error(`WASM HTTP ${response.status}`);
    const { instance } = await WebAssembly.instantiate(await response.arrayBuffer(), {});
    return new NativeClient(instance, mapBytes);
  }
  load(bytes) {
    const data = new Uint8Array(bytes.buffer ?? bytes, bytes.byteOffset ?? 0, bytes.byteLength);
    if (data.byteLength > this.e.input_capacity()) throw new Error('Input exceeds WASM capacity');
    // The first pointer call initializes Rust storage and may grow memory.
    // Resolve it before reading memory.buffer; a prior view can be detached.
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
    if (!this.wireSealed || !this.e.seal_wire_packet) return packet;
    this.load(packet);
    return this.output(this.e.seal_wire_packet(packet.byteLength));
  }
  openWire(wirePacket) {
    if (!this.wireSealed || !this.e.open_wire_packet) return wirePacket;
    this.load(wirePacket);
    return this.output(this.e.open_wire_packet(wirePacket.byteLength));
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
  receivePlain(bytes, nowUs) {
    const payloadLength = bytes.byteLength;
    this.load(bytes);
    const result = this.checked(this.e.receive_frame(payloadLength, BigInt(nowUs)));
    if (result === 1) { this.seq = 0n; this.ready = false; }
    if (result === 7) return {result,payloadLength,ack:this.sealWire(this.output(this.e.make_visibility_ack()))};
    if (result === 2 || result === 3 || result === 4 || result === 8) {
      this.ready = true;
      return { result, payloadLength, ack: this.sealWire(this.output(this.e.make_ack())) };
    }
    return { result, payloadLength, ack: null };
  }
  send(socket, kind, x, y, nowUs) {
    if (!this.ready || socket.readyState !== 1 || socket.bufferedAmount > 4096) return false;
    const seq = this.seq + 1n;
    const packet = this.output(this.e.make_input(seq, kind, x, y));
    socket.send(this.sealWire(packet)); // Unsent input never reaches the prediction commit.
    this.load(packet);
    try { this.checked(this.e.commit_input(packet.length, BigInt(nowUs))); }
    catch (error) { this.disconnect(); socket.close(); throw error; }
    this.seq = seq;
    return true;
  }
  ping(nowUs) { return this.sealWire(this.output(this.e.make_ping(BigInt(nowUs)))); }
  disconnect() { this.ready = false; this.wireSealed = false; if (this.e.configure_wire_security) this.e.configure_wire_security(0, 0); this.checked(this.e.disconnect()); }
  sample(nowUs) {
    const length = this.checked(this.e.sample(BigInt(nowUs)));
    const d = new DataView(this.e.memory.buffer, this.e.output_ptr(), length);
    const p = at => ({ x: d.getInt32(at, true), y: d.getInt32(at + 4, true) });
    const u128 = at => Number(d.getBigUint64(at, true)) + Number(d.getBigUint64(at + 8, true)) * 2 ** 64;
    return { authority: p(0), logical: p(8), presentation: p(16), tick: d.getBigUint64(24, true), intent: d.getBigUint64(32, true),
      phase: d.getUint32(40, true), authorityPhase: d.getUint32(96, true), pending: d.getUint32(44, true), frozen: Boolean(d.getUint32(48, true)), navigationWork: d.getUint32(52, true),
      rawError: Math.sqrt(u128(56)), replayError: Math.sqrt(u128(72)), epoch: d.getBigUint64(88, true), predictedPresentation: p(100), displayWork:d.getUint32(108,true),displayWaiting:Boolean(d.getUint32(112,true)),displayFailures:d.getUint32(116,true),motion:{from:p(120),to:p(128),moving:Boolean(d.getUint32(136,true))} };
  }
  segmentClear(a, b) { return Boolean(this.e.display_segment_clear(a.x, a.y, b.x, b.y)); }
  remotes(nowUs) {const length=this.checked(this.e.sample_remotes(BigInt(nowUs))),d=new DataView(this.e.memory.buffer,this.e.output_ptr(),length),out=[];for(let i=0;i<d.getUint32(0,true);i++){const at=4+i*40;out.push({id:`${d.getUint32(at,true)}:${d.getUint32(at+4,true)}`,x:d.getInt32(at+8,true)/16,y:d.getInt32(at+12,true)/16,movement:d.getUint32(at+16,true),failures:d.getUint32(at+20,true),motion:{moving:d.getUint32(at+16,true)===1,from:{x:d.getInt32(at+24,true),y:d.getInt32(at+28,true)},to:{x:d.getInt32(at+32,true),y:d.getInt32(at+36,true)}}});}return out;}
  selectGoal(point, radius) {
    const len = this.checked(this.e.select_goal(point.x, point.y, radius));
    if (!len) return null;
    const d = new DataView(this.e.memory.buffer, this.e.output_ptr(), len);
    return { x: d.getInt32(0, true), y: d.getInt32(4, true) };
  }
}
