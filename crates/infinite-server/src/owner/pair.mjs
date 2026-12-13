// Pairing codes never enter URLs, browser storage, diagnostic logs or the
// event timeline. The issuer is authoritative for expiry and consumption.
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
  function render(info,nodes) {
    $('pairing').hidden=!info;
    $('pairHelp').hidden=!!info || !nodes.some(n=>n?.setup);
    if(!info) return;
    const {id,hub,addr,fresh,authorized,links,seconds}=info;
    const member=hub!==0 && hub!==id, root=hub===id;
    const enabled=fresh || !!hub;
    const pending=!!seconds && enabled && !root;
    if(generation && info.generation!==generation) clearCode();
    if(current?.seconds && !pending && !changing) {
      result(authorized?'主控已获授权。请在主控继续组网。':'配对码已失效。');
    }
    const installed=info.control.installed;
    control(info,root);
    current=info;
    $('pairSelf').textContent='节点 '+id+' · '+addr;
    $('pairRole').innerHTML=installed?pill(root?'配对发起节点':'组成员','blue'):!enabled?pill('已有部署','grey'):root?pill('主控 · 已配对 '+links.length+' / 2','blue'):
      member?pill(authorized?'已授权给节点 '+hub:'已撤销授权',authorized?'green':'grey'):pill('待配对','blue');
    $('pairHint').textContent=installed?'固定管理组 · 配对发起节点 '+hub:!enabled?'原组继续沿用已有管理方式。':member?
      '配对后仍保留本机管理权限。重新授权仅限原主控。':
      links.length===2?'已添加两台服务器，可在下方检查组网。':'仅在受保护的私网配对。每台服务器保留独立的管理密钥。';
    $('addPeer').hidden=!enabled || member || (installed?nodes.slice(1,3).every(Boolean):links.length>=2);
    $('addPeer').querySelector('label').textContent=installed?'恢复已有节点的配对授权':'在主控添加服务器';
    $('addPeer').querySelector('small').textContent=installed?'撤销后仅可重新配对原编号、原地址，之后需重新允许接管。':'每组可添加两台服务器。请先核对编号和私网地址。';
    $('addPeer').querySelector('button').textContent=installed?'恢复授权':'添加服务器';
    $('sendCode').hidden=!enabled || root || (installed && authorized);
    $('pairPending').hidden=!pending;
    $('pairCreate').hidden=pending;
    $('issued').parentElement.hidden=!generation;
    $('issue').textContent=authorized?'生成新配对码':'生成配对码';
    until=pending?Date.now()+seconds*1000:0;
    tick();
    const buttons=(installed?[]:links).map(id=>{
      const b=document.createElement('button');
      b.className='btn'; b.textContent='移除节点 '+id;
      b.onclick=()=>change('forget',String(id),'从主控移除节点 '+id+'？',['仅移除管理连接，保留部署、存档和组成员。重新连接需要新码。']);
      return b;
    });
    if(authorized) {
      const b=document.createElement('button');
      b.className='btn'; b.textContent=installed?'撤销配对与接管授权':'撤销主控授权';
      b.onclick=()=>change('revoke','','撤销主控管理权限？',[installed?'同时停止本机管理接管。恢复时需向原配对节点重新发码并允许接管。':'停止接受主控的新管理请求。副本与已部署的服务继续运行。']);
      buttons.push(b);
    }
    $('pairLinks').replaceChildren(...buttons);
  }
  async function change(action,body,title,lines) {
    if(changing || busy()) return;
    changing=true;
    $('pairing').setAttribute('aria-busy','true');
    try {
      if(title && !await confirmChange(title,lines)) return;
      const reply=await api('pair/'+action,body);
      if(action==='issue') {
        const [stamp,code]=reply.split('\n');
        generation=stamp;
        $('issued').value=code;
        until=Date.now()+300000;
      } else if(action!=='forget') clearCode();
      const text=({permit:'已允许管理接管。',withdraw:'本机已暂停参与。',enable:'已启用自动接管。',issue:'请复制配对码，在主控的“添加服务器”中使用。',cancel:'配对码已作废。',add:current?.control.installed?'已恢复配对，请在该节点重新允许接管。':'已添加服务器，主控可继续部署。',revoke:'已撤销主控授权。',forget:'已从主控移除管理连接。'})[action];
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
  return {render,busy:()=>changing,member:()=>current?.hub && current.hub!==current.id &&
      !(current.control.installed && current.control.permitted),
    disconnected:()=>{
      if(!current?.control.installed) return;
      $('controlLost').hidden=false;
      $('controlBadge').innerHTML=$('controlRole').innerHTML=pill('主控状态未知','amber');
      $('controlAction').hidden=true;
    },
    readonly:()=>current?.control.installed && (!current.control.primary || !$('controlLost').hidden),
    group:()=>current?.links?.length>0};
}
