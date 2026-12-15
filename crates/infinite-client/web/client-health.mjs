import {Histogram} from './performance-window.mjs';

const descriptions = {
  cpu:['主线程繁忙','减少同屏非关键动画或后台任务，检查帧耗时能否恢复。'],
  gpu:['GPU 绘制耗时偏高','降低绘制分辨率，或减少透明特效和高精度模型。'],
  memory:['纹理缓存压力','检查是否反复加载相同图集，优先缩小远景贴图。'],
  assets:['资源加载积压','观察切图后队列是否清空。持续积压时检查图集大小和资源服。'],
  network:['游戏链路延迟偏高','检查上行排队和线路质量，也可核对服务器步进耗时。'],
  pacing:['帧间隔偏长，原因未确认','检查浏览器限帧、电源模式及后台任务，再用相同路线复测。'],
  stable:['运行平稳','保持自动适配。可以在更拥挤的场景再测一次。'],
  waiting:['等待有效样本','请保持页面在前台并移动一段距离。'],
};
export const explain = code => descriptions[code] ?? descriptions.waiting;

function windowStats() {
  return {frames:0, elapsed:0, slow:0, long:0, busy:0, gpu:0, gpuSlow:0, backlog:0,
    delayedFrames:0, cpuLimitedFrames:0, uploadStalls:0, evictions:0, over:0, network:0, delayed:0, peakQueue:0, peakBuffered:0,
    peakTextures:0, peakReady:0, uploaded:0, worstGap:0, consecutive:0, longest:0};
}

function collect(s,f) {
  s.frames++;
  s.elapsed += f.gap;
  s.worstGap = Math.max(s.worstGap,f.gap);
  if (f.gap > 24) s.slow++;
  if (f.delayed) s.delayedFrames++;
  if (f.cpuLimited) s.cpuLimitedFrames++;
  if (f.gap >= 50) {
    s.long++;
    s.longest = Math.max(s.longest,++s.consecutive);
  } else s.consecutive = 0;
  if (f.cpu + f.decode >= 13) s.busy++;
  if (Number.isFinite(f.gpu)) {
    s.gpu++;
    if (f.gpu >= 14) s.gpuSlow++;
  }
  if (f.queued >= 4 || f.ready >= f.uploadLimit && f.ready > 0) s.backlog++;
  if (f.uploadMs >= 4) s.uploadStalls++;
  if (f.textureBytes > f.textureLimit) s.over++;
  s.evictions += f.evicted;
  s.peakTextures = Math.max(s.peakTextures,f.textureBytes);
  s.peakReady = Math.max(s.peakReady,f.ready);
  s.peakQueue = Math.max(s.peakQueue,f.queued);
  s.uploaded += f.uploaded;
  const net = f.link;
  if (net && (net.samples >= 3 && Number.isFinite(net.clockMs) || net.buffered >= 4096)) {
    s.peakBuffered = Math.max(s.peakBuffered,net.buffered ?? 0);
    s.network++;
    if (net.clockMs >= 180 || net.jitterMs >= 55 || net.buffered >= 4096) s.delayed++;
  }
}

// More than one signal may be present. Unknown GPU timing never counts as
// either slow or fast. Cache occupancy alone is not proof of memory pressure.
function classify(s) {
  if (s.frames < 5) return ['waiting'];
  const issues = [];
  const slow = s.slow >= s.frames*0.20 || s.long >= s.frames*0.06 || s.worstGap >= 250;
  if (s.over >= s.frames*0.25 ||
      (s.evictions >= Math.max(4,s.elapsed*0.006) && s.uploaded >= 1048576)) issues.push('memory');
  if (s.backlog >= s.frames*0.4 || s.uploadStalls >= s.frames*0.1) issues.push('assets');
  if (s.gpu >= 3 && s.gpuSlow >= s.gpu*0.4) issues.push('gpu');
  if (s.busy >= s.frames*0.25 && s.uploadStalls < s.busy*0.5) issues.push('cpu');
  if (slow && !issues.length) issues.push('pacing');
  if (s.network >= 5 && s.delayed >= s.frames*0.4) issues.push('network');
  return issues.length ? issues : ['stable'];
}

// The load limiter must remain active even when GPU time or mixed CPU/GPU
// work determines the headline strategy.
function resourceIssue(issues) {
  return issues.includes('memory') ? 'memory' : issues.includes('assets') ? 'assets' : null;
}

function measurement(duration) {
  const histories = {};
  for (const key of ['gap','cpu','decode','gpu','uploadMs','clockMs','jitterMs']) histories[key] = new Histogram();
  return {duration, stats:windowStats(),histories, strategies:{}, minScale:1, maxLevel:0, scaleChanges:0, limitedFrames:0,
    modes:new Set(), lastEcho:null};
}

