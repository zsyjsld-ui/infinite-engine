// Bounded demand queue for immutable visual chunks. Identifiers must include
// their content version. Only the current visible set is pinned.
export class SceneResidency {
  constructor({load, release = () => {}, concurrency = 3, capacity = 72, retries = 0, onError = () => {}}) {
    if (!Number.isInteger(concurrency) || concurrency < 1 ||
        !Number.isInteger(capacity) || capacity < 1) throw new RangeError('Invalid chunk budget');
    Object.assign(this,{load,release,concurrency,capacity,onError});
    this.cache = new Map();
    this.jobs = new Map();
    this.wanted = new Set();
    this.failed = new Set();
    this.backoff = new Map();
    this.retries = Math.min(3, Math.max(0,retries|0));
    this.now = 0;
    this.closed = false;
    this.paused = false;
  }
  update(keys, now = performance.now(), order) {
    if (this.closed) return;
    this.paused = false;
    this.now = now;
    for (const [key, retry] of this.backoff) {
      if (now >= retry.due) this.failed.delete(key);
    }
    const previous=this.wanted;
    this.wanted = new Set(keys);
    // Preserve painter order in wanted. Keep a separate center-first load
    // order only while the very same visible set is being filled.
    if (order) this.priority = new Set([...order.filter(key=>this.wanted.has(key)),...this.wanted]);
    else if (this.priority) {
      if (previous.size!==this.wanted.size || !this.jobs.size) this.priority=null;
      else for (const key of this.wanted) if (!previous.has(key)) { this.priority=null; break; }
    }
    for (const [key,job] of this.jobs) {
      if (!this.wanted.has(key)) job.abort();
    }
    for (const key of this.wanted) {
      if (!this.cache.has(key)) continue;
      const value = this.cache.get(key);
      this.cache.delete(key);
      this.cache.set(key,value);
    }
    if (this.proxies?.size) {
      for (const key of this.proxies.keys()) if (!this.wanted.has(key)) this.proxies.delete(key);
    }
    for (const key of this.failed) if (!this.wanted.has(key)) this.failed.delete(key);
    for (const key of this.backoff.keys()) if (!this.wanted.has(key)) this.backoff.delete(key);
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
  // Keep the last visible set. Resume from a fresh demand list on the
  // first draw, even if a cancelled read settles while suspended.
  suspend() {
    this.paused = true;
    this.priority = null;
    for (const job of this.jobs.values()) job.abort();
    for (const [key,value] of this.cache) {
      if (this.wanted.has(key)) continue;
      this.cache.delete(key);
      this.release(value);
    }
  }

  #pump() {
    if (this.closed || this.paused) return;
    for (const key of this.priority ?? this.wanted) {
      if (this.jobs.size >= this.concurrency) break;
      if (this.jobs.has(key) || this.cache.has(key) || this.failed.has(key)) continue;
      const job = new AbortController();
      this.jobs.set(key,job);
      let loader;
      Promise.resolve().then(()=>{
        job.signal.throwIfAborted();
        loader=this.load;
        return this.load(key,job.signal);
      }).then(value=>{
        this.backoff.delete(key);
        if (job.signal.aborted || this.closed || !this.wanted.has(key)) this.release(value);
        else {
          this.cache.set(key,value);
          this.proxies?.delete(key);
        }
      }, error=>{
        if (!job.signal.aborted && !this.closed) {
          // A speculative loader may still settle after promotion. Its
          // failure must not put the first real demand into backoff.
          if (loader!==this.load) return;
          this.failed.add(key);
          const attempt = (this.backoff.get(key)?.attempt ?? 0) + 1;
          if (attempt <= this.retries) {
            this.backoff.set(key,{attempt,due:this.now+1000*4**(attempt-1)});
          } else this.backoff.delete(key);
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

  // Only presentation can see a borrowed low-detail substitute. It never
  // counts as loaded and never enters the owning cache or the retry path.
  getVisual(key) {
    if (this.cache.has(key)) return this.cache.get(key);
    if (!this.wanted.has(key) || !this.fallback) return;
    if (!this.proxies) this.proxies=new Map();
    if (!this.proxies.has(key)) {
      let value;
      try {
        value=this.fallback(key);
        if (typeof value?.then==='function') {
          Promise.resolve(value).catch(()=>{});
          value=undefined;
        }
      } catch { value=undefined; }
      this.proxies.set(key,value);
    }
    return this.proxies.get(key);
  }
  dispose() {
    if (this.closed) return;
    this.closed = true;
    for (const job of this.jobs.values()) job.abort();
    for (const value of this.cache.values()) this.release(value);
    this.priority = null;
    this.wanted.clear();
    this.proxies?.clear();
    this.fallback=null;
    this.cache.clear();
    this.failed.clear();
    this.backoff.clear();
  }
}

// Adapt presentation work with hysteresis. Never thin gameplay events,
// change simulation time or request more entities as the camera turns.
export class FrameBudget {
  constructor() { this.level = this.pixelLevel = this.slow = this.fast = 0; }
  sample(dtMs, health, cpuLimited=false) {
    if (!Number.isFinite(dtMs) || dtMs <= 0 || dtMs > 500) {
      this.fast = this.slow = 0;
      return this.level;
    }
    // Do not turn one suspended callback into a sustained downshift.
    // Confirmed CPU overruns can trim peripheral animation early, without
    // a resize. Keep monitoring for independent GPU pressure as usual.
    if (cpuLimited && dtMs>24 && this.level===0) this.level=1;
    this.slow = dtMs > 24 ? this.slow + Math.min(dtMs,50) : Math.max(0,this.slow - dtMs);
    this.fast = dtMs < 19 ? this.fast + dtMs : 0;
    if (this.slow >= 600 || this.fast >= 4000) {
      // A strategy change or sampling reset alone must not resize a canvas.
      // Re-evaluate even when the actor budget is already at its lowest.
      if (this.slow >= 600) {
        this.level = Math.min(2,this.level+1);
        if (!health?.holdPixels()) this.pixelLevel = Math.min(this.level,this.pixelLevel+1);
      } else {
        this.level = Math.max(0,this.level-1);
        this.pixelLevel = Math.max(0,this.pixelLevel-1);
      }
      this.slow = this.fast = 0;
    }
    return this.level;
  }
}

function oldestFirst(a,b) { return a.last-b.last; }

// Presentation scheduling only. Position, targeting and events remain live.
// Distance is measured from the player in fractions of the projected half-view.
export class ActorBudget {
  constructor() {
    this.actors = new Map();
    this.counts = [0,0,0];
    this.slot = 0;
    this.frame = 0;
    this.deferred = [];
  }

  update(view, position, now, options) {
    const {owner,remotes,combat,worldOverlay,epoch} = options;
    const pressure = view.scene.actorLod === false ? 0 : view.qualityLevel;
    const ground = view.ground, renderer = view.worldRenderer;
    const bounds = renderer?.actorBounds;
    const budget = pressure && renderer?.poseBudget;
    const limited = Number.isSafeInteger(budget) && budget > 0;
    const center = pressure && !ground && view.screenPoint(position.x,position.y);
    const focus = combat?.pose?.(owner,now);
    const frame = ++this.frame;
    this.counts.fill(0);
    this.updated = 0;
    this.culled = 0;
    this.postponed = 0;
    this.deferred.length = 0;
    const track = (id, actor, pose) => {
      let state = this.actors.get(id);
      if (!state) {
        state = {level:0, last:-Infinity, frames:[], point:{x:0,y:0}, phase:(this.slot++ % 16)/16};
        this.actors.set(id,state);
      }
      const wasHidden = state.visible === false;
      if (ground) {
        state.screen ??= {x:0,y:0};
        ground.screenPoint(actor.x,actor.y,0,state.screen);
      }
      state.visible = !ground || id === owner || ground.actorVisible(state.screen,
        typeof bounds === 'function' ? renderer.actorBounds(actor) : bounds);
      if (!state.visible) this.culled++;
      const important = id === owner || id === worldOverlay?.selectedTargetId ||
        id === focus?.target || pose || actor.hitFlash || options.criticalActors?.has(id) ||
        worldOverlay?.shields?.has?.(id) || view.hitFlashes.flashes.has(id) ||
        (pressure && (combat?.damage?.(id,now) || combat?.healing?.(id,now) ||
          combat?.controlNotice?.(id,now)));
      let level = 0;
      if (pressure && !important) {
        const q = ground ? state.screen : view.screenPoint(actor.x,actor.y);
        const origin = ground ? this.actors.get(owner).screen : center;
        const d = Math.hypot((q.x-origin.x)*2/view.width,(q.y-origin.y)*2/view.height);
        const near = (pressure === 1 ? 0.62 : 0.42) - (state.level >= 1 ? 0.08 : 0);
        const far = (pressure === 1 ? 0.94 : 0.76) - (state.level === 2 ? 0.08 : 0);
        level = d >= far ? 2 : d >= near ? 1 : 0;
      }
      const interval = level === 0 ? 0 : level === 1 ? 1000/30 : (pressure === 1 ? 50 : 1000/12);
      const moving = !!actor.motion?.moving;
      // Stagger phases so a crowd entering a cheaper tier does not wake up together.
      const period = level ? Math.floor(now/interval + state.phase) : 0;
      const model = ground && options.appearances?.get?.(id)?.model;
      const urgent = !level || wasHidden || now < state.last || state.last === -Infinity ||
        state.model !== model || state.moving !== moving || state.epoch !== epoch ||
        Math.abs(actor.x-state.x) + Math.abs(actor.y-state.y) > 96;
      state.update = false;
      if (state.visible && (urgent || state.pending || period !== state.period || state.level !== level)) {
        // The soft cap applies only to reusable background poses. A long
        // stall, a new model or re-entry must not show an obsolete pose.
        if (limited && !urgent && now-state.last < 2*interval) {
          this.deferred.push(state);
        } else {
          state.update = true;
          state.last = now;
          this.updated++;
        }
      }
      state.pending = false;
      if (!level) state.frames.length = 0;
      state.period = period;
      state.x = actor.x;
      state.y = actor.y;
      state.epoch = epoch;
      state.model = model;
      state.moving = moving;
      // Aim, expression and HUD anchors follow the current simulation point
      // even when a cheaper animation tier is reusing a previous pose.
      state.point.x = actor.x;
      state.point.y = actor.y;
      state.frame = frame;
      state.level = level;
      state.pose = pose;
      state.intervalMs = interval;
      this.counts[level]++;
    };
    track(owner,position,focus);
    for (const actor of remotes ?? []) track(actor.id,actor,combat?.pose?.(actor.id,now));
    const queue = this.deferred;
    if (limited && queue.length > budget) queue.sort(oldestFirst);
    for (let i=0; i<queue.length; i++) {
      const state = queue[i];
      if (i < budget) {
        state.update = true;
        state.last = now;
        this.updated++;
      } else {
        state.pending = true;
        this.postponed++;
      }
    }
    queue.length = 0;
    this.actors.forEach((state,id) => {
      if (state.frame !== frame) this.actors.delete(id);
    });
    return this.actors;
  }
}
