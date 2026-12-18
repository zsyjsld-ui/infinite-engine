import {aggregate,combatWait} from './host.mjs';
import {hostAction} from './host.mjs';
import {quickPanel} from './quick.mjs';
import {capacity,planningSignal} from './planning.mjs';
import {fleet,freshness,entrySummary,mapStatus,transportStatus} from './health.mjs';
import {pairing} from './pair.mjs';
import {releases} from './releases.mjs';
import {wizard} from './wizard.mjs';
const $ = id => document.getElementById(id);
const icons = {
 check:'M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0 M8 12l3 3 5-6',
 warning:'M12 3 2 21h20L12 3 M12 10v4 M12 17v.1',
 pulse:'M2 12h5l3-8 4 16 3-8h5',
 network:'M9 3h6v5H9z M12 8v4 M5 16v-4h14v4 M2 16h6v5H2z M16 16h6v5h-6z',
 grid:'M3 3h7v7H3z M14 3h7v7h-7z M3 14h7v7H3z M14 14h7v7h-7z',
 sliders:'M3 7h5m4 0h9M3 17h10m4 0h4 M8 4h4v6H8z M13 14h4v6h-4z',
 bell:'M4 17h16l-2-4V9a6 6 0 0 0-12 0v4z M10 20q2 2 4 0',
 lock:'M5 10h14v11H5z M8 10V7a4 4 0 0 1 8 0v3 M12 14v3',
 refresh:'M20 11a8 8 0 1 0-2 7 M20 5v6h-6',
 users:'M3 20v-2a5 5 0 0 1 5-5h3a5 5 0 0 1 5 5v2 M13 7a3.5 3.5 0 1 0-7 0 3.5 3.5 0 0 0 7 0 M16 4q6 3 0 6 M18 14q4 1 3 6',
 traffic:'M7 20V4l-4 4 M7 4l4 4 M17 4v16l4-4 M17 20l-4-4',
 disk:'M3 8l3-4h12l3 4v11H3z M3 12h18 M7 16h1m4 0h5',
 queue:'M3 6h12m-12 6h7m-7 6h5 M21 16a5 5 0 1 1-10 0 5 5 0 1 1 10 0 M16 13v3l2 1',
 server:'M3 4h18v6H3z M3 14h18v6H3z M7 7h1m-1 10h1',
 upload:'M4 16v4h16v-4 M12 16V4l5 5 M12 4L7 9',
 download:'M4 16v4h16v-4 M12 4v11l5-5 M12 15l-5-5'
};
const icon = name => `<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="${icons[name]}"/></svg>`;
for (const el of document.querySelectorAll('[data-icon]')) el.insertAdjacentHTML('afterbegin', icon(el.dataset.icon));
const esc = v => String(v).replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;').replaceAll('"','&quot;');
const num = n => Number.isFinite(n) ? n.toLocaleString('zh-CN') : '—';
const mb = n => Number.isFinite(n) ? num(n/1000) : '—';
const time = () => new Date().toLocaleTimeString('zh-CN',{hour12:false});
const pill = (text,color='green') => `<span class="pill ${color}">${esc(text)}</span>`;
const detailPair = (label,text) => `<div><small>${esc(label)}</small><b>${esc(text)}</b></div>`;
let key='', names=[], nodes=[], page='home', current=0, draft=null, edit=false;
let refreshing=false, auto=true, history=[], incidents=[], timeline=[], toastTimer, saving=false;
const messages = {400:'配置格式有误，请检查数值及 TOML 字段',401:'密钥无效或已更换',403:'管理入口不允许此请求',
  409:'配置或节点代次已变更，请重新载入再编辑',422:'请核对地图清单、组密钥和资源预算',423:'游戏端口已被占用',503:'请检查副本连通性，或稍后重试',
  500:'配置文件读写失败，请检查目录权限',502:'远端管理入口不可达，请检查隧道和密钥',504:'节点响应超时'};
