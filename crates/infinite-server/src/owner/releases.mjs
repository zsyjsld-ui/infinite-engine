function bytes(n) {
  if(n<1024) return n+' B';
  if(n<1048576) return (n/1024).toFixed(1)+' KiB';
  return (n/1048576).toFixed(1)+' MiB';
}

function duration(n) {
  if(n<60) return n+' 秒';
  const m=Math.floor(n/60);
  return (m<60?m+' 分':Math.floor(m/60)+' 小时 '+m%60+' 分')+' '+n%60+' 秒';
}

export function backupSummary(b,now=Math.floor(Date.now()/1000)) {
  // Prefer the resource host's clock. Older boards only supply Unix time.
  const age=b?.age??(now-b?.at);
  const verified=b?.ok===true && b.at>0 && Number.isInteger(age) && age>=0;
  const recent=verified && age<=300;
  const risk=verified?'恢复点距今 '+duration(age)+'，此后写入和未提交变更可能丢失。'+
    (recent?'':'已超过 5 分钟，暂停版本切换。'):'尚未确认可用恢复点，暂停版本切换。';
  const p=b?.transfer;
  const parts=[];
  if(p) {
    if(p.stage==='paused') parts.push('游戏服繁忙，等待带宽');
    else if(p.stage==='retry') parts.push('连接中断，准备续传');
    else if(b.active && p.stage==='verify') parts.push('正在校验整批备份');
    else if(b.active) parts.push('分线 '+p.lane+(p.count?'/'+p.count:''));
    else if(!b.ok) parts.push('本轮未完成');
    parts.push('已传 '+bytes(p.sent),'复用 '+bytes(p.reused));
    if(b.active && p.stage==='transfer' && p.remaining>0) {
      if(p.rate>0) parts.push(bytes(p.rate)+'/秒','本线约剩 '+duration(Math.ceil(p.remaining/p.rate)));
      else parts.push('正在估算本线用时');
    }
    if(p.legacy) parts.push('旧版限速');
  }
  const problem=b?.reason==='space'?'资源服备份空间不足，请检查磁盘和配额，保留备份目录。':
    b?.reason==='damaged'?'备份校验异常，请保留原文件，用 vault.py check 查找完整恢复点。':'';
  return {recent,risk:!verified && problem?problem+'暂停版本切换。':risk,transfer:parts.join(' · ')};
}

export function offsiteSummary(r,stale=false) {
  if(!r) return '独立异地副本 · 尚无确认回执';
  if(stale || ![r.age,r.confirmedAge,r.sent].every(n=>Number.isSafeInteger(n) && n>=0) ||
     r.confirmedAge>r.age) return '独立异地副本 · 状态待核实，请在异地端执行 check。';
  const point='独立异地副本 · 恢复点距今 '+duration(r.age);
  if(r.confirmedAge>900) return point+'，超过 15 分钟未收到确认，请检查异地任务、网络和磁盘。';
  if(r.age>900) return point+'，来源备份过旧，请检查资源服采集。';
  return point+' · '+duration(r.confirmedAge)+'前确认 · 新传分块 '+bytes(r.sent);
}

const tierNames=['五分钟','小时','每日','每周','每月'];

export function historyView(h,tier='',date='',chosen='') {
  const all=h?.points||[], points=all.filter(([at,,kind])=>{
    if(tier==='held'?kind<8:tier!=='' && (kind&7)!==Number(tier)) return false;
    if(!date) return true;
    const day=new Date(at*1000);
    return [day.getFullYear(),String(day.getMonth()+1).padStart(2,'0'),
      String(day.getDate()).padStart(2,'0')].join('-')===date;
  });
  const row=points.find(p=>p[1]===chosen) || (!chosen?points[0]:null);
  const id=row?.[1],held=row?.[2]>=8;
  const size=n=>n>=1073741824?(n/1073741824).toFixed(1)+' GiB':bytes(n);
  const total=h.omitted||all.length;
  const protectedCount=all.filter(p=>p[2]>=8).length;
  const title=total+' 个恢复点 · '+(h.omitted?'请在异地端查看列表':'已锁定 '+protectedCount+' 个');
  const space='已用约 '+size(h.used)+' / '+size(h.cap)+' · 扣除网站预留后可再用约 '+size(h.available);
  const command=/^[a-f0-9]{24}$/.test(id||'')?
    'python3 -I -B /opt/infinite-fleet/offsite.py recover /srv/rescue/recover-'+id+' --point '+id:'';
  return {points,row,held,title,space,command,full:protectedCount>=64};
}

