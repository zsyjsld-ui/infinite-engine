// A presentation-only pass. It never edits the event stream, targeting,
// flight list or the caller's source arrays. Coordinates here are CSS pixels.
const floating = new Set(['damage','healing','control','shield']);
const presetRadius = new Map([
  ['ice-wave',82],['medusa-petrify',42],['star-heal',36],['firework-burst',114],
  ['butterfly',16],['fireball',16],['soul-arrow',16],
]);
const clamp = (n,min,max) => Math.max(min,Math.min(n,max));
const matches = (id,other) => id != null && id === other;
const source = v => v.sourceId ?? v.actorId ?? v.ownerId ?? v.entityId;

// Only private, numeric work buffers survive a frame. Output objects can be
// retained by a 3D adapter. An unusually large burst uses temporary storage.
const scratchByView=new WeakMap();
const retainedLimit=2048;
class CombatScratch {
  constructor(capacity) {
    this.capacity=capacity;
    this.point={x:0,y:0};
    this.x=new Float64Array(capacity);
    this.y=new Float64Array(capacity);
    this.kept=new Int32Array(capacity);
    this.rank=new Uint8Array(capacity);
    this.distance=new Float64Array(capacity);
    this.indices=new Uint32Array(capacity);
    this.sorted=new Uint32Array(capacity);
    this.offsets=new Uint32Array(1024);
    this.rects=new Float64Array((capacity+32)*4);
    this.reset();
  }

  reset() {
    this.length=0;
    this.stride=1;
    this.maxRank=0;
    this.used=0;
  }

  add(index,rank,distance) {
    this.indices[this.length++]=index;
    this.rank[index]=rank;
    this.distance[index]=distance;
    this.stride=Math.max(this.stride,distance+1);
    this.maxRank=Math.max(this.maxRank,rank);
  }

  // Stable counting sort by importance then distance band. Keep ties in
  // input order. Extreme projections must never dictate a large allocation.
  order() {
    const {indices,sorted,rank,distance,length,stride,offsets}=this;
    const range=stride*(this.maxRank+1);
    if (!(range<=offsets.length)) {
      return indices.subarray(0,length).sort((a,b)=>rank[a]-rank[b] || distance[a]-distance[b]);
    }
    offsets.fill(0,0,range);
    for (let j=0;j<length;j++) {
      const i=indices[j];
      offsets[rank[i]*stride+distance[i]]++;
    }
    let cursor=0;
    for (let j=0;j<range;j++) {
      const n=offsets[j];
      offsets[j]=cursor;
      cursor+=n;
    }
    for (let j=0;j<length;j++) {
      const i=indices[j];
      sorted[offsets[rank[i]*stride+distance[i]]++]=i;
    }
    return sorted;
  }

  occupy(left,right,top,bottom) {
    const i=this.used;
    this.rects[i]=left;
    this.rects[i+1]=right;
    this.rects[i+2]=top;
    this.rects[i+3]=bottom;
    this.used+=4;
  }

  overlaps(left,right,top,bottom) {
    const r=this.rects;
    for (let i=0;i<this.used;i+=4) {
      if (left<r[i+1] && right>r[i] && top<r[i+3] && bottom>r[i+2]) return true;
    }
    return false;
  }
}

function scratchFor(view,capacity) {
  if (capacity>retainedLimit) return new CombatScratch(capacity);
  let scratch=scratchByView.get(view);
  if (!scratch || scratch.capacity<capacity) {
    let size=32;
    while (size<capacity) size*=2;
    scratch=new CombatScratch(size);
    scratchByView.set(view,scratch);
  }
  scratch.reset();
  return scratch;
}

function essential(v,owner,selected,focus) {
  const id=source(v);
  return v.critical || v.danger || v.telegraph || v.cosmetic === false ||
    matches(id,owner) || matches(v.targetId,owner) || matches(id,selected) ||
    (id != null && focus?.has(id));
}

// Reserve space around actual blasts and explicit warnings. Do not let a
// burst of alerts turn collision testing into an unbounded pairwise scan.
function warningAreas(view,options,now) {
  const areas=[];
  function reserve(v,r) {
    if (!(r>0) || !Number.isFinite(r)) return;
    const p=view.screenPoint(v.x,v.y);
    const m=view.ground?.matrix;
    const rx=r*(m ? Math.hypot(m.a,m.c) : view.effectiveZoom);
    const ry=r*(m ? Math.hypot(m.b,m.d) : view.effectiveZoom);
    if (p.x+rx<0 || p.x-rx>view.width || p.y+ry<0 || p.y-ry>view.height) return;
    areas.push({left:p.x-rx,right:p.x+rx,top:p.y-ry,bottom:p.y+ry});
  }
  for (const f of options.worldOverlay?.flights ?? []) {
    if (areas.length>=32) return areas;
    if (f.blast) reserve(f,f.radius);
  }
  for (const list of [options.vfx,options.worldOverlay?.vfx]) {
    for (const v of list ?? []) {
      if (areas.length>=32) return areas;
      if (!v?.danger && !v?.telegraph) continue;
      if (v.durationMs!=null && now-v.startedAt>v.durationMs) continue;
      reserve(v,v.radius ?? (v.radiusPx ?? presetRadius.get(v.kind) ?? 24)*Math.abs(v.scale ?? 1));
    }
  }
  return areas;
}

