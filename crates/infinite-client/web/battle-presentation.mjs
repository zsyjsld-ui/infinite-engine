// Bounded presentation driven only by decoded authoritative vitals/events.
// Animation time never schedules damage or decides when an actor revives.
export class BattlePresentation {
  constructor(){this.reset();}
  reset(){this.actors=new Map();this.lastBatch=null;this.cancelledAt=-Infinity;}
  receive(state,events,now){
    const visible=new Set(state.vitals.map(v=>v.id));
    for(const id of this.actors.keys())if(!visible.has(id))this.actors.delete(id);
    for(const v of state.vitals){
      let a=this.actors.get(v.id);if(!a){a={dead:false,deadAt:now,windup:null,release:null,damage:null};this.actors.set(v.id,a);}
      const dead=v.health?.current===0;
      // A sampled target may lose HP without a matching individual public
      // hit. Report the net bar change separately, never as an attack.
      if (a.hp && v.health && !dead && a.hp.maximum===v.health.maximum &&
          v.health.current<a.hp.current && v.id!==state.owner.id &&
          a.hp.current-v.health.current>(a.reported??0)) {
        a.netLoss={at:now,amount:a.hp.current-v.health.current};
      }
      if (!a.hp || a.hp.current!==v.health?.current || a.hp.maximum!==v.health?.maximum) {
        a.reported=0;
        if (!v.health || !a.hp || v.health.current>=a.hp.current || a.hp.maximum!==v.health.maximum || dead) a.netLoss=null;
      }
      a.hp=v.health;
      if(dead!==a.dead){a.dead=dead;a.deadAt=now;a.release=null;a.damage=null;a.healing=null;a.ownDamage=null;a.ownHealing=null;}
      if(dead){a.windup=null;a.controlNotice=null;continue;}
      if(v.windup){if(a.windup?.key!==v.windup.startMs){a.windup={key:v.windup.startMs,target:v.windup.target,at:now,duration:Math.max(1,v.windup.hitMs-v.windup.startMs)};a.aim=v.windup.target;a.release=null;}}
      else a.windup=null;
    }
    const batches=new Map();
    for(const e of events){
      const a=this.actors.get(e.attacker),target=this.actors.get(e.target);
      if (target && (e.kind===3 || e.kind===5)) {
        if (target.netLoss?.at===now) target.netLoss=null;
        else if (e.b!==target.hp?.current) target.reported=(target.reported??0)+e.a;
      }
      if(e.kind===2){if(a&&(!a.windup||a.windup.key===e.a)){a.windup=null;a.release=null;}if(e.attacker===state.owner.id)this.cancelledAt=now;}
      if(e.kind===3){
        if(a&&!a.dead&&a.release?.ms!==e.ms)a.release={at:now,target:a.aim??e.target,ms:e.ms};
        if(target)target.damage={at:now,amount:e.a,sourceId:e.attacker};
        if(e.attacker===state.owner.id){const key=`${e.attacker}/${e.ms}`;let batch=batches.get(key);if(!batch){batch={ms:e.ms,count:0,damage:0};batches.set(key,batch);}batch.count++;batch.damage+=e.a;}
      }
      // A reaction can hurt without releasing a cast, changing aim, clearing
      // an existing windup, or contributing to the owner's active-hit batch.
      if(e.kind===5&&target)target.damage={at:now,amount:e.a,reflected:true,sourceId:e.attacker};
      // Friendly treatment never releases an attack, changes aim or mutates HP.
      if(e.kind===8&&target&&!target.dead)target.healing={at:now,amount:e.a,skill:e.skill,sourceId:e.attacker};
      // One personal sample per target survives intervening hits from the crowd.
      if (target && e.attacker===state.owner.id) {
        if (e.kind===3 || e.kind===5) target.ownDamage=target.damage;
        if (e.kind===8 && !target.dead) target.ownHealing=target.healing;
      }
      // A short control can begin and end before the next snapshot. Keep a
      // brief notice of the transition, never a second simulated control state.
      if((e.kind===6||e.kind===7)&&target&&!target.dead)target.controlNotice={at:now,kind:e.controlKind,ended:e.kind===7,effect:e.effect};
      if((e.kind===3||e.kind===5)&&e.b===0&&target)target.controlNotice=null;
    }
    // An ordered batch may span packets; merge by authoritative attacker/time.
    for(const batch of batches.values()){
      if(this.lastBatch?.ms===batch.ms){this.lastBatch.count+=batch.count;this.lastBatch.damage+=batch.damage;}
      else this.lastBatch={...batch,at:now};
    }
  }
  pose(id,now){
    const a=this.actors.get(id);if(!a)return null;
    if(a.dead)return{action:'dead',elapsed:Math.max(0,now-a.deadAt)};
    if(a.windup)return{action:'attack',target:a.windup.target,progress:Math.min(.72,Math.max(0,now-a.windup.at)/a.windup.duration*.72),windup:true};
    if(a.release&&now-a.release.at<180)return{action:'attack',target:a.release.target,progress:.75+.25*Math.max(0,now-a.release.at)/180,windup:false};
    return null;
  }
  #feedback(latest,personal,now) {
    const item=personal && now-personal.at<1000 ? personal : latest;
    return item && now-item.at<1000 ? {...item,progress:Math.max(0,now-item.at)/1000} : null;
  }
  damage(id,now,preferOwn=false) {
    const a=this.actors.get(id);
    return this.#feedback(a?.damage,preferOwn && a?.ownDamage,now);
  }
  netLoss(id,now){const d=this.actors.get(id)?.netLoss;return d&&now-d.at<450?d.amount:null;}
  healing(id,now,preferOwn=false) {
    const a=this.actors.get(id);
    return this.#feedback(a?.healing,preferOwn && a?.ownHealing,now);
  }
  controlNotice(id,now){const a=this.actors.get(id),n=a?.controlNotice;return !a?.dead&&n&&now-n.at<700?n:null;}
}
export function combatFrame(scene,animation,pose,now,clipSet=null){
  const clips=clipSet??scene?.player??null;
  const clip=pose&&(clips?.[pose.action]??scene?.player?.[pose.action]);if(!clip?.directionAngles?.length||!clip?.frames?.length)return animation.frame(scene,now,clips);
  const angles=clip.directionAngles;
  let direction=0,bestCos=Math.cos(angles[0]-animation.angle);
  for(let i=1;i<angles.length;i++){const c=Math.cos(angles[i]-animation.angle);if(c>bestCos){bestCos=c;direction=i;}}
  const index=pose.action==='dead'?Math.min(clip.framesPerDirection-1,Math.floor(pose.elapsed/clip.frameMs)):Math.min(clip.framesPerDirection-1,Math.floor(pose.progress*clip.framesPerDirection));
  const raw=clip.frames[direction*clip.framesPerDirection+index];
  if(raw.texture===clip.texture)return raw;
  if(raw.texture===undefined&&Object.isExtensible(raw)){raw.texture=clip.texture;return raw;}
  return{...raw,texture:clip.texture};
}