function historyPanel($,protect) {
  const box=$('historyBox'),tier=$('historyTier'),date=$('historyDay'),select=$('historyPoint');
  const lock=$('historyLock'),command=$('historyCommand'),message=$('historyResult');
  let state,busy,chosen='',group='',key='';
  const when=at=>at?new Date(at*1000).toLocaleString():'尚无记录';
  function update(s,waiting) {
    state=s;
    busy=waiting;
    const r=s?.offsite,h=r?.history;
    box.hidden=!h;
    if(!h) {lock.disabled=true;return}
    if(group!==s.group) {
      chosen=key=tier.value=date.value=message.textContent='';
      group=s.group;
    }
    const v=historyView(h,tier.value,date.value,chosen);
    $('historyTitle').textContent='历史恢复点 · '+v.title;
    $('historySpace').textContent=v.space;
    $('historyVerified').textContent='上次隔离开服成功 '+when(h.checked)+' · 分批巡检完成 '+when(h.reviewed)+' · 手动全库核验完成 '+when(h.audit);
    const warning=h.available<2147483648?'剩余空间紧张，请检查配额和网站预留。':'';
    const alert=h.alert?'巡检发现恢复点 '+h.alert+' 异常，已暂停回收。请在异地端修复后执行 audit。':'';
    $('historyWarning').textContent=alert+warning+(r.unknown || s.stale || r.confirmedAge>900?
      '当前为历史回执，请在异地端确认最新状态。':'');
    const signature=JSON.stringify(v.points);
    if(key!==signature) {
      key=signature;
      select.replaceChildren(...v.points.map(([at,id,kind])=>new Option(
        when(at)+' · '+tierNames[kind&7]+(kind>=8?' · 已锁定':'')+' · '+id.slice(0,6),id)));
    }
    if(v.row) select.value=chosen=v.row[1];
    else select.selectedIndex=-1;
    select.disabled=!v.points.length;
    command.value=v.command;
    $('historyCopy').disabled=!v.command;
    const pending=h.pending===chosen;
    lock.textContent=v.held?'已锁定':pending?'等待异地确认':'锁定恢复点';
    lock.disabled=!!(waiting || s.busy || s.stale || r.unknown || r.confirmedAge>900 ||
      !v.command || v.held || h.pending || v.full || h.alert===chosen);
    $('historyHint').textContent=!v.points.length?'没有符合条件的恢复点。':
      !v.row?'所选恢复点已不在列表中，请重新选择。':
      h.pending?'保护请求已排队，待下一轮同步确认。':
      v.held?'此批次不会自动过期。只能在异地端解除锁定。':
      v.full?'已锁定 64 个恢复点，请在异地端核对。':'锁定后不随时间自动清理。';
  }
  tier.onchange=date.onchange=()=>{chosen=message.textContent='';update(state,busy)};
  select.onchange=()=>{chosen=select.value;message.textContent='';update(state,busy)};
  $('historyCopy').onclick=async()=>{
    try {
      await navigator.clipboard.writeText(command.value);
      message.textContent='已复制。在异地备份目录执行，只生成新目录。';
    } catch {
      command.select();
      message.textContent='请复制已选中的命令。';
    }
  };
  lock.onclick=()=>{if(!lock.disabled) protect(chosen)};
  return update;
}

