// Observations, not a claim about the underlying cause. Only static codes
// and measurements already admitted by the runtime log may be exported.
const BEFORE=30000, AFTER=15000, COOLDOWN=60000, KEEP=3;

function detect({event,data:d}) {
  const hits=[];
  const mark=(code,metric=event,threshold=1)=>hits.push({code,metric,threshold});
  if (event==='context_lost' || event==='rejection' || event==='error') mark(event);
  if (event==='close' && d.unexpected===1) mark('disconnect','unexpected');
  if ((event==='scene' || event==='loading') && d.elapsedMs>=8000) mark('scene_wait','elapsedMs',8000);
  if (event==='combat' && d.confirmMs>=250) mark('combat_delay','confirmMs',250);
  if (event==='window' && !d.hidden && d.frames>0) {
    if (d.worstGapMs>=250) mark('frame_stall','worstGapMs',250);
    if (d.fallbackFrames>=15) mark('refresh_stall','fallbackFrames',15);
    if (d.rttMs>=300) mark('link_delay','rttMs',300);
    if (d.bufferedBytes>=32768) mark('send_backlog','bufferedBytes',32768);
  }
  return hits;
}

function merge(c,hits) {
  for (const hit of hits) if (!c.signals.some(x=>x.code===hit.code)) c.signals.push(hit);
}

function create(row,history,hits) {
  const recent=history.filter(e=>e.seq<row.seq && row.upMs-e.upMs<=BEFORE);
  return {run:row.run,triggerSeq:row.seq,triggerUtcMs:row.utcMs,complete:false,restored:false,
    beforeTruncated:row.upMs<BEFORE || recent.length>48 ||
      !recent.length || row.upMs-recent[0].upMs<BEFORE-5000,
    afterTruncated:false,repeats:0,signals:hits,events:[...recent.slice(-48),row]};
}

// Reconstruct from sanitized events. Never copy stored findings or labels.
export function restore(raw,clean) {
  const events=clean(raw?.events);
  const at=events.findIndex(r=>r.seq===raw?.triggerSeq);
  if (at<0) return null;
  const trigger=events[at],hits=detect(trigger);
  if (!hits.length || events.length>81 || events.some((r,i)=>r.run!==trigger.run ||
      (i>0 && (r.seq<=events[i-1].seq || r.upMs<events[i-1].upMs)))) return null;
  const c=create(trigger,events.slice(0,at),hits);
  c.restored=true;
  c.beforeTruncated ||= raw.beforeTruncated===true;
  c.afterTruncated=raw.afterTruncated===true;
  for (const e of events.slice(at+1)) {
    if (e.upMs-trigger.upMs>AFTER+5000) return null;
    c.events.push(e);
    const next=detect(e);
    if (next.length) {merge(c,next);c.repeats++}
  }
  c.complete=c.events.at(-1).upMs-trigger.upMs>=AFTER && !c.afterTruncated;
  return c;
}

const labels=new Map(Object.entries({
  context_lost:'图形上下文丢失', rejection:'异步任务异常', error:'运行异常',
  disconnect:'连接中断', scene_wait:'加载等待', combat_delay:'战斗确认延迟',
  frame_stall:'画面停顿', refresh_stall:'刷新异常', link_delay:'网络延迟', send_backlog:'发送积压',
}));

export function incidentSummary(data) {
  const last=data.incidents[0];
  const signals=last?.signals.map(s=>labels.get(s.code)).filter(Boolean);
  const message=last?'最近记录到'+signals.join('、')+'。':'未触发自动诊断，已附近期运行记录。';
  const partial=last && !last.complete ?
    (last.restored || last.afterTruncated?'后续记录不完整。':'仍在采集，稍后可再次导出。'):'';
  const storage=data.loading?'上次记录仍在恢复。':
    data.storage==='memory'?'当前只保存在内存，关闭页面前请留存。':'';
  return message+partial+storage;
}

