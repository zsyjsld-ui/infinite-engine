// Per-session estimates only. Never probe the origin or race duplicate bodies.
export class OriginRate {
  constructor() { this.reset() }
  reset() { this.kbps=this.until=this.failedUntil=0 }
  sample(bytes,ms,now) {
    if (bytes<32768 || !(ms>0)) return;
    const rate=Math.max(1,Math.min(100000,Math.floor(bytes*8/ms)));
    this.kbps=this.measured(now)?Math.floor((this.kbps+rate)/2):rate;
    this.until=now+30000;
    this.failedUntil=0;
  }
  failed(now) { this.reset(); this.failedUntil=now+10000 }
  measured(now) { return now<this.until?this.kbps:0 }
  reference(floor,now) {
    if (now<this.failedUntil) return 0;
    const rate=this.measured(now);
    // The configured ceiling is not a speed guarantee. Allow for startup.
    return rate?Math.min(rate,floor||rate):Math.min(floor,1024);
  }
}

export function slower(bytes,peer,origin) {
  if (!origin || bytes<16384) return false;
  const fallback=bytes*8/origin;
  return !peer || bytes*8/peer>fallback*1.25+150;
}

// Do not count the handshake or the first packet as steady-state throughput.
// Require two distinct slow windows. Never discard a nearly complete tail.
export class Progress {
  constructor(now) {
    this.last=this.start=this.requested=now;
    this.base=this.used=this.strikes=0;
  }
  check(now,used,size,origin) {
    if (used>this.used) {
      if (!this.used) { this.start=now; this.base=used }
      this.last=now;
      this.used=used;
    }
    if (origin && now-this.last>=400 && size-used>=16384) return true;
    if (!used || now-this.start<200) return false;
    const rate=Math.floor((used-this.base)*8/(now-this.start));
    this.base=used;
    this.start=now;
    // During paced startup a coarse browser timer can turn a requested
    // 16 ms delay into 30 ms. Still catch very slow transit during ramp-up.
    const benchmark=used<65536 && now-this.requested<1000?Math.min(origin,640):origin;
    this.strikes=slower(size-used,rate,benchmark)?this.strikes+1:0;
    return this.strikes>=2;
  }
}
