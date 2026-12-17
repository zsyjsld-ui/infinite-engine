// Pure snapshot evaluation. Keep incident identities stable while gauges move.
// A controller's estimate or a role label alone cannot establish availability.
const grade = rank => rank >= 80 ? ['立即处理','red'] : rank >= 40 ? ['需要关注','amber']
  : rank >= 20 ? ['正在保护','blue'] : ['等待数据','grey'];
function finding(rank, title, action, scope = '') {
  const [label, color] = grade(rank);
  return {rank, title, action, label, color, scope};
}
const state = (label, color, title, action) => ({rank:0,label,color,title,action});
const normal = state('正常','green','运行正常','暂未发现持续压力，无需调整配置。');
const waiting = state('采样中','grey','等待有效采样','保持自动刷新，取得有效样本后再判断余量。');
const idle = state('未运行','grey','等待开服','请在开服组网中检查部署进度。');
const standby = state('待命','grey','候选节点待命','当前未承载玩家，无需调整。');
const order = (a,b) => b.rank-a.rank;

const endLabels={read:'读端中断',send:'发送失败',timeout:'首次确认超时',queue:'消息通道中断',
  route:'分线路由关闭',policy:'接入策略拒绝',other:'其他',peer:'对端关闭',replaced:'会话替换',shutdown:'停服'};
export function entrySummary(entry) {
  if(!entry) return [];
  const causes={Egress:'出口紧张',Cpu:'计算繁忙',Storage:'存档承压',Latency:'多人确认变慢',Connections:'连接紧张'};
  const mode=entry.mode==='Returning'?'仅限近期重连':entry.mode==='Slow'?'放慢接入':'正常接入';
  const reason=causes[entry.cause];
  const ends=Object.entries(endLabels).filter(([k])=>entry.ends?.[k]>0);
  const summary=ends.map(([k,label])=>label+' '+entry.ends[k]).join('，');
  const rows=[['自动接入',mode+(reason?' · '+reason:'')]];
  if(Number.isFinite(entry.tx)) rows.push(['整机出口',(entry.tx/1000).toFixed(2)+' Mbps']);
  if(Number.isFinite(entry.hostCpu)) rows.push(['整机 CPU 占用及等待',entry.hostCpu+'%']);
  rows.push(['近两分钟连接结束',summary||'无']);
  return rows;
}

// A blocked optional UDP echo or unavailable overlay metadata is inconclusive.
// Only the replica check can suspend automatic placement on this host.
export function pathsOf(n) {
  if(!Array.isArray(n?.setup?.paths)) return [];
  return n.setup.paths.filter(p=>Number.isInteger(p?.id)).map(p=>{
    const name='节点 '+n.id+' → 副本 '+p.id;
    const relay=p.route==='derp'||p.route==='peer';
    const route=p.route==='direct'?'直连':p.route==='derp'?'DERP 中继':p.route==='peer'?'节点中继':'路径未知';
    const unstable=p.udp>=6 && p.received>0 && p.received*4<=p.udp*3;
    const check=relay?'检查两端组网直连条件和出口拥塞。':'检查两端出口占用与副本负载。';
    const issue=p.state==='missing'?finding(68,name+' 未响应','暂停向该节点自动分配分线。检查副本进程、磁盘和组网连接。')
      :p.state==='slow'?finding(55,name+' 延迟或抖动偏高','已暂停向该节点自动分配分线。'+check)
      :p.state==='stale'?finding(46,name+' 检测已过期','检查节点负载与组网连接，采样恢复后自动重评。')
      :p.state==='recovering'?finding(23,name+' 正在恢复','等待连续三次平稳响应，再自动评估分线分配。')
      :unstable?finding(41,name+' UDP 回包不稳定',check+'这是副本间探测，玩家网络需单独核实。'):null;
    const label=p.state==='ready'?(unstable?'UDP 波动':'正常'):p.state==='slow'?'偏慢':p.state==='missing'?'未响应'
      :p.state==='recovering'?'恢复中':p.state==='stale'?'过期':'采样中';
    return {p,name,route,issue,label,color:issue?.color??(p.state==='ready'?'green':'grey')};
  });
}

const mapCauses = {
  Application:['采集出错','请检查该地图的存档回调和服务日志。'],
  InvalidSize:['快照大小异常','请检查地图快照是否为空或超过 2 MiB。'],
  Missing:['缺少必需快照','请检查地图是否按要求返回完整快照。'],
  Unavailable:['无法读取地图','请核对地图挂载状态和服务日志。'],
  Unconfirmed:['写入未确认','请检查副本连接、磁盘和存档容量。'],
  Overdue:['采集超时','请检查地图长帧、上一张地图的写入和副本延迟。'],
};