const drillAdvice={
  transfer:'正在校验或接收异地备份，完成后自动重试。',
  host:'等待确认首机的存档历史和运行版本，请检查 SSH 和版本助手。',
  upgrade:'版本切换结束后将自动重新检查。',
  version:'请在服务端版本中发布与首机当前运行版本完全一致的程序。',
  disk:'请检查资源服私有目录的空间、权限和演练记录。',
  backup:'请检查异地备份是否完整，分线与存档历史是否匹配首机。',
  isolation:'请检查 Linux 用户命名空间、回环网络和隔离运行库。',
  boot:'请检查当前版本能否在资源服隔离目录启动。',
  restore:'存档导入未通过，请核对版本、分线清单和备份完整性。',
  health:'请检查各分线接管、入口、存档进度和副本健康。',
  shutdown:'演练进程未正常停服，请检查停机存档流程。',
  timeout:'演练超时，请检查资源服负载和磁盘速度。'
};

function capacityAdvice(b) {
  const reason={
    memory:'可用内存估计 '+b.availableMiB+' MiB，至少需要 '+b.requiredMiB+' MiB。',
    cpu:'CPU 持续繁忙。',
    steal:'虚拟 CPU 被持续抢占。',
    reclaim:'内存回收压力较高。',
    io:'磁盘读写持续阻塞。',
    measurement:'无法读取资源指标，请检查 Linux 进程和内存统计权限。',
  };
  return reason[b.reason]||'请检查资源服负载。';
}

export function drillSummary(d) {
  const stamp=t=>new Date(t*1000).toLocaleString();
  const span=ms=>duration(Math.ceil(ms/1000));
  const pass=d.status==='passed', running=d.status==='running', failed=d.status==='failed';
  const label=running?'演练中':failed?'未通过':pass?(d.historical?'历史通过':'通过'):'待演练';
  const tone=running?'blue':pass && !d.historical?'green':'amber';
  const detail=running?'正在隔离环境中恢复备份并检查各分线':
    pass && !d.historical?'预计恢复至开服约 '+span(d.estimateMs)+' · '+d.lanes+' 条分线':
    pass?'上次演练用时 '+span(d.ms)+'，待重新确认':failed?'演练未完成，请检查下方原因':'等待演练条件就绪';
  const time=[d.at?'上次演练 '+stamp(d.at):'',d.point?'备份 '+stamp(d.point):'',
    d.next?'下次检查 '+stamp(d.next):''].filter(Boolean).join(' · ');
  const tip=running?'演练使用临时副本，玩家仍连接原服。':pass?
    (d.historical?'仅代表此前的备份和版本。':
    '本次用时 '+span(d.ms)+'。按最近 '+d.samples+' 次同版本演练估算，不含新机准备、跨云传输和入口切换。'):
    d.stage==='capacity'?capacityAdvice(d)+'将自动重试，持续等待时请检查资源服负载。':
    drillAdvice[d.stage] || '请检查资源服演练进程。';
  return {label,tone,detail,time,tip};
}

const playerAdvice={
  ...drillAdvice,
  version:'请核对已发布的运行版和目标版程序及其摘要。',
  login:'登录验收失败，请检查账号授权、登录服务和分线票据。',
  enter:'角色进图失败，请检查游戏连接、角色身份和初始同步。',
  map:'切图验收失败，请检查目标地图、分线入口和返回原图的授权。',
  reconnect:'断线重连失败，请检查新票据、旧连接释放和角色接管。',
  save:'未能读回已保存的测试角色，请检查存档格式和停服写入。',
  resume:'角色恢复后无法重新进图，请检查角色数据及会话代次。',
  rollback:'原版未能接管目标版写入的存档。请保留现用版本，核对回退程序的读写兼容性。',
  browser:'请先处理下方浏览器验收提示。',
  changed:'验收期间节点或恢复点发生变化，请刷新后重试。'
};

