// Opt-in bounded diagnostics. Histograms cover the whole configured window;
// they are CPU/draw-submission observations, never GPU or display-scanout times.
// Fine 25us linear bins in [0..40ms] eliminate 60Hz VSync quantization false positives
// (16.667ms -> 16.675ms <= 16.7ms budget, instead of coarse 2% log bin 16.78ms).
const LINEAR_MAX_MS=40,LINEAR_STEP=.025,LINEAR_BINS=1600,TAIL_STEP=Math.log(1.025),BINS=2048;
export class Histogram{
 constructor(){this.bins=new Uint32Array(BINS);this.count=0;this.sum=0;this.max=0;}
 add(value){if(!Number.isFinite(value)||value<0)throw Error('Invalid measurement');const index=value===0?0:value<=LINEAR_MAX_MS?Math.min(LINEAR_BINS,Math.ceil(value/LINEAR_STEP)):Math.min(BINS-1,LINEAR_BINS+Math.ceil(Math.log(value/LINEAR_MAX_MS)/TAIL_STEP));this.bins[index]++;this.count++;this.sum+=value;this.max=Math.max(this.max,value);}
 summary(){const upper=i=>i===0?0:i<=LINEAR_BINS?Math.min(this.max,i*LINEAR_STEP):i===BINS-1?this.max:Math.min(this.max,LINEAR_MAX_MS*Math.exp((i-LINEAR_BINS)*TAIL_STEP));const percentile=p=>{let seen=0,rank=Math.ceil(this.count*p);for(let i=0;i<BINS;i++){seen+=this.bins[i];if(seen>=rank)return upper(i);}return this.max;};return{count:this.count,mean:this.count?this.sum/this.count:null,p50Upper:this.count?percentile(.5):null,p95Upper:this.count?percentile(.95):null,p99Upper:this.count?percentile(.99):null,p999Upper:this.count?percentile(.999):null,max:this.max};}
}
const METRICS=new Set(['frameGapMs','resumeGapMs','sampleMs','remotesMs','renderMs','pageMs','cpuMs','decodeMs','textureUploadMs','resourceLoadMs','geometryUploadMs','longTaskMs','localMotionSubmitMs','authorityReceiptMs','authoritySubmitMs','telemetryMs','drawCalls','visibleActors','visibleProjectiles']);
const COUNTERS=new Set(['frames','packets','receivedBytes','sentBytes','resourceLoads','resourceBytes','textureUploads','textureUploadBytes','geometryUploads','geometryUploadBytes','longTasks','commands','rejected','superseded','interrupted','noMotion','expired','pendingOverflow','traceOverflow','errors']);
const PEAKS=new Set(['wasmBytes','jsHeapBytes','textureBytes','queuedResources','pendingInputs']);
const LIMITS={frameGapMs:[16.7,33.3],sampleMs:[3],remotesMs:[3],decodeMs:[3]};
const bucket=()=>({metrics:{},counters:{},peaks:{},budgets:{}});
export class PerformanceWindow{
 constructor({warmupMs=60000,durationMs=600000,clock=()=>performance.now(),hidden=false}={}){
  if(!Number.isFinite(warmupMs)||warmupMs<0||warmupMs>60000||!Number.isFinite(durationMs)||durationMs<1000||durationMs>600000)throw Error('Measurement duration');
  this.clock=clock;this.warmupMs=warmupMs;this.durationMs=durationMs;this.startAt=null;this.buckets={startup:bucket(),warmup:bucket(),measurement:bucket()};this.pending=new Map();this.traces=[];this.visibility={hidden,since:clock()};this.capabilities={longTasks:false,jsHeap:false,gpuTiming:false};this.observer=null;
 }
 start(at=this.clock()) {if(this.startAt!==null||!Number.isFinite(at)||at<this.clock()-1000)throw Error('Measurement already started or invalid clock');this.startAt=at;return this.startAt;}
 phase(at=this.clock()){if(this.startAt===null||at<this.startAt)return'startup';if(at<this.startAt+this.warmupMs)return'warmup';if(at<this.startAt+this.warmupMs+this.durationMs)return'measurement';return'done';}
 record(name,value,at=this.clock()){if(!METRICS.has(name))throw Error('Unknown metric');const b=this.buckets[this.phase(at)];if(b){(b.metrics[name]??=new Histogram()).add(value);for(const limit of LIMITS[name]??[]){const k=name+':'+limit,row=b.budgets[k]??={limit,count:0,exceeded:0};row.count++;if(value>limit+1e-6)row.exceeded++;}}}
 count(name,value=1,at=this.clock()){if(!COUNTERS.has(name)||!Number.isSafeInteger(value)||value<0)throw Error('Invalid counter');const b=this.buckets[this.phase(at)];if(b)b.counters[name]=(b.counters[name]??0)+value;}
 peak(name,value,at=this.clock()){if(!PEAKS.has(name))throw Error('Unknown peak');if(!Number.isFinite(value)||value<0)return;const b=this.buckets[this.phase(at)];if(b)b.peaks[name]=Math.max(b.peaks[name]??0,value);}
 visibilityChanged(hidden,at=this.clock()){
  if(this.visibility.hidden===hidden)return;
  // Aggregated closed hidden intervals keep memory independent of tab changes.
  if(this.visibility.hidden)this.addHidden(this.visibility.since,at);
  this.visibility.hidden=hidden;this.visibility.since=at;
 }
 addHidden(from,to){for(const p of ['warmup','measurement']){const bounds=this.bounds(p);if(bounds){const duration=Math.max(0,Math.min(to,bounds[1])-Math.max(from,bounds[0]));this.buckets[p].hiddenMs=(this.buckets[p].hiddenMs??0)+duration;}}}
 bounds(phase){if(this.startAt===null||!['warmup','measurement'].includes(phase))return null;const mid=this.startAt+this.warmupMs;return phase==='warmup'?[this.startAt,mid]:[mid,mid+this.durationMs];}
 observeLongTask(start,duration){for(const p of ['warmup','measurement']){const bounds=this.bounds(p);if(!bounds)continue;const overlap=Math.max(0,Math.min(start+duration,bounds[1])-Math.max(start,bounds[0]));if(overlap){this.count('longTasks',1,Math.max(start,bounds[0]));this.record('longTaskMs',overlap,Math.max(start,bounds[0]));}}}
 upload({type,durationMs,bytes},at=this.clock()) {const names={texture:['textureUploadMs','textureUploads','textureUploadBytes'],geometry:['geometryUploadMs','geometryUploads','geometryUploadBytes'],resource:['resourceLoadMs','resourceLoads','resourceBytes']}[type];if(!names)throw Error('Upload kind');this.record(names[0],durationMs,at);this.count(names[1],1,at);this.count(names[2],bytes,at);}
 observeBrowser(){if(typeof PerformanceObserver==='undefined'||!PerformanceObserver.supportedEntryTypes?.includes('longtask'))return;this.capabilities.longTasks=true;this.observer=new PerformanceObserver(list=>{for(const e of list.getEntries())this.observeLongTask(e.startTime,e.duration);});this.observer.observe({type:'longtask',buffered:true});}
 command(connection,sequence,kind,sample,at=this.clock(),source='ui'){
  this.count('commands',1,at);if(kind>=5){for(const p of this.pending.values())if(p.connection===connection&&p.local===null){this.count('interrupted',1,p.sent);this.finish(p,'later-battle-command-before-motion',at);}}if(![0,1,2,4].includes(kind)||!['warmup','measurement'].includes(this.phase(at)))return;
  if(this.pending.size>=256){this.count('pendingOverflow',1,at);return;}
  const key=connection+':'+sequence;this.pending.set(key,{key,connection,sequence:String(sequence),kind,source,sent:at,phase:this.phase(at),origin:sample?.presentation??null,stationary:Boolean(sample&&!sample.motion.moving&&[0,3,4,6].includes(sample.phase)),receipt:null,local:null,authority:null});
 }
 receipt(connection,received,at=this.clock()){for(const p of this.pending.values())if(p.connection===connection&&p.receipt===null&&BigInt(p.sequence)<=received)p.receipt=at;}
 rejected(connection,sequence,at=this.clock()){const key=connection+':'+sequence,p=this.pending.get(key);if(p){this.count('rejected',1,p.sent);this.finish(p,'rejected',at);}}
 finish(p,status,at){this.pending.delete(p.key);if(this.traces.length<4096)this.traces.push({...p,status,finished:at});else this.count('traceOverflow',1,p.sent);}
 frame({at=this.clock(),gap,continuous,sample,connection,costs,drawCalls,visibleActors,visibleProjectiles,wasmBytes,textureBytes,queuedResources}){
  const started=this.clock(),phase=this.phase(at);if(phase==='done')return;
  this.count('frames',1,at);if(this.phase(at-gap)===phase)this.record(continuous?'frameGapMs':'resumeGapMs',gap,at);
  for(const [name,value]of Object.entries(costs))this.record(name,value,at);
  for(const [name,value]of Object.entries({drawCalls,visibleActors,visibleProjectiles}))if(value!==undefined)this.record(name,value,at);
  for(const [name,value]of Object.entries({wasmBytes,textureBytes,queuedResources,pendingInputs:sample.pending}))this.peak(name,value,at);
  for(const p of this.pending.values()){
   if(p.connection!==connection||at-p.sent>10000){this.count('expired',1,p.sent);this.finish(p,'expired-or-reconnected',at);continue;}
   if(sample.intent===BigInt(p.sequence)){
    if(p.stationary&&p.kind!==0&&p.local===null&&sample.motion.moving&&p.origin&&(sample.presentation.x!==p.origin.x||sample.presentation.y!==p.origin.y)){p.local=at;this.record('localMotionSubmitMs',at-p.sent,p.sent);}
    // No pending input means Sample.intent is the authoritative intent rather
    // than the newest predicted command. Receipt alone does not prove acceptance.
    if(sample.pending===0&&p.receipt!==null&&p.authority===null){p.authority=at;this.record('authorityReceiptMs',p.receipt-p.sent,p.sent);this.record('authoritySubmitMs',at-p.sent,p.sent);}
    if(p.authority!==null&&(!p.stationary||p.kind===0||p.local!==null))this.finish(p,'confirmed',at);
    else if(p.authority!==null&&[3,4,5,6].includes(sample.authorityPhase)){this.count('noMotion',1,p.sent);this.finish(p,'terminal-without-motion',at);}
   }else if(sample.pending===0&&sample.intent>BigInt(p.sequence)){this.count('superseded',1,p.sent);this.finish(p,'superseded-before-confirming-draw',at);}
  }
  this.record('telemetryMs',Math.max(0,this.clock()-started),at);
 }
 snapshot(at=this.clock()){
  const buckets=Object.fromEntries(Object.entries(this.buckets).map(([name,b])=>{const bounds=this.bounds(name);const open=this.visibility.hidden&&bounds?Math.max(0,Math.min(at,bounds[1])-Math.max(this.visibility.since,bounds[0])):0;return[name,{...b,metrics:Object.fromEntries(Object.entries(b.metrics).map(([k,h])=>[k,h.summary()])),hiddenMs:(b.hiddenMs??0)+open}]}));
  return{version:1,phase:this.phase(at),startAt:this.startAt,warmupMs:this.warmupMs,durationMs:this.durationMs,observedAt:at,capabilities:{...this.capabilities},buckets,pending:[...this.pending.values()],traces:this.traces.slice(),histogramBytes:Object.values(this.buckets).reduce((n,b)=>n+Object.keys(b.metrics).length*BINS*4,0),scope:'Whole configured window; histogram percentile upper bounds (2% logarithmic buckets), exact mean/max. CPU submission only, not GPU completion/scanout. Local-motion latency uses stationary-start movement probes. Authority latency requires matching intent with no pending input; superseded/rejected/unresolved commands reported separately. JS heap and GPU availability explicit.'};
 }
 dispose(){if(this.observer){for(const e of this.observer.takeRecords())this.observeLongTask(e.startTime,e.duration);this.observer.disconnect();}}
}