function ageText(ms) {
  if(!Number.isFinite(ms)) return '本次接管后尚无确认记录';
  const s=Math.floor(ms/1000);
  const ago=s<1?'刚刚':s<60?s+' 秒前':s<3600?Math.floor(s/60)+' 分 '+s%60+' 秒前':
    Math.floor(s/3600)+' 小时 '+Math.floor(s%3600/60)+' 分前';
  return '上次确认在'+ago;
}

// Same order as owner::checkpoint_json. Timestamps stay out of incident IDs.
export function mapStatus([slot,map,channel,state,age,failures,required]) {
  const name='地图 '+map+' · 分线 '+channel+' · 槽位 '+slot;
  const detail=ageText(age)+(failures?' · 连续失败 '+failures+' 次':'');
  const problem=mapCauses[state];
  if(problem) return {name,detail,label:problem[0],action:problem[1],color:'red'};
  if(state==='Confirmed') return {name,detail,label:'已确认',color:'green'};
  if(state==='Skipped' && !required)
    return {name,detail,label:age==null?'未提供快照':'沿用上次',color:'grey'};
  return {name,detail,label:'等待首次确认',color:'blue',action:'请等待完整快照写入。'};
}

export function transportStatus(m) {
  const t=m?.transport;
  if(!t || !(m.hosts>0)) return null;
  const reasons=[];
  if(t.steal) reasons.push('CPU 抢占');
  if(t.burst) reasons.push('出口突发');
  if(t.retransmit) reasons.push('TCP 重传增多');
  if(!reasons.length) return t.recovering
    ? finding(22,'后台传输逐步恢复','短时压力已回落，等待后台额度自动恢复。') : null;
  const action=t.steal ? '若反复出现，请检查云主机 CPU 争用，必要时迁移分线。'
    : t.burst ? '若反复出现，请核对出口额度，将大文件分流到资源服。'
    : '结合玩家确认延迟检查代理和线路，整机重传也可能来自其他连接。';
  return finding(36,reasons.join(' · '),'已收紧后台传输，优先保障战斗。'+action);
}

