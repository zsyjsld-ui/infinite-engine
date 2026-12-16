// Local-only game signals. Rate is the total across all outbound channels.
export class UploadGuard {
  constructor(limit,now=()=>performance.now()) {
    this.limit=this.cap=limit;
    this.lastSent=this.lastCut=-Infinity;
    this.healthySince=null;
    this.now=now;
    this.holdUntil=this.slowUntil=this.battleUntil=0;
    this.tracked=false;
    this.echoLimit=1800;
  }

  connecting() {
    this.tracked=true;
    this.lastSent=-Infinity;
    this.healthySince=null;
    this.lastFrame=this.lastEcho=-Infinity;
    this.echoLimit=1800;
    this.baseline=Infinity;
    this.echo=this.fallbacks=null;
    this.rising=false;
    this.slowFrames=0;
    this.window=this.now();
  }

  sent() { this.lastSent=this.now() }

  // Only back off on pressure that coincides with a recent upload. Combat
  // and time away from the game never count as evidence of a weak uplink.
  adapt(now,pressure) {
    if (pressure || now<this.battleUntil || now<this.holdUntil || now-this.lastEcho>this.echoLimit) {
      this.healthySince=null;
      if (pressure && now>=this.battleUntil && now-this.lastSent<=1000 &&
          this.lastSent>this.lastCut && now-this.lastCut>=1000) {
        this.cap=Math.min(this.limit,Math.max(512,Math.floor(this.cap/2)));
        this.lastCut=now;
      }
    } else if (this.cap<this.limit) {
      this.healthySince??=now;
      if (now-this.healthySince>=15000) {
        this.cap=Math.min(this.limit,this.cap+256);
        this.healthySince=now;
      }
    }
  }

  combat() {
    this.healthySince=null;
    this.battleUntil=this.now()+8000;
    this.slowUntil=Math.max(this.slowUntil,this.battleUntil+4000);
  }

  observe(link,gap,cpu,waiting) {
    const now=this.now();
    if (now-this.lastFrame>500 || now-this.lastEcho>this.echoLimit) this.healthySince=null;
    this.lastFrame=now;
    const buffered=link?.buffered ?? 0;
    let stop=waiting || buffered>=4096 || gap>=120 || cpu>=50;
    let slow=buffered>=1024;
    if (now-this.window>=1000) {
      this.slowFrames=0;
      this.window=now;
    }
    if (gap>=50 || cpu>=25) {
      slow=true;
      if (++this.slowFrames>=3) stop=true;
    }
    if (link && Number.isFinite(link.clockMs) && link.samples>=3) {
      if (this.echo!==link.echo) {
        const fresh=now-this.lastEcho<=this.echoLimit;
        this.lastEcho=now;
        this.echo=link.echo;
        // Once the 500 ms game clock is established, yield after two
        // missing replies. A gap alone is not proof of uplink saturation.
        this.echoLimit=link.samples>=4 ? 1100 : 1800;
        // Allow very gradual route drift. A queue spike must not reset the baseline.
        this.baseline=Math.min(this.baseline+0.25,link.clockMs);
        // A smoothed clock can hide the first several hundred ms of
        // queue growth. Use each fresh receipt once, only while sending.
        const extra=(link.latestMs ?? link.clockMs)-this.baseline;
        const uploading=fresh && now-this.lastSent<=1000 && now>=this.battleUntil;
        const rising=uploading && extra>=18;
        if (rising) {
          slow=true;
          if (extra>=45 || this.rising) stop=true;
        }
        this.rising=rising;
      }
      const rise=link.clockMs-this.baseline;
      if (link.clockMs>=180 || rise>=45 || link.jitterMs>=35 ||
          (this.fallbacks!=null && link.inputFallbacks>this.fallbacks)) stop=true;
      if (link.clockMs>=110 || rise>=12 || link.jitterMs>=15) slow=true;
      this.fallbacks=link.inputFallbacks;
    }
    this.adapt(now,slow || (stop && !waiting));
    if (stop) this.holdUntil=now+5000;
    if (stop || slow) this.slowUntil=Math.max(this.slowUntil,now+(stop?9000:4000));
  }

  rate(connection=globalThis.navigator?.connection) {
    const now=this.now();
    const network=connection?.effectiveType;
    if (connection?.saveData || connection?.type==='cellular' ||
        network==='slow-2g' || network==='2g' || network==='3g') return 0;
    // During an actual upload, yield if a game echo is 150 ms late.
    // Do not count silence as evidence against the long-term cap.
    if (this.tracked && this.lastSent>=this.lastEcho && now-this.lastEcho>=650) return 0;
    if (now<this.battleUntil || now<this.holdUntil ||
        (this.tracked && (now-this.lastFrame>500 || now-this.lastEcho>this.echoLimit))) return 0;
    return now<this.slowUntil ? Math.min(this.cap,1024,Math.floor(this.limit/2)) : this.cap;
  }
}