const entryAdvice={
  bundle:'请检查预发布客户端资源包和 WASM 文件。',
  disk:'请检查私有目录权限和资源服剩余空间。',
  isolation:'请检查用户命名空间、回环网络与运行库。',
  endpoint:'无法创建临时入口，请检查回环端口是否被占用。',
  startup:'候选版本未能在隔离环境中开服，请检查启动参数与分线状态。',
  cleanup:'临时环境未正常结束，请检查进程退出和目录清理。',
  config:'请检查专用测试入口、资源摘要、测试账号和密钥权限。',
  environment:'请检查 Node.js、Playwright、浏览器及沙箱运行环境。',
  page:'无法打开 HTTPS 页面，请检查域名、证书和页面路径。',
  login:'登录失败，请检查测试账号授权、登录入口和禁止缓存设置。',
  version:'登录入口报告的构建与目标程序不符，请核对预发布版本。',
  assets:'资源加载或版本校验失败，请核对资源清单和文件。',
  socket:'未建立目标 WSS 连接，请检查分线地址、证书和代理。',
  ticket:'角色、入场票据或重连代次异常，请检查接入服务。',
  display:'首屏未正常绘制，请检查画面、视角切换和角色同步。',
  script:'客户端脚本或页面进程异常，请检查测试页面。',
  reconnect:'断线后未恢复，请检查重签票据和重连路径。',
  performance:'体验指标超出预算，请检查版本变化和验收机负载。',
  timeout:'浏览器验收超时，请检查测试入口和验收机负载。'
};

export function browserSummary(b) {
  if(!b) return '';
  if(b.status==='disabled') return '浏览器验收未配置，本批仅验证隔离服务端。';
  if(b.status==='waiting') return '隔离检查通过后将验证浏览器接入。';
  if(b.status==='skipped') return '前置检查未通过，浏览器验收未运行。';
  const scope={local:'本机临时环境 · 未测公网。',public:'临时 HTTPS 入口。',split:'独立登录与 WSS 入口。'}[b.mode]||'';
  if(b.status==='running') return scope+(b.mode==='local'?
    '正在隔离开服并验证双视角进图和重连。':'正在通过测试入口检查 HTTPS 登录、WSS、双视角首屏和断线重连。');
  const labels={classic:'经典 2.5D','3d':'自由视角 3D'};
  if(b.status!=='passed') {
    if(b.stage==='capacity') {
      const action=['memory','reclaim'].includes(b.reason)?'请释放内存后重试。':
        b.reason==='steal'?'请错峰重试或更换宿主。':'请等待负载恢复后重试。';
      return scope+'资源服保护已拦截本次验收。'+capacityAdvice(b)+action;
    }
    if(b.stage==='cleanup' && b.reason) {
      const detail={presence:'角色未确认离线',health:'分线未恢复健康',shutdown:'未收到停服确认'};
      return scope+'临时环境未正常结束。'+(detail[b.reason]||'隔离进程异常退出')+'，请检查资源服状态后重试。';
    }
    const key={firstMs:'首屏',p95:'帧间隔 P95',reconnectMs:'重连'}[b.metric];
    const value=b.metrics?.[b.view]?.[b.metric];
    const why=key && value?' '+key+' '+value+' 毫秒'+(b.previous?'，上次 '+b.previous+' 毫秒':'')+'。':'';
    const localAdvice={
      page:'无法打开本机测试页面，请检查临时入口和客户端资源包。',
      socket:'无法连接本机分线，请检查临时服和回环网络。',
    };
    const previewAdvice={
      config:'请核对临时测试服配置、入口地址和资源摘要。',
      version:'候选程序与目标程序不符，请核对已登记文件和入口响应。',
    };
    if(b.mode==='split') previewAdvice.socket='请检查独立 WSS 域名、证书、代理及到临时服的回程隧道。';
    const advice=(b.mode==='local' && localAdvice[b.stage]) || (b.mode && previewAdvice[b.stage]) || entryAdvice[b.stage];
    return scope+(labels[b.view]||'浏览器')+'未通过。'+(advice||'请检查验收环境。')+why;
  }
  const storage=b.storage==='memory'?'测试存档使用内存盘。':b.storage==='disk'?'测试存档使用临时磁盘目录。':'';
  return scope+'浏览器验收通过。'+(b.mode?storage+'临时环境已清理。':'')+Object.entries(labels).map(([id,name])=>{
    const m=b.metrics[id];
    const link=b.mode==='split'?'\n领票到入场　首次 '+m.entryMs+' 毫秒，重连 '+m.resumeEntryMs+' 毫秒':'';
    return '\n'+name+'　首屏 '+(m.firstMs/1000).toFixed(2)+' 秒，重连 '+(m.reconnectMs/1000).toFixed(2)+' 秒'+
      '\n帧间隔 P95 '+m.p95+' 毫秒'+link;
  }).join('');
}