function hint(msg) {
  clearTimeout(toastTimer);
  $('toast').textContent=msg;
  $('toast').hidden=false;
  toastTimer=setTimeout(()=>{$('toast').hidden=true},4800);
}
async function api(path, body) {
  const r=await fetch('/api/'+path,{method:body===undefined?'GET':'POST',body,
    headers:{Authorization:'Bearer '+key},cache:'no-store',redirect:'error',credentials:'omit',
    signal:AbortSignal.timeout(['check','deploy','pair/enable','pair/join','pair/extend'].includes(path)?35000:path.startsWith('pair/')?16000:10000)});
  if(!r.ok) {
    if(r.status===401 && !$('console').hidden) location.reload();
    if(path.startsWith('pair/')) {
      if(path==='pair/join' && r.status===400) throw Error('请复制完整的一次性入口码。');
      if(path==='pair/join' && r.status===409) throw Error('请使用原服务器组的入口码。管理其他组请使用独立的入口目录。');
      if(path==='pair/join' && [410,502,503,504].includes(r.status)) throw Error('请检查私网、当前主控和三台授权，重新生成入口码后再试。');
      if(path==='pair/portal-revoke' && !r.ok) throw Error('撤销未全部确认，请恢复三台连接后在当前主控再次撤销。');
      if(path==='pair/enable' && r.status===423) throw Error('请先在另外两台的开服组网页面允许管理接管。');
      if(path==='pair/enable' && [502,504].includes(r.status)) throw Error('请检查三台配对端口双向互通、版本和授权，恢复后再次启用。');
      if(path==='pair/provision' && r.status===422) throw Error('配对发起节点与三个副本的组网地址不一致。请检查原登记地址和跨云路由。');
      if(path==='pair/provision' && r.status===400) throw Error('请核对 HTTPS 下载地址、SHA-256 和出口额度。');
      const errors={400:'配对码格式错误',409:'节点已绑定或状态有变，请刷新后核对原主控和编号',410:'配对码无效、已过期或已被使用，请重新生成',422:'节点身份或地图清单不匹配',500:'无法保存配对记录，请检查磁盘和目录权限',502:'配对端口不可达，请检查私网地址和防火墙',504:'请求超时，请刷新核对结果'};
      if(errors[r.status]) throw Error(errors[r.status]);
    }
    throw Error(messages[r.status] || '管理服务暂不可用');
  }
  return body===undefined ? r.json() : r.text();
}
let snapshot, failed=false, expiry;
const outdated=()=>freshness(history.at(-1)?.at,Date.now(),failed,auto);
const subject=e=>(e.scope ? e.scope+' · ' : '')+e.title;
const phases={Healthy:'正常',Limited:'限流',Paused:'暂停新增',Recovering:'恢复中'};
function role(n) {return !n?'不可达':n.live?.maintenance?'维护中':n.live?(n.world?'主用':'运行中'):n.stopped?'已停止':({ready:'待部署',staged:'已准备',blocked:'需检修',running:'候选',detached:'已移除',parked:'已退出',retry:'退出待确认',draining:'正在退出',joining:'正在加入'})[n.setup?.phase]??'未接管'}
function record(events) {
  const at=time();
  timeline.unshift(...events.map(text=>({at,text})));
  timeline.length=Math.min(timeline.length,100);
}
function track(next) {
  snapshot=fleet(next,names,{member:pair.member(),readOnly:pair.readonly()});
  const now=snapshot.issues.filter(e=>e.rank>=40).map(subject);
  if(nodes.length) record(next.flatMap((n,i)=>role(n)!==role(nodes[i]) ? [names[i]+' · '+role(nodes[i])+' → '+role(n)] : []));
  record([...now.filter(s=>!incidents.includes(s)).map(s=>'出现 · '+s),
          ...incidents.filter(s=>!now.includes(s)).map(s=>'解除 · '+s)]);
  incidents=now;
  nodes=next;
  const active=nodes.flatMap(n=>n?.live?[n.live]:[]);
  const sum=get=>active.length && active.every(n=>Number.isFinite(get(n))) ? active.reduce((s,n)=>s+get(n),0) : null;
  history.push({at:Date.now(),players:sum(n=>n.players),out:sum(n=>n.out),target:sum(n=>n.target),
    pending:sum(n=>n.pending),waiting:sum(n=>n.recovery?.waiting??0),maps:sum(n=>n.maps),open:active.length});
  history=history.filter(s=>s.at>Date.now()-60000).slice(-100);
}
function card(label,value,unit,foot,symbol,color) {
  return `<article class="panel"><div class="stat">${label}<span class="icon ${color}">${icon(symbol)}</span></div><div class="big">${value}<small>${unit}</small></div><small>${esc(foot)}</small></article>`;
}
const bar = pct => `<progress class="${pct>=85?'hot':''}" value="${Math.min(100,Math.max(0,+pct))}" max="100"></progress>`;
const alertList = (issues,links) => issues.map(e=>'<div class="entry">'+pill(e.label,e.color)+
  '<div><b>'+esc(links?subject(e):e.title)+'</b><small>'+esc(e.action)+'</small></div>'+
  (links && nodes[e.index]?'<button class="link" data-open="'+e.index+'">查看节点 ›</button>':'')+'</div>').join('');

function summaryCard(v,stale) {
  const iconName=v.color==='green'?'check':v.rank>=40?'warning':'pulse';
  const extra=!stale && v.rank>=40 && nodes[v.index] ? '<button class="btn" data-open="'+v.index+'">查看节点 ›</button>' : '';
  const all=!stale && incidents.length ? '<button class="link" data-page="alerts">全部告警 ('+incidents.length+')</button>' : '';
  return '<div class="verdict '+v.color+'"><span class="mark">'+icon(iconName)+'</span>'+
    '<div class="message"><h2>'+(v.rank?'<span>'+esc(v.label)+'</span>':'')+esc(subject(v))+'</h2><p>'+esc(v.action)+'</p></div>'+
    (extra || all ? '<div class="tools">'+all+extra+'</div>' : '')+'</div>';
}

