// Both the admission check and already-running previews must defer to
// the same foreground queues. The active chunk cache excludes previews.
export function foregroundBusy(view) {
  return view?.qualityLevel >= 2 || view?.cache?.gpuBusy || view?.cache?.loading ||
    view?.cache?.queuedCount || view?.chunkCache?.jobs?.size;
}

// One account for speculative work in a view. A real draw replenishes it.
// Timers may wake a waiter after a draw but never grant more time on their own.
export class ResourceBudget {
  constructor(clock=()=>performance.now()) {
    this.clock=clock;
    this.waiters=new Set();
    this.pauses=this.deferrals=this.promotions=0;
    this.reset();
  }

  reset() {
    this.frameMs=1000/60;
    this.fastFrames=this.normalFrames=this.lightFrames=this.cooldown=0;
    this.sliceMs=this.left=this.suspended ? 0 : 2;
    this.deadline=Infinity;
    this.cpuFrames=this.splitFrames=this.gpuHold=0;
    this.measuredAt=-Infinity;
    this.overruns=this.recovery=0;
    this.cpuLimited=false;
    this.lastCost=null;
  }

  // Measured submission work is only part of the interval to the next
  // draw. Never attribute the rest to a particular driver or process.
  delayed(gap) {
    return this.lastCost!=null && gap>=100 && gap-this.lastCost>=80;
  }

  sample({gap,cpu,decode=0,gpu,gpuBusy,continuous,switchMs,resourcePressure,foreground,networkBusy}) {
    if (!continuous || !(gap>0 && gap<=500)) {
      this.reset();
      if (!continuous) this.sliceMs=this.left=0;
      else if (gap>500 || gpuBusy || (switchMs ?? 0)+cpu+decode>=this.frameMs*.83) {
        // Reset stale measurements without granting a fresh preview slice
        // on a foreground freeze or an expensive first submission.
        this.pauses++;
        this.cooldown=2;
        this.sliceMs=this.left=0;
      }
    } else {
      // Require repeated short intervals before assuming a faster display.
      // A missed refresh must never increase the available CPU time.
      this.fastFrames=gap<14 ? this.fastFrames+1 : 0;
      this.normalFrames=gap>=14 && gap<20 ? this.normalFrames+1 : 0;
      if (this.fastFrames>=4) this.frameMs=Math.max(6,this.frameMs*.75+gap*.25);
      // Moving a window from a fast screen to 60 Hz must not lock it out.
      if (this.normalFrames>=8) this.frameMs=1000/60;
      const frame=this.frameMs;
      const work=Number.isFinite(cpu+decode) ? Math.max(0,cpu+decode) : frame;
      const busy=Math.max(work,Number.isFinite(gpu) ? gpu : 0);
      // Use observed work, not just slow callback cadence on a capped
      // display. Leave room for input and composition after a heavy run.
      if (work>=frame*.85 && Number.isFinite(cpu+decode)) {
        this.recovery=0;
        if (++this.overruns>=4) this.cpuLimited=true;
      } else {
        this.overruns=0;
        // A moderate but steady workload must not starve previews forever.
        this.recovery+=work<frame*.68 ? 1 : .25;
        if (this.recovery>=8) this.cpuLimited=false;
      }
      // A cold landing adds catalog and first-use work on top of a normal
      // draw. Keep this forecast separate from the upload time allowance.
      this.measuredAt=this.clock();
      this.cpuFrames=work>=frame*.2 ? this.cpuFrames+1 : 0;
      this.gpuHold=gpuBusy || gpu>=frame*.75 ? 6 : Math.max(0,this.gpuHold-1);
      if (this.cpuFrames>=3 || work>=frame*.7 || gap>frame*1.5 || this.gpuHold) this.splitFrames=8;
      else if (this.splitFrames) this.splitFrames--;
      this.lightFrames=work<=2 && gap>=14 && gap<20 && busy<frame*.75 && !gpuBusy
        ? this.lightFrames+1 : 0;
      if (gpuBusy || gap>frame*1.5 || busy>=frame*.83) {
        if (this.sliceMs>0) this.pauses++;
        this.cooldown=2;
        this.sliceMs=0;
      } else if (this.cooldown>0) {
        this.cooldown--;
        this.sliceMs=0;
      } else {
        const spare=Math.max(0,frame-busy-2);
        // Back off immediately but grow by at most one ms per good frame.
        this.sliceMs=Math.min(5,spare*.6,this.sliceMs+1);
      }
      this.left=this.sliceMs;
      this.deadline=this.clock()+Math.max(0,frame-work-2);
    }
    this.lastCost=continuous && Number.isFinite(cpu) ? Math.max(0,cpu) : null;
    // Revoke any unspent slice too. Promotion bypasses this check for the
    // requested destination without waking unrelated asset prefetches.
    if (this.cpuLimited || resourcePressure || foreground || networkBusy) this.sliceMs=this.left=0;
    if (this.left>0 && this.waiters.size && !this.waking) {
      this.waking=true;
      setTimeout(()=>{
        this.waking=false;
        for (const wake of this.waiters) wake();
      },0);
    }
  }

  // Never carry pressure across a long pause, reconnect or hidden tab.
  get landingMode() {
    if (!this.splitFrames || this.clock()-this.measuredAt>250) return 'immediate';
    return this.gpuHold ? 'gpu' : 'staged';
  }

  // Only a sustained light load warrants avoiding cold worker startup.
  // Sample before a redirect resets the current view's measurements.
  get lightLoad() { return this.lightFrames>=12; }

  // The caller supplies the pinned transfer size, or leaves it unknown for
  // generated scenes. Narrow time slices need a longer approach to finish.
  leadMs(bytes) {
    const base=bytes==null ? 1600 : 600+Math.min(2000,bytes/1024);
    return Math.min(3000,base*Math.max(1,3/Math.max(1,this.sliceMs)));
  }

  snapshot() {
    const {frameMs,sliceMs,pauses,deferrals,promotions}=this;
    return {frameMs,sliceMs,pauses,deferrals,promotions,cpuLimited:this.cpuLimited,waiting:this.waiters.size,landingMode:this.landingMode};
  }

  preview() { return new Preview(this); }
}

class Preview {
  constructor(budget) {
    this.budget=budget;
    this.promoted=false;
  }

  remaining() {
    return Math.min(this.budget.left,this.budget.deadline-this.budget.clock());
  }

  charge(ms) {
    this.budget.left=Math.max(0,this.budget.left-ms);
  }

  async wait(signal) {
    signal?.throwIfAborted();
    while (!this.promoted && this.remaining()<=0) {
      const {waiters}=this.budget;
      this.budget.deferrals++;
      await new Promise(resolve=>{
        const wake=()=>{
          waiters.delete(wake);
          signal?.removeEventListener('abort',wake);
          resolve();
        };
        wake.owner=this;
        waiters.add(wake);
        signal?.addEventListener('abort',wake,{once:true});
      });
      signal?.throwIfAborted();
    }
  }

  // No more frames are required after a redirect. The caller still bounds
  // the join time, and cancellation still wins over promotion.
  promote() {
    this.promoted=true;
    let resumed=false;
    for (const wake of this.budget.waiters) {
      if (wake.owner===this) {
        resumed=true;
        wake();
      }
    }
    if (resumed) this.budget.promotions++;
  }
}