export function acceptanceSummary(check,name) {
  const scope=check.scope==='backup'?'异地备份':'现用版本生成的隔离测试存档';
  if(check.status==='running') return {
    title:'升级前验收中 · '+name,
    detail:scope+' · 正在验证登录、角色进图、切图、重连、存档恢复和版本回退，线上服务继续运行。'
  };
  const passed=check.status==='passed';
  const when=new Date(check.at*1000).toLocaleString();
  return {
    title:'最近验收'+(passed?'通过':'未通过')+' · '+name,
    detail:when+' · '+scope+' · '+duration(Math.ceil(check.ms/1000))+'。'+
      (passed?'登录、角色进图、切图、断线重连及存档恢复均通过。'+
        (check.probe==='save-roundtrip-v1'?'原版已读回目标版存档并重新进图。':'未验证版本回退。'):
        '已在停服前拦截。'+(playerAdvice[check.stage]||'请检查资源服验收环境。'))
  };
}

export function deliverySummary(d) {
  if(!d.online) return {tone:'amber',badge:'未连接',usage:'请检查资源进程是否已加载私有分发策略。',peers:''};
  const fair=Math.floor(d.target/Math.max(1,d.active)), floor=d.liveFloor;
  const warning=!!floor && d.active>0 && fair<floor;
  const mode=floor?'按需托底 · '+floor+' kbps':'全员供给';
  const usage=(d.auto?'自动 · ':'')+mode+' · '+d.active+' 组下载中';
  const reason=d.auto && d.applied?d.reason:'';
  const load='资源块发送 '+(d.used==null?'采样中':(d.used/1000).toFixed(1)+' Mbps')+' · 出口预算 '+(d.target/1000).toFixed(1)+' Mbps'+
    (d.total==null?'':' · 总发送 '+(d.total/1000).toFixed(1)+' Mbps')+
    (d.anonymous?' · 含 '+d.anonymous+' 组匿名来源':'');
  const slow=d.slowReceipts===true;
  const alert=warning?'每组约可分 '+fair+' kbps，'+(d.auto?'已按可用带宽均分，持续不足时建议增加出口。':'建议降低托底目标或增加出口。'):
    slow?'玩家回源中位速度 '+d.originMedian+' kbps。请检查共享出口、代理响应缓冲和玩家线路。':'';
  const x=d.exchange;
  const receipts=d.originPlayers?'近 15 秒实测回源中位速度 '+d.originMedian+' kbps（'+d.originPlayers+' 个账号）。':'';
  const peers=x?receipts+'近两分钟客户端上报 · 互传接收 '+(x.peerBytes/1048576).toFixed(1)+' MiB · 回源 '+(x.sourceBytes/1048576).toFixed(1)+
    ' MiB · 可供资源 '+x.uploaders+' 人'+(x.samples?' · 切图 P95 '+(x.p95/1000).toFixed(2)+' 秒（'+x.samples+' 次）':' · 暂无切图样本'):
    '互传服务未连接或策略同步中。玩家仍可回源。';
  return {tone:!d.applied || warning || slow?'amber':'green',
    badge:!d.applied?'等待生效':warning?'带宽不足':slow?'回源偏慢':'已生效',usage,reason,load,alert,peers};
}

