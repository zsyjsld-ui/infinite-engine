// The portal may only request reviewed files from the private staging area.
export function releases({$,api,confirmChange}) {
  let view, pending=false, revision=0;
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
  function render(s) {
    view=s;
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
    const ok=s.ready && !paused;
    const state=s.stale?'已过期':frozen?'执行中':paused?'需要恢复':ok?'全组就绪':'等待检查';
    $('releaseBadge').replaceChildren(span(state,'pill '+(frozen?'blue':ok?'green':'amber')));
    $('releaseTitle').textContent=s.current?'当前版本 '+label(s,s.current):'正在核对各机版本';
    $('releaseHint').textContent=s.message;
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
    if(!info?.portal || !info.configured) {render(null);return}
    try {
      const s=await api('releases');
      if(seq!==revision) return;
      if(s && nodes.some(n=>n?.setup?.group && n.setup.group!==s.group)) throw Error();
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
    lines.push(file?'仅发布到资源服，暂不重启游戏服。':
      restore?'按相反顺序恢复中断批次的旧程序，保留存档。':
      '逐台排空并重启，在线玩家可能短暂重连。请确认新旧版本的协议和存档双向兼容。');
    if(!await confirmChange(titles[op],lines)) return;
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
