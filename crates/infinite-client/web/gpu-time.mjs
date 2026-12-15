// Track just the first draws following a cut. A fence marks completion of
// GL commands, not presentation by the browser or the physical display.
// Poll at most once in a later frame and never wait or force a flush.
export class TransitionMonitor {
  #release() {
    try { this.gl.deleteSync(this.fence); } catch { this.gl=null; }
    this.fence=null;
  }

  reset() {
    if (this.fence) this.#release();
    this.gl=this.record=null;
    this.last=null;
    this.misses=0;
  }

  start(gl,start,end=start) {
    this.reset();
    this.startTime=start;
    if (gl?.fenceSync && gl.clientWaitSync && gl.deleteSync) this.gl=gl;
    return this.record={frames:0,switchMs:end-start,firstSubmitMs:null,peakSubmitGapMs:0,longGaps:0,peakCpuMs:0,
      peakGpuMs:null,peakUploadMs:0,fenceChecks:0,pacedFrames:0};
  }

  pending(gl) {
    if (!this.record) return false;
    if (this.gl && gl!==this.gl) { this.reset(); return false; }
    if (!this.fence) return false;
    let state;
    try { state=gl.clientWaitSync(this.fence,0,0); }
    catch {
      this.#release();
      this.gl=null;
      return false;
    }
    this.record.fenceChecks++;
    if (state===gl.TIMEOUT_EXPIRED && ++this.misses<=3) {
      // Single-frame latency is common even on an idle compositor. Require
      // the same marker to remain pending across two separate callbacks.
      if (this.misses===1) return false;
      this.record.pacedFrames++;
      return true;
    }
    this.#release();
    this.misses=0;
    // An unsupported or stuck fence cannot starve the queue.
    if (state!==gl.ALREADY_SIGNALED && state!==gl.CONDITION_SATISFIED) this.gl=null;
    return false;
  }

  submitted(gl,end,sample,streaming) {
    const r=this.record;
    if (!r) return;
    if (this.last==null) r.firstSubmitMs=end-this.startTime;
    else {
      const gap=end-this.last;
      r.peakSubmitGapMs=Math.max(r.peakSubmitGapMs,gap);
      if (gap>=50) r.longGaps++;
    }
    this.last=end;
    r.peakCpuMs=Math.max(r.peakCpuMs,sample.cpu);
    r.peakUploadMs=Math.max(r.peakUploadMs,sample.uploadMs);
    if (Number.isFinite(sample.gpu)) r.peakGpuMs=Math.max(r.peakGpuMs ?? 0,sample.gpu);
    if (++r.frames>=12) { this.reset(); return; }
    // Sample the landing once. Do not keep inserting fences when the
    // optional work they could throttle has already drained.
    if ((r.frames===1 || streaming) && gl && gl===this.gl && !this.fence) {
      try { this.fence=gl.fenceSync(gl.SYNC_GPU_COMMANDS_COMPLETE,0); }
      catch { this.gl=null; }
      if (!this.fence) this.gl=null;
    }
  }
}

// WebGL2 timing is optional. Keep at most one outstanding query, and never
// read a result until the driver reports it available on a later frame.
export class GpuTime {
  constructor() {
    this.context = null;
    this.query = null;
    this.enabled = false;
    this.active = false;
  }

  reset() {
    this.end();
    try {
      if (this.query) this.context.deleteQuery(this.query);
    } catch { /* a lost context owns no usable measurements */ }
    this.query = null;
    this.context = null;
    this.enabled = false;
  }

  begin(gl, now) {
    if (this.context !== gl) {
      this.reset();
      this.context = gl;
      this.next = 0;
      try {
        this.ext = gl?.getExtension?.('EXT_disjoint_timer_query_webgl2');
        this.enabled = Boolean(this.ext);
      } catch { this.enabled = false; }
    }
    if (!this.enabled || now < this.next) return null;
    try {
      if (gl.isContextLost?.()) {
        this.reset();
        return null;
      }
      const ext = this.ext;
      let ms = null;
      if (this.query) {
        const ready = gl.getQueryParameter(this.query,gl.QUERY_RESULT_AVAILABLE);
        if (!ready && now-this.sent < 1000) {
          this.next = now+32;
          return null;
        }
        // The flag covers the whole interval since the last check. Read
        // it only when consuming or retiring this query, before reuse.
        const invalid = gl.getParameter(ext.GPU_DISJOINT_EXT);
        if (ready && !invalid && now-this.sent < 1000) {
          const ns = gl.getQueryParameter(this.query,gl.QUERY_RESULT);
          if (Number.isFinite(ns) && ns > 0 && ns <= 2e9) ms = ns/1e6;
        }
        gl.deleteQuery(this.query);
        this.query = null;
      } else {
        // Discard any disjoint flag predating our first interval.
        gl.getParameter(ext.GPU_DISJOINT_EXT);
      }
      this.next = now+100;
      if (gl.getQuery(ext.TIME_ELAPSED_EXT,gl.CURRENT_QUERY)) return ms;
      this.query = gl.createQuery();
      if (!this.query) return ms;
      this.sent = now;
      gl.beginQuery(ext.TIME_ELAPSED_EXT,this.query);
      this.active = true;
      return ms;
    } catch {
      try { if (this.query) gl.deleteQuery(this.query); } catch {}
      this.query = null;
      this.enabled = false;
      return null;
    }
  }

  end() {
    if (!this.active) return;
    this.active = false;
    try { this.context.endQuery(this.ext.TIME_ELAPSED_EXT); }
    catch { this.enabled = false; }
  }
}