function summarize(run) {
  const s = run.stats;
  const issues = classify(s);
  const timing = {};
  for (const [name,h] of Object.entries(run.histories)) {
    const {count,p50Upper,p95Upper,p99Upper,max} = h.summary();
    timing[name] = count ? {count,p50:p50Upper,p95:p95Upper,p99:p99Upper,max} : null;
  }
  return {
    version:1, activeMs:s.elapsed, frames:s.frames, modes:[...run.modes],
    transition:run.transition ? {...run.transition} : null,
    fps:1000*s.frames/s.elapsed, longFrames:s.long, longestRun:s.longest,
    delayedFrames:s.delayedFrames, cpuLimitedFrames:s.cpuLimitedFrames,
    timing, peakQueue:s.peakQueue, peakBufferedBytes:s.peakBuffered, peakTextureBytes:s.peakTextures,
    peakWaitingBytes:s.peakReady, uploadBytes:s.uploaded, evictions:s.evictions,
    minScale:run.minScale, maxLevel:run.maxLevel, strategies:run.strategies,
    scaleChanges:run.scaleChanges, limitedFrames:run.limitedFrames,
    issues, advice:issues.map(code=>explain(code)[1]),
  };
}

export class ClientHealth {
  constructor() {
    this.run = this.report = null;
    this.reset();
  }

  reset() {
    this.strategy = 'balanced';
    this.issues = ['waiting'];
    this.nextStrategy = null;
    this.pendingMs = 0;
    this.networkBusy = false;
    this.resourcePressure = null;
    this.pressureMs = 0;
    this.stats = windowStats();
    if (this.run) {
      this.run.stats.consecutive = 0;
      this.run.lastEcho = null;
      this.run.lastScale = null;
    }
  }

  start(duration = 10000) {
    if (this.run || !Number.isFinite(duration) || duration < 1000 || duration > 60000) return false;
    this.report = null;
    this.run = measurement(duration);
    return true;
  }

  cancel() { this.run = null; }

  // Called only on a slow-frame downshift. Use the current window before
  // a stable strategy exists. Sparse evidence falls back to the last window.
  holdPixels() {
    const s = this.stats;
    const signals = s.frames >= 5 && s.elapsed >= 200 ? classify(s) : this.issues;
    return !signals.includes('gpu') && (signals.includes('cpu') || !!resourceIssue(signals));
  }

  sample(f) {
    if (!f.continuous || !(f.gap > 0) || !Number.isFinite(f.gap)) {
      this.reset();
      return;
    }
    collect(this.stats,f);
    if (this.stats.elapsed >= 800) {
      const issues = this.issues = classify(this.stats);
      this.networkBusy = issues.includes('network');
      const pressure = resourceIssue(issues);
      // Treat alternating cache and queue pressure as continuous contention.
      if (!!pressure === !!this.resourcePressure) this.pressureMs = 0;
      else this.pressureMs += Math.min(this.stats.elapsed,1000);
      if (this.pressureMs >= (pressure ? 1600 : 3200)) {
        this.resourcePressure = pressure;
        this.pressureMs = 0;
        if (!pressure && (this.strategy === 'memory' || this.strategy === 'assets')) this.strategy = 'balanced';
      } else if (pressure && this.resourcePressure) this.resourcePressure = pressure;
      const strategy = issues.includes('gpu') && issues.includes('cpu') ? 'balanced' :
        issues.includes('gpu') ? 'gpu' : pressure ?? (issues.includes('cpu') ? 'cpu' : 'balanced');
      if (strategy !== this.nextStrategy) this.pendingMs = 0;
      this.nextStrategy = strategy;
      this.pendingMs += Math.min(this.stats.elapsed,1000);
      if (this.pendingMs >= (strategy === 'balanced' ? 3200 : 1600)) this.strategy = strategy;
      this.stats = windowStats();
    }
    const run = this.run;
    if (!run) return;
    collect(run.stats,f);
    run.modes.add(f.world ? '3d' : 'classic');
    if (run.lastScale != null && run.lastScale !== f.scale) run.scaleChanges++;
    run.lastScale = f.scale;
    if (f.resourcePressure) run.limitedFrames++;
    run.minScale = Math.min(run.minScale,f.scale);
    run.maxLevel = Math.max(run.maxLevel,f.level);
    const strategy = f.tuning ?? (f.adaptive ? this.strategy : 'fixed');
    run.strategies[strategy] = (run.strategies[strategy] ?? 0)+1;
    const h = run.histories;
    h.gap.add(f.gap);
    h.cpu.add(f.cpu);
    h.decode.add(f.decode);
    h.uploadMs.add(f.uploadMs);
    if (Number.isFinite(f.gpu)) h.gpu.add(f.gpu);
    if (Number.isFinite(f.link?.clockMs) && f.link.echo !== run.lastEcho) {
      run.lastEcho = f.link.echo;
      h.clockMs.add(f.link.clockMs);
      if (Number.isFinite(f.link.jitterMs)) h.jitterMs.add(f.link.jitterMs);
    }
    if (run.stats.elapsed >= run.duration) {
      this.report = summarize(run);
      this.run = null;
    }
  }

  snapshot() {
    return {strategy:this.strategy, issues:this.issues.slice(),networkBusy:this.networkBusy,
      resourcePressure:this.resourcePressure,
      transition:this.transition ? {...this.transition} : null,
      elapsedMs:this.run?.stats.elapsed ?? null, report:this.report};
  }
}