export function assess(n) {
  const issues = [];
  const add = (...args) => issues.push(finding(...args));
  const limit = (...args) => issues.push({...finding(...args),capacityLimit:true});
  const live = n?.live, m = n?.machine;
  if(!n) add(86,'管理入口不可达','先检查管理进程、配对授权和隧道，再核实游戏服是否在线。');
  const migrating=n?.setup?.storage?.pending;
  if(migrating) add(53,'正在迁移存档副本','保持组内各机在线，在开服组网查看进度。长时间未推进时检查磁盘和分线端口。');
  if(n?.replicas) {
    const copies = n.replicas.filter(x=>x!=null).length;
    if(copies<2) add(100,'存档副本响应不足两份','优先恢复至少两台副本的连接和磁盘服务，暂缓开新服。');
    else if(copies<3 && !migrating) add(69,'一份存档副本未响应','检查离线副本的磁盘和连接，确认恢复到三份响应。');
  }
  for(const {issue} of pathsOf(n)) if(issue) issues.push(issue);
  if(n?.setup?.hostError && n.setup.phase!=='retry') {
    const reason=({423:'游戏端口被占用。请释放端口后重新加入。',422:'请核对已保存的资源预算和地图配置。',500:'无法保存接管设置，请检查磁盘和权限。'})[n.setup.hostError];
    add(82,n.setup.phase==='parked'?'加入未完成':'退出未完成',reason || '请检查存档多数派和当前主用状态，刷新后重试。');
  }
  if(n?.setup?.phase==='blocked') add(94,'部署中断','核对原存档目录和权限，保留已有存档。');
  if(n?.setup?.phase==='retry') add(98,'停服存档尚未确认','保持进程与副本在线，检查磁盘和连接后重试。不要强制关机。');
  if(n?.setup?.phase==='draining') add(29,'正在确认存档','等待地图和角色存档写入，确认退出后再关闭进程。');
  if(n?.setup?.phase==='joining') add(27,'正在加入','正在检查副本、端口与预算，等待主用节点就绪。');
  if(n?.stopped && !live && n.setup?.phase!=='retry') add(90,'宿主已停止','检查宿主日志、端口和存档状态，再决定是否启动。');
  if(live) {
    const r=live, pressure=[r.pressure,r.recovery?.pressure];
    const has = code=>pressure.includes(code);
    const g=r.ingress;
    if(g?.active>0)
      add(48,'已临时限制异常来源','查看节点设置中的签名错误和超速断开。限制会自动解除，若影响正常玩家，请核对共享出口和代理配置。');
    if(g?.recent>=32)
      add(51,'新连接拒绝较多','近一分钟拒绝 '+g.recent+' 次。请区分集中重连、容量已满和来源限流，再核对代理流量。');
    if(g?.reduced)
      add(28,'已调低新连接上限','计算或出口持续承压，负载稳定后自动恢复。已接入玩家继续使用原连接。');
    const e=r.entry;
    if(e?.mode==='Returning' || e?.mode==='Slow') {
      const scope=e.lanes?.length?'分线 '+e.lanes.join('、')+' ':'';
      const reason=({Egress:'核对整机出口，优先分流到其他机器。',Cpu:'检查同机负载与 CPU 抢占。',
        Latency:'检查多名玩家的确认延迟和线路。',Storage:'检查存档积压和磁盘响应。',
        Connections:'检查现有连接和人数上限。'})[e.cause]??'检查节点余量。';
      if(e.mode==='Returning') add(73,scope+'已暂停新增',reason+'近期断线玩家仍可重试，压力回落后自动恢复。');
      else add(38,scope+'正在放慢接入',reason+'新角色优先使用其他可用分线。');
    }
    const errors=['read','send','timeout','queue'].reduce((v,k)=>v+(e?.ends?.[k]??0),0);
    if(errors>=Math.max(3,Math.ceil((r.players??0)/10)))
      add(60,'近期连接中断较多','近两分钟记录 '+errors+' 次。查看连接结束分类，核对线路和服务器排队。');
    const checks=r.checkpoints;
    if(checks?.blocked>0 && checks.rows?.length) {
      const first=mapStatus(checks.rows[0]);
      const more=checks.blocked>1?' 等 '+checks.blocked+' 张地图':'';
      add(first.color==='red'?97:30,first.name+more+' · '+first.label,
        first.detail+'。'+first.action+'暂缓升级，不要强制关机。');
    }
    if(r.failed>0) add(99,'存档写入失败','暂缓新增玩家，优先检查磁盘空间、写权限和存档服务。');
    else if(r.overdue) add(96,'存档检查点超时','检查磁盘延迟和待写队列，确认积压开始下降。');
    else if(r.storage==='Paused') add(83,'存档积压，已暂停新增','优先恢复磁盘写入，等存档保护解除后再接入。');
    else if(r.storage==='Limited' || has('Storage')) add(71,'存档压力偏高','暂缓新增玩家，检查磁盘响应与最久等待时间。');
    else if(r.storage==='Recovering') add(24,'存档正在恢复','等待写入队列消化，暂时保持现有配置。');
    if(r.blocked) add(82,'存档内存额度已满','先排查写入积压，再核对可用内存与存档预算。');
    if(has('Full')) limit(78,'游戏连接已满','将新玩家分配到有余量的节点。');
    else if(has('Connections')) limit(57,'接近连接上限','提前分流，检查活跃连接和重连队列。');
    if(has('Scheduling')) add(68,'模拟步进不稳定','暂缓加人，检查慢分片和同机进程争用。');
    else if(r.busy || has('Cpu') || r.effort==='Paused')
      limit(66,'计算压力偏高','先把新玩家分配到空闲节点。持续繁忙时检查同机任务或增加算力。');
    const delayed = has('Network') || r.warningKind==='DelayedAcks';
    const shared = has('SharedEgress') || r.warningKind==='SharedLimit';
    if(shared) limit(65,'共享出口余量不足','检查同组流量，把资源下载移出游戏服，必要时改用独立出口。');
    else if(has('Egress') || r.warningKind==='LocalLimit')
      limit(64,'出口带宽不足','先将资源下载分流到资源服，再检查出口额度或分区。');
    else if(!delayed && has('Bandwidth'))
      add(62,'重连正在限速','核对出口额度和重连排队人数，等流量回落后再加人。');
    else if(!delayed && (r.saturated || r.warning))
      add(60,'出口或网络确认承压','对比出口流量和确认延迟，先分流下载，再检查网络抖动。');
    if(delayed) add(63,'多人网络确认延迟','先检查丢包、抖动和运营商线路，再决定是否增加带宽。');
    if(r.maintenance) add(31,'维护中','已暂停新登录和重连。可恢复接入，或在确认玩家已知晓后保存退出。');
    if(r.paceSeconds>0) add(25,'接入限速中','服主临时放慢了登录和重连，可在快捷管理中提前恢复。');
    if(!issues.length && r.thinned) add(23,'移动更新已降频','暂缓加人，观察出口流量和确认延迟能否恢复。');
    if(!issues.length && r.effort==='Reduced') add(21,'已降低压缩计算量','引擎正在自动调节，先观察计算占用，无需手动切换。');
  }
  const transport=transportStatus(m);
  if(transport) issues.push(transport);
  if(m?.waiting) add(52,'同机协调超时','检查同机协调目录和进程权限。');
  if(m?.memory && !live?.blocked) add(61,'同机内存紧张','检查其他进程和存档内存预算，暂缓扩容。');
  if(m?.disk && !live?.failed && (!live || live.storage==='Healthy')) add(62,'同机磁盘繁忙','检查备份和其他进程的读写负载。');
  if(m?.cpu && !live?.busy && live?.pressure!=='Cpu' && live?.effort!=='Paused')
    add(59,'同机计算繁忙','检查其他进程的负载，暂缓增加分线。');
  if(m?.congested && !live?.saturated && !live?.warning && !['Egress','SharedEgress'].includes(live?.pressure))
    add(58,'同机出口拥堵','检查其他进程流量，优先把大文件下载转到资源服。');
  issues.sort(order);
  const base = n?.setup?.phase==='detached' ? state('已移除','grey','已解除配对','重新启动本机启动器即可登记。') : n?.setup?.phase==='parked' ? state('已退出','grey','已退出接管','需要时重新加入，存档投票成员未变。') : !n ? waiting : !live ? (n.setup && n.setup.phase!=='running' ? idle : standby)
    : !Number.isFinite(live.compute) || !Number.isFinite(live.players) || !live.storage ? waiting : normal;
  const result = issues[0] ?? (n?.world && !n.replicas && (!n.setup || live || n.setup.phase==='running') ? waiting : base);
  return {result,issues};
}

