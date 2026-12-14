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

function filterEffects(view,options,now,stats,warnings) {
  const overlay=options.worldOverlay;
  const main=options.vfx ?? [], extra=overlay?.vfx ?? [];
  if (!main.length && !extra.length) return options;
  const list=main.length ? (extra.length ? [...main,...extra] : main) : extra;
  const {width,height,effectiveZoom:zoom,qualityLevel:level}=view;
  const area=width*height;
  const maxCount=clamp(Math.floor(area/[16000,24000,36000][level]),8,[48,32,20][level]);
  const maxParticles=[128,72,36][level];
  const pixelBudget=area*[0.75,0.48,0.28][level];
  let pixels=pixelBudget, particles=maxParticles, count=0;
  const groups=new Set(), pending=[], keep=new Array(list.length);
  for (let i=0;i<list.length;i++) {
    const v=list[i];
    if (!v || !Number.isFinite(v.x) || !Number.isFinite(v.y)) continue;
    const circles=v.circles?.length ?? 0;
    stats.input++;
    stats.particlesIn+=circles;
    const known=presetRadius.has(v.kind);
    // Unknown application effects may be warnings. Only declared cosmetics
    // and identified remote presets qualify for detail reduction.
    if (essential(v,options.owner,overlay?.selectedTargetId,options.criticalActors) ||
        (!v.cosmetic && (!known || source(v)==null || v.layer==='ground' || v.clip ||
          v.frame || v.kind==='fireball' || v.kind==='soul-arrow'))) {
      keep[i]=v;
      stats.protected++;
      continue;
    }
    if (v.startedAt != null && v.durationMs != null && now-v.startedAt > v.durationMs) continue;
    const p=view.screenPoint(v.x,v.y);
    const frame=v.frame;
    const radius=v.radiusPx ?? (frame ? Math.max(frame.drawW ?? frame.w,frame.drawH ?? frame.h)/2 :
      presetRadius.get(v.kind) ?? 32);
    const r=Math.max(2, radius*Math.abs(v.scale ?? 1)*zoom);
    if (warnings.some(a=>p.x>=a.left && p.x<=a.right && p.y>=a.top && p.y<=a.bottom)) continue;
    if (p.x+r<0 || p.y+r<0 || p.x-r>width || p.y-r>height) continue;
    const distance=Math.abs(p.x-width/2)+Math.abs(p.y-height/2);
    pending.push({v,i,r,circles,rank:Math.floor(distance/128)});
  }
  const dense=pending.length>maxCount || stats.particlesIn>maxParticles || (level>0 && pending.length>8);
  if (dense) pending.sort((a,b)=>a.rank-b.rank || a.i-b.i);
  for (const {v,i,r,circles} of pending) {
    const span=clamp(r/zoom,36,96);
    const key=v.mergeKey ?? v.clip ?? v.kind;
    let group;
    if (dense && (typeof key==='string' || typeof key==='number')) {
      // World-space cells keep duplicates stable during camera motion.
      group=[v.layer ?? 'overhead',key,Math.floor(v.x/span),Math.floor(v.y/span)].join('/');
      if (groups.has(group)) {stats.merged++;continue;}
    }
    const n=Math.min(circles,particles,dense ? [8,5,3][level] : circles);
    if (circles && n===0 && !v.frame && !v.clip) continue;
    let cost=4*r*r;
    for (let j=0;j<n;j++) {
      const c=v.circles[Math.floor(j*circles/n)];
      cost+=(2*Math.max(1,c.radius ?? 2)*zoom)**2;
    }
    if (count>=maxCount || !Number.isFinite(cost) || cost>pixels) continue;
    if (group) groups.add(group);
    pixels-=cost;
    count++;
    particles-=n;
    if (n===circles) keep[i]=v;
    else {
      const sampled=[];
      for (let j=0;j<n;j++) sampled.push(v.circles[Math.floor(j*circles/n)]);
      keep[i]={...v,circles:sampled};
    }
  }
  // Selection is priority ordered, submission remains in original layer order.
  const a=[], b=[];
  for (let i=0;i<keep.length;i++) {
    if (!keep[i]) continue;
    (i<main.length?a:b).push(keep[i]);
    stats.particlesOut+=keep[i].circles?.length ?? 0;
    stats.kept++;
  }
  stats.optionalPixels=Math.round(pixelBudget-pixels);
  return {...options,vfx:a,worldOverlay:overlay ? {...overlay,vfx:b} : overlay};
}

