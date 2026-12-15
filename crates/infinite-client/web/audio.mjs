// Bounded WebAudio scheduler with user-gesture unlock, hidden-tab suspension,
// 3-track mixer (`music / own / others`), URL-keyed lazy-load & bounded fetch pool,
// per-cue burst throttling, per-track + global polyphony caps, and retro synth fallback.

const DEFAULT_INTERVAL_MS = {
  ui: 40,
  step: 220,
  cast: 80,
  hit: 55,
  reflect: 75,
  heal: 90,
  pickup: 65,
  equip: 80,
  coin: 60,
  error: 140,
};

const SYNTH_PRESETS = {
  ui: { type: 'triangle', startHz: 620, endHz: 780, duration: 0.045, gain: 0.08 },
  step: { type: 'sine', startHz: 150, endHz: 95, duration: 0.035, gain: 0.04 },
  cast: { type: 'sine', startHz: 340, endHz: 560, duration: 0.09, gain: 0.1 },
  hit: { type: 'sawtooth', startHz: 210, endHz: 85, duration: 0.075, gain: 0.12 },
  reflect: { type: 'square', startHz: 520, endHz: 280, duration: 0.07, gain: 0.09 },
  heal: { type: 'triangle', startHz: 440, endHz: 660, duration: 0.13, gain: 0.1 },
  pickup: { type: 'triangle', startHz: 520, endHz: 880, duration: 0.085, gain: 0.1 },
  equip: { type: 'sine', startHz: 300, endHz: 460, duration: 0.08, gain: 0.09 },
  coin: { type: 'sine', startHz: 880, endHz: 1320, duration: 0.09, gain: 0.09 },
  error: { type: 'sawtooth', startHz: 190, endHz: 130, duration: 0.11, gain: 0.09 },
};

const VALID_TRACKS = new Set(['music', 'own', 'others']);

function clamp01(v, fallback = 1) {
  const n = Number(v);
  return Number.isFinite(n) ? Math.max(0, Math.min(1, n)) : fallback;
}

function isUrlLike(str) {
  return (
    typeof str === 'string' &&
    (str.startsWith('/') ||
      str.startsWith('./') ||
      str.startsWith('../') ||
      str.startsWith('http://') ||
      str.startsWith('https://'))
  );
}

export class SoundScheduler {
  constructor({
    createContext = null,
    fetchArrayBuffer = null,
    soundManifest = null,
    maxPolyphony = 8,
    maxOthersPolyphony = null,
    maxConcurrentLoads = 3,
    maxBufferBytes = 16 * 1024 * 1024,
    volume = 0.6,
    trackVolumes = null,
    muted = false,
  } = {}) {
    this.createContext =
      createContext ??
      (() => {
        const Ctor = globalThis.AudioContext ?? globalThis.webkitAudioContext;
        return Ctor ? new Ctor() : null;
      });
    this.fetchArrayBuffer =
      fetchArrayBuffer ??
      (async (url, options) => {
        const res = await fetch(url, options);
        if (!res.ok) throw new Error(`音频 HTTP ${res.status}`);
        return res.arrayBuffer();
      });

    this.soundManifest = soundManifest ?? {};
    this.maxPolyphony = Math.max(1, maxPolyphony | 0);
    this.maxConcurrentLoads = Math.max(1, maxConcurrentLoads | 0);
    this.maxBufferBytes = Math.max(64 * 1024, maxBufferBytes | 0);
    this.volume = clamp01(volume, 0.6);
    this.muted = Boolean(muted);
    this.hidden = false;
    this.unlocked = false;

    this.trackVolumes = {
      music: clamp01(trackVolumes?.music, 0.5),
      own: clamp01(trackVolumes?.own, 1.0),
      others: clamp01(trackVolumes?.others, 0.65),
    };
    this.trackMuted = { music: false, own: false, others: false };
    this.trackMaxVoices = {
      music: 1,
      own: this.maxPolyphony,
      others:
        maxOthersPolyphony != null
          ? Math.max(1, maxOthersPolyphony | 0)
          : Math.max(1, Math.ceil(this.maxPolyphony / 2)),
    };
    this.trackActiveVoices = { music: 0, own: 0, others: 0 };

    this.ctx = null;
    this.master = null;
    this.buses = { music: null, own: null, others: null };
    this.currentMusicUrl = null;
    this.currentMusicSource = null;

    // `buffers` maps cue -> decoded AudioBuffer; `urlBuffers` deduplicates by URL across cues & lazy plays.
    this.buffers = new Map();
    this.urlBuffers = new Map();
    this.loadingUrls = new Map();
    this.uncached = new Set();
    this.generation = 0;
    this.loadQueue = [];
    this.activeLoads = 0;
    this.bufferBytes = 0;
    this.lastCueAt = new Map();
    this.activeVoices = 0;

    this.metrics = {
      played: 0,
      throttled: 0,
      polyphonyDrops: 0,
      trackDrops: 0,
      suspendedDrops: 0,
      decodeFailures: 0,
      lazyLoads: 0,
    };
  }