// The portal may only request reviewed files from the private staging area.
export function releases({$,api,confirmChange,onLoginLimits}) {
  let view, storage, starter=false, pending=false, revision=0;
  const span=(text,style='')=>{
    const el=document.createElement('span');
    el.textContent=text;
    el.className=style;
    return el;
  };
  const label=(s,v)=>s.versions.find(x=>x.sha===v)?.name || v?.slice(0,12) || '未确认';
  const options=(id,items)=>{
    const select=$(id), prev=select.value;
    const values=items.map(item=>new Option(item.name+' · '+item.sha.slice(0,10),item.name));
    select.replaceChildren(...values);
    if(items.some(x=>x.name===prev)) select.value=prev;
    select.disabled=pending || view.busy || !values.length;
  };
  let editing=null;
  const mode=$('deliveryMode'),rate=$('deliveryRate'),apply=$('applyDelivery');
  const version=d=>d?.auto?'auto':d?.revision;
  function controls() {
    const d=view?.delivery, floor=mode.value==='floor', auto=mode.value==='auto';
    $('deliveryLabel').hidden=!floor;
    $('deliveryTip').textContent=auto?
      d?.supportsAuto || d?.auto?'按出口压力、互传效果和切图等待自动调整。手动选择其他模式可停止自动调整。':
      '请先更新并连接资源服和互传服务。':floor?
      rate.checkValidity()?'优先互传，缺块或过慢时资源服每人补给至约 '+(rate.valueAsNumber/8).toFixed(0)+' KB/s，拥塞时平分。':
      '请填写 256 至 100000 之间的整数。':
      '资源服向每名有下载需求的玩家公平供给，允许互传的玩家还可并行加速。';
    rate.disabled=mode.disabled=pending || !d?.online || view.busy || view.stale || (!d.applied && !d.auto);
    const value=floor?rate.valueAsNumber:0;
    const unchanged=auto?d?.auto || !d?.supportsAuto:!d?.auto && value===d?.floor;
    apply.disabled=mode.disabled || unchanged || (floor && !rate.checkValidity()) || !Number.isInteger(value);
  }
  mode.onchange=rate.oninput=()=>{editing=version(view?.delivery);controls()};
  apply.onclick=async()=>{
    const s=view;
    if(apply.disabled || !s?.delivery || pending) return;
    const name=mode.value==='floor'?String(rate.valueAsNumber):mode.value;
    pending=true;
    render(s);
    try {
      const reply=JSON.parse(await api('releases',[s.group,s.nonce,'delivery',name].join('/')));
      ++revision;
      editing=null;
      $('deliveryResult').textContent='';
      render(reply);
    } catch {
      $('deliveryResult').textContent='修改未确认，请刷新后重试。';
    } finally {pending=false;render(view)}
  };
  const history=historyPanel($,async id=>{
    const s=view;
    if(!s || pending || !await confirmChange('锁定历史恢复点',[
        '编号 '+id,'异地端将在下次同步时复核并锁定。解除锁定须在异地端操作。'])) return;
    const result=$('historyResult');
    if(pending || view?.nonce!==s.nonce || view.group!==s.group) {
      result.textContent='状态已变化，请重新核对。';
      return;
    }
    pending=true;
    render(s);
    try {
      const reply=JSON.parse(await api('releases',[s.group,s.nonce,'protect',id].join('/')));
      ++revision;
      result.textContent='';
      render(reply);
    } catch {
      result.textContent='操作未确认，请刷新后核对。';
    } finally {pending=false;render(view)}
  });
  function render(s) {
    view=s;
    $('deliveryBox').hidden=!s?.delivery;
    if(s?.delivery) {
      const d=s.delivery,summary=deliverySummary(d);
      $('deliveryBadge').replaceChildren(span(summary.badge,'pill '+summary.tone));
      $('deliveryUsage').textContent=summary.usage;
      $('deliveryReason').hidden=!summary.reason;
      $('deliveryReason').textContent=summary.reason||'';
      $('deliveryLoad').textContent=summary.load||'';
      $('deliveryAlert').hidden=!summary.alert;
      $('deliveryAlert').textContent=summary.alert||'';
      $('deliveryPeers').textContent=summary.peers;
      if(editing!==version(d)) {
        mode.value=d.auto?'auto':d.floor?'floor':'all';
        rate.value=String(d.floor||2048);
        editing=null;
      }
      controls();
    }
    onLoginLimits(s?.stale?null:s?.loginLimits);
    $('backupBox').hidden=!starter;
    history(starter?s:null,pending);
    $('drillBox').hidden=!starter || !s?.drill;
    if(starter && s?.drill) {
      const d=drillSummary(s.drill);
      $('drillBadge').replaceChildren(span(d.label,'pill '+d.tone));
      $('drillDetail').textContent=d.detail;
      $('drillTime').textContent=d.time;
      $('drillTip').textContent=d.tip;
    }
    const backup=s?.backup;
    const {recent,risk,transfer}=backupSummary(backup);
    if(starter) {
      const healthy=recent;
      const status=healthy?(backup.active?'已有可用备份 · 更新中':'已校验'):
        backup?.ok?'备份较旧':backup?.active?'等待有效备份':'需要检查';
      $('backupBadge').replaceChildren(span(status,'pill '+(healthy?'green':backup?.active && !backup.ok?'blue':'amber')));
      $('backupTransfer').textContent=transfer;
      $('backupTransfer').hidden=!transfer;
      $('backupRisk').textContent=risk;
      $('offsiteDetail').textContent=offsiteSummary(s?.offsite,s?.stale);
      $('backupDetail').textContent=backup?.at?'上批采集开始 · '+new Date(backup.at*1000).toLocaleString()+
        ' · '+backup.lanes+' 条分线':'尚未确认完整备份';
      const distributed=storage?.hosts?.length===3;
      const layout=!storage?'暂时无法确认副本位置。':storage.pending?
        '正在迁移存档，保持各机在线。':distributed?'投票副本分布在三台游戏服。':'三份投票副本都在首台游戏服。';
      $('backupTip').textContent=layout+(healthy?
        (distributed?'单机离线时先检查剩余两票和分线接管状态。':storage && !storage.pending?
          '首机故障时，须先隔离原机，再用资源服备份恢复。':'请在开服组网查看副本状态。'):backup?.active?
        '请等待整批校验完成。若持续等待带宽，请检查游戏服出口负载。':'请检查资源服备份进程、SSH 隧道和可用磁盘。');
    }
    $('rollout').textContent=starter?'停服升级':'全组滚动升级';
    $('entryBox').hidden=!s?.quality?.length;
    $('entryRows').replaceChildren(...(s?.quality??[]).map(q=>{
      const row=document.createElement('p');
      const slow=q.ms===null || q.ms>=180 || q.jitter>=60 || q.miss>=25;
      const hint=q.count<3?'样本较少':slow?'检查玩家线路与入口代理':'接入平稳';
      const timing=q.ms===null?'暂无有效响应':'中位耗时 '+q.ms+'\u00a0ms · 波动 '+q.jitter+'\u00a0ms';
      row.append(span(hint,'pill '+(q.count<3?'grey':slow?'amber':'green')),
        '  节点 '+q.id+' · '+q.count+' 人 · '+timing+' · 未响应 '+q.miss+'%');
      return row;
    }));
    $('releaseBox').hidden=!s;
    if(!s) return;
    const frozen=pending || s.busy || s.stale, paused=s.recover && !s.busy;
    const ok=s.ready && !paused && (!starter || recent);
    const state=s.stale?'已过期':frozen?'执行中':paused?'需要恢复':ok?'全组就绪':'等待检查';
    $('releaseBadge').replaceChildren(span(state,'pill '+(frozen?'blue':ok?'green':'amber')));
    $('releaseTitle').textContent=s.current?'当前版本 '+label(s,s.current):'正在核对各机版本';
    $('releaseHint').textContent=s.message;
    $('acceptanceBox').hidden=!s.acceptance;
    if(s.acceptance) {
      const check=acceptanceSummary(s.acceptance,label(s,s.acceptance.version));
      $('acceptanceTitle').textContent=check.title;
      $('acceptanceDetail').textContent=check.detail;
      $('browserDetail').textContent=browserSummary(s.acceptance.browser);
    }
    $('releaseRows').replaceChildren(...s.nodes.map(n=>{
      const row=document.createElement('div');
      const current=n.id===s.active;
      row.append(span('节点 '+n.id+(n.primary?' · 主控':n.extra?' · 扩容':'')),
        span(label(s,n.version),'releaseHash'),
        span(n.players==null?'—':n.players+' 人在线','muted'),
        span(current?'切换中':n.ready?'就绪':'待确认','pill '+(current?'blue':n.ready?'green':'amber')));
      return row;
    }));
    const choices=s.versions.filter(x=>x.sha!==s.current);
    options('releaseVersion',choices);
    options('releaseCandidate',s.inbox);
    $('rollout').disabled=frozen||!ok||!choices.length;
    $('publish').disabled=frozen||s.recover||!s.inbox.length;
    $('rollback').disabled=frozen||!ok||!s.previous||s.previous===s.current;
    $('rollback').textContent=s.previous?'回退至 '+label(s,s.previous):'回退上一版';
    $('recover').hidden=!paused;
    $('recover').disabled=frozen;
    $('releaseProgress').hidden=!s.busy || !s.total;
    $('releaseProgress').max=s.total||1;
    $('releaseProgress').value=s.done;
    $('releaseEmpty').hidden=!!s.inbox.length;
  }
  async function refresh(info,nodes) {
    const seq=++revision;
    storage=info?.offline?null:nodes[0]?.setup?.storage;
    starter=!!(info?.starter && (info.offline || nodes[0]?.setup?.starter));
    if(!(info?.portal && info.configured || starter)) {render(null);return}
    try {
      const s=await api('releases');
      if(seq!==revision) return;
      if(s && nodes.some(n=>n?.setup?.group && n.setup.group!==s.group)) throw Error();
      if(info?.offline && s) {
        s.stale=true;
        s.quality=[];
        s.message="首台游戏服离线，请先检查 SSH 隧道和游戏服务。";
        if(s.backup) s.backup={...s.backup,ok:false,active:false};
        if(s.drill) s.drill={...s.drill,historical:true};
      }
      render(s);
    } catch {
      if(seq!==revision) return;
      render({versions:[],nodes:[],inbox:[],message:'版本服务不可达或组号不符。请检查资源服的版本管理进程与清单。',done:0});
    }
  }
  const titles={publish:'发布服务端版本',rollout:'全组滚动升级',rollback:'回退上一版',recover:'恢复未完成批次'};
  async function submit(op) {
    const s=view;
    if(!s || pending || s.busy || $(op).disabled) return;
    const file=op==='publish', restore=op==='recover';
    const item=file?s.inbox.find(x=>x.name===$('releaseCandidate').value):
      op==='rollout'?s.versions.find(x=>x.name===$('releaseVersion').value):null;
    const lines=['服务器组 '+s.group+' · '+s.nodes.length+' 台'];
    if(item) lines.push(item.name+' · SHA-256 '+item.sha);
    if(op==='rollback') lines.push('目标版本 '+label(s,s.previous)+' · '+s.previous);
    if(!file && !restore) lines.push('切换前将隔离验证玩家登录、进图、切图、重连和存档恢复。未通过时保持原服运行。');
    lines.push(file?'仅发布到资源服，暂不重启游戏服。':
      restore?'按相反顺序恢复中断批次的旧程序，保留存档。':
      starter?'首台游戏服重启期间全组停服。请确认备份时间及存档兼容性，安排维护时段。':
      '逐台排空并重启，在线玩家可能短暂重连。请确认新旧版本的协议和存档双向兼容。');
    if(!await confirmChange(starter && op==='rollout'?'停服升级':titles[op],lines)) return;
    const result=$('releaseResult');
    if(view?.nonce!==s.nonce) {result.textContent='版本状态已更新，请重新核对。';return}
    pending=true;
    render(s);
    try {
      const reply=JSON.parse(await api('releases',[s.group,s.nonce,op,item?.name??'-'].join('/')));
      result.textContent='已受理，进度由资源服持续更新。';
      ++revision;
      pending=false;
      render(reply);
    } catch {
      result.textContent='请求未确认，请先刷新核对，避免重复提交。';
    } finally {pending=false;render(view)}
  }
  for(const op of Object.keys(titles)) $(op).onclick=()=>submit(op);
  return refresh;
}