function arrange(view,options,position,stats,warnings) {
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
  const feet=view.ground ? new Map((options.remotes ?? []).map(a=>[a.id,a])) : null;
  feet?.set(owner,position);
  const entries=[],outBars=[],outLabels=[];
  let names=0,texts=0;
  function add(item,bar) {
    const id=item.entityId;
    const self=matches(id,owner),target=matches(id,selected);
    const named=item.kind==='actor' || item.kind==='owner-vital';
    if (!bar && !named && !floating.has(item.kind)) { outLabels.push(item);return; }
    const foot=feet?.get(id);
    const p=foot ? view.screenPoint(foot.x,foot.y) : view.screenPoint(item.x,item.y);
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
      if (!actor || view.screenPoint(actor.x,actor.y).y<0) return;
    }
    const order=bar ? 0 : named ? 1 : 2;
    const rank=protectedItem ? order : bar ? (item.ratio<=0.25 || item.shieldRatio>0 ? 3 : 4) :
      item.kind==='control' ? 5 : named ? 7 : 6;
    const distance=Math.abs(p.x-width/2)+Math.abs(p.y-height/2);
    entries.push({item,bar,named,p,protectedItem,rank,bucket:Math.floor(distance/96)});
  }
  for (const bar of bars) add(bar,true);
  for (const label of labels) add(label,false);
  entries.sort((a,b)=>a.rank-b.rank || a.bucket-b.bucket);
  const occupied=[],priority=[];
  let reserved=false;
  for (const {item,bar,named,p,protectedItem} of entries) {
    if (!protectedItem && !reserved) {
      occupied.push(...warnings);
      reserved=true;
    }
    if (!protectedItem && (bar ? outBars.length>=barLimit : named ? names>=nameLimit : texts>=textLimit)) continue;
    const scale=item.scale ?? 1;
    let w=(item.widthPx ?? 42)+4, h=(item.heightPx ?? 4)+5;
    if (!bar) {
      const lines=String(item.text ?? '').split('\n');
      let longest=0;
      for (const line of lines) {
        let size=0;
        for (const ch of line) size+=ch.charCodeAt(0)<128 ? 8 : 13;
        longest=Math.max(size,longest);
      }
      w=(Math.min(240,longest+8))*scale+3;
      h=18*scale+14*(lines.length-1)+2;
    }
    const x=clamp(p.x,Math.min(w/2,width/2),Math.max(width-w/2,width/2));
    const y0=p.y+(bar?h/2-2:0);
    let rect;
    const tries=protectedItem ? 9 : bar ? 1 : 2;
    const origin=clamp(y0,h/2,Math.max(h/2,height-h/2));
    for (let step=0;step<tries;step++) {
      const dy=step<5 ? -step*h : (step-4)*h;
      const y=clamp(origin+dy,h/2,Math.max(h/2,height-h/2));
      const candidate={left:x-w/2,right:x+w/2,top:y-h/2,bottom:y+h/2,y};
      let clash=false;
      for (const prev of occupied) {
        if (candidate.left<prev.right && candidate.right>prev.left &&
            candidate.top<prev.bottom && candidate.bottom>prev.top) {clash=true;break;}
      }
      if (!clash) {rect=candidate;break;}
      if (protectedItem && !step) rect=candidate;
    }
    // Critical values remain visible even if there is no free lane.
    if (!rect) continue;
    occupied.push(rect);
    const y=rect.y-(bar?h/2-2:0);
    const placed={...item,screenX:x,screenY:y};
    if (!view.ground) {
      placed.x=item.x+(x-p.x)/zoom;
      placed.y=item.y+(y-p.y)/zoom;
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

export function combatDisplay(view,options,position,now) {
  const overlay=options.worldOverlay;
  if (view.scene.combatBudget===false || !(options.vfx?.length || overlay?.vfx?.length ||
      overlay?.labels?.length || overlay?.bars?.length)) {
    view.combatStats=null;
    return options;
  }
  const stats=view.combatStats={input:0,kept:0,protected:0,merged:0,optionalPixels:0,
    particlesIn:0,particlesOut:0,barsIn:0,barsOut:0,labelsIn:0,labelsOut:0};
  const warnings=warningAreas(view,options,now);
  const effects=filterEffects(view,options,now,stats,warnings);
  return arrange(view,effects,position,stats,warnings);
}