  unlock() {
    if (!this.ctx) {
      this.ctx = this.createContext();
      if (this.ctx) {
        this.master = this.ctx.createGain();
        this.master.gain.value = this.muted ? 0 : this.volume;
        this.master.connect(this.ctx.destination);
        for (const track of ['music', 'own', 'others']) {
          const bus = this.ctx.createGain();
          bus.gain.value = this.trackMuted[track] ? 0 : this.trackVolumes[track];
          bus.connect(this.master);
          this.buses[track] = bus;
        }
      }
    }
    if (!this.ctx) return false;
    this.unlocked = true;
    if (!this.hidden && this.ctx.state === 'suspended') {
      void this.ctx.resume?.();
    }
    if (this.currentMusicUrl && !this.currentMusicSource) {
      void this.playMusic(this.currentMusicUrl);
    }
    return true;
  }

  setMuted(muted) {
    this.muted = Boolean(muted);
    if (this.master) {
      this.master.gain.value = this.muted ? 0 : this.volume;
    }
  }

  setVolume(volume) {
    this.volume = clamp01(volume, 0);
    if (this.master && !this.muted) {
      this.master.gain.value = this.volume;
    }
  }

  setTrackVolume(track, volume) {
    if (!VALID_TRACKS.has(track)) return false;
    this.trackVolumes[track] = clamp01(volume, this.trackVolumes[track]);
    const bus = this.buses[track];
    if (bus && !this.trackMuted[track]) {
      bus.gain.value = this.trackVolumes[track];
    }
    return true;
  }

  setTrackMuted(track, muted) {
    if (!VALID_TRACKS.has(track)) return false;
    this.trackMuted[track] = Boolean(muted);
    const bus = this.buses[track];
    if (bus) {
      bus.gain.value = this.trackMuted[track] ? 0 : this.trackVolumes[track];
    }
    return true;
  }

  setHidden(hidden) {
    this.hidden = Boolean(hidden);
    if (!this.hidden) this.#pumpLoadQueue();
    if (!this.ctx) return;
    if (this.hidden) {
      void this.ctx.suspend?.();
    } else if (this.unlocked && this.ctx.state === 'suspended') {
      void this.ctx.resume?.();
    }
  }

  setManifest(manifest) {
    this.stopMusic();
    this.soundManifest = manifest ?? {};
    this.buffers.clear();
    this.urlBuffers.clear();
    this.uncached.clear();
    this.generation++;
    this.lastCueAt.clear();
    for (const job of this.loadingUrls.values()) {
      job.controller.abort();
      job.resolveDone(null);
    }
    this.loadingUrls.clear();
    this.loadQueue.length = 0;
    this.bufferBytes = 0;
  }

  resolveUrl(cueOrUrl) {
    if (!cueOrUrl) return null;
    const entry = this.soundManifest?.[cueOrUrl];
    if (typeof entry === 'string') return entry;
    if (entry && typeof entry.url === 'string') return entry.url;
    if (isUrlLike(cueOrUrl)) return cueOrUrl;
    return null;
  }

  #loadUrl(url, cueAliases = []) {
    if (!this.ctx || !url) return Promise.resolve(null);
    if (this.urlBuffers.has(url)) {
      const cached = this.urlBuffers.get(url);
      for (const cue of cueAliases) {
        if (this.resolveUrl(cue) === url) this.buffers.set(cue, cached);
      }
      return Promise.resolve(cached);
    }
    if (this.uncached.has(url) && url !== this.currentMusicUrl) return Promise.resolve(null);
    const existing = this.loadingUrls.get(url);
    if (existing) {
      for (const cue of cueAliases) existing.aliases.add(cue);
      return existing.promise;
    }

