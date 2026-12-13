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
    current=info;
    $('pairSelf').textContent='节点 '+id+' · '+addr;
    $('pairRole').innerHTML=!enabled?pill('已有部署','grey'):root?pill('主控 · 已配对 '+links.length+' / 2','blue'):
      member?pill(authorized?'已授权给节点 '+hub:'已撤销授权',authorized?'green':'grey'):pill('待配对','blue');
    $('pairHint').textContent=!enabled?'原组继续沿用已有管理方式。':member?
      '配对后仍保留本机管理权限。重新授权仅限原主控。':
      links.length===2?'已添加两台服务器，可在下方检查组网。':'仅在受保护的私网配对。每台服务器保留独立的管理密钥。';
    $('addPeer').hidden=!enabled || member || links.length>=2;
    $('sendCode').hidden=!enabled || root;
    $('pairPending').hidden=!pending;
    $('pairCreate').hidden=pending;
    $('issued').parentElement.hidden=!generation;
    $('issue').textContent=authorized?'生成新配对码':'生成配对码';
    until=pending?Date.now()+seconds*1000:0;
    tick();
    const buttons=links.map(id=>{
      const b=document.createElement('button');
      b.className='btn'; b.textContent='移除节点 '+id;
      b.onclick=()=>change('forget',String(id),'从主控移除节点 '+id+'？',['仅移除管理连接，保留部署、存档和组成员。重新连接需要新码。']);
      return b;
    });
    if(authorized) {
      const b=document.createElement('button');
      b.className='btn'; b.textContent='撤销主控授权';
      b.onclick=()=>change('revoke','','撤销主控管理权限？',['停止接受主控的新管理请求。副本与已部署的服务继续运行。']);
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
      const text=({issue:'请复制配对码，在主控的“添加服务器”中使用。',cancel:'配对码已作废。',add:'已添加服务器，主控可继续部署。',revoke:'已撤销主控授权。',forget:'已从主控移除管理连接。'})[action];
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
    if(+id===current.id || current.links.includes(+id)) return result('编号已存在。重新授权前请先移除旧管理连接。',true);
    change('add',code,'添加节点 '+id+'？',['请与新服务器页面核对私网地址 '+addr,'首次配对将绑定此主控。请只使用可信服务器生成的配对码。']);
  };
  return {render,busy:()=>changing,member:()=>current?.hub && current.hub!==current.id,
    group:()=>current?.links?.length>0};
}
