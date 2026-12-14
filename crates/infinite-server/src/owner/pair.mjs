// Pairing codes never enter URLs, browser storage, diagnostic logs or the
// event timeline. The issuer is authoritative for expiry and consumption.
// Device enrollment belongs only in the local download. Never pass a
// tailnet key to the engine, a resource URL or an activity message.
import {pathsOf} from './health.mjs';

function showPaths(nodes) {
  const rows=nodes.flatMap(pathsOf).sort((a,b)=>(b.issue?.rank??0)-(a.issue?.rank??0));
  const box=document.getElementById('replicaPaths');
  box.hidden=!rows.length;
  const ready=rows.filter(({p})=>p.state==='ready').length;
  const title=rows.find(r=>r.issue)?.issue.title;
  box.querySelector('summary').textContent='跨云线路 · '+ready+'/'+rows.length+' 条通过检查'+(title?' · '+title:'');
  const make=(tag,text,style)=>{
    const element=document.createElement(tag);
    element.textContent=text;
    if(style) element.className=style;
    return element;
  };
  document.getElementById('pathRows').replaceChildren(...rows.map(({p,name,route,label,color})=>{
    const item=document.createElement('div');
    const rtt=p.rtt==null?'耗时待测':'平均 '+p.rtt+' ms · 抖动 '+p.jitter+' ms';
    const echo=p.received?'UDP 回包 '+p.received+'/'+p.udp:'UDP 未确认';
    item.append(make('strong',name),make('span',label,'pill '+color),make('span',route),
      make('span',rtt),make('span','检查成功 '+(p.checked-p.failed)+'/'+p.checked+' · '+echo),
      make('span',p.upload==null?'上传待测':'上传约 '+p.upload+' kbps'));
    return item;
  }));
}

const validDeviceKey=auth=>!auth || /^tskey-auth-[a-zA-Z0-9_-]{12,180}$/.test(auth);
export function installationScript(template,auth='') {
  if(!template.startsWith('#!/usr/bin/python3') || !template.includes('\nMESH_KEY = ""\n'))
    throw Error('请刷新并检查组网节点版本。');
  if(!validDeviceKey(auth))
    throw Error('请使用 Tailscale 一次性设备授权密钥。');
  const script=template.replace('\nMESH_KEY = ""\n','\nMESH_KEY = "'+auth+'"\n');
  if(new TextEncoder().encode(script).length>16384) throw Error('脚本过长，请缩短资源地址。');
  return script;
}

function download(template,auth,filename) {
  const link=document.createElement('a');
  link.href=URL.createObjectURL(new Blob([installationScript(template,auth)],{type:'application/octet-stream'}));
  link.download=filename;
  link.click();
  setTimeout(()=>URL.revokeObjectURL(link.href),1000);
}

