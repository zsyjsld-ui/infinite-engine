// Only authenticated broker replies may opt into HTTPS edge measurements.
// A timeout also covers TLS/CORS failure. It is not a datagram loss estimate.
function origins(list) {
  if (!Array.isArray(list) || !list.length || list.length > 3) return [];
  try {
    return list.map(value => {
      const url = new URL(value);
      if (url.protocol !== 'wss:' || url.username || url.password ||
          !/^wss:\/\/[A-Za-z0-9.-]+(?::[0-9]{1,5})?$/.test(value)) throw Error();
      return url.origin;
    });
  } catch { return []; }
}

async function measure(origin, cancel) {
  const times = [];
  const url = 'https://' + new URL(origin).host + '/entry-ping';
  for (let i = 0; i < 3; i++) {
    if (cancel.aborted) break;
    const start = performance.now();
    try {
      const result = await fetch(url, {
        credentials:'omit', cache:'no-store', redirect:'error', referrerPolicy:'no-referrer',
        signal:AbortSignal.any([cancel, AbortSignal.timeout(300)]),
      });
      if (result.status === 204) times.push(Math.min(1500, Math.round(performance.now()-start)));
    } catch { /* missing sample */ }
  }
  // Drop the cold handshake for timing only when two warm probes survived.
  const warm = times.length === 3 ? times.slice(1) : times;
  const ms = warm.length ? Math.round(warm.reduce((a,b)=>a+b,0)/warm.length) : 0;
  const jitter = warm.length === 2 ? Math.abs(warm[1]-warm[0]) : 0;
  const miss = 3-times.length;
  return {origin, ms, jitter, miss, score:miss===3 ? 1200 : ms+jitter+180*miss};
}

// Six reliable game clocks, sampled at 500 ms. The third-highest
// observation ignores one-off spikes without letting a single fast
// response hide a congested path. A batch after a stall isn't a trend.
export class EchoWindow {
  samples = [];

  reset() { this.samples.length = 0; }

  add(now, ms) {
    const samples = this.samples;
    const last = samples.at(-1);
    if (last && (now < last.at || now - last.at > 1250)) this.reset();
    if (samples.length === 6) samples.shift();
    samples.push({at:now, ms});
    if (samples.length < 6 || now - samples[0].at < 2000) return null;
    let first = 0, second = 0, third = 0;
    for (const sample of samples) {
      const value = sample.ms;
      if (value >= first) { third = second; second = first; first = value; }
      else if (value >= second) { third = second; second = value; }
      else if (value > third) third = value;
    }
    return {peak:first, repeated:third};
  }
}