function planFor(i,stale=outdated()) {
  return capacity(nodes[i],planningSignal(snapshot,i,stale));
}
function openQuick(i) {
  return '<button class="btn compact" data-quick="'+i+'">快捷管理</button>';
}
function row(n,i,stale) {
  const r=n?.live, status=stale || snapshot.reports[i].result, a=r?.recovery;
  const stats=r?[
    num(r.players)+'<button class="link trial" data-trial="'+i+'" title="试算目标人数">'+esc(planFor(i,stale).label)+' ›</button>',!Number.isFinite(r.compute)?'采样中':num(r.compute/100)+'%'+bar(r.compute/100),
    mb(r.out)+' / '+(r.target>0?mb(r.target)+bar(100*r.out/r.target):'未设'),num(a?.waiting),
  ]:['—','—','—','—'];
  return `<tr><td><div class="name"><span class="server">${icon('server')}</span><div><strong>${esc(names[i])}</strong><small>${n?'节点 '+num(n.id)+' · '+esc(role(n))+(r?' · '+num(r.maps)+' 张地图':''):'连接失败'}</small></div></div></td>
  <td>${pill(status.rank?status.title:status.label,status.color)}</td>
  ${stats.map((s,k)=>`<td data-label="${['活跃玩家','计算占用','出口 / 额度 (Mbps)','重连排队'][k]}">${s}</td>`).join('')}
  <td>${r?openQuick(i):''}<button class="link" data-open="${i}" ${n?'':'disabled'}>详情 ›</button></td></tr>`;
}
function chart() {
  const metric=$('metric').value, net=metric==='out', t=history.at(-1)?.at??0;
  const points=history.map(s=>[s.at,s[metric]===null?null:s[metric]/(net?1000:1)]);
  const max=Math.max(net?0.01:2,...points.map(p=>p[1]??0));
  const h=net?Math.ceil(max*100*1.15)/100:Math.ceil(max/2)*2;
  const x=at=>50+((at-t)/60000+1)*540, y=v=>164-v/h*137;
  const series=[];
  let last=0;
  for(const [at,v] of points) {
    if(v===null) {last=0;continue}
    if(at-last>6500) series.push([]);
    series.at(-1).push([x(at),y(v)]);
    last=at;
  }
  $('chart').innerHTML=`<div class="muted">近 60 秒 · ${net?'Mbps':'人数 / 数量'} · 从本次访问开始采样</div>
    <svg viewBox="0 0 610 197" role="img" aria-label="近一分钟趋势">
    <defs><linearGradient id="fill" x2="0" y2="1"><stop stop-color="#19b294" stop-opacity=".3"/><stop offset="1" stop-color="#19b294" stop-opacity=".02"/></linearGradient></defs>
    ${[0,h/2,h].map(v=>`<text x="0" y="${y(v)+4}">${num(v)}</text><path d="M50 ${y(v)}H590" stroke="#e6ebf1" stroke-dasharray="4 4"/>`).join('')}
    ${[60,45,30,15,0].map(v=>`<text x="${x(t-v*1000)}" y="188" text-anchor="middle">${v?'-'+v+'s':'当前'}</text>`).join('')}
    ${series.map(s=>`<path d="M${s[0][0]} 164 L${s.join(' ')} L${s.at(-1)[0]} 164Z" fill="url(#fill)"/><polyline points="${s.join(' ')}" stroke="#099579" stroke-linejoin="round" stroke-width="2.6" fill="none"/><circle cx="${s.at(-1)[0]}" cy="${s.at(-1)[1]}" r="4" fill="#099579"/>`).join('')}
    ${series.length?'':'<text x="320" y="85" text-anchor="middle">暂无有效采样</text>'}</svg>`;
}
function replicas() {
  const n=nodes[+$('replica').value];
  $('replicas').innerHTML=n?.replicas ? n.replicas.map((seq,j)=>`<div class="details"><div><b>副本 0${j+1}</b><small>${seq===null?'检查线路、密钥和磁盘':(n.setup?.partitions?.length?'各分线最小序号 ':'日志序号 ')+esc(seq)}</small></div>${seq===null?pill('未响应','red'):pill('已响应')}</div>`).join('') : `<div class="body muted">${!n?'节点不可达':n.world?'等待副本采样…':'此节点未配置副本监测'}</div>`;
}
let loginLimits;
function securityOverview(stale) {
  const active=nodes.filter(n=>n?.live);
  const observed=active.map(n=>n.live.ingress).filter(Boolean);
  const incomplete=observed.length!==active.length || nodes.some(n=>!n);
  const b=stale?null:loginLimits;
  $('brokerCounts').hidden=!b;
  if(b) {
    const state=b.enabled?pill('来源保护已开启',b.active?'amber':'green'):pill('来源保护未开启','grey');
    $('brokerCounts').innerHTML='<b>登录入口</b>'+state+
      '<span>累计限流 · 登录 '+num(b.sessions)+' 次 · 维护查询 '+num(b.maintenance)+' 次 · 选线 '+num(b.choices)+' 次</span>'+
      (b.enabled?'<span>临时封禁 '+num(b.active)+' 条 · 累计封禁 '+num(b.bans)+' 次 · 拦截 '+num(b.denied)+' 次</span>':'')+
      (b.untracked?pill('来源记录已满 '+num(b.untracked)+' 次','amber'):'');
  }
  $('security').hidden=!observed.length && !b;
  const sum=key=>observed.reduce((s,g)=>s+g[key],0);
  const limited=observed.filter(g=>g.reduced).length;
  $('securityState').innerHTML=stale?pill(stale.label,'grey'):incomplete?pill('数据不完整','grey'):
    sum('active')||b?.active?pill('临时限制中','amber'):limited?pill('自动限流中','blue'):
    sum('recent')?pill('近期有拦截','blue'):pill('监测中');
  $('securityMetrics').innerHTML=observed.length?[
    ['近一分钟拒绝连接',num(sum('recent'))+' 次'],['当前临时封禁',num(sum('active'))+' 条'],
    ['自动限流节点',limited+' / '+observed.length],['累计超速断开',num(sum('rate'))+' 次']
  ].map(row=>detailPair(...row)).join(''):'';
  $('securityNote').textContent=observed.length?
    '统计 '+observed.length+' 个活动节点。封禁按分线分别计数。打开服务器组的「详情」查看限流原因和分线数据。':'暂未收到活动节点的防护数据。';
}
function ingressDetails(node,stale) {
  const g=node?.live?.ingress;
  $('ingress').hidden=!g;
  if(!g) return;
  $('ingressState').innerHTML=stale?pill(stale.label,'grey'):g.reduced?pill('已调低上限','blue'):
    g.active?pill('临时限制中','amber'):pill('监测中');
  $('ingressMetrics').innerHTML=[
    ['每秒新连接上限',num(g.limit)+' / '+num(g.base)],['近一分钟拒绝连接',num(g.recent)],
    ['当前临时封禁',num(g.active)],['累计触发封禁',num(g.bans)],
    ['来源超限',num(g.source)],['总速率超限',num(g.global)],['并发已满',num(g.capacity)],
    ['封禁期间拦截',num(g.denied)],['票据签名错误',num(g.invalid)],['超速断开',num(g.rate)],
    ['自动收紧次数',num(g.reductions)],['来源记录已满次数',num(g.untracked)]
  ].map(row=>detailPair(...row)).join('');
  $('ingressLanes').innerHTML=(node.setup?.partitions??[]).filter(l=>l.epoch!=='0' && l.ingress).map(l=>{
    const x=l.ingress;
    return '<p><b>分线 '+num(l.slot)+'</b>'+ (x.reduced?pill('已收紧','blue'):pill('原额度'))+
      '<span>每秒上限 '+num(x.limit)+'</span><span>近一分钟拒绝 '+num(x.recent)+' 次</span><span>临时封禁 '+num(x.active)+' 条</span></p>';
  }).join('');
}
function render() {
  const s=history.at(-1);
  if(!s) return;
  setup.render(nodes,names);
  $('count').hidden=!incidents.length;
  $('count').textContent=incidents.length;
  const stale=outdated();
  const verdict=stale || snapshot.result;
  $('verdict').innerHTML=summaryCard(verdict,stale);
  $('notice').hidden=page==='home' || (!stale && (page==='alerts' || !incidents.length));
  $('notice').innerHTML=stale ? esc(stale.title+'。'+stale.action) :
    esc(incidents[0]??'')+' <button data-page="alerts">查看全部告警</button>';
  const missing=nodes.some(n=>!n);
  $('health').innerHTML=stale?pill(stale.label,'grey'):missing?pill('数据不完整','amber'):
    '<span class="muted">'+s.open+' 个活动节点</span>';
  $('summary').innerHTML=card('活跃玩家',num(s.players),'人',s.players===null?'等待有效采样':num(s.maps)+' 张已挂载地图','users','blue')+
    card('出口流量',mb(s.out),'Mbps','当前总额度 '+mb(s.target)+' Mbps','traffic','green')+
    card('待写存档',num(s.pending),'份','最久等待 '+num(s.open?Math.max(...nodes.map(n=>n?.live?.oldest??0)):null)+' ms','disk','purple')+
    card('重连排队',num(s.waiting),'人',s.open+' 个活动节点 · '+nodes.length+' 个已配置','queue','amber');
  $('size').textContent=nodes.length;
  $('list').innerHTML=`<table class="nodes"><thead><tr>${['节点 / 角色','健康状态','活跃玩家 / 试算','计算占用','出口 / 额度 (Mbps)','重连排队','操作'].map(t=>'<th>'+t+'</th>').join('')}</tr></thead><tbody>${nodes.map((n,i)=>row(n,i,stale)).join('')}</tbody></table>`;
  securityOverview(stale);
  chart(); replicas(); quick.render();
  $('incidents').innerHTML=alertList(snapshot.issues.filter(e=>e.rank>=40),true)||
    '<div class="entry muted">'+(stale?'等待刷新后确认':verdict.color==='grey'?'等待有效数据':'未发现活动告警')+'</div>';
  $('timeline').innerHTML=timeline.map(e=>`<div class="entry"><small>${e.at}</small>${esc(e.text)}</div>`).join('')||'<div class="entry muted">访问期间暂无变更</div>';
  if(page==='settings') details();
}
const fields=['workers','cpu','net','margin'], labels=['工作线程','CPU 核数','出口 Mbps','CPU 安全水位 %'];
const units=[1,1000,1000,100], keys=['worker_threads','total_cpu_millicores','total_egress_kbps','safe_cpu_watermark_bps'];
const switches=[...$('switches').querySelectorAll('input')];
function fill(values) {
  fields.forEach((id,i)=>$(id).value=values[i]/units[i]);
}
function values(){
  return fields.map((id,i)=>Math.round($(id).valueAsNumber*units[i]));
}
function serialize(v) {
  return 'deployment_version = 1\n'+keys.map((k,i)=>k+' = '+v[i]+'\n').join('');
}
function size(n) {
  if(!Number.isFinite(n)) return '—';
  const unit=n>=1048576?2:n>=1024?1:0;
  return num(Math.round(n*100/1024**unit)/100)+' '+['B','KiB','MiB'][unit];
}
function machineBudget(m) {
  $('machine').hidden=!m;
  if(!m) return;
  const reasons=[m.waiting&&'协调超时',m.congested&&'带宽不足',m.cpu&&'CPU 忙',m.memory&&'存档内存紧张',m.disk&&'存储忙'].filter(Boolean);
  const t=m.transport, protection=transportStatus(m);
  if(protection) reasons.push(protection.title);
  $('machineState').textContent=reasons.join(' · ') || (m.bulk?'自动分配':'暂停后台传输');
  $('machineState').className='pill '+(reasons.length || !m.bulk?'amber':'blue');
  $('machineMetrics').innerHTML=[
    ['参与进程',num(m.processes)+' 个'],['游戏宿主',num(m.hosts)+' 个'],
    ['安全出口上限',mb(m.ceiling)+' Mbps'],['前台用量估计',mb(m.foreground)+' Mbps'],
    ['本进程后台预算',mb(m.bulk)+' Mbps'],
    ...(Number.isFinite(t?.stealPeak)?[['近 5 秒 CPU 抢占峰值',num(t.stealPeak)+'%']]:[]),
    ...(Number.isFinite(t?.txPeak)?[['近 5 秒出口峰值',mb(t.txPeak)+' Mbps']]:[]),
    ...(Number.isFinite(t?.retryPeak)?[['近 5 秒单次 TCP 重传峰值',num(t.retryPeak)+' 段']]:[]),
    ...(Number.isFinite(t?.retrans)&&Number.isFinite(t.out)?
      [['最近一次 TCP 重传 / 发出',num(t.retrans)+' / '+num(t.out)+' 段']]:[])
  ].map(row=>detailPair(...row)).join('');
  $('machineNote').textContent=m.waiting?'暂时无法取得同机负载，请检查本机协调目录。':
    m.congested?'游戏服出口余量不足，大文件与快照正文已暂停。请检查玩家流量和带宽配置。':
    protection?.action || '后台预算由快照和本机大文件共用。独立资源服使用自己的出口。';
  if(Number.isFinite(t?.retryPeak)) $('machineNote').textContent+=' 约每 200 毫秒采样一次。TCP 计数涵盖本机所有连接，不能据此推算玩家丢包率。';
}
function snapshotTransfers(t) {
  $('snapshotTransfers').hidden=!t;
  $('snapshotMetrics').innerHTML=t?[
    ['本机直接恢复',num(t.local)+' 次'],['按需接收',num(t.received)+' 次'],
    ['按需发送',num(t.sent)+' 次'],['整份传输',num(t.full)+' 次'],
    ['传输量 / 全量基准',size(t.payload)+' / '+size(t.image)],
    [t.payload>t.image?'额外传输':'减少传输',size(Math.abs(t.image-t.payload))],
    ['流式完成 / 断点续传',num(t.streams)+' / '+num(t.resumed)+' 次'],
    ['续传保留数据',size(t.prefix)],
    ['最近发送限速',t.kbps==null?'暂无发送':t.kbps===0?'拥塞暂停':mb(t.kbps)+' Mbps']
  ].map(row=>detailPair(...row)).join(''):'';
}
function archiveRecovery(a) {
  $('archiveRecovery').hidden=!a;
  if(!a) { $('archiveMetrics').replaceChildren(); $('archiveMode').textContent=''; return }
  $('archiveMode').textContent=a.disk?(a.shared?'共享与磁盘':'磁盘重建'):a.shared?'共享读取':'无历史角色';
  $('archiveMetrics').innerHTML=[
    ['归档恢复',num(Math.round(a.restoreUs/100)/10)+' ms'],
    ['共享 / 磁盘重建',num(a.shared)+' / '+num(a.disk)+' 人'],
    ['仍在引用',num(a.pinned)+' 人'],
    ['已用 / 共享额度',size(a.charged)+' / '+size(a.budget)],
    ['共享数据 · 省写',size(a.sharedBytes)],['累计省读',size(a.avoidedReadBytes)]
  ].map(row=>detailPair(...row)).join('');
}
function mapRecovery(checks) {
  $('mapRecovery').hidden=!checks;
  if(!checks) { $('mapChecks').replaceChildren(); return }
  const {rows,count,blocked}=checks;
  $('mapSummary').textContent=blocked?blocked+' / '+count+' 暂缓升级':count+' 张地图';
  $('mapSummary').className='pill '+(blocked?'amber':'grey');
  $('mapChecks').innerHTML=rows.map(mapStatus).map(m=>
    '<div class="entry">'+pill(m.label,m.color)+'<div><b>'+esc(m.name)+'</b><small>'+
    esc(m.detail)+(m.action?' · '+esc(m.action):'')+'</small></div></div>').join('');
  $('mapNote').textContent=(count>rows.length?'优先列出异常，仅展示前 '+rows.length+' 条。':'')+
    '以本次接管后的采样为准。上次确认后的地图变化可能丢失。静态地图可不提供快照，角色存档单独确认。';
}

