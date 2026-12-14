// Bounded demand queue for immutable visual chunks. Identifiers must include
// their content version. Only the current visible set is pinned.
export class SceneResidency {
  constructor({load, release, concurrency = 3, capacity = 72, onError = () => {}}) {
    if (!Number.isInteger(concurrency) || concurrency < 1 ||
        !Number.isInteger(capacity) || capacity < 1) throw new RangeError('Invalid chunk budget');
    Object.assign(this,{load,release,concurrency,capacity,onError});
    this.cache = new Map();
    this.jobs = new Map();
    this.wanted = new Set();
    this.failed = new Set();
    this.closed = false;
  }
  update(keys) {
    if (this.closed) return;
    this.wanted = new Set(keys);
    for (const [key,job] of this.jobs) {
      if (!this.wanted.has(key)) job.abort();
    }
    for (const key of this.wanted) {
      if (!this.cache.has(key)) continue;
      const value = this.cache.get(key);
      this.cache.delete(key);
      this.cache.set(key,value);
    }
    for (const key of this.failed) if (!this.wanted.has(key)) this.failed.delete(key);
    this.#trim();
    this.#pump();
  }
  #trim() {
    for (const [key,value] of this.cache) {
      if (this.cache.size <= this.capacity) break;
      if (!this.wanted.has(key)) {
        this.cache.delete(key);
        this.release(value);
      }
    }
  }
  #pump() {
    if (this.closed) return;
    for (const key of this.wanted) {
      if (this.jobs.size >= this.concurrency) break;
      if (this.jobs.has(key) || this.cache.has(key) || this.failed.has(key)) continue;
      const job = new AbortController();
      this.jobs.set(key,job);
      Promise.resolve().then(()=>this.load(key,job.signal)).then(value=>{
        if (job.signal.aborted || this.closed || !this.wanted.has(key)) this.release(value);
        else this.cache.set(key,value);
      }, error=>{
        if (!job.signal.aborted && !this.closed) {
          this.failed.add(key);
          this.onError(key,error);
        }
      }).finally(()=>{
        this.jobs.delete(key);
        this.#trim();
        this.#pump();
      });
    }
  }
  get(key) { return this.cache.get(key); }
  dispose() {
    if (this.closed) return;
    this.closed = true;
    for (const job of this.jobs.values()) job.abort();
    for (const value of this.cache.values()) this.release(value);
    this.wanted.clear();
    this.cache.clear();
    this.failed.clear();
  }
}

// Adapt presentation work with hysteresis. Never thin gameplay events,
// change simulation time or request more entities as the camera turns.
export class FrameBudget {
  constructor() { this.level = 0; this.slow = 0; this.fast = 0; }
  sample(dtMs) {
    if (!Number.isFinite(dtMs) || dtMs <= 0 || dtMs > 500) {
      this.fast = this.slow = 0;
      return this.level;
    }
    this.slow = dtMs > 24 ? this.slow + dtMs : Math.max(0,this.slow - dtMs);
    this.fast = dtMs < 19 ? this.fast + dtMs : 0;
    if (this.slow >= 600 || this.fast >= 4000) {
      this.level = Math.max(0, Math.min(2, this.level + (this.slow >= 600 ? 1 : -1)));
      this.slow = this.fast = 0;
    }
    return this.level;
  }
}
