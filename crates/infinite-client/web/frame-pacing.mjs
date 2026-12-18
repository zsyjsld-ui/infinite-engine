// Pace presentation only. Sample controls and prediction on every callback.
// A pending wake always wins the next presentation slot.
const ACTIVE_MS=1500, IDLE_MS=8000, NEARBY_MS=1500;

export class FramePacer {
  constructor() {
    this.drawn=this.skipped=this.fallbacks=0;
    this.nativeUntil=-Infinity;
    this.recovering=false;
    this.nativeGapMs=this.nativeLagMs=this.timerLateMs=0;
    this.recoveryFrames=this.recoveryEpisodes=this.maxRefreshGap=0;
    this.reset();
  }

  reset() {
    this.lastCallback=this.lastDraw=null;
    this.maxGap=this.callbackGap=0;
    this.target=0;
    this.next=0;
    this.lastStall=this.lastActive=this.lastNearby=-Infinity;
    this.pending=false;
    this.wake();
    this.nearby=false;
    this.reason='resume';
    this.revision=null;
  }

  wake() {
    if (!this.pending) {
      this.pending=true;
      this.interrupt?.();
    }
  }
  observeMotion() { this.nearby=true; }

  // Do not treat heartbeats or unchanged state snapshots as player input.
  receive(update,owner) {
    if (update.result===1 || update.result===8 || update.mapDelta || update.rejected) this.wake();
    if (update.events?.length) {
      this.observeMotion();
      for (const event of update.events) {
        if (owner==null || event.attacker===owner || event.target===owner) {
          this.wake();
          return owner!=null;
        }
      }
    }
    return false;
  }

  // Returns true for one presentation. Pass a monotonic timestamp in ms.
  // callbackGap preserves genuine stalls across skipped presentation slots.
  due(now,view,active=false,enabled=true) {
    if (this.lastCallback!=null && now<this.lastCallback) this.reset();
    const step=this.lastCallback==null ? 0 : now-this.lastCallback;
    this.lastCallback=now;
    this.maxGap=Math.max(this.maxGap,step);
    const revision=view.cache?.readyRevision;
    const loading=view.transition?.record || view.deferredCatalog || view.cache?.queuedCount ||
      view.chunkCache?.jobs?.size || revision!==this.revision;
    this.revision=revision;
    // Fall back to native scheduling if an idle clock repeatedly stalls.
    if (this.target && step>=100) {
      if (now-this.lastStall<=6000) {
        this.nativeUntil=now+30000;
        this.fallbacks++;
        this.lastStall=-Infinity;
      } else this.lastStall=now;
    }
    const reason=now<this.nativeUntil ? 'recovery' : !enabled ? 'native' : view.health?.run ? 'measurement' :
      active ? 'active' : this.pending ? 'input' : loading ? 'loading' : null;
    if (reason) this.lastActive=now;
    if (this.nearby) this.lastNearby=now;
    this.pending=this.nearby=false;
    const quiet=now-this.lastActive;
    const target=quiet<ACTIVE_MS ? 0 : quiet<IDLE_MS || now-this.lastNearby<NEARBY_MS ? 30 : 15;
    this.reason=reason ?? (target===0 ? 'hold' : target===30 ? 'watch' : 'idle');
    if (target) {
      const period=1000/target;
      if (target!==this.target) this.next=this.lastDraw+period;
      this.target=target;
      // Accumulate fractional periods on high refresh displays. Allow a
      // small timestamp tolerance and never repay old slots after a stall.
      if (now+1.5<this.next) {
        this.skipped++;
        return false;
      }
      this.next+=period;
      if (this.next<=now+1.5) this.next=now+period;
    } else this.target=0;
    this.callbackGap=this.maxGap;
    this.maxGap=0;
    this.lastDraw=now;
    this.drawn++;
    return true;
  }

  snapshot() {
    return {reason:this.reason,targetFps:this.target || null,drawn:this.drawn,
      skipped:this.skipped,fallbacks:this.fallbacks,recovering:this.recovering,
      recoveryFrames:this.recoveryFrames,recoveryEpisodes:this.recoveryEpisodes,maxRefreshGap:this.maxRefreshGap};
  }
}

// Passive capture also covers controls created dynamically by a host.
// Hovering a mouse over an inactive window need not keep it at full rate.
export function watchFrameInput(pacer,root=globalThis) {
  const wake=event=>{
    if (event.type!=='pointermove' || event.buttons || event.pointerType==='touch') pacer.wake();
  };
  const events=['pointerdown','pointermove','pointerup','pointercancel','keydown','keyup',
    'wheel','input','click','resize','focus'];
  for (const type of events) root.addEventListener(type,wake,{capture:true,passive:true});
  return ()=>{for (const type of events) root.removeEventListener(type,wake,{capture:true});};
}

export function personalCombat(panel) {
  const phase=panel?.state?.phase;
  return panel?.personalWindup || (phase>=1 && phase<=4) || phase===9;
}

export function playing(sample,panel) {
  return sample.motion?.moving || sample.phase===1 || sample.phase===2 || sample.displayWaiting ||
    sample.catchupBacklogUs>0 || panel?.pendingApproach || personalCombat(panel);
}

