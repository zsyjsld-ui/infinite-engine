// The node id, revision and world generation are checked a second time
// by the destination, even across a management handoff or a reordered list.
export function hostButtons(node,i) {
  const s=node?.setup, live=node?.live;
  if(!s?.revision || !s.epoch || (live && live.epoch!==s.epoch)) return '';
  const button=(action,text)=>'<button class="btn compact" type="button" data-host="'+action+'" data-index="'+i+'">'+text+'</button>';
  switch(s.phase) {
    case 'parked':return button('join','重新加入');
    case 'retry':return button('retry','重试安全退出');
    case 'running':
      if(!live) return s.epoch==='0' && !node.stopped ? button('leave','退出接管') : '';
      return live.maintenance ? button('cancel','恢复接入')+button('leave','保存并退出') : button('maintain','开始维护');
    default:return '';
  }
}

export function hostAction(nodes,i,action) {
  const n=nodes[i], s=n.setup;
  const peers=nodes.filter(p=>p && p.id!==n.id && p.setup?.group===s.group && p.setup.phase==='running' && !p.stopped);
  const handoff=peers.length?'另有 '+peers.length+' 台运行中的宿主。接管需要存档多数派，玩家需要重连。':
    '当前看不到其他运行中的宿主。退出后整个区可能停服，直到重新加入。';
  const storage=s.storage?.pending?'存档迁移中，请保持进程在线。':
    s.extra && !s.storage?.hosts?.includes(n.id)?'退出后可在原配对发起节点移除本机。':'本机仍提供存档副本，请保持进程在线。';
  const messages={
    maintain:['开始维护？','暂停新登录和重连，已在线的 '+n.live?.players+' 名玩家可以继续游戏。','请通知玩家。可随时恢复接入，点击「保存并退出」才会断开连接。'],
    cancel:['结束维护？','恢复登录和重连，自动负载保护继续生效。'],
    join:['重新加入服务器组？','将检查副本、游戏端口和已保存的配置。若组内暂无主用，本机可能立即接管。'],
    retry:['重试安全退出？','请先恢复磁盘和副本连接。未确认前请勿关机。',storage],
    leave:n.live?['保存并退出主用服务？','将断开 '+n.live.players+' 名玩家并等待存档确认。',handoff,storage]:
      ['退出接管？','本机不再自动接管，重启后仍保持退出。',storage]
  };
  const [title,...lines]=messages[action];
  return {title,lines,payload:['host',n.id,s.revision,s.epoch,action].join('/'),
    valid:current=>current?.setup?.revision===s.revision && current.setup.epoch===s.epoch && current.setup.phase===s.phase};
}

// Aggregate independent channels once per host. Never multiply an
// uplink budget by the number of worlds sharing it.
export function aggregate(node) {
  const live=node?.live;
  const lanes=node?.setup?.partitions?.filter(s=>s.epoch!=='0');
  if(!live || !lanes?.length) return;
  const total=field=>lanes.reduce((n,l)=>n+l[field],0);
  live.players=total('players');
  live.maps=lanes.length;
  live.out=total('out');
  live.maintenance=lanes.every(s=>s.maintenance);
  // Each partition owns a different listener. The top-level live host
  // aliases one of them, so never add it again or count standby lanes.
  if(lanes.every(l=>l.ingress)) {
    const totals={};
    for(const key of ['base','limit','reductions','opens','recent','source','global','capacity',
                      'denied','active','bans','invalid','rate','untracked'])
      totals[key]=lanes.reduce((s,l)=>s+l.ingress[key],0);
    totals.lanes=lanes.filter(l=>l.ingress.reduced).map(l=>l.slot);
    totals.reduced=totals.lanes.length>0;
    live.ingress=totals;
  } else if(lanes.length>1) live.ingress=null;
  // Per-line counters are disjoint. Host CPU and TX are shared gauges.
  const monitored=lanes.filter(l=>l.entry);
  if(monitored.length) {
    const rank={Open:0,Slow:1,Returning:2};
    const worst=monitored.reduce((a,b)=>rank[b.entry.mode]>rank[a.entry.mode]?b:a);
    const ends={};
    for(const {entry} of monitored) for(const [k,v] of Object.entries(entry.ends??{}))
      if(Number.isSafeInteger(v)) ends[k]=(ends[k]??0)+v;
    live.entry={...worst.entry,ends,lanes:monitored.filter(l=>l.entry.mode===worst.entry.mode).map(l=>l.slot)};
  }
  if(lanes.length<2) return;
  live.multi=true;
  live.sizing=null;
  live.compute=total('cpu');
  const stores=lanes.map(l=>l.archive).filter(Boolean);
  const sum=k=>stores.reduce((t,s)=>t+s[k],0);
  live.failed=sum('failed');
  live.pending=sum('pending');
  live.oldest=Math.max(0,...stores.map(s=>s.oldest));
  live.overdue=stores.some(s=>s.overdue);
  live.blocked=stores.some(s=>s.blocked);
  live.storage=['Paused','Limited','Recovering','Healthy'].find(k=>stores.some(s=>s.storage===k));
  if(node.machine?.ceiling) live.target=node.machine.ceiling;
  if(live.recovery) Object.assign(live.recovery,{waiting:sum('waiting'),rate:sum('rate'),
    deferred:sum('deferred'),open:lanes.length,total:lanes.length,archives:null});
}

// Compare complete local percentiles, never average percentiles or
// count a partition twice through the top-level host alias.
export function combatWait(node, stale=false) {
  if (stale || !node?.live) return '—';
  const lanes=node.setup?.partitions;
  const active=lanes?.length ? lanes.filter(l=>l.epoch!=='0') : [node.live];
  let worst=null;
  for (const lane of active) {
    const q=lane.combatQueue;
    if (!q || !Number.isSafeInteger(q.samples) || q.samples<16 ||
        !Number.isFinite(q.ageMs) || q.ageMs<0 || q.ageMs>10000 ||
        !Number.isFinite(q.p95Us) || q.p95Us<0) continue;
    if (!worst || q.p95Us>worst.combatQueue.p95Us) worst=lane;
  }
  if (!worst) return '暂无近期样本';
  const ms=(worst.combatQueue.p95Us/1000).toFixed(1)+' ms';
  return Number.isSafeInteger(worst.slot) ? '分线 '+worst.slot+' · '+ms : ms;
}
