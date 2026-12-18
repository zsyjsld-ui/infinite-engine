// All intervals use the local monotonic clock. Only an exact authority
// sequence can confirm a command. Gaps and superseded draws are counted
// separately so a later snapshot never turns them into fast successes.
function distribution(values) {
  if (!values.length) return null;
  values.sort((a,b)=>a-b);
  const at=p=>Math.round(10*values[Math.ceil(values.length*p)-1])/10;
  return {samples:values.length,p50:at(.5),p95:at(.95),max:at(1)};
}

export class CombatTiming {
  constructor() {
    this.pending=new Map();
    this.history=[];
    this.awaitingDraw=null;
    this.fence=null;
    this.rejected=this.skipped=this.merged=this.overflow=this.missedGpu=0;
  }

  sent(seq,kind,at,queuedBytes=0,uplinkBusy=false) {
    if (this.pending.size===32) {
      this.pending.delete(this.pending.keys().next().value);
      this.overflow++;
    }
    this.pending.set(seq,{kind,at,queuedBytes,uplinkBusy});
  }

  // Give the new command one short turn ahead of application traffic.
  // Do not extend this grace period by repeating unconfirmed inputs.
  yielding(now) {
    if (!this.pending.size) return false;
    const first=this.pending.values().next().value;
    return now>=first.at && now-first.at<120;
  }

  reject(seq) {
    if (this.pending.delete(seq)) this.rejected++;
  }

  confirm(seq,now) {
    for (const [key,entry] of this.pending) {
      if (key>seq) break;
      this.pending.delete(key);
      if (key!==seq) { this.skipped++; continue; }
      entry.ack=now;
      if (this.awaitingDraw) this.merged++;
      this.awaitingDraw=entry;
      if (this.history.length===128) this.history.shift();
      this.history.push(entry);
      return entry;
    }
  }

  submitted(now,gl) {
    const entry=this.awaitingDraw;
    if (!entry) return;
    this.awaitingDraw=null;
    entry.draw=now;
    if (!gl?.fenceSync) return;
    if (this.fence) { this.missedGpu++; return; }
    // Diagnostic mode only. At most one fence, no synchronous waits,
    // no pixel reads and no retries after a context change or timeout.
    const sync=gl.fenceSync(gl.SYNC_GPU_COMMANDS_COMPLETE,0);
    if (!sync) { this.missedGpu++; return; }
    gl.flush();
    const poll=()=>{
      const t=performance.now();
      const status=gl.clientWaitSync(sync,0,0);
      if (status===gl.TIMEOUT_EXPIRED && t-now<500) {
        this.fence.timer=setTimeout(poll,4);
        return;
      }
      if (status===gl.ALREADY_SIGNALED || status===gl.CONDITION_SATISFIED) entry.gpu=t;
      else this.missedGpu++;
      this.cancelFence();
    };
    this.fence={gl,sync,timer:setTimeout(poll,4)};
  }

  cancelFence() {
    if (!this.fence) return;
    const {timer,gl,sync}=this.fence;
    clearTimeout(timer);
    gl.deleteSync(sync);
    this.fence=null;
  }

  suspend() {
    this.cancelFence();
    this.pending.clear();
    this.awaitingDraw=null;
  }

  // Do not sort the history for each refresh of the diagnostics panel.
  latestLine() {
    const row=this.history.at(-1);
    if (!row) return '';
    const ms=end=>end==null ? '—' : Math.round(end-row.at);
    return `最近战斗指令 (ms)  确认 ${ms(row.ack)} / 提交 ${ms(row.draw)} / GPU ${ms(row.gpu)}\n`;
  }

  snapshot() {
    const series=rows=>{
      const draws=rows.filter(r=>r.draw!=null);
      const gpu=draws.filter(r=>r.gpu!=null);
      return {
        confirmMs:distribution(rows.map(r=>r.ack-r.at)),
        queuedBytes:distribution(rows.map(r=>r.queuedBytes)),
        uplinkBusy:rows.filter(r=>r.uplinkBusy).length,
        confirmToDrawMs:distribution(draws.map(r=>r.draw-r.ack)),
        inputToDrawMs:distribution(draws.map(r=>r.draw-r.at)),
        drawToGpuMs:distribution(gpu.map(r=>r.gpu-r.draw)),
        inputToGpuMs:distribution(gpu.map(r=>r.gpu-r.at)),
      };
    };
    return {all:series(this.history),attacks:series(this.history.filter(r=>r.kind===5)),
      pending:this.pending.size,rejected:this.rejected,skipped:this.skipped,merged:this.merged,
      overflow:this.overflow,missedGpu:this.missedGpu};
  }
}