function details() {
  const n=nodes[current], r=n?.live, valid=!!n;
  const report=snapshot?.reports[current], stale=outdated();
  const advice=stale || report?.result;
  if(page==='settings') $('notice').hidden=!!stale || !incidents.length || snapshot.issues[0]?.index===current;
  $('advice').innerHTML=!advice?'':report?.issues.length && !stale ? alertList(report.issues,false) :
    '<div class="entry">'+pill(advice.label,advice.color)+'<div>'+esc(advice.action)+'</div></div>';
  $('shortcuts').hidden=!r;
  $('shortcuts').innerHTML=r?openQuick(current)+'<button class="link" data-trial="'+current+'">人数试算 ›</button>':'';
  $('adaptive').hidden=!r;
  if(r) {
    const pct=n=>Number.isFinite(n)?num(n/100)+'%':'—';
    const plan=planFor(current,stale);
    const mode=r.switches?.[2]===false?'已关闭':r.effort==='Paused'?'暂时停用':
      ({Full:'完整',Reduced:'轻量'})[r.effort];
    const detail=({Economy:'节省带宽',Balanced:'均衡',Detail:'高细节'})[r.motionQuality];
    $('signals').innerHTML=[
      ['建议新增',plan.label],
      ['计算占用',pct(r.compute)],['主步迟到占比',pct(r.late)],['确认延迟占比',pct(r.delayed)],
      ['战斗排队 P95（最慢分线）',combatWait(n,stale)],
      ['压缩计算上限',mode??'—'],['移动细节',detail??'—'],
      ['封包检测到出口压力',r.packingPressure==null?'—':r.packingPressure?'是':'否'],
    ].map(v=>detailPair(...v)).join('');
  }
  mapRecovery(r?.checkpoints);
  archiveRecovery(r?.recovery?.archives);
  ingressDetails(n,stale);
  snapshotTransfers(n?.transfers);
  machineBudget(n?.machine);
  $('about').innerHTML=[['当前状态',role(n)],['地图代次',n?.setup?.partitions?.length?'见开服组网':r?.epoch!=='0' && r?r.epoch:'—'],['已开放分线',r?.recovery?num(r.recovery.open)+' / '+num(r.recovery.total):'—'],
    ['签票目标',r?.recovery?num(r.recovery.rate)+' 人/秒':'—'],['暂缓签票',num(r?.recovery?.deferred)],...entrySummary(r?.entry),['角色存档',r?.failed>0?'写入失败':r?.overdue?'检查点超时':r?.blocked?'内存不足':phases[r?.storage]??'—'],['错过步数',num(r?.missed)]].map(row=>detailPair(...row)).join('');
  switches.forEach((box,i)=>{box.disabled=!r || r.multi || saving || pair.readonly();box.checked=r?.switches[i]??false});
  for(const el of $('profile').elements) el.disabled=!valid || saving || (pair.readonly() && el.type==='submit');
  if(!edit && n) {draft=n; fill(n.next)}
  if(!n) { if(!edit) fields.forEach(id=>$(id).value=''); $('pending').textContent='节点当前不可达，暂不可编辑。';return }
  $('net').min=n.netFloor/1000;
  $('net').nextElementSibling.textContent='当前最低 '+n.netFloor/1000+' Mbps';
  $('margin').max=n.ceiling/100;
  $('limit').textContent='宿主允许的上限为 '+n.ceiling/100+'%';
  const changed=n.running.some((x,i)=>n.next[i]!==x);
  $('pending').textContent=(pair.readonly()?'管理只读，可导出配置。':edit && draft?.version!==n.version?'其他窗口已修改配置，请重新载入。':changed?'有已保存配置等待重启。':'已保存配置与运行值一致。')+
    ' 当前使用 '+n.running[0]+' 线程，'+n.running[1]/1000+' 核，'+n.running[2]/1000+' Mbps，CPU 安全水位 '+n.running[3]/100+'%。';
}
function confirmChange(title,lines) {
  $('question').textContent=title;
  $('changes').replaceChildren(...lines.map(t=>{const p=document.createElement('p');p.textContent=t;return p}));
  const dialog=$('confirm');
  dialog.returnValue='no';
  return new Promise(resolve=>{
    dialog.onclose=()=>resolve(dialog.returnValue==='yes');
    dialog.showModal();
  });
}
async function update(action,payload,title,lines,index=current,valid=()=>true){
  const target=nodes[index], name=names[index];
  if(saving || pair.readonly() || outdated() || !target) return hint('请恢复刷新并确认管理权限后再试。');
  if(!await confirmChange(title,lines)) return;
  const latest=nodes[index];
  if(saving || pair.readonly() || outdated() || name!==names[index] ||
      !latest || target.id!==latest.id || target.version!==latest.version ||
      (action==='live' && (target.live?.edit!==latest.live?.edit || target.live?.epoch!==latest.live?.epoch)) ||
      !valid()) {
    hint('状态已变化，请刷新后重试。');
    return true;
  }
  saving=true;
  if(page==='settings') details();
  quick.render();
  try {
    const reply=await api(index+'/'+action,payload);
    if(action==='save') {edit=false;draft=null}
    record([names[index]+' · '+title]);
    hint(reply==='accepted'?'已受理，请查看组网状态。退出确认前请勿关机。':action==='save'?'已保存，节点下次启动时读取。':'已更新，请查看当前节点状态。');
  } catch(e) {
    hint(pair.portal()?e.message+'。请刷新核对结果，入口不会自动重复提交。':e.message);
  }
  finally {await refresh().catch(err=>hint('请刷新核对结果。'+err.message)); saving=false; if(page==='settings') details()}
  return true;
}
$('profile').oninput=()=>{edit=true};
$('profile').onsubmit=async e=>{
  e.preventDefault();
  if(!draft || !nodes[current]) return;
  const v=values(), lines=v.flatMap((x,i)=>x!==draft.next[i]?[labels[i]+'　'+draft.next[i]/units[i]+' → '+x/units[i]]:[]);
  if(!lines.length) {edit=false;details();return hint('配置没有变化')}
  if(v[1]*v[3]<10000*Math.max(1,draft.cpuFloor)) return hint('安全 CPU 预算不足，至少需要 '+Math.max(1,draft.cpuFloor)/1000+' 核');
  await update('save',draft.version+'\n'+serialize(v),'保存 '+names[current]+' 的部署配置？',[...lines,'当前服务保持运行，重启后生效。']);
};
$('restore').onclick=()=>{draft=nodes[current];fill(draft.running);edit=true;details()};
$('runtime-log').onclick=()=>downloadLog(false);
$('incident-pack').onclick=()=>downloadLog(true);
async function downloadLog(incident){
  const index=current;
  const button=$(incident?'incident-pack':'runtime-log');
  button.disabled=true;
  try {
    const data=await api(index+(incident?'/incidents':'/log'));
    if(data?.schema!==1 || !Array.isArray(incident?data.incidents:data.events))
      throw Error('此节点未提供对应诊断数据，请检查节点版本。');
    if(incident && data.loading) throw Error('正在恢复上次的故障记录，请稍后再导出。');
    const link=document.createElement('a');
    link.href=URL.createObjectURL(new Blob([JSON.stringify(data)],{type:'application/json'}));
    link.download=(incident?'infinite-incident-server-':'infinite-server-')+index+'-'+Date.now()+'.json';
    link.click();
    setTimeout(()=>URL.revokeObjectURL(link.href),30000);
    if (incident) {
      const count=data.incidents.length;
      const message=count?'已导出 '+count+' 段故障记录。':'未触发自动诊断，已导出近期运行记录。';
      const labels=new Map(Object.entries({
        save_wait:'存档等待',save_failed:'归档失败',drain_retry:'重新排空存档',slow_drain:'排空缓慢',
        combat_queue:'战斗指令排队',tick_delay:'模拟步延迟',checkpoint_failure:'检查点失败',
        service_error:'服务异常',slow_write:'磁盘慢写',
      }));
      const signals=data.incidents[0]?.signals?.map(s=>labels.get(s.code)).filter(Boolean).join('、');
      const partial=data.incidents.some(c=>!c.complete || c.afterTruncated);
      hint(message+(signals?'最近记录到'+signals+'。':'')+(partial?'部分故障的后续记录尚不完整。':'')+
        (data.incidentErrors || data.diskDropped?'请检查日志目录权限和可用空间。':''));
      return;
    }
    hint('已导出本次运行的近期记录 '+data.events.length+' 条'+
      (data.diskDropped?'，有 '+data.diskDropped+' 条未写入磁盘，请检查磁盘空间和权限。':'。'));
  } catch(e) { hint(e.message); }
  finally { button.disabled=false; }
};
$('export').onclick=()=>{
  if(!$('profile').reportValidity()) return;
  const link=document.createElement('a');
  link.href=URL.createObjectURL(new Blob([serialize(values())],{type:'text/plain'}));
  link.download='infinite-deploy-node-'+nodes[current].id+'.toml';
  link.click(); setTimeout(()=>URL.revokeObjectURL(link.href),1000);
};
$('import').onclick=()=>$('file').click();
$('file').onchange=async e=>{
  const f=e.target.files[0], index=current, rev=draft?.version;
  e.target.value='';
  if(!f) return;
  if(f.size>16384) return hint('配置文件不能超过 16 KiB');
  try {
    const s=await api(index+'/preview',rev+'\n'+await f.text());
    if(index!==current || page!=='settings' || rev!==draft?.version) return;
    const data=Object.fromEntries(s.trim().split('\n').map(l=>l.split(' = ')));
    fill(keys.map(k=>+data[k])); edit=true; hint('已填入体检结果，请核对后保存');
  } catch(err){hint(err.message)}
};
switches.forEach((el,i)=>el.onchange=async ()=>{
  const live=nodes[current]?.live;
  if(!live || saving) return;
  const before=live.switches.map(Number), after=[...before];
  after[i]=+el.checked;
  el.checked=!!before[i];
  const action=(after[i]?'开启':'关闭')+el.parentNode.firstChild.textContent;
  await update('live',[live.edit,live.epoch,before.join(''),after.join('')].join('/'),action+'？',[names[current]+' · 节点 '+nodes[current].id,'仅对当前实例生效，自动负载保护保持开启。']);
});
async function navigate(target,id=current) {
  if(saving || setup.busy() || pair.busy()) return;
  if(edit && (target!==page || current!==id) && !await confirmChange('放弃未保存的部署配置？',['继续将丢弃表单中的修改。'])) {
    $('node').value=current;return;
  }
  if(target!==page || current!==id) edit=false;
  page=target; current=id; $('node').value=id;
  for(const b of document.querySelectorAll('nav button')) {
    const yes=b.dataset.page===page;
    $(b.dataset.page).hidden=!yes;
    b.classList.toggle('active',yes);
    if(yes) $('title').textContent=({home:'运行总览',setup:'开服组网',settings:'节点设置',alerts:'告警中心'})[page];
  }
  render();
  window.scrollTo(0,0);
}
async function refresh(){
  if(refreshing) await refreshing.catch(()=>{});
  if(refreshing) return refreshing;
  $('refresh').disabled=true;
  refreshing=(async()=>{
    const [labels,info]=await Promise.all([api('nodes'),api('pair/info')]).catch(async error=>{
      // The authenticated resource-host companion can still report the last
      // backup when the SSH tunnel or the storage machine is unavailable.
      const local=await api('releases').catch(()=>null);
      if(!local?.starter) throw error;
      return [['首台游戏服'],{offline:true,portal:true,starter:true,control:{installed:false}}];
    });
    const next=info?.offline?[null]:await Promise.all(labels.map((_,i)=>api(i+'/state').catch(()=>null)));
    // A registration can move indices. Discard samples taken during a change.
    if(!info?.offline && JSON.stringify(await api('nodes'))!==JSON.stringify(labels)) throw Error('节点清单已更新，请刷新。');
    if(JSON.stringify(labels)!==JSON.stringify(names)) {
      const replica=names[+$('replica').value];
      const index=labels.indexOf(names[current]);
      if(index<0) {edit=false;draft=null}
      current=Math.max(0,index);
      nodes=labels.map(s=>nodes[names.indexOf(s)]);
      names=labels;
      for(const id of ['node','replica']) $(id).replaceChildren(...names.map((s,i)=>new Option(s,i)));
      $('node').value=current;
      $('replica').value=Math.max(0,names.indexOf(replica));
    }
    next.forEach(aggregate);
    pair.render(info,next);
    void releaseView(info,next);
    if(failed) $('toast').hidden=true;
    failed=false;
    track(next);
    clearTimeout(expiry);
    expiry=setTimeout(()=>{if(outdated()) render()},12050);
    $('last').textContent='更新于 '+time();
    render();
  })();
  try {await refreshing}
  catch(e) {
    failed=true;
    pair.disconnected();
    if(snapshot) render();
    throw e;
  }
  finally {refreshing=false;$('refresh').disabled=false}
}
const releaseView=releases({$,api,confirmChange,onLoginLimits:counts=>{
  loginLimits=counts;
  securityOverview(outdated());
}});
const pair=pairing({$,api,confirmChange,refresh,record,pill,busy:()=>setup.busy() || saving});
const setup=wizard({$,api,confirmChange,esc,pill,icon,serialize,refresh,record,pair});
const quick=quickPanel({$,update,navigate,serialize,labels,units,read:i=>{
  const node=nodes[i], stale=outdated();
  return {node,name:names[i],plan:node?.live?planFor(i,stale):null,busy:saving,
    locked:saving?'正在提交…':stale?stale.action:pair.readonly()?'当前管理入口只读。':
      edit?'请先保存或放弃正在编辑的部署配置。':''};
}});
function sample() {
  if(!pair.busy() && !setup.busy() && !saving && !refreshing) refresh().catch(e=>hint(e.message));
}
document.addEventListener('click',e=>{
  const b=e.target.closest('button');
  if(b?.dataset.host) {
    const i=+b.dataset.index;
    if(edit || setup.busy() || pair.busy()) return hint('请先完成正在进行的配置。');
    const a=hostAction(nodes,i,b.dataset.host);
    if($('quick').open) $('quick').close();
    update('live',a.payload,a.title,[names[i]+' · 节点 '+nodes[i].id,...a.lines],i,()=>a.valid(nodes[i]));
    return;
  }
  if(b?.dataset.quick!==undefined) quick.open(+b.dataset.quick,true);
  if(b?.dataset.trial!==undefined) quick.open(+b.dataset.trial,false);
  if(b?.dataset.page) navigate(b.dataset.page);
  if(b?.dataset.open!==undefined) navigate('settings',+b.dataset.open);
});
$('metric').onchange=chart;
$('replica').onchange=replicas;
$('node').onchange=()=>navigate('settings',+$('node').value);
$('refresh').onclick=sample;
$('auto').onclick=()=>{
  auto=!auto;
  $('auto').setAttribute('aria-pressed',String(auto));
  $('auto').textContent=auto?'自动刷新':'已暂停';
  render();
  if(auto) sample();
};
$('logout').onclick=()=>location.reload();
$('login').onsubmit=async e=>{
  e.preventDefault();
  key=$('key').value.trim().toLowerCase();
  $('loginError').textContent='正在连接…';
  try {
    $('key').value='';
    $('login').hidden=true;
    await refresh();
    $('replica').value=Math.max(0,nodes.findIndex(n=>n?.world));
    for(const el of [document.querySelector('nav'),$('logout'),$('console')]) el.hidden=false;
    await navigate((pair.portal() && !nodes.length) || (nodes.some(n=>n?.setup) && !nodes.some(n=>n?.live))?'setup':'home');
    setInterval(()=>{if(auto && !document.hidden) sample()},3000);
    document.addEventListener('visibilitychange',()=>{if(auto && !document.hidden) { if(outdated()) render(); sample(); }});
  } catch(e) { $('login').hidden=false; $('loginError').textContent=e.message }
};
