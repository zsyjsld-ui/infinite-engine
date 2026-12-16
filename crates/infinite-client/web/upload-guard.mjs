// Local-only game signals. Rate is the total across all outbound channels.
export class UploadGuard {
  constructor(limit,now=()=>performance.now()) {
    this.limit=limit;
    this.now=now;
    this.holdUntil=this.slowUntil=this.battleUntil=0;
    this.tracked=false;
  }

  connecting() {
    this.tracked=true;
    this.lastFrame=this.lastEcho=-Infinity;
    this.baseline=Infinity;
    this.echo=this.fallbacks=null;
    this.slowFrames=0;
    this.window=this.now();
  }

  combat() {
    this.battleUntil=this.now()+8000;
    this.slowUntil=Math.max(this.slowUntil,this.battleUntil+4000);
  }

  observe(link,gap,cpu,waiting) {
    const now=this.now();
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
        this.lastEcho=now;
        this.echo=link.echo;
        // Allow very gradual route drift. A queue spike must not reset the baseline.
        this.baseline=Math.min(this.baseline+0.25,link.clockMs);
      }
      const rise=link.clockMs-this.baseline;
      if (link.clockMs>=180 || rise>=45 || link.jitterMs>=35 ||
          (this.fallbacks!=null && link.inputFallbacks>this.fallbacks)) stop=true;
      if (link.clockMs>=110 || rise>=12 || link.jitterMs>=15) slow=true;
      this.fallbacks=link.inputFallbacks;
    }
    if (stop) this.holdUntil=now+5000;
    if (stop || slow) this.slowUntil=Math.max(this.slowUntil,now+(stop?9000:4000));
  }

  rate(connection=globalThis.navigator?.connection) {
    const now=this.now();
    const network=connection?.effectiveType;
    if (connection?.saveData || connection?.type==='cellular' ||
        network==='slow-2g' || network==='2g' || network==='3g') return 0;
    if (now<this.battleUntil || now<this.holdUntil ||
        (this.tracked && (now-this.lastFrame>500 || now-this.lastEcho>1800))) return 0;
    return now<this.slowUntil ? Math.min(1024,Math.floor(this.limit/2)) : this.limit;
  }
}
