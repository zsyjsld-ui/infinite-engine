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
    this.page = page;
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

  async fresh(search = '') {
    this.cancel();
    const current = this.round;
    for (let i = 0; i < this.entries.length; i++) {
      const {href, same} = this.entries[this.index];
      const controller = this.pending = new AbortController();
      const timer = setTimeout(() => controller.abort(), 3500);
      try {
        // Do not forward the page's query or referrer to another origin.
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