    const aliases = new Set(cueAliases);
    let resolveDone;
    const promise = new Promise(resolve => {
      resolveDone = resolve;
    });
    const job = { url, aliases, promise, resolveDone, controller: new AbortController() };
    this.loadingUrls.set(url, job);
    this.loadQueue.push(job);
    this.#pumpLoadQueue();
    return promise;
  }

  #pumpLoadQueue() {
    if (this.hidden) return;
    while (this.activeLoads < this.maxConcurrentLoads && this.loadQueue.length > 0) {
      const job = this.loadQueue.shift();
      this.activeLoads++;
      Promise.resolve()
        .then(async () => {
          const { signal } = job.controller;
          if (signal.aborted) return null;
          const raw = await this.fetchArrayBuffer(job.url, { signal });
          if (signal.aborted) return null;
          const decoded = raw.byteLength <= this.maxBufferBytes
            ? await this.ctx.decodeAudioData(raw.slice(0)) : null;
          // A decode already in progress cannot be cancelled by Web Audio.
          if (signal.aborted) return null;
          const pcm = decoded?.length * decoded?.numberOfChannels * Float32Array.BYTES_PER_ELEMENT;
          const bytes = Number.isSafeInteger(pcm) && pcm > 0 ? pcm : raw.byteLength;
          if (!decoded || this.bufferBytes + bytes > this.maxBufferBytes) {
            // Avoid decoding the same rejected effect on every hit. Music
            // can play once directly from its source without a cache entry.
            if (this.uncached.size >= 256) this.uncached.delete(this.uncached.values().next().value);
            this.uncached.add(job.url);
            return job.url === this.currentMusicUrl ? decoded : null;
          }
          this.urlBuffers.set(job.url, decoded);
          this.bufferBytes += bytes;
          for (const cue of job.aliases) {
            if (this.resolveUrl(cue) === job.url) {
              this.buffers.set(cue, decoded);
            }
          }
          return decoded;
        })
        .catch(() => {
          if (!job.controller.signal.aborted) this.metrics.decodeFailures++;
          return null;
        })
        .then(result => {
          if (this.loadingUrls.get(job.url) === job) this.loadingUrls.delete(job.url);
          this.activeLoads--;
          job.resolveDone(result);
          this.#pumpLoadQueue();
        });
    }
  }

  async preload(cues = Object.keys(this.soundManifest)) {
    if (!this.ctx) return 0;
    let loaded = 0;
    const generation = this.generation;
    for (const cue of cues) {
      if (generation !== this.generation) break;
      const url = this.resolveUrl(cue);
      if (!url) continue;
      const hadBefore = this.buffers.has(cue);
      const buf = await this.#loadUrl(url, [cue]);
      if (buf && !hadBefore) loaded++;
    }
    return loaded;
  }

  async playMusic(cueOrUrl, { loop = true } = {}) {
    const url = this.resolveUrl(cueOrUrl);
    if (!url) return false;
    this.currentMusicUrl = url;
    if (!this.unlocked || !this.ctx) return false;

    const decoded = await this.#loadUrl(url, cueOrUrl !== url ? [cueOrUrl] : []);
    if (!decoded || this.currentMusicUrl !== url || !this.ctx) return false;

    this.stopMusic(true);
    const src = this.ctx.createBufferSource();
    src.buffer = decoded;
    if ('loop' in src) src.loop = Boolean(loop);
    src.connect(this.buses.music ?? this.master);
    this.currentMusicSource = src;
    this.trackActiveVoices.music = 1;
    src.onended = () => {
      if (this.currentMusicSource === src) {
        this.currentMusicSource = null;
        this.trackActiveVoices.music = 0;
      }
    };
    src.start(this.ctx.currentTime ?? 0);
    return true;
  }

  stopMusic(keepUrl = false) {
    if (!keepUrl) this.currentMusicUrl = null;
    const prev = this.currentMusicSource;
    if (prev) {
      this.currentMusicSource = null;
      this.trackActiveVoices.music = 0;
      try {
        prev.stop?.();
      } catch {
        // Ignore already-stopped source nodes.
      }
    }
  }

  play(cue, nowMs = performance.now(), options = {}) {
    const track = VALID_TRACKS.has(options?.track) ? options.track : 'own';
    if (track === 'music') {
      void this.playMusic(options?.url ?? cue, options);
      return true;
    }
    if (this.muted || this.volume <= 0) return false;
    if (this.trackMuted[track] || this.trackVolumes[track] <= 0) return false;
    if (this.hidden || !this.unlocked || !this.ctx) {
      this.metrics.suspendedDrops++;
      return false;
    }

    const throttleKey = `${track}:${cue}`;
    const minGap = DEFAULT_INTERVAL_MS[cue] ?? 60;
    const prev = this.lastCueAt.get(throttleKey);
    if (prev !== undefined && nowMs - prev < minGap) {
      this.metrics.throttled++;
      return false;
    }
    if (this.trackActiveVoices[track] >= this.trackMaxVoices[track]) {
      this.metrics.trackDrops++;
      this.metrics.polyphonyDrops++;
      return false;
    }
    if (this.activeVoices >= this.maxPolyphony) {
      this.metrics.polyphonyDrops++;
      return false;
    }

    this.lastCueAt.set(throttleKey, nowMs);
    const url = options?.url ?? this.resolveUrl(cue);
    const buffer = this.buffers.get(cue) ?? (url ? this.urlBuffers.get(url) : null);
    if (buffer) {
      this.#playBuffer(buffer, track);
      this.metrics.played++;
      return true;
    }

    if (url && !this.loadingUrls.has(url)) {
      this.metrics.lazyLoads++;
      void this.#loadUrl(url, cue !== url ? [cue] : []);
    }

    const preset = SYNTH_PRESETS[cue] ?? SYNTH_PRESETS.ui;
    this.#playSynth(preset, track);
    this.metrics.played++;
    return true;
  }

  #playBuffer(buffer, track = 'own') {
    const src = this.ctx.createBufferSource();
    src.buffer = buffer;
    src.connect(this.buses[track] ?? this.master);
    this.activeVoices++;
    this.trackActiveVoices[track]++;
    let released = false;
    const release = () => {
      if (!released) {
        released = true;
        this.activeVoices = Math.max(0, this.activeVoices - 1);
        this.trackActiveVoices[track] = Math.max(0, this.trackActiveVoices[track] - 1);
      }
    };
    src.onended = release;
    src.start(this.ctx.currentTime ?? 0);
  }

  #playSynth(preset, track = 'own') {
    const t0 = this.ctx.currentTime ?? 0;
    const osc = this.ctx.createOscillator();
    const env = this.ctx.createGain();
    osc.type = preset.type;
    osc.frequency.setValueAtTime(preset.startHz, t0);
    osc.frequency.exponentialRampToValueAtTime(Math.max(20, preset.endHz), t0 + preset.duration);
    env.gain.setValueAtTime(preset.gain, t0);
    env.gain.exponentialRampToValueAtTime(0.0008, t0 + preset.duration);
    osc.connect(env);
    env.connect(this.buses[track] ?? this.master);

    this.activeVoices++;
    this.trackActiveVoices[track]++;
    let released = false;
    const release = () => {
      if (!released) {
        released = true;
        this.activeVoices = Math.max(0, this.activeVoices - 1);
        this.trackActiveVoices[track] = Math.max(0, this.trackActiveVoices[track] - 1);
      }
    };
    osc.onended = release;
    osc.start(t0);
    osc.stop(t0 + preset.duration + 0.005);
  }

  snapshot() {
    return {
      unlocked: this.unlocked,
      muted: this.muted,
      hidden: this.hidden,
      volume: this.volume,
      trackVolumes: { ...this.trackVolumes },
      trackMuted: { ...this.trackMuted },
      trackActiveVoices: { ...this.trackActiveVoices },
      currentMusicUrl: this.currentMusicUrl,
      activeVoices: this.activeVoices,
      loadedCues: this.buffers.size,
      loadedUrls: this.urlBuffers.size,
      queuedLoads: this.loadQueue.length,
      activeLoads: this.activeLoads,
      cacheLimit: this.maxBufferBytes,
      bufferBytes: this.bufferBytes,
      ...this.metrics,
    };
  }
}
