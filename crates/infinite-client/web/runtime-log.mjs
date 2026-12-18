// A support export is deliberately independent of the detailed developer
// snapshot. Never serialize a socket, error, account, URL or renderer object.
import {Incidents} from './incidents.mjs';

const fields = new Map(Object.entries({
  start:[], hidden:[], visible:[], focus:[], blur:[], pagehide:[], pageshow:[],
  error:[], rejection:[], context_lost:[], context_restored:[],
  connect:['handover'], open:['wt'], ready:['wt'], close:['wt','code','unexpected'],
  combat:['confirmMs','queuedBytes','uplinkBusy'],
  loading:['elapsedMs'], scene:['is3d','elapsedMs'], recovery:['active','focused'],
  window:['elapsedMs','frames','longFrames','worstGapMs','submitMaxMs',
    'nativeGapMs','nativeLagMs','timerLateMs','fallbackFrames','rttMs',
    'jitterMs','bufferedBytes','queue','focused','hidden','skipped','combatCount','confirmMaxMs'],
}));
const LIMIT=128;
const number=x=>Number.isSafeInteger(x) && x>=0 ? x : 0;
const metric=x=>Number.isFinite(x) ? number(Math.round(x)) : 0;
function entry(event,data,run,seq,utcMs,upMs) {
  const keys=fields.get(event);
  if (!keys) return null;
  const values={};
  for (const k of keys) if (Number.isFinite(data?.[k])) values[k]=metric(data[k]);
  return {schema:1,engine:'0.2.0-dev.1',side:'web',run:number(run),seq:number(seq),
    utcMs:number(utcMs),upMs:number(upMs),event,data:values};
}

// Copy through the numeric schema again. Previous records may have been
// written by an older build, a different tab, or other same-origin code.
export function previousEvents(raw) {
  if (!Array.isArray(raw)) return [];
  return raw.slice(-LIMIT).filter(r=>r?.schema===1 && r.side==='web' && r.engine==='0.2.0-dev.1')
    .map(r=>entry(r.event,r.data,r.run,r.seq,r.utcMs,r.upMs)).filter(Boolean);
}

