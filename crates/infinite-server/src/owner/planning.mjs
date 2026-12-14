// Host projections already account for comparable samples, shared links and
// fanout. Never add capacity across hosts that may share a physical budget.
const count = n => Number.isSafeInteger(n) && n>=0;
const people = n => n.toLocaleString('zh-CN')+' 人';

export function planningSignal(snapshot,index,stale) {
  const {result,issues}=snapshot.reports[index];
  return stale || snapshot.issues.find(e=>e.index==null && e.rank>=40)
    || issues.find(e=>!e.capacityLimit) || result;
}

export function capacity(n, signal) {
  const r=n?.live, p=r?.sizing;
  const unknown = (label,action) => ({label,action,spare:null});
  if(!r) return unknown('未承载玩家','请查看当前主用节点。');
  if(signal?.color==='grey') return unknown('等待数据',signal.action);
  if(signal?.rank>=40 && !signal.capacityLimit) return unknown('暂缓新增',signal.action);
  if(r.paceSeconds>0) return unknown('接入限速中','临时限速期间先观察队列，恢复自动接入后再试算。');
  if(signal?.rank && !signal.capacityLimit) return unknown('暂缓新增',signal.action);
  // Do not add per-line estimates: they already compete for a common
  // uplink. Show one sampled line at a time and re-evaluate after each batch.
  const e=r.entry;
  const hostBound=e && count(e.tx) && count(e.hostCpu) && count(e.used) && count(r.players)
    ? Math.floor(r.players*Math.sqrt(80/Math.max(1,e.used,e.hostCpu))) : null;
  if(r.multi && count(hostBound) && !r.thinned && !signal?.rank && !r.recovery?.waiting) {
    const lanes=(n.setup?.partitions??[]).filter(l=>l.epoch!=='0' && !l.maintenance &&
      l.entry?.mode==='Open' && count(l.spare) && l.players>=8);
    const best=lanes.sort((a,b)=>b.spare-a.spare)[0];
    if(best) {
      const spare=Math.max(0,Math.min(best.spare,hostBound-r.players,Math.floor(best.players/2)));
      return {label:spare?'约可再接 '+people(spare):'暂缓新增',spare,
        action:spare?'按分线 '+best.slot+' 的近期负载估算。先小批接入，分线余量不可相加。':'先观察整机负载和分线余量。'};
    }
  }
  if(!p || ![r.players,r.recommended,p.worker,p.primary,p.egress,p.connections,p.free].every(count)
    || r.players<8 || !(r.target>0) || typeof p.shared!=='boolean' || typeof p.dense!=='boolean')
    return unknown('样本不足',signal?.rank ? signal.action :
      '至少需要 8 名活跃玩家和近 5 个窗口中 4 个相近的有效样本。请在有代表性的负载下再看。');
  const lines = [
    ['主循环',p.primary,'先检查同机争用和慢分片。优先拆分热点地图或换更强的单核，单加工作线程帮助有限。'],
    ['工作线程',p.worker,'优先增加本节点可用的 CPU，或把新玩家分到其他机器。先核实宿主是否有可用核心。'],
    [p.shared?'共享出口':'出口带宽',p.egress,p.shared?
      '先把下载移到资源服，核对同组流量。新增区服宜使用独立出口。':
      '先把下载移到资源服。若仍不足，优先增加独立带宽或把新玩家分到另一出口。'],
    ['连接名额',Math.min(p.connections,r.players+p.free),'检查连接数上限与未完成的登录，必要时将新玩家分到其他节点。']
  ];
  if(count(hostBound)) lines.push(['整机余量',hostBound,'检查同机 CPU 与实际网卡出口。建议分批接入并观察负载变化。']);
  const bound = Math.min(...lines.map(x=>x[1]),r.recommended,r.players+Math.floor(r.players/2));
  const hold = !!signal?.rank || r.thinned || r.recovery?.waiting>0;
  const spare = hold ? 0 : Math.max(0,bound-r.players);
  const action=signal?.rank ? signal.action : r.recovery?.waiting>0 ? '先等待重连队列消化。'
    : r.thinned ? '等待移动更新恢复后再评估。'
    : spare ? '按当前负载分批接入。团战密度改变后需重新评估。' : '暂缓新增，检查限制项或准备分流。';
  // A reduced workload or an unresolved incident can hide the actual demand.
  const blocked = r.thinned || r.recovery?.waiting>0 || r.effort==='Paused';
  return {label:spare?'约可再接 '+people(spare):'暂缓新增',spare,action,
    players:r.players,dense:p.dense,lines:blocked?null:lines,hold};
}

export function forecast(plan, goal) {
  if(!plan.lines) return {title:plan.label,action:plan.action};
  if(!count(goal) || goal<Math.max(1,plan.players) || goal>1000000)
    return {title:'请核对目标人数',action:'请填写不低于当前活跃人数的整数，最多 100 万人。'};
  const gaps=plan.lines.filter(([,total])=>goal>total).sort((a,b)=>a[1]-b[1]);
  const base={gaps,goal};
  if(gaps.length>1) return {...base,title:'优先分流到其他节点',action:
    gaps.map(g=>g[0]).join('、')+' 都可能不足。只升级一项仍有瓶颈。先把新增玩家分到空闲节点，没有余量时再开新区或加机器。'};
  if(gaps.length) return {...base,title:'先解决'+gaps[0][0],action:gaps[0][2]};
  if(plan.hold) return {...base,title:'先处理当前压力',action:plan.action};
  if(goal>plan.players+plan.spare) return {...base,title:'需要分批验证',action:
    '目标超过近期样本能可靠估算的范围。先试到 '+people(plan.players+plan.spare)+'，稳定后再评估。不要据此直接购机。'};
  return {...base,title:'当前余量可覆盖目标',action:'暂时无需扩容。分批接入，留意高峰期的实际表现。'};
}

// Preserve custom threads unless the operator actually changes the CPU budget.
export function resources(node, cpu, net) {
  const [threads,oldCpu,,margin]=node.next;
  const cores=Math.round(cpu*1000),kbps=Math.round(net*1000);
  if(!count(cores) || !count(kbps) || cores<1 || cores>1000000 || kbps<1 || kbps>1000000000 ||
     cores/1000!==cpu || kbps/1000!==net) return {error:'请填写有效的 CPU 和带宽额度，最多三位小数。'};
  if(!(margin>0 && margin<=node.ceiling) || cores*margin<10000*Math.max(1,node.cpuFloor) || kbps<node.netFloor)
    return {error:'低于本节点最低要求。CPU 至少 '+Math.ceil(10000*Math.max(1,node.cpuFloor)/margin)/1000+
      ' 核，出口至少 '+node.netFloor/1000+' Mbps。'};
  return {values:[cores===oldCpu?threads:Math.min(64,Math.ceil(cpu)),cores,kbps,margin]};
}