// Some Windows Chromium compositors pause RAF for hundreds of milliseconds
// after repeated callbacks without a swap. Use one interruptible foreground
// pulse there while throttled. Never run two loops or poll a hidden page.
export function startFrameLoop(pacer,draw,host=globalThis,ready=()=>true) {
  const nav=host.navigator;
  const windows=(nav?.userAgentData?.platform==='Windows' || nav?.platform==='Win32');
  const pulse=windows && !!host.chrome && !nav?.userAgentData?.mobile;
  let timer=null,raf=null,stopped=false,bridge=0,last=-Infinity;
  let alarm=null,lastFrame=0,lastRefresh=null,suspended=false,checking=false;
  const graceMs=80,recoveryMs=34;
  // A throttled desktop tab can deliver one native callback per second.
  // Keep the existing watchdog cadence for one more interval after a
  // recovery frame. Two timely callbacks restore the normal grace period.
  let probing=false;
  const visible=()=>!stopped && !suspended && !host.document.hidden;
  const watchable=()=>visible() && raf!=null && timer==null && (!pacer.target || pacer.pending) && ready();
  function disarm() {
    if (alarm!=null) host.clearTimeout(alarm);
    alarm=null;
    probing=false;
    pacer.recovering=false;
    lastRefresh=null;
  }
  // Keep the native callback pending. If only the refresh clock has
  // stopped, sample the current pose at most 30 times/s until it returns.
  // Never replay missed frames or create a second RAF chain.
  function checkRefresh() {
    alarm=null;
    if (!watchable()) return disarm();
    const now=host.performance.now();
    const remaining=(pacer.recovering || probing ? recoveryMs : graceMs)-(now-lastFrame);
    if (remaining>0) {
      alarm=host.setTimeout(checkRefresh,Math.ceil(remaining));
      return;
    }
    pacer.timerLateMs=Math.max(pacer.timerLateMs,-remaining);
    if (!pacer.recovering && !probing) pacer.recoveryEpisodes++;
    probing=false;
    pacer.recovering=true;
    pacer.recoveryFrames++;
    pacer.maxRefreshGap=Math.max(pacer.maxRefreshGap,now-lastRefresh);
    lastFrame=now;
    last=Math.max(last,now);
    // Drawing can reset the pacer and synchronously call interrupt().
    checking=true;
    try { draw(last); } finally { checking=false; }
    if (watchable()) alarm=host.setTimeout(checkRefresh,recoveryMs);
    else disarm();
  }
  function arm() {
    if (checking) return;
    if (!watchable()) return disarm();
    if (alarm==null) {
      if (lastRefresh==null) lastRefresh=lastFrame=host.performance.now();
      alarm=host.setTimeout(checkRefresh,graceMs);
    }
  }
  function next() {
    if (stopped) return;
    if (pulse && visible() && pacer.target && !pacer.pending) {
      disarm();
      bridge=12;
      timer=host.setTimeout(tick,16);
      return;
    }
    raf=host.requestAnimationFrame(run);
    // Returning to RAF after an idle swap chain can delay the next frame.
    // For a bounded handoff, the first clock to fire cancels the other.
    if (bridge && visible()) {
      disarm();
      bridge--;
      timer=host.setTimeout(tick,20);
    } else {
      bridge=0;
      arm();
    }
  }
  function run(now) {
    const native=raf!=null;
    raf=null;
    if (timer!=null) {
      host.clearTimeout(timer);
      timer=null;
    }
    if (stopped) return;
    if (native && visible() && lastRefresh!=null) {
      const wall=host.performance.now();
      pacer.nativeGapMs=Math.max(pacer.nativeGapMs,wall-lastRefresh);
      pacer.nativeLagMs=Math.max(pacer.nativeLagMs,wall-now);
      pacer.maxRefreshGap=Math.max(pacer.maxRefreshGap,wall-lastRefresh);
      probing=pulse && pacer.recovering;
      lastRefresh=wall;
      const duplicate=pacer.recovering && wall-lastFrame<8;
      pacer.recovering=false;
      if (duplicate) return next();
      lastFrame=wall;
    }
    // RAF timestamps refer to the start of a refresh. A timer may
    // already have submitted a newer pose in that same refresh period.
    if (now<last) now=Math.max(last,host.performance.now());
    last=now;
    draw(now);
    next();
  }
  function tick() {
    timer=null;
    if (raf!=null) host.cancelAnimationFrame(raf);
    raf=null;
    run(host.performance.now());
  }
  function interrupt() {
    if (raf!=null) {
      if (timer==null) arm();
      return;
    }
    if (timer==null) return;
    host.clearTimeout(timer);
    timer=null;
    if (host.document.hidden || !pacer.target) {
      bridge=0;
      next();
    } else timer=host.setTimeout(tick,0);
  }
  function visibility(event) {
    if (event.type==='pagehide') suspended=true;
    if (event.type==='pageshow') suspended=false;
    disarm();
    if (!visible()) {
      if (timer!=null) host.clearTimeout(timer);
      timer=null;
      bridge=0;
    } else if (raf==null) next();
    else arm();
  }
  host.document.addEventListener?.('visibilitychange',visibility);
  host.addEventListener?.('pagehide',visibility);
  host.addEventListener?.('pageshow',visibility);
  pacer.interrupt=interrupt;
  next();
  return ()=>{
    stopped=true;
    disarm();
    host.document.removeEventListener?.('visibilitychange',visibility);
    host.removeEventListener?.('pagehide',visibility);
    host.removeEventListener?.('pageshow',visibility);
    if (timer!=null) host.clearTimeout(timer);
    if (raf!=null) host.cancelAnimationFrame(raf);
    pacer.interrupt=null;
  };
}