export class RuntimeLog {
  constructor(host=globalThis) {
    this.host=host;
    this.base=host.performance.now();
    this.run=Date.now();
    this.seq=this.evicted=this.skipped=0;
    this.events=[]; this.previous=[];
    this.incidents=new Incidents(host,previousEvents);
    this.reset(this.base);
    this.storage='memory';
    this.add('start');
    this.open();
  }
  open() {
    try {
      const req=this.host.indexedDB?.open('infinite-runtime-v1',1);
      if (!req) return;
      req.onupgradeneeded=()=>req.result.createObjectStore('sessions');
      req.onsuccess=()=>{
        try {
          const db=this.db=req.result;
          db.onversionchange=()=>{db.close();this.db=null;this.storage='memory'};
          const last=db.transaction('sessions').objectStore('sessions').openCursor(null,'prev');
          last.onsuccess=()=>{
            const c=last.result;
            if (c && c.key!==this.run) this.previous=previousEvents(c.value);
          };
          this.persist();
        } catch { this.storage='memory'; }
      };
    } catch { /* Private mode and blocked storage still allow an export. */ }
  }
  add(event, data) {
    if (!fields.has(event)) return;
    const now=this.host.performance.now();
    // Coalesce bursts without allowing one bad event to hide disconnects.
    if (now-(this.last?.get(event)??-Infinity)<250) { this.skipped++; return; }
    (this.last??=new Map()).set(event,now);
    const row=entry(event,data,this.run,++this.seq,Date.now(),metric(now-this.base));
    this.events.push(row);
    this.incidents.record(row,this.events);
    if (this.events.length>LIMIT) {this.events.shift();this.evicted++}
  }
  persist() {
    if (!this.db || this.pending || this.saved===this.seq) return;
    try {
      const seq=this.seq, tx=this.db.transaction('sessions','readwrite');
      this.pending=true;
      tx.oncomplete=()=>{this.pending=false;this.storage='indexedDB';this.saved=seq};
      tx.onabort=()=>{this.pending=false;this.storage='memory'};
      const store=tx.objectStore('sessions');
      store.put(this.events,this.run);
      const keys=store.openKeyCursor(null,'prev');
      let count=0;
      keys.onsuccess=()=>{
        const c=keys.result;
        if (!c) return;
        if (++count>3) store.delete(c.key);
        c.continue();
      };
    } catch {this.pending=false;this.storage='memory'}
  }
  reset(now) {
    this.at=now;
    this.confirmMax=this.combatCount=0;
    this.frames=this.long=this.gap=this.submit=this.fallback=0;
    this.rtt=this.jitter=this.buffered=this.queue=undefined;
  }
  combat(row) {
    const ms=row.ack-row.at;
    if (this.host.document?.hidden || !Number.isFinite(ms) || ms<0) return;
    this.confirmMax=Math.max(this.confirmMax,ms);
    this.combatCount++;
    if (ms>=250) this.add('combat',{confirmMs:ms,queuedBytes:row.queuedBytes,uplinkBusy:Number(!!row.uplinkBusy)});
  }
  incidentBundle() {return JSON.stringify(this.incidents.bundle(this))}
  focused() {return Number(!!this.host.document?.hasFocus?.())}
  // No per-frame allocations, file calls, additional RAF or GPU queries.
  frame(pacer,submit,link,queue) {
    this.frames++;
    if (pacer.callbackGap>=50) this.long++;
    this.gap=Math.max(this.gap,pacer.callbackGap||0);
    this.submit=Math.max(this.submit,submit);
    if (pacer.recovering) this.fallback++;
    if (!!pacer.recovering!==!!this.active) {
      this.active=!!pacer.recovering;
      this.add('recovery',{active:Number(this.active),focused:this.focused()});
    }
    if (Number.isFinite(link?.clockMs)) this.rtt=Math.max(this.rtt??0,link.clockMs);
    if (Number.isFinite(link?.jitterMs)) this.jitter=Math.max(this.jitter??0,link.jitterMs);
    if (Number.isFinite(link?.buffered)) this.buffered=Math.max(this.buffered??0,link.buffered);
    if (Number.isFinite(queue)) this.queue=Math.max(this.queue??0,queue);
  }
  sample(pacer) {
    const now=this.host.performance.now();
    if (now-this.at<250) return;
    const hidden=Number(!!this.host.document?.hidden);
    if (!hidden || this.frames) this.add('window',{
      combatCount:this.combatCount,confirmMaxMs:this.confirmMax,
      elapsedMs:now-this.at,frames:this.frames,longFrames:this.long,
      worstGapMs:this.gap,submitMaxMs:this.submit,nativeGapMs:pacer.nativeGapMs,
      nativeLagMs:pacer.nativeLagMs,timerLateMs:pacer.timerLateMs,
      fallbackFrames:this.fallback,rttMs:this.rtt,jitterMs:this.jitter,
      bufferedBytes:this.buffered,queue:this.queue,focused:this.focused(),hidden,skipped:this.skipped,
    });
    pacer.nativeGapMs=pacer.nativeLagMs=pacer.timerLateMs=0;
    this.reset(now);
  }
  watch(pacer) {
    const h=this.host;
    const listeners=[];
    const on=(target,k,fn)=>{
      target?.addEventListener?.(k,fn,true);
      listeners.push(()=>target?.removeEventListener?.(k,fn,true));
    };
    for (const [name,code] of Object.entries({focus:'focus',blur:'blur',pagehide:'pagehide',
      pageshow:'pageshow',error:'error',unhandledrejection:'rejection',
      webglcontextlost:'context_lost',webglcontextrestored:'context_restored'})) {
      on(h,name,e=>{
        if ((name==='focus'||name==='blur') && e.target!==h) return;
        if (name==='pagehide') this.sample(pacer);
        this.add(code);
        if (name==='pagehide' || code==='error' || code==='rejection') this.persist();
      });
    }
    on(h.document,'visibilitychange',()=>{
      this.sample(pacer);
      this.add(h.document.hidden?'hidden':'visible');
      this.persist();
    });
    const timer=h.setInterval(()=>{this.sample(pacer);this.persist()},5000);
    timer?.unref?.(); // Embedded hosts must be able to exit without an explicit pagehide.
    return ()=>{h.clearInterval(timer);for (const off of listeners) off()};
  }
  export() {
    return JSON.stringify({schema:1,storage:this.storage,skipped:this.skipped,evicted:this.evicted,
      previous:this.previous,events:this.events});
  }
}
