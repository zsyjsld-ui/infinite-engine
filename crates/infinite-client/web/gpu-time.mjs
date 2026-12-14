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
        const invalid = gl.getParameter(ext.GPU_DISJOINT_EXT);
        if (!ready && !invalid && now-this.sent < 1000) {
          this.next = now+32;
          return null;
        }
        if (ready && !invalid) {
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