// Hosts can describe deterministic particles without allocating a list for
// every candidate. Existing concrete arrays always take precedence.
function circleCount(v,sample) {
  if (v.circles!=null) return v.circles.length;
  if (!sample || v.circleCount==null) return 0;
  if (!Number.isInteger(v.circleCount) || v.circleCount<0 || v.circleCount>4096)
    throw RangeError('Expected 0 to 4096 procedural circles per effect');
  return v.circleCount;
}

function sampleCircles(v,sample,count,n) {
  const circles=[];
  for (let j=0;j<n;j++) circles.push(sample(v,Math.floor(j*count/n)));
  return circles;
}

function fullEffects(options) {
  const sample=options.sampleCircle;
  if (!sample) return options;
  const expand=list=>list?.map(v=>{
    const count=v && !v.circles && circleCount(v,sample);
    return count ? {...v,circles:sampleCircles(v,sample,count,count)} : v;
  });
  const overlay=options.worldOverlay;
  return {...options,vfx:expand(options.vfx),
    worldOverlay:overlay ? {...overlay,vfx:expand(overlay.vfx)} : overlay};
}

function filterEffects(view,options,now,stats,warnings) {
  const overlay=options.worldOverlay;
  const main=options.vfx ?? [], extra=overlay?.vfx ?? [];
  if (!main.length && !extra.length) return options;
  const total=main.length+extra.length;
  const sample=options.sampleCircle;
  let generated;
  const work=scratchFor(view,total);
  const {width,height,effectiveZoom:zoom,qualityLevel:level}=view;
  const area=width*height;
  const maxCount=clamp(Math.floor(area/[16000,24000,36000][level]),8,[48,32,20][level]);
  const maxParticles=[128,72,36][level];
  const pixelBudget=area*[0.75,0.48,0.28][level];
  let pixels=pixelBudget, particles=maxParticles, count=0;
  const keep=work.kept;
  keep.fill(-1,0,total);
  for (let i=0;i<total;i++) {
    const v=i<main.length ? main[i] : extra[i-main.length];
    if (!v || !Number.isFinite(v.x) || !Number.isFinite(v.y)) continue;
    const circles=circleCount(v,sample);
    stats.input++;
    stats.particlesIn+=circles;
    const known=presetRadius.has(v.kind);
    // Unknown application effects may be warnings. Only declared cosmetics
    // and identified remote presets qualify for detail reduction.
    if (essential(v,options.owner,overlay?.selectedTargetId,options.criticalActors) ||
        (!v.cosmetic && (!known || source(v)==null || v.layer==='ground' || v.clip ||
          v.frame || v.kind==='fireball' || v.kind==='soul-arrow'))) {
      keep[i]=circles;
      stats.protected++;
      continue;
    }
    if (v.startedAt != null && v.durationMs != null && now-v.startedAt > v.durationMs) continue;
    const p=view.screenPoint(v.x,v.y,0,work.point);
    const frame=v.frame;
    const radius=v.radiusPx ?? (frame ? Math.max(frame.drawW ?? frame.w,frame.drawH ?? frame.h)/2 :
      presetRadius.get(v.kind) ?? 32);
    const r=Math.max(2, radius*Math.abs(v.scale ?? 1)*zoom);
    let covered=false;
    for (let j=0;j<warnings.length;j++) {
      const a=warnings[j];
      if (p.x>=a.left && p.x<=a.right && p.y>=a.top && p.y<=a.bottom) {covered=true;break;}
    }
    if (covered) continue;
    if (p.x+r<0 || p.y+r<0 || p.x-r>width || p.y-r>height) continue;
    const distance=Math.abs(p.x-width/2)+Math.abs(p.y-height/2);
    work.x[i]=r;
    work.add(i,0,Math.floor(distance/128));
  }
  const dense=work.length>maxCount || stats.particlesIn>maxParticles || (level>0 && work.length>8);
  const order=dense ? work.order() : work.indices;
  // At most 48 accepted decorations. Compare numeric cells before their
  // kind and layer, without assembling a string key for every candidate.
  const accepted=work.sorted===order ? work.indices : work.sorted;
  let groups=0;
  for (let k=0;k<work.length;k++) {
    const i=order[k];
    const v=i<main.length ? main[i] : extra[i-main.length];
    const r=work.x[i], circles=circleCount(v,sample);
    const span=clamp(r/zoom,36,96);
    const key=v.mergeKey ?? v.clip ?? v.kind;
    const grouped=dense && (typeof key==='string' || typeof key==='number');
    if (grouped) {
      const gx=Math.floor(v.x/span), gy=Math.floor(v.y/span);
      let duplicate=false;
      for (let j=0;j<groups;j++) {
        const a=accepted[j];
        if (work.x[a]!==gx || work.y[a]!==gy) continue;
        const other=a<main.length ? main[a] : extra[a-main.length];
        if ((v.layer ?? 'overhead')===(other.layer ?? 'overhead') &&
            String(key)===String(other.mergeKey ?? other.clip ?? other.kind)) {
          duplicate=true;
          break;
        }
      }
      if (duplicate) { stats.merged++;continue; }
      work.x[i]=gx;
      work.y[i]=gy;
    }
    if (count>=maxCount) continue;
    const n=Math.min(circles,particles,dense ? [8,5,3][level] : circles);
    if (circles && n===0 && !v.frame && !v.clip) continue;
    let cost=4*r*r;
    if (cost>pixels) continue;
    // Resolve only after projection, grouping and count limits. Save the
    // exact samples used for pixel accounting until ordered submission.
    const resolved=n && !v.circles ? sampleCircles(v,sample,circles,n) : null;
    for (let j=0;j<n;j++) {
      const c=resolved ? resolved[j] : v.circles[Math.floor(j*circles/n)];
      cost+=(2*Math.max(1,c.radius ?? 2)*zoom)**2;
    }
    if (!Number.isFinite(cost) || cost>pixels) continue;
    if (resolved) (generated ??= [])[i]=resolved;
    if (grouped) accepted[groups++]=i;
    pixels-=cost;
    count++;
    particles-=n;
    keep[i]=n;
  }
  // Selection is priority ordered, submission remains in original layer order.
  const a=[], b=[];
  for (let i=0;i<total;i++) {
    const n=keep[i];
    if (n<0) continue;
    const v=i<main.length ? main[i] : extra[i-main.length];
    const circles=circleCount(v,sample);
    const output=i<main.length ? a : b;
    if (circles && !v.circles) {
      output.push({...v,circles:generated?.[i] ?? sampleCircles(v,sample,circles,n)});
    } else if (n===circles) output.push(v);
    else {
      const sampled=[];
      for (let j=0;j<n;j++) sampled.push(v.circles[Math.floor(j*circles/n)]);
      output.push({...v,circles:sampled});
    }
    stats.particlesOut+=n;
    stats.kept++;
  }
  stats.optionalPixels=Math.round(pixelBudget-pixels);
  return {...options,vfx:a,worldOverlay:overlay ? {...overlay,vfx:b} : overlay};
}