export function fleet(nodes,names,{member=false,readOnly=false}={}) {
  const reports = nodes.map(assess);
  const issues = reports.flatMap(({issues},i)=>issues.map(item=>({...item,index:i,scope:names[i]})));
  const active = nodes.filter(n=>n?.live).length;
  if(readOnly) issues.push(finding(70,'管理接管未就绪','管理设置暂时只读，请在开服组网中核对授权和连接。'));
  const unseen=nodes.some(n=>n?.setup?.workers?.some(id=>!nodes.some(p=>p?.id===id && p.setup?.group===n.setup.group)));
  if(unseen) issues.push(finding(67,'接管宿主未全部显示','在原配对发起节点核对新增宿主和游戏主用状态。'));
  if(!member && !active && !unseen && !nodes.some(n=>n?.setup?.phase==='draining') && nodes.some(n=>n && (!n.setup || n.setup.phase==='running')))
    issues.push(finding(89,'未观测到活动宿主','核对候选节点和副本状态，确认主用节点是否已接管。'));
  const groups = new Set(nodes.filter(n=>n?.setup?.phase==='running').map(n=>n.setup.group));
  for(const group of groups) {
    const members=nodes.filter(n=>n?.setup?.group===group), scope='组 '+group;
    const voters=members[0].setup.storage?.hosts??members[0].setup.members;
    if(!member && (members.length<voters.length ||
       (members.some(n=>n.setup.extra) && voters.some(id=>!members.some(n=>n.id===id)))))
      issues.push(finding(67,'部分节点不可见','检查配对连接和管理隧道。',scope));
    if(!member && members[0].setup.partitions?.length) {
      for(const p of members[0].setup.partitions) {
        const count=members.filter(n=>n.setup.partitions?.some(q=>q.slot===p.slot && q.epoch!=='0')).length;
        if(!count) issues.push(finding(72,'分线 '+p.slot+' 等待确认','请查看开服组网的交接进度，核对副本、候选和接管宿主。',scope));
        if(count>1) issues.push(finding(91,'分线 '+p.slot+' 代次正在变化','刷新确认唯一主用，在代次稳定前暂停手工操作。',scope));
      }
    }
    if(active && !members.some(n=>n.live))
      issues.push(finding(88,'未观测到主用节点','检查副本响应与接管进度。',scope));
  }
  issues.sort(order);
  const parked=nodes.some(n=>n?.setup?.phase==='parked');
  const result = issues[0] ?? (!active ? (parked ? state('已暂停','grey','当前没有运行中的游戏宿主','在开服组网中点重新加入，恢复游戏服务。') : member ? standby : idle)
    : reports.some(x=>x.result===waiting) ? waiting : normal);
  return {reports,issues,active,result};
}

export function freshness(last,now,failed,auto) {
  if(failed) return state('状态未知','grey','刷新失败','下方为上次数据。请检查管理连接并重新刷新。');
  if(!auto) return state('已暂停','grey','自动刷新已暂停','下方为上次数据。恢复自动刷新后再判断当前状态。');
  if(!last || now-last>12000 || now<last)
    return state('状态未知','grey','数据已过期','等待最新状态或手动刷新。');
  return null;
}