// Session origins come from the deploying page, never from URL parameters
// or a previous server's error response. Each successful fetch is single use.
export class SessionPool {
  constructor(paths = [], page = globalThis.location?.href ?? 'http://localhost/') {
    const origin = new URL(page).origin;
    this.entries = [];
    for (const path of paths.length ? paths : ['/session']) {
      const url = new URL(path, page);
      const local = ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname);
      const same = url.origin === origin;
      if (url.username || url.password || url.search || url.hash ||
          !(url.protocol === 'https:' || (url.protocol === 'http:' && (same || local) &&
            !origin.startsWith('https:')))) throw Error('不安全的会话入口');
      // Preserve the original relative URL for existing fetch adapters.
      const href = paths.length ? url.href : '/session';
      if (!this.entries.some(x => x.href === href)) this.entries.push({href, same});
    }
    if (this.entries.length > 8) throw Error('会话入口过多');
    this.index = 0;
    this.round = 0;
    this.epochs = new Map();
    this.issued = new WeakMap();
    this.page = page;
    this.readings = new Map();
    this.avoid = new Map();
    this.preferred = new Map();
    this.playing = new WeakMap();
    this.gameCosts = new Map();
  }

  static fromPage() {
    const tags = globalThis.document?.querySelectorAll?.('meta[name="infinite-session"]') ?? [];
    return new SessionPool(Array.from(tags, tag => tag.content));
  }

  cancel() {
    ++this.round;
    this.pending?.abort();
  }

  rotate() {
    this.index = (this.index + 1) % this.entries.length;
  }

  delay(attempt) {
    if (this.entries.length === 1) {
      const base = Math.min(30000, 1500 * 2 ** Math.min(attempt, 5));
      return base + Math.floor(Math.random() * Math.min(3000, base / 2));
    }
    return Math.min(8000, 400 * 2 ** Math.min(attempt, 5)) + Math.floor(Math.random() * 500);
  }

  retryDelay(error, attempt) {
    if (!error.busy) return this.delay(attempt);
    // The active host owns this queue. Never race other origins while
    // waiting, and never let all clients wake on the same second.
    const floor = error.retryMs || 5000;
    const base = Math.max(floor, Math.min(8000, 500 * 2 ** Math.min(attempt, 4)));
    return base + Math.floor(Math.random() * Math.max(500, base / 2));
  }

  // Poll only the trusted entry that issued this session. No new ticket,
  // no redirect and no change to the failover cursor on a failed check.
  watchMaintenance(grant, notify) {
    const entry = this.entries[this.index], round = this.round;
    if (grant.maintenanceCheck !== true || !grant.mapEpoch) return;
    const controller = new AbortController();
    let timer, last = false;
    const schedule = () => { timer = setTimeout(check, 15000 + Math.random() * 10000); };
    const current = () => round === this.round && !controller.signal.aborted;
    const check = async () => {
      if (!current()) return;
      try {
        const response = await fetch(entry.href.replace(/\/$/, '') + '/maintenance', {
          cache:'no-store', credentials:'include', redirect:'error', referrerPolicy:'no-referrer',
          signal:AbortSignal.any([controller.signal, AbortSignal.timeout(4000)]),
        });
        if (response.status === 401 || response.status === 403 || response.status === 404) return;
        const info = response.ok && await response.json();
        if (current() && info && info.epoch === grant.mapEpoch &&
            typeof info.maintenance === 'boolean' && info.maintenance !== last) {
          last = info.maintenance;
          notify(last);
        }
      } catch { /* A failed status read does not invalidate the game connection. */ }
      if (current()) schedule();
    };
    schedule();
    return () => { clearTimeout(timer); controller.abort(); };
  }

  async survey(paths, signal) {
    const now = performance.now();
    for (const [url,item] of this.readings) if (item.until <= now) this.readings.delete(url);
    for (const [url,until] of this.avoid) if (until <= now) this.avoid.delete(url);
    const results = await Promise.all([...new Set(paths)].map(async url => {
      const old = this.readings.get(url);
      if (old) return old;
      const sample = await measure(url,signal);
      signal.throwIfAborted();
      sample.until = performance.now() + (sample.miss ? 5000 : 45000);
      if (this.readings.size >= 24) this.readings.delete(this.readings.keys().next().value);
      this.readings.set(url,sample);
      return sample;
    }));
    return results.map(r=>({...r, score:r.score+(this.avoid.has(r.origin)?1600:0)}));
  }

  // For character creation only. The game must persist and authorize the
  // final choice before fresh() can issue a single-use game session.
  async recommend(permission) {
    const entry = this.entries.find(e=>e.same);
    if (!entry || !/^IEPICK1\.[0-9]{1,12}\.[1-8]{1,4}\.[a-f0-9]{64}$/.test(permission))
      throw Error('需要同源分线授权');
    const signal = AbortSignal.timeout(4500);
    const r = await fetch(entry.href.replace(/\/$/,'')+'/choices', {
      cache:'no-store', credentials:'omit', redirect:'error', referrerPolicy:'no-referrer',
      headers:{Authorization:'Bearer '+permission}, signal,
    });
    if (!r.ok) throw Error('无法获取可选分线');
    const data = await r.json();
    if (!Array.isArray(data.choices) || data.choices.length>4) throw Error('无效分线');
    const rows = data.choices.filter(x=>x && !x.closed && !x.maintenance && Number.isInteger(x.slot) && x.slot>0 && x.slot<=8 && permission.split('.')[2].includes(String(x.slot)));
    // Compare primary routes first. Alternate ingress is tested at admission.
    const paths = rows.map(x=>origins(x.paths)[0]);
    const samples = await this.survey(paths.filter(Boolean),signal);
    const load = v=>Number.isInteger(v) && v>=0 && v<=100 ? v : 50;
    const ranked = rows.map((r,i)=>{
      const net = samples.find(s=>s.origin===paths[i]);
      const cost = Math.max(load(r.compute),load(r.used));
      const score = (net?.score??1200) + Math.round(cost*cost/100) +
        Math.max(0,cost-80)*6 + (r.pressure?250:0);
      return {slow:r.slow===true, failed:net?.miss===3,
        choice:{slot:r.slot, score, ms:net && net.miss<3?net.ms:null}};
    });
    // Prefer a responsive route over a failed probe, then shield hosts
    // that are already pacing new arrivals. Keep broker order for ties.
    return ranked.sort((a,b)=>Number(a.failed)-Number(b.failed) ||
      Number(a.slow)-Number(b.slow) || a.choice.score-b.choice.score)[0]?.choice ?? null;
  }

  failedPath(grant) {
    if (!origins(grant?.entryPaths).length) return;
    const url = new URL(grant.ws).origin;
    if (this.avoid.size>=24) this.avoid.delete(this.avoid.keys().next().value);
    this.avoid.set(url,performance.now()+30000);
  }

  // An HTTPS edge can answer locally while its game upstream takes a
  // detour. Learn only from consecutive reliable WSS echoes. No player
  // data leaves this page and no live session is interrupted.
  observePath(grant, ms) {
    const path = this.playing.get(grant);
    if (!path || !Number.isFinite(ms) || ms < 0 || ms > 4000) return;
    const now = performance.now();
    const recent = path.window.add(now, ms);
    if (!recent) return;
    const slow = Math.max(150, path.edge+80);
    if (recent.repeated >= slow) {
      this.gameCosts.delete(path.key);
      if (this.gameCosts.size >= 24) this.gameCosts.delete(this.gameCosts.keys().next().value);
      this.gameCosts.set(path.key, {ms:Math.min(1000, recent.repeated), until:now+30000});
    } else if (recent.peak < slow) {
      this.gameCosts.delete(path.key);
    }
  }

  async select(grant, ws, entry, signal) {
    const paths = origins(grant.entryPaths);
    if (!entry.same || paths[0]!==ws.origin || !/^\/line\/[1-8]\/ws$/.test(ws.pathname) ||
        ws.search || ws.hash || ws.protocol!=='wss:') return;
    const samples = await this.survey(paths,signal);
    const lane = JSON.stringify([ws.origin, ws.pathname, grant.nodeId]);
    const prev = this.preferred.get(lane) ?? ws.origin;
    const now = performance.now();
    const key = s=>lane + s.origin;
    // A newer grant may be using a different line. Never promote a
    // partially reachable edge solely because the current one was slow.
    const alternatives = samples.filter(s=>s.miss===0 && !this.avoid.has(s.origin));
    const adjust = alternatives.length > 1 &&
      alternatives.some(s=>this.gameCosts.get(key(s))?.until > now);
    const cost = s=>{
      const game = adjust && this.gameCosts.get(key(s));
      const adjusted = game?.until>now ? Math.max(s.score, game.ms) : s.score;
      return adjusted+(s.origin===prev ? 0 : 20);
    };
    const ranked = adjust ? alternatives : samples;
    const best = ranked.reduce((a,b)=>cost(b)<cost(a)?b:a);
    const chosen = samples.every(s=>s.miss===3) && !this.avoid.has(ws.origin) ? samples[0] : best;
    if (samples.length>1 && chosen.miss===0) {
      this.playing.set(grant, {key:key(chosen), edge:chosen.ms, window:new EchoWindow()});
    }
    if (chosen.origin!==ws.origin) {
      grant.ws = chosen.origin + ws.pathname;
      delete grant.wt;
      delete grant.wtCertHashSha256;
    }
    if (this.preferred.size>=24) this.preferred.delete(this.preferred.keys().next().value);
    this.preferred.set(lane,chosen.origin);
    const cached = this.readings.get(chosen.origin);
    if (cached && !cached.reported) {
      cached.reported = true;
      const {ms,jitter,miss} = chosen;
      void fetch(entry.href.replace(/\/$/,'')+'/quality', {
        method:'POST', credentials:'same-origin', cache:'no-store', redirect:'error',
        referrerPolicy:'no-referrer', headers:{'Content-Type':'application/json'},
        body:JSON.stringify({node:grant.nodeId,ms,jitter,miss}), signal:AbortSignal.timeout(1200),
      }).catch(()=>{});
    }
  }

  // The timer starts before the successful request, including its return
  // trip and any route survey. Keep a handshake margin after a slow map
  // load. A suspended browser may advance only one of the two clocks.
  needsRenewal(grant) {
    const stamp = this.issued.get(grant);
    if (!stamp) return false;
    const elapsed = Math.max(performance.now()-stamp.at, Date.now()-stamp.wall);
    return elapsed >= stamp.ttl - Math.min(2000, stamp.ttl/4);
  }

  async fresh(search = '') {
    this.cancel();
    const current = this.round;
    for (let i = 0; i < this.entries.length; i++) {
      const {href, same} = this.entries[this.index];
      const controller = this.pending = new AbortController();
      const timer = setTimeout(() => controller.abort(), 3500);
      try {
        // Do not forward the page's query or referrer to another origin.
        const at = performance.now(), wall = Date.now();
        const response = await fetch(href + (same ? search : ''), {
          cache:'no-store', credentials:'include', redirect:'error', referrerPolicy:'no-referrer',
          signal:controller.signal,
        });
        if (!response.ok) {
          const error = Error('获取会话失败（HTTP ' + response.status + '）');
          error.terminal = response.status >= 400 && response.status < 500 &&
            ![408, 429].includes(response.status);
          error.maintenance = response.status === 503 && response.headers?.get('X-World-Maintenance') === '1';
          error.busy = response.status === 429 || error.maintenance;
          if (error.busy) {
            const read = name => {
              const value = response.headers?.get(name);
              return /^[0-9]{1,7}$/.test(value) ? Number(value) : undefined;
            };
            const seconds = read('Retry-After') ?? 0;
            const ms = read('X-Reconnect-Ms') ?? 0;
            error.retryMs = Math.min(60000, Math.max(seconds * 1000, ms));
            if (error.maintenance) error.retryMs = Math.max(15000, error.retryMs);
            error.waiting = read('X-Reconnect-Queue');
          }
          throw error;
        }
        const grant = await response.json();
        if (current !== this.round || controller.signal.aborted) throw Error('会话已过期');
        if (grant.error) return grant;
        const ws = new URL(grant.ws, this.page);
        if (!['ws:', 'wss:'].includes(ws.protocol) || ws.username || ws.password ||
            (this.page.startsWith('https:') && ws.protocol !== 'wss:') ||
            typeof grant.token !== 'string') throw Error('无效会话');
        atob(grant.token);
        // A portal may legitimately lead to a different, younger channel.
        const channel = grant.mapId + '/' + grant.channelId;
        const last = this.epochs.get(channel) ?? 0n;
        if (grant.mapEpoch !== undefined || last) {
          if ((typeof grant.mapEpoch !== 'string' && !Number.isSafeInteger(grant.mapEpoch)) ||
              !/^[1-9][0-9]{0,19}$/.test(grant.mapEpoch) ||
              BigInt(grant.mapEpoch) < last || BigInt(grant.mapEpoch) > 0xffffffffffffffffn) {
            throw Error('地图代次已过期');
          }
          this.epochs.delete(channel);
          this.epochs.set(channel, BigInt(grant.mapEpoch));
          if (this.epochs.size > 256) this.epochs.delete(this.epochs.keys().next().value);
        }
        if (grant.entryPaths) {
          clearTimeout(timer);
          await this.select(grant,ws,this.entries[this.index],controller.signal);
          if (current !== this.round || controller.signal.aborted) throw Error('会话已过期');
        }
        const ttl = grant.ticketTtlMs;
        if (Number.isSafeInteger(ttl) && ttl > 0 && ttl <= 60000) {
          this.issued.set(grant, {at, wall, ttl});
        }
        return grant;
      } catch (error) {
        if (current !== this.round || error.terminal || error.busy) throw error;
        this.rotate();
        if (i + 1 === this.entries.length) throw error;
      } finally {
        clearTimeout(timer);
        if (controller === this.pending) this.pending = null;
      }
    }
  }
}

// TCP may remain open long after losing its peer. Observe a decoded reliable
// clock reply, not arbitrary bytes. Resume with a fresh window after sleep.
export function watchSocket(expire) {
  let last = performance.now(), progress = last, ready = false;
  const timer = setInterval(() => {
    const now = performance.now();
    if (globalThis.document?.hidden || now - last > 2000) progress = now;
    last = now;
    if (now - progress >= (ready ? 6500 : 5500)) {
      clearInterval(timer);
      expire();
    }
  }, 500);
  timer.unref?.();
  return {
    observe(packet, accepted, datagram) {
      if (accepted && (!ready || (!datagram && (packet.result === 5 ||
          packet.updates?.some(u => u.result === 5))))) progress = performance.now();
      ready ||= accepted;
    },
    stop() { clearInterval(timer); },
  };
}