function arrange(view,options,position,stats,warnings,actorDetails) {
  const overlay=options.worldOverlay;
  if (!overlay) return options;
  const {bars=[],labels=[],selectedTargetId:selected}=overlay;
  if (!bars.length && !labels.length) return options;
  const {width,height,effectiveZoom:zoom,qualityLevel:level}=view;
  const {owner}=options;
  const density=width*height/[1,1.4,2][level];
  const barLimit=clamp(Math.floor(density/12000),10,[64,44,32][level]);
  const nameLimit=clamp(Math.floor(density/48000),3,[12,8,5][level]);
  const textLimit=clamp(Math.floor(density/30000),7,[24,16,10][level]);
  const work=scratchFor(view,bars.length+labels.length);
  const feet=view.ground && !actorDetails ? new Map() : null;
  if (feet) {
    for (const a of options.remotes ?? []) feet.set(a.id,a);
    feet.set(owner,position);
  }
  const outBars=[],outLabels=[];
  let names=0,texts=0;
  function add(item,bar,index) {
    const id=item.entityId;
    const self=matches(id,owner),target=matches(id,selected);
    const named=item.kind==='actor' || item.kind==='owner-vital';
    if (!bar && !named && !floating.has(item.kind)) { outLabels.push(item);return; }
    const detail=actorDetails?.get(id);
    const foot=detail?.point ?? feet?.get(id);
    const point=foot ?? item;
    const projected=view.ground && detail?.screen;
    const p=projected ? work.point : view.screenPoint(point.x,point.y,0,work.point);
    if (projected) {
      p.x=projected.x;
      p.y=projected.y;
    }
    if (foot) {
      p.x+=(item.x-foot.x)*zoom;
      p.y+=(item.y-foot.y)*zoom;
    }
    if (!Number.isFinite(p.x) || !Number.isFinite(p.y)) return;
    const protectedItem=self || target || item.critical || matches(item.sourceId,owner) ||
      (id!=null && options.criticalActors?.has(id));
    if (p.x < -100 || p.x > width+100 || p.y > height+44) return;
    if (p.y < -44) {
      // A visible actor's feedback can rise above the top edge at high zoom.
      if (!protectedItem) return;
      const actor=foot ?? (self ? position : options.remotes?.find(a=>a.id===id));
      if (!actor || (detail?.screen ?? view.screenPoint(actor.x,actor.y)).y<0) return;
    }
    const order=bar ? 0 : named ? 1 : 2;
    const rank=protectedItem ? order : bar ? (item.ratio<=0.25 || item.shieldRatio>0 ? 3 : 4) :
      item.kind==='control' ? 5 : named ? 7 : 6;
    const distance=Math.abs(p.x-width/2)+Math.abs(p.y-height/2);
    work.x[index]=p.x;
    work.y[index]=p.y;
    work.add(index,rank,Math.floor(distance/96));
  }
  for (let i=0;i<bars.length;i++) add(bars[i],true,i);
  for (let i=0;i<labels.length;i++) add(labels[i],false,bars.length+i);
  const order=work.order(),priority=[];
  let reserved=false;
  for (let k=0;k<work.length;k++) {
    const i=order[k], bar=i<bars.length, protectedItem=work.rank[i]<3;
    const item=bar ? bars[i] : labels[i-bars.length];
    const named=item.kind==='actor' || item.kind==='owner-vital';
    const px=work.x[i], py=work.y[i];
    if (!protectedItem && !reserved) {
      for (const a of warnings) work.occupy(a.left,a.right,a.top,a.bottom);
      reserved=true;
    }
    if (!protectedItem && (bar ? outBars.length>=barLimit : named ? names>=nameLimit : texts>=textLimit)) continue;
    const scale=item.scale ?? 1;
    let w=(item.widthPx ?? 42)+4, h=(item.heightPx ?? 4)+5;
    if (!bar) {
      const text=String(item.text ?? '');
      let longest=0,size=0,lines=1;
      for (let j=0;j<text.length;j++) {
        const ch=text.charCodeAt(j);
        if (ch===10) {
          longest=Math.max(longest,size);
          size=0;
          lines++;
        } else {
          size+=ch<128 ? 8 : 13;
          if (ch>=0xd800 && ch<=0xdbff && (text.charCodeAt(j+1)&0xfc00)===0xdc00) j++;
        }
      }
      w=Math.min(240,Math.max(longest,size)+8)*scale+3;
      h=18*scale+14*(lines-1)+2;
    }
    const x=clamp(px,Math.min(w/2,width/2),Math.max(width-w/2,width/2));
    const left=x-w/2,right=x+w/2;
    const y0=py+(bar?h/2-2:0);
    let center;
    const tries=protectedItem ? 9 : bar ? 1 : 2;
    const origin=clamp(y0,h/2,Math.max(h/2,height-h/2));
    for (let step=0;step<tries;step++) {
      const dy=step<5 ? -step*h : (step-4)*h;
      const y=clamp(origin+dy,h/2,Math.max(h/2,height-h/2));
      if (!work.overlaps(left,right,y-h/2,y+h/2)) {center=y;break;}
    }
    // Critical values remain visible even if there is no free lane.
    if (center===undefined) {
      if (!protectedItem) continue;
      center=origin;
    }
    work.occupy(left,right,center-h/2,center+h/2);
    const y=center-(bar?h/2-2:0);
    const placed={...item,screenX:x,screenY:y};
    if (!view.ground) {
      placed.x=item.x+(x-px)/zoom;
      placed.y=item.y+(y-py)/zoom;
    }
    if (bar) outBars.push(placed);
    else {
      (protectedItem?priority:outLabels).push(placed);
      if (named) names++;
      else texts++;
    }
  }
  outLabels.push(...priority);
  stats.barsIn=bars.length;
  stats.barsOut=outBars.length;
  stats.labelsIn=labels.length;
  stats.labelsOut=outLabels.length;
  return {...options,worldOverlay:{...overlay,bars:outBars,labels:outLabels}};
}

export function combatDisplay(view,options,position,now,actorDetails=null) {
  const overlay=options.worldOverlay;
  if (view.scene.combatBudget===false || !(options.vfx?.length || overlay?.vfx?.length ||
      overlay?.labels?.length || overlay?.bars?.length)) {
    view.combatStats=null;
    return fullEffects(options);
  }
  const stats=view.combatStats={input:0,kept:0,protected:0,merged:0,optionalPixels:0,
    particlesIn:0,particlesOut:0,barsIn:0,barsOut:0,labelsIn:0,labelsOut:0};
  const warnings=warningAreas(view,options,now);
  const effects=filterEffects(view,options,now,stats,warnings);
  return arrange(view,effects,position,stats,warnings,actorDetails);
}