export function pairing({$,api,confirmChange,pill,refresh,record,busy}) {
  let current=null, generation='', until=0, changing=false;
  function result(text,error=false) {
    $('pairResult').textContent=text;
    $('pairResult').hidden=!text;
    $('pairResult').className=error?'amber':'green';
  }
  function clearCode() {
    generation='';
    $('issued').value='';
    $('issued').type='password';
  }
  function tick() {
    const left=Math.ceil((until-Date.now())/1000);
    if(left<=0) {
      if(until) {
        clearCode();
        $('pairPending').hidden=true;
        $('pairCreate').hidden=false;
        until=0;
      }
      return;
    }
    $('ttl').textContent='剩余 '+Math.floor(left/60)+' 分 '+String(left%60).padStart(2,'0')+' 秒';
  }
  setInterval(tick,1000);
  function control(info,root) {
    const {id,hub,authorized,control:c}=info;
    $('handoff').hidden=!c.eligible && !c.installed;
    $('controlLost').hidden=true;
    $('controlBadge').hidden=!c.installed;
    if(!c.eligible && !c.installed) return;
    const label=c.primary?'管理主控 · 节点 '+c.primary+(id===c.primary?'（本机）':''):
      !c.installed?(root?'待启用':c.permitted?'已允许':'待授权'):
      !c.permitted?'本机已退出 · 只读':!c.armed?'启用未完成 · 只读':'等待多数确认 · 只读';
    const badge=pill(label,c.primary?'green':c.installed?'amber':'blue');
    $('controlBadge').innerHTML=badge;
    $('controlRole').innerHTML=badge;
    if(c.primary && c.primary!==current?.control.primary) record(['管理主控已就绪 · 节点 '+c.primary]);
    $('controlTip').textContent=!root && !authorized?'请先向原配对节点重新授权，再允许接管。':
      !root && !c.permitted?'允许后，三台服务器的管理密钥都可查看全组、修改配置和运行开关。仅对可信成员授权。':
      !c.armed?(root?'请在另外两台的「开服组网」中允许接管，并放行三台间双向配对端口（默认 TCP 8911）。':
        '请在配对节点 '+hub+' 启用自动接管。请保持三台的私网配对端口双向互通。'):
      c.primary?'故障时使用任一存活节点的地址和本机密钥登录。配置修改自动转交管理主控，游戏宿主独立选举。':
        '至少两台已授权节点必须互通。正在等待接管，暂时只能查看，请检查私网与授权。';
    const button=$('controlAction');
    button.hidden=root?c.armed:!authorized;
    button.className=!root && c.permitted?'btn':'primary';
    button.textContent=root?(c.installed?'继续启用':'启用自动接管'):c.permitted?'暂停本机参与':'允许管理接管';
    button.onclick=()=>root?change('enable','','启用管理主控自动接管？',[
      '三台机器的本地管理密钥将具备全组管理权限，请分别保管。',
      '本组将固定三台管理成员。启用中断可在此重试。仅剩一台时，配置和运行开关暂停写入。']):
      c.permitted?change('withdraw','','暂停本机参与管理接管？',[
        '本机停止投票和跨机管理。已启用接管的组内，本机配置变为只读。可在此重新允许。']):
      change('permit','','允许管理接管？',[
        '启用后，三台服务器都能用各自的管理密钥查看全组、修改配置及运行开关。',
        '请确认所有成员可信。原配对节点仍负责首次启用，游戏服务保持运行。']);
  }
  let ticketId='',expiry=0;
  function clearTicket() {
    $('ticket').type='password';
    $('ticket').value='';
    $('ticketBox').hidden=true;
    ticketId='';
  }
  function countdown() {
    const seconds=Math.max(0,Math.ceil((expiry-Date.now())/1000));
    $('portalTTL').textContent=seconds?'单次有效 · 剩余 '+seconds+' 秒':'';
    $('cancelPortal').hidden=!seconds;
    if(!seconds) clearTicket();
  }
  setInterval(countdown,1000);

  function portalView(info) {
    const portal=!!info?.portal, c=info?.control;
    const leader=c?.primary;
    const issuer=!portal && c?.armed && leader===info.id;
    $('portalPanel').hidden=!portal && !c?.armed;
    $('portalAdmin').hidden=!issuer;
    $('joinPortal').hidden=!portal || (info.configured && info.online.length>0);
    $('routeInfo').hidden=!portal || !info.configured;
    if(info?.offline) {
      $('joinPortal').hidden=true;
      $('portalStatus').innerHTML=pill('暂时离线','amber');
      $('portalTitle').textContent='无法连接首台游戏服';
      $('portalTip').textContent='请检查 SSH 隧道和游戏服务。仍可在运行总览查看资源服的备份记录。';
      return;
    }
    if(!portal) {
      if(!issuer || ticketId!==info.grant.generation) clearTicket();
      expiry=issuer && info.grant.seconds?Date.now()+info.grant.seconds*1000:0;
      countdown();
      if(!c?.armed) return;
      $('portalStatus').innerHTML=info.grant.active?pill('本机已授权','green'):pill('本机尚未授权','grey');
      $('portalTitle').textContent=issuer?'在服主电脑上使用一个固定地址管理全组':'在当前管理主控生成入口码';
      $('portalTip').textContent=issuer?
        '在独立管理机运行 launch --portal，打开显示的地址并登录。确认入口能通过私网访问三台的配对端口，然后粘贴入口码。':
        leader?'请前往节点 '+leader+' 的开服组网页面。':'请等待管理主控选举完成。';
      $('issuePortal').textContent=expiry?'重新生成入口码':'生成入口码';
      return;
    }
    const ready=info.configured, online=info.online??[], route=info.gateway;
    const path=route?'入口节点 '+route+' · 直连 '+online.length+' / 3':'暂无可用连接';
    $('controlLost').hidden=true;
    $('controlBadge').hidden=!ready;
    if(ready && !route && current?.gateway) portalResult('');
    $('controlBadge').innerHTML=leader?pill('管理主控 · 节点 '+leader,'green'):pill('暂时只读','amber');
    $('routeLabel').textContent=route?'统一入口 · 节点 '+route+' · 直连 '+online.length+'/3':'统一入口 · 自动重连中';
    $('portalStatus').innerHTML=!ready?pill('首次连接','blue'):pill(leader?'自动切换已开启':'等待恢复',leader?'green':'amber');
    $('portalTitle').textContent=ready?path:'用一枚入口码连接三台服务器';
    $('portalTip').textContent=!ready?
      '在已启用自动接管的管理主控上，打开「开服组网」并生成入口码。确认本机到三台服务器的配对端口（默认 TCP 8911）私网互通。':
      !route?'正在自动重连。请检查私网和授权。如已更换入口授权，可在下方粘贴原组的新码。':
      !leader?'正在等待管理多数确认，仍可查看在线节点。确认后将自动恢复修改。':
      '请收藏当前地址。管理主控变更后无需重新登录。无法直连的节点会尝试经组内其他节点访问。';
    $('paths').innerHTML=(info.members??[]).map(id=>pill('节点 '+id+(online.includes(id)?' · 直连':' · 直连不可用'),online.includes(id)?'green':'amber')).join('');
    if(current?.configured && current.gateway!==route) record(['统一入口 · '+path]);
    if(leader && current?.control.primary!==leader) record(['管理主控已就绪 · 节点 '+leader]);
  }

  function portalResult(text,error=false) {
    $('portalResult').textContent=text;
    $('portalResult').hidden=!text;
    $('portalResult').className=error?'amber':'green';
  }
  async function link(action,body,title,lines) {
    if(changing || busy()) return;
    changing=true;
    $('portalPanel').setAttribute('aria-busy','true');
    try {
      if(!await confirmChange(title,lines)) return;
      const reply=await api('pair/'+action,body);
      clearTicket();
      if(action==='portal-issue') {
        const [id,code]=reply.split('\n');
        ticketId=id;
        $('ticket').value=code;
        $('ticketBox').hidden=false;
        expiry=Date.now()+300000;
      }
      const text=({join:'已绑定服务器组，后续启动将自动连接。','portal-issue':'请将入口码交给可信的管理机，使用后清理剪贴板。',
        'portal-cancel':'入口码已作废。','portal-revoke':'三台已确认撤销统一入口。'})[action];
      portalResult(text);
      record([text]);
      await refresh();
    } catch(e) {
      portalResult(e.message,true);
      await refresh().catch(()=>{});
    } finally {
      changing=false;
      $('portalPanel').removeAttribute('aria-busy');
    }
  }
  $('issuePortal').onclick=()=>link('portal-issue','','生成一次性入口码？',[
    '有效期五分钟。持码人可绑定一个管理入口，查看全组、修改部署配置和运行开关。',
    '成功兑换会替换本组原有的入口授权。请只在可信管理机使用。']);
  $('cancelPortal').onclick=()=>link('portal-cancel',current.grant.generation,'作废当前入口码？',['已连接的入口继续使用。']);
  $('revokePortal').onclick=()=>link('portal-revoke','','撤销本组统一入口？',['停止入口的后续管理请求并作废待用码。各节点的本机管理页和游戏服务仍可使用。']);
  $('copyPortal').onclick=async()=>{
    const field=$('ticket');
    if(!field.value) return;
    try {await navigator.clipboard.writeText(field.value);portalResult('入口码已复制，使用后请清理剪贴板。')}
    catch {field.type='text';field.select();portalResult('请手动复制选中的入口码，注意遮挡屏幕。')}
  };
  $('ticket').onblur=()=>{$('ticket').type='password'};
  $('joinPortal').onsubmit=e=>{
    e.preventDefault();
    const code=$('portalInvite').value.trim();
    $('portalInvite').value='';
    const match=/^IEP1-(\d+)@([a-fA-F0-9.:\[\]]+)\/[A-Za-z0-9_-]{43}\/[A-Za-z0-9_-]{43}$/.exec(code);
    if(!match) return portalResult('请粘贴完整的 IEP1 入口码。',true);
    link('join',code,'连接节点 '+match[1]+' 所在的服务器组？',[
      '请核对管理主控的私网地址 '+match[2],'连接后将加密保存入口授权，并替换该组原有入口。']);
  };
  function render(info,nodes) {
    portalView(info);
    showPaths(nodes);
    if(!info?.overlay || !info.expandable) $('workerKey').value='';
    if(info && (!info.fresh || info.hub)) $('seedKey').value='';
    $('balance').hidden=!info?.balance;
    $('balance').textContent=info?.balance?'分线调度 · '+info.balance:'';
    $('seeds').hidden=!!info && (!info.fresh || !!info.hub || !!info.portal);
    $('workerNetwork').hidden=!info?.overlay;
    $('networkHelp').textContent=info?.overlay?
      '跨云加机 · 资源服走公网 HTTPS，游戏节点使用 Tailscale 虚拟 IPv6。支持 Ubuntu 22.04 / 24.04 x86-64 新机。':
      '资源服可在任意网络。新机须能通过私网或加密隧道直达原登记地址。请勿公开配对或副本端口。';
    $('autoHost').hidden=!info?.expandable || !!info.starter || info.ticketed && !info.hub;
    $('cancelInstall').hidden=!info?.provisioning;
    $('pairing').hidden=!info || !!info.portal;
    if(info?.portal) {current=info;return}
    $('pairHelp').hidden=!!info || !nodes.some(n=>n?.setup);
    if(!info) return;
    const {id,hub,addr,fresh,authorized,links,seconds}=info;
    const member=hub!==0 && hub!==id, root=hub===id;
    const enabled=fresh || !!hub || info.extra;
    const pending=!!seconds && enabled && !root;
    if(generation && info.generation!==generation) clearCode();
    if(current?.seconds && !pending && !changing) {
      result(authorized?'主控已获授权。请在主控继续组网。':'配对码已失效。');
    }
    const installed=info.control.installed;
    control(info,root);
    current=info;
    $('pairSelf').textContent='节点 '+id+' · '+addr+(info.overlay?' · 跨云组网地址':'');
    $('pairRole').innerHTML=installed?pill(root?'配对发起节点':'组成员','blue'):!enabled?pill('已有部署','grey'):root?pill('主控 · 已配对 '+links.length+' / 2','blue'):
      member?pill(authorized?'已授权给节点 '+hub:'已撤销授权',authorized?'green':'grey'):pill('待配对','blue');
    $('pairHint').textContent=installed?'固定管理组 · 配对发起节点 '+hub:!enabled?'原组继续沿用已有管理方式。':member?
      '配对后仍保留本机管理权限。重新授权仅限原主控。':
      links.length===2?'已添加两台服务器，可在下方检查组网。':'仅在受保护的私网配对。每台服务器保留独立的管理密钥。';
    const storage=nodes[0]?.setup?.storage;
    const protectedHost=id=>storage?.pending || storage?.hosts?.includes(id);
    if(info.expandable && !hub) {
      $('pairRole').innerHTML=pill(storage?.pending?'正在迁移存档':storage?.hosts?.length===3?'三机存档 · 可扩容':'单机存档 · 可扩容',storage?.pending?'amber':'blue');
      $('pairHint').textContent='新增宿主会接手空闲分线。三台游戏服就绪后自动分散副本，请保留异地备份。';
    }
    if(info.extra) {
      $('pairRole').innerHTML=pill('接管宿主','blue');
      $('pairHint').textContent='本机不保存投票副本。退出接管后可由原发起节点移除。';
    }
    if(info.expandable && !hub && info.ticketed) $('pairHint').textContent=info.starter?
      '请先在资源服登记新机入口并分发专用密钥，再粘贴加入码。配置核对后会自动分配空闲分线。':
      '请在资源服统一入口添加游戏服。新机须先登记登录配置。';
    if(info.extra && protectedHost(id)) {
      $('pairRole').innerHTML=pill(storage.pending?'迁移中':'存档节点','blue');
      $('pairHint').textContent='退出游戏接管仍需保持进程在线，请保留本机和存档目录。';
    }
    if(storage?.pending) $('pairHint').textContent='请保持所有节点和组网端口在线。'+(storage.status||'等待迁移完成。');
    $('extendPeer').hidden=!!storage?.pending || !info.expandable || info.ticketed && !hub && !info.starter;
    $('issueHost').hidden=info.extra && protectedHost(id) || !fresh && !(info.extra && nodes[0]?.setup?.phase==='parked');
    $('issue').hidden=!!info.extra || !!info.starter;
    $('addPeer').hidden=info.starter || info.extra || !enabled || member || (installed?nodes.slice(1,3).every(Boolean):links.length>=2);
    $('addPeer').querySelector('label').textContent=installed?'恢复已有节点的配对授权':'在主控添加服务器';
    $('addPeer').querySelector('small').textContent=installed?'撤销后仅可重新配对原编号、原地址，之后需重新允许接管。':'每组可添加两台服务器。请先核对编号和私网地址。';
    $('addPeer').querySelector('button').textContent=installed?'恢复授权':'添加服务器';
    $('sendCode').hidden=info.starter || info.extra && nodes[0]?.setup?.phase!=='parked' || !enabled || root || (installed && authorized);
    $('pairPending').hidden=!pending;
    $('pairCreate').hidden=pending;
    $('issued').parentElement.hidden=!generation;
    $('issue').textContent=authorized?'生成新配对码':'生成配对码';
    until=pending?Date.now()+seconds*1000:0;
    tick();
    const buttons=(installed?[]:links).map(id=>{
      const b=document.createElement('button');
      b.className='btn'; b.textContent='断开节点 '+id+' 的管理连接';
      b.onclick=()=>change('forget',String(id),'从主控移除节点 '+id+'？',['仅移除管理连接，保留部署、存档和组成员。重新连接需要新码。']);
      return b;
    });
    for(const n of nodes.filter(n=>n?.setup?.extra && !protectedHost(n.id) && n.setup.phase==='parked' && info.workers?.includes(n.id))) {
      const b=document.createElement('button');
      b.className='btn'; b.textContent='移除已退出的宿主 '+n.id;
      b.onclick=()=>change('unlink',n.id+'/'+n.setup.revision,'从组中移除宿主 '+n.id+'？',
        ['只解除已停用宿主的关联，不删除原组存档。','再次配对前需重新启动这台机器的启动器。']);
      buttons.push(b);
    }
    for(const id of info.workers||[]) {
      if(protectedHost(id) || nodes.some(n=>n?.setup?.extra && n.id===id)) continue;
      const b=document.createElement('button');
      b.className='btn'; b.textContent='核对宿主 '+id+' 的移除回执';
      b.onclick=()=>change('unlink',id+'/receipt','核对宿主 '+id+' 是否已经移除？',
        ['仅在目标机确认曾解除本次配对后清除记录。若只是离线，仍保留关联。']);
      buttons.push(b);
    }
    if(info.extra && !protectedHost(id) && nodes[0]?.setup?.phase==='parked') {
      const b=document.createElement('button');
      b.className='btn'; b.textContent='解除本机与原组的关联';
      b.onclick=()=>change('detach',nodes[0].setup.revision,'本机退出原组？',
        ['解除本机对原主控的授权，重启后可重新登记。请在原配对发起节点核对移除回执。']);
      buttons.push(b);
    }
    if(authorized && !info.extra) {
      const b=document.createElement('button');
      b.className='btn'; b.textContent=installed?'撤销配对与接管授权':'撤销主控授权';
      b.onclick=()=>change('revoke','','撤销主控管理权限？',[installed?'同时停止本机管理接管。恢复时需向原配对节点重新发码并允许接管。':'停止接受主控的新管理请求。副本与已部署的服务继续运行。']);
      buttons.push(b);
    }
    $('pairLinks').replaceChildren(...buttons);
  }
  async function change(action,body,title,lines,auth='') {
    if(changing || busy()) return;
    changing=true;
    $('pairing').setAttribute('aria-busy','true');
    try {
      if(title && !await confirmChange(title,lines)) return;
      const reply=await api('pair/'+action,body);
      if(action==='provision') {
        download(reply,auth,'infinite-user-data.py');
      }
      if(action==='issue' || action==='issue-host') {
        const [stamp,code]=reply.split('\n');
        generation=stamp;
        $('issued').value=code;
        until=Date.now()+300000;
      } else if(action!=='forget') clearCode();
      const text=({provision:'脚本已生成，请在 30 分钟内交给新机。完成后下方会出现新宿主。','cancel-provision':'已撤销待用的新机授权。','issue-host':'把加入码交给原配对发起节点，仅用于可信私网。',extend:'宿主已登记，正在核对启动条件。请查看下方组网状态。',unlink:'已从组内移除。',detach:'本机已移除，请在原发起节点核对回执。重启后可重新登记。',permit:'已允许管理接管。',withdraw:'本机已暂停参与。',enable:'已启用自动接管。',issue:'请复制配对码，在主控的“添加服务器”中使用。',cancel:'配对码已作废。',add:current?.control.installed?'已恢复配对，请在该节点重新允许接管。':'已添加服务器，主控可继续部署。',revoke:'已撤销主控授权。',forget:'已从主控移除管理连接。'})[action];
      result(text);
      record([text]);
      await refresh();
    } catch(e) {
      result(e.message,true);
      await refresh().catch(()=>{});
    } finally {
      changing=false;
      $('pairing').removeAttribute('aria-busy');
    }
  }
  function deviceKey(id) {
    const auth=$(id).value.trim();
    $(id).value='';
    if(!validDeviceKey(auth))
      throw Error('请使用 Tailscale 一次性设备授权密钥。');
    return auth;
  }
  $('seedForm').onsubmit=async e=>{
    e.preventDefault();
    if(changing || busy()) return;
    changing=true;
    const note=$('seedResult');
    note.textContent='';
    try {
      const id=$('seedId').value, mode=$('seedMode').value;
      const auth=deviceKey('seedKey');
      const body=[id,mode,$('seedUrl').value.trim(),$('seedHash').value.trim(),$('seedRate').value].join('\n');
      if(!await confirmChange('准备跨云节点 0'+id+'？',[
        auth?'新机将通过官方软件源安装 Tailscale 并使用单次密钥入网。':'请确认此机器已安装 Tailscale 并连接本组网络。',
        '下载的脚本仅交给这台可信新机。节点启动后仍需在管理页配对。'])) return;
      download(await api('seed',body),auth,'infinite-seed-'+id+'.py');
      note.textContent='已生成节点 0'+id+' 的脚本。'+(id==='3'?'请在节点 01 配对。':'请为下一台准备独立密钥。');
      if(id!=='3') $('seedId').value=String(Number(id)+1);
    } catch(e) {note.textContent=e.message}
    finally {changing=false}
  };
  $('installer').onsubmit=e=>{
    e.preventDefault();
    const url=$('releaseUrl').value.trim(), hash=$('releaseHash').value.trim(), rate=$('releaseMbps').value;
    if(!/^https:\/\/[^@?#\s]+$/.test(url) || !/^[0-9a-f]{64}$/i.test(hash)) return result('请使用无查询参数的 HTTPS 文件地址和构建方提供的 SHA-256。',true);
    let auth='';
    try {if(current?.overlay) auth=deviceKey('workerKey')} catch(e) {return result(e.message,true)}
    change('provision',[url,hash,rate].join('\n'),'为一台新服务器授权自动部署？',[
      '将自动分配编号，新机独立出口 '+rate+' Mbps。只使用已核验的同版本 Linux 服务端文件。',
      ...(auth?['新机将自动安装并连接 Tailscale，设备授权独立于游戏入组授权。']:[]),
      '脚本包含一次性入组授权。新机器可读写本组存档，请仅交给自己管理的可信机器。'],auth);
  };
  $('cancelInstall').onclick=()=>change('cancel-provision','','撤销未使用的自动入组授权？',['已加入的机器继续工作。']);
  $('issueHost').onclick=()=>change('issue-host','','允许本机加入运行中的组？',['持码人可以把这台机器加入其接管池并管理它。只交给可信组，5 分钟内单次有效。']);
  $('extendPeer').onsubmit=e=>{
    e.preventDefault();
    const code=$('hostCode').value.trim();
    $('hostCode').value='';
    const match=/^IEH1-(\d+)@([a-fA-F0-9.:\[\]]+)\/[A-Za-z0-9_-]{43}$/.exec(code);
    if(!match) return result('请使用完整的 IEH1 运行组加入码。',true);
    change('extend',code,'添加接管宿主 '+match[1]+'？',['请核对新机器私网地址 '+match[2],
      '新机器将获得读写本组存档所需的凭据。只添加自己控制的可信服务器。','三台游戏服满足条件后自动分散副本，承担投票的机器需保留在线。不会立即搬迁在线玩家。']);
  };
  $('issue').onclick=()=>change('issue','');
  $('cancelCode').onclick=()=>change('cancel',current.generation);
  $('copyCode').onclick=async()=>{
    if(!$('issued').value) return;
    try {
      await navigator.clipboard.writeText($('issued').value);
      result('已复制，使用后请清理剪贴板。');
    } catch {
      $('issued').type='text';
      $('issued').select();
      result('请手动复制已选中的配对码，注意遮挡屏幕。');
    }
  };
  $('issued').onblur=()=>{$('issued').type='password'};
  $('addPeer').onsubmit=e=>{
    e.preventDefault();
    const code=$('invite').value.trim();
    $('invite').value='';
    const parsed=/^IE1-(\d+)@([a-fA-F0-9.:\[\]]+)\/[A-Za-z0-9_-]{43}$/.exec(code);
    if(!parsed) return result('配对码格式有误，请完整复制。',true);
    const [,id,addr]=parsed;
    if(+id===current.id || (!current.control.installed && current.links.includes(+id))) return result('编号已存在。重新授权前请先移除旧管理连接。',true);
    change('add',code,(current.control.installed?'恢复节点 ':'添加节点 ')+id+'？',['请与新服务器页面核对私网地址 '+addr,'首次配对将绑定此主控。请只使用可信服务器生成的配对码。']);
  };
  return {render,portal:()=>!!current?.portal,busy:()=>changing,member:()=>current?.extra || current?.hub && current.hub!==current.id &&
      !(current.control.installed && current.control.permitted),
    disconnected:()=>{
      if(!current?.control.installed) return;
      $('controlLost').hidden=false;
      $('controlBadge').innerHTML=$('controlRole').innerHTML=pill('主控状态未知','amber');
      $('controlAction').hidden=true;
      $('portalAdmin').hidden=true;
      clearTicket();
      if(current.portal) $('routeLabel').textContent='统一入口 · 等待本机连接恢复';
    },
    readonly:()=>current?.offline || current?.control.installed && (!current.control.primary || !$('controlLost').hidden),
    group:()=>current?.links?.length>0};
}