export class Incidents {
  constructor(host,clean) {
    this.list=[];
    this.lastHit=-Infinity;
    this.suppressed=this.errors=0;
    this.storage='memory';
    this.dirty=new Set();
    this.clean=clean;
    try {
      const req=host.indexedDB?.open('infinite-incidents-v1',1);
      if (!req) return;
      this.loading=true;
      req.onupgradeneeded=()=>req.result.createObjectStore('cases');
      req.onerror=req.onblocked=()=>{this.loading=false;this.errors++};
      req.onsuccess=()=>{
        try {
          const db=this.db=req.result;
          db.onversionchange=()=>{db.close();this.db=null;this.storage='memory'};
          const last=db.transaction('cases').objectStore('cases').openCursor(null,'prev');
          let n=0;
          last.onerror=()=>{this.loading=false;this.errors++};
          last.onsuccess=()=>{
            const cur=last.result;
            if (cur && n++<KEEP) {
              const c=restore(cur.value,this.clean);
              if (!c) this.errors++;
              else if (this.list.length<KEEP &&
                !this.list.some(x=>x.run===c.run && x.triggerSeq===c.triggerSeq)) this.list.push(c);
              cur.continue();
            } else {
              this.loading=false;
              this.storage='indexedDB';
              this.persist();
            }
          };
        } catch {this.errors++;this.loading=false}
      };
    } catch {this.errors++;this.loading=false}
  }

  record(row,history) {
    const hits=detect(row);
    const last=this.list[0];
    const quiet=row.upMs-this.lastHit;
    if (hits.length) this.lastHit=row.upMs;
    if (last && !last.restored) {
      const trigger=last.events.find(e=>e.seq===last.triggerSeq);
      const age=row.upMs-trigger.upMs;
      if (!last.complete && !last.ended) {
        if (age<=AFTER+5000) {
          if (last.events.length<81) last.events.push(row);
          else last.afterTruncated=true;
          if (hits.length) {last.repeats++;merge(last,hits)}
          last.ended=age>=AFTER;
          last.complete=last.ended && !last.afterTruncated;
          this.dirty.add(last);
          if (last.ended || row.event==='window' || row.event==='pagehide' || row.event==='hidden') this.persist();
          return;
        }
        last.afterTruncated=last.ended=true;
        this.dirty.add(last);
        this.persist();
      }
      if (hits.length && quiet<COOLDOWN && hits.every(h=>last.signals.some(x=>x.code===h.code))) {
        this.suppressed++;
        return;
      }
    }
    if (!hits.length) return;
    const c=create(row,history,hits);
    this.list.unshift(c);
    while (this.list.length>KEEP) this.dirty.delete(this.list.pop());
    this.dirty.add(c);
    this.persist();
  }

  persist() {
    if (!this.db || this.loading || this.pending || !this.dirty.size) return;
    const batch=[...this.dirty];
    try {
      const tx=this.db.transaction('cases','readwrite');
      const store=tx.objectStore('cases');
      this.pending=true;
      tx.onabort=()=>{this.pending=false;this.storage='memory';this.errors++;
        for (const c of batch) if (this.list.includes(c)) this.dirty.add(c)};
      tx.oncomplete=()=>{this.pending=false;this.storage='indexedDB';this.persist()};
      for (const c of batch) {store.put(c,[c.run,c.triggerSeq]);this.dirty.delete(c)}
      const keys=store.openKeyCursor(null,'prev');
      let count=0;
      keys.onsuccess=()=>{
        const c=keys.result;
        if (!c) return;
        if (++count>KEEP) store.delete(c.key);
        c.continue();
      };
    } catch {this.pending=false;this.errors++;this.storage='memory'}
  }

  bundle(log) {
    return {schema:1,type:'infinite-incident',side:'web',engine:'0.2.0-dev.1',
      exportUtcMs:Date.now(),beforeMs:BEFORE,afterMs:AFTER,storage:this.storage,
      loading:!!this.loading,incidentErrors:this.errors,skipped:log.skipped,evicted:log.evicted,
      suppressed:this.suppressed,lastSeq:log.seq,incidents:this.list,
      recent:this.list.length?undefined:log.events.slice(-48)};
  }
}
