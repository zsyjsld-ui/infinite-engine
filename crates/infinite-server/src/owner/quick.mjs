import {hostButtons} from './host.mjs';
import {forecast,resources} from './planning.mjs';

// One selected node, no writes on open or refresh. A changed target invalidates
// the dialog rather than silently rebinding a pending action or typed budget.
export function quickPanel({$,read,update,navigate,serialize,labels,units}) {
  const dialog=$('quick');
  let index, identity;
  const token=ctx=>JSON.stringify([ctx.name,ctx.node?.id,ctx.node?.version,ctx.node?.live?.epoch,ctx.node?.live?.edit]);
  const profile=()=>resources(read(index).node,$('quickCpu').valueAsNumber,$('quickNet').valueAsNumber);
  const changed=(a,b)=>a.some((v,i)=>v!==b[i]);
  function open(id,actions) {
    const ctx=read(id);
    if(!ctx.node?.live) return;
    index=id;
    identity=token(ctx);
    $('quickTitle').textContent=ctx.name+' · 节点 '+ctx.node.id;
    $('goal').value=Math.max(100,ctx.node.live.players||0);
    $('quickCpu').value=ctx.node.next[1]/1000;
    $('quickNet').value=ctx.node.next[2]/1000;
    $('budget').open=false;
    dialog.showModal();
    tab(actions);
  }
  function tab(actions) {
    $('showPlan').setAttribute('aria-pressed',String(!actions));
    $('showActions').setAttribute('aria-pressed',String(actions));
    $('operations').hidden=!actions;
    $('plan').hidden=actions;
    render();
  }
  function trial(plan) {
    $('room').textContent=plan.label;
    $('basis').textContent=plan.lines?('当前 '+plan.players+' 人 · '+(plan.dense?'含密集战斗':'近期负载')+' · 仅此节点'):plan.action;
    $('trial').hidden=!plan.lines;
    if(!plan.lines) return;
    const f=forecast(plan,$('goal').valueAsNumber);
    const msg=$('prediction');
    msg.className=!f.gaps || f.gaps.length?'amber':plan.hold || f.goal>plan.players+plan.spare?'blue':'green';
    const title=document.createElement('b');
    title.textContent=f.title;
    const stretch=f.goal>plan.players*1.5;
    msg.replaceChildren(title,document.createTextNode(f.action+(stretch && f.gaps?.length?
      ' 目标超出近期人数的 1.5 倍，先分批验证再决定是否扩容。':'')));
    $('limits').replaceChildren(...(f.gaps?plan.lines:[]).map(line=>{
      const el=document.createElement('div'), bad=f.gaps.includes(line);
      el.className=bad?'amber':stretch || plan.hold?'grey':'green';
      el.textContent=line[0]+' · '+(bad?'可能不足':stretch || plan.hold?'未见短缺':'可覆盖');
      return el;
    }));
  }
  function render() {
    if(!dialog.open) return;
    const ctx=read(index);
    const lost=!ctx.node?.live || identity!==token(ctx);
    const locked=lost?'节点或配置已变更。请关闭后重新打开。':ctx.locked;
    $('quickError').hidden=!locked;
    $('quickError').textContent=locked||'';
    $('moreSettings').disabled=lost || ctx.busy;
    for(const id of ['defaults','pace','quickCpu','quickNet','saveQuick','undoProfile']) $(id).disabled=!!locked;
    if(lost) {
      $('trial').hidden=true;
      $('room').textContent='请重新选择节点';
      $('basis').textContent='';
      $('operations').hidden=true;
      return;
    }
    const controls=locked?'':hostButtons(ctx.node,index);
    $('quickHost').hidden=!controls;
    $('quickHost').innerHTML=controls;
    trial(ctx.plan);
    const n=ctx.node,r=n.live, current=r.paceSeconds;
    $('quickNote').textContent=(ctx.plan.spare>0?ctx.plan.label+'。':'')+ctx.plan.action;
    $('paceNote').textContent=current>0?'约 '+Math.ceil(current/60)+' 分钟后恢复自动调节。':
      '适合短时集中登录。新登录和重连可能排队，不会踢人或减少已有团战流量。';
    $('pace').textContent=current>0?'提前恢复':current===0?'限速 10 分钟':'版本未支持';
    $('pace').disabled ||= r.multi || !Number.isSafeInteger(current);
    if(r.multi) $('paceNote').textContent='多分线分别自动调节，临时限速仅适用于单一实例。';
    const on=r.switches.every(Boolean);
    $('defaults').textContent=on?'已全部开启':'全部开启';
    $('defaults').disabled ||= on || r.multi;
    const {values,error}=profile();
    $('undoProfile').hidden=!changed(n.next,n.running);
    $('saveQuick').disabled ||= !!error || !changed(values,n.next);
    $('budgetNote').textContent=error || '下次启动使用 '+values[0]+' 个工作线程，CPU 安全水位保持 '+values[3]/100+'%。';
  }
  async function submit(action,body,title,lines) {
    const ctx=read(index);
    if(ctx.locked || identity!==token(ctx)) return render();
    const done=await update(action,body,title,[ctx.name+' · 节点 '+ctx.node.id,...lines],index,
      ()=>dialog.open && identity===token(read(index)) && !read(index).locked);
    if(done) dialog.close();
    render();
  }
  function save(next) {
    const n=read(index).node;
    if(!n || !next) return;
    const lines=next.flatMap((v,i)=>v===n.next[i]?[]:[labels[i]+'　'+n.next[i]/units[i]+' → '+v/units[i]]);
    if(lines.length) return submit('save',n.version+'\n'+serialize(next),'保存下次启动配置？',
      [...lines,'替换该节点的待启用配置。当前服务继续运行，云服务器规格不变。']);
  }
  $('pace').onclick=()=>{
    const live=read(index).node?.live;
    if(!live) return;
    const stop=live.paceSeconds>0;
    return submit('live',[live.edit,live.epoch,'pace',stop?'stop':'start'].join('/'),
      stop?'恢复自动接入速度？':'放慢登录和重连 10 分钟？',
      [stop?'立即取消临时限制，保留自动负载保护。':'当前实例每 50 毫秒最多接受 4 次公开登录。高峰排队过久可能需要重试。10 分钟后自动恢复。']);
  };
  $('defaults').onclick=()=>{
    const r=read(index).node?.live;
    if(!r) return;
    return submit('live',[r.edit,r.epoch,r.switches.map(Number).join(''),'111'].join('/'),
      '开启自动优化与告警？',['立即开启自适应封包、带宽和容量告警日志。仅对本次运行生效，临时接入限速保持不变。']);
  };
  $('quickProfile').oninput=render;
  $('quickProfile').onsubmit=e=>{e.preventDefault(); if(!$('saveQuick').disabled) save(profile().values)};
  $('undoProfile').onclick=()=>save(read(index).node?.running);
  $('goal').oninput=render;
  for(const button of dialog.querySelectorAll('[data-goal]')) button.onclick=()=>{$('goal').value=button.dataset.goal; render()};
  $('quickClose').onclick=()=>dialog.close();
  $('moreSettings').onclick=()=>{dialog.close();navigate('settings',index)};
  $('showPlan').onclick=()=>tab(false);
  $('showActions').onclick=()=>tab(true);
  return {open,render};
}
