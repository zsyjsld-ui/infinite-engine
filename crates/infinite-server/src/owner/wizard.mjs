import {hostButtons} from './host.mjs';
// Only operator-registered sites are eligible. Submit stable configuration
// revisions, never browser-supplied node addresses, keys or filesystem paths.
export function wizard({$,api,confirmChange,esc,pill,icon,serialize,refresh,record,pair}) {
  let nodes=[], names=[], picked=[], size=1, step=0, signature='', submitting=false;
  let frozen='', prepared='', done=false;
  const idle = i => nodes[i]?.setup?.phase==='ready';
  const label = i => esc(names[i]);
  const revision = list => list.map(i=>i+'/'+nodes[i]?.version).join(',');
  const sites = () => nodes.flatMap((n,i)=>n?.setup?[i]:[]);
  const active = i => nodes[i]?.live;
  const matches = (i,j) => nodes[i]?.setup?.match===nodes[j]?.setup?.match;
  const help = text => $('feedback').textContent=text;
  const status = i => active(i)?.maintenance?pill('维护中','amber'):active(i)?pill('主用'):!nodes[i]?pill('不可达','red'):
    nodes[i].stopped?pill('已停止','red'):({
      ready:pill('可部署','blue'),staged:pill('已准备','amber'),
      detached:pill('已移除','grey'),parked:pill(nodes[i].setup.hostError?'加入失败':'已退出',nodes[i].setup.hostError?'red':'grey'),
      draining:pill('正在退出','amber'),joining:pill('正在加入','blue'),retry:pill('退出待确认','red'),running:pill('候选','grey'),blocked:pill('检查存档','red')
    })[nodes[i].setup.phase];
  function diagram(list,preview=false) {
    const first=nodes[list[0]].setup;
    const storage=preview?null:first.storage;
    const voters=storage?.hosts??first.members;
    const single=preview?list.length===1:voters.length===1;
    const primary=list.find(active);
    const ok=primary!==undefined;
    const staged=list.some(i=>nodes[i].setup.phase==='staged');
    const paused=list.every(i=>nodes[i].setup.phase==='parked');
    const split=nodes[list[0]].setup.partitions?.length;
    const owned=list.flatMap(i=>nodes[i].setup.partitions||[]).filter(s=>s.epoch!=='0');
    const title=paused?'所示宿主均已退出':pair.member() && !ok && !staged?'本机为候选节点':preview?(single?'单机部署':'三节点组网'):ok?'服务已接管':staged?'等待完成部署':'等待主节点就绪';
    const root=preview?'部署预览':split?'独立分线 · 当前可见 '+owned.length+' / '+split:ok?'游戏入口 · '+esc(active(primary).socket):pair.member()?'当前未在本机接管':'暂无活动入口';
    const local=list.every(i=>/^(127\.|\[::1\])/.test(nodes[i].setup.address));
    let tip=single?'三份副本保存在同一节点，无法防护整机故障。':
      local?'这些副本使用回环地址，适合本机演练。整机容灾需要三个独立故障域。':'需要三个独立故障域和互通的副本端口。请确认节点不共用同一主机或磁盘。';
    const expected=voters.length;
    const visible=list.filter(i=>voters.includes(nodes[i].id)).length;
    if(pair.member()) tip='请到主控管理台查看全部成员和当前游戏入口。';
    else if(!preview && expected>visible) tip='当前只能观测 '+visible+' / '+expected+' 个副本节点，请检查配对连接或管理隧道。';
    if(storage?.pending) tip='正在迁移存档，已切换至 '+expected+' / 3 台。请保持所有节点在线。';
    if(storage?.hosts?.length===3 && !nodes[list[0]].replicas?.every(x=>x!=null)) {
      tip='副本响应尚未全部确认，请先检查存档和连接。'+tip;
    } else if(storage?.status) tip=esc(storage.status)+'。'+tip;
    if(!preview && split) tip+=' 各分线独立接管。维护将影响本机承载的全部分线。';
    if(!preview && !single) tip+=' 计划整组停服时，先退出所有候选，再维护并保存退出主用。退出接管仍保留存档副本。';
    return `<article class="panel diagram"><div class="head"><h2>${title}</h2>${preview?pill('待确认','blue'):pill('组 '+nodes[list[0]].setup.group,ok?'green':'amber')}</div>
      <div class="body"><div class="hub">${icon('network')}${root}</div>
      <div class="branches ${list.length===1?'solo':''}">${list.map((i,k)=>{
        const s=nodes[i].setup;
        const position=preview?k:voters.indexOf(nodes[i].id);
        const disk=position<0?'接管宿主 · 无投票副本':single?'本机三副本':
          !preview && expected===2 && position===0?'本机两副本':'副本 0'+(position+1);
        return `<div class="branch"><div class="machine"><div class="stat"><strong>${label(i)}</strong>${status(i)}</div>
          <small>${preview?'计划挂载':'配置'} ${+s.maps} 张地图 · 节点 ${+nodes[i].id}</small>
          ${preview?'':(s.partitions||[]).filter(l=>l.epoch!=='0').map(l=>'<div class="lane"><b>地图 '+(+l.map)+' · 线 '+(+l.channel)+'</b>　'+(+l.players)+' 人 · '+(+l.out)+' kbps'+(l.entry?.mode==='Returning'?' · 仅限近期重连':l.entry?.mode==='Slow'?' · 放慢接入':'')+'<small>'+esc(l.socket)+' · 代次 '+esc(l.epoch)+'</small></div>').join('')}
          <div class="disk">${icon('disk')}${disk}<span>${position<0?(active(i)?esc(active(i).socket):s.port?'游戏端口 '+(+s.port):'接管时分配端口'):esc(s.address)}</span></div>
          ${preview || pair.readonly()?'':'<div class="row hostControls">'+hostButtons(nodes[i],i)+'</div>'}</div></div>`;
      }).join('')}</div><p class="note">${tip}</p>${preview?'':'<div class="row end"><button type="button" class="link" data-page="home">查看运行总览 ›</button></div>'}</div></article>`;
  }
  function drawGroups() {
    const groups=new Map();
    for(const i of sites()) {
      const s=nodes[i].setup;
      if(!s.group) continue;
      if(!groups.has(s.group)) groups.set(s.group,[]);
      groups.get(s.group).push(i);
    }
    $('topology').innerHTML=[...groups.values()].map(list=>diagram(list.sort((a,b)=>Number(!!nodes[a].setup.extra)-Number(!!nodes[b].setup.extra) || nodes[a].id-nodes[b].id))).join('');
  }
  function choose() {
    const available=sites().filter(idle);
    const staged=sites().find(i=>nodes[i].setup.phase==='staged');
    if(staged!==undefined) {
      const s=nodes[staged].setup;
      size=s.members.length;
      picked=s.members.map(id=>sites().find(i=>nodes[i].id===id && matches(staged,i) &&
        (idle(i)||nodes[i].setup.group===s.group))).filter(i=>i!==undefined);
    } else {
      const first=available.find(i=>available.filter(j=>matches(i,j)).length>=size)??available[0];
      picked=first===undefined?[]:available.filter(i=>matches(first,i)).slice(0,size);
    }
  }
  function select() {
    const split=sites().some(i=>idle(i)&&nodes[i].setup.partitions?.length);
    if(pair.group()) size=3;
    const resume=sites().some(i=>nodes[i].setup.phase==='staged');
    const mode=(n,title,text)=>`<button type="button" data-size="${n}" class="mode" aria-pressed="${size===n}" ${resume || n===1 && pair.group()?'disabled':''}>
      <span class="icon ${n===1?'blue':'green'}">${icon(n===1?'server':'network')}</span>
      <span><b>${title}</b><small>${text}</small></span></button>`;
    $('stage').innerHTML=`<div class="modes">${mode(1,'单机开服',split?'保留本机三副本，可逐步增加游戏服':'在一个节点启动，适合快速试用')}${mode(3,'三节点组网','每节点一份副本，自动选出主用宿主')}</div>
      <div class="stat"><b>${resume?'继续原组部署':'选择已登记的节点'}</b><small>已选 ${picked.length} / ${size}</small></div>
      <div class="roster">${sites().map(i=>{
        const n=nodes[i], checked=picked.includes(i);
        return `<button type="button" class="site" data-site="${i}" aria-pressed="${checked}" ${resume||!idle(i)?'disabled':''}>
          <span class="choice">${checked?'✓':''}</span><span class="station">${label(i)}<small>${esc(n.setup.address)} · 节点 ${+n.id}</small></span>
          <span class="resources">${+n.next[1]/1000} 核 · ${+n.next[2]/1000} Mbps</span>${status(i)}</button>`;
      }).join('')}</div>`;
    const ready=picked.length===size && picked.every(i=>matches(i,picked[0])) &&
      new Set(picked.map(i=>nodes[i].id)).size===size;
    if(ready && size===1 && !resume && !pair.group()) {
      const start=document.createElement('button');
      start.type='button'; start.className='btn'; start.textContent='按当前配置一键开区';
      start.onclick=async()=>{
        if(submitting || pair.busy()) return;
        const i=picked[0], expected=revision([i]), n=nodes[i];
        submitting=true;
        let error='';
        try {
          if(!await confirmChange('在 '+names[i]+' 单机开区？',[
            n.next[1]/1000+' 核 · '+n.next[2]/1000+' Mbps · '+n.setup.maps+' 张地图',
            '将自动检查端口和配置。开服时三份存档在本机，无法抵御整机故障。'])) return;
          if(!idle(i) || nodes[i].id!==n.id || revision([i])!==expected) throw Error('节点已变化，请刷新核对。');
          await api('check',expected);
          await api('deploy',expected);
          record([names[i]+' · 已提交单机开区']);
        } catch(e) {error=e.message+' 请核对下方部署状态。'}
        finally {
          await refresh().catch(()=>{error='请刷新确认部署结果。'});
          submitting=false; done=true; render(nodes,names);
          if(error) help(error);
        }
      };
      $('stage').append(start);
    }
    $('proceed').disabled=!ready;
    help(!ready?'请选择编号不同、地图清单与组密钥一致的节点。其他机器需要先配对。':resume?
      '上次部署未全部完成。只会继续已确认的组合，保留已创建的副本。':
      size===1?'存档的三份副本位于同一主机，整机故障时无法自动接管。':
      '请把三个节点放在独立主机上。本机演练可以验证选举和切换，无法防护整机故障。');
  }
  function resources() {
    frozen=revision(picked);
    $('stage').innerHTML=picked.map(i=>{
      const n=nodes[i], v=n.next;
      const field=(title,k,unit,min,max,step)=>`<label>${title}<input type="number" id="v-${i}-${k}" required value="${+v[k]/unit}" min="${min}" max="${max}" step="${step}" ${idle(i)?'':'disabled'}></label>`;
      return `<div class="budget"><div class="stat"><b>${label(i)}</b><small>带宽最低 ${+n.netFloor/1000} Mbps</small></div>
        <div class="inputs">${field('出口带宽（Mbps）',2,1000,+n.netFloor/1000,1000000,.001)}
        ${field('CPU 预算（核）',1,1000,.001,1000,.001)}${field('工作线程',0,1,1,64,1)}${field('安全水位（%）',3,100,.01,n.ceiling/100,.01)}</div></div>`;
    }).join('');
    help('已填入节点配置。请按实际购买的带宽或共享份额填写，无法从网卡速度判断套餐。改动会先保存，再进行部署检查。');
  }
  function draw() {
    $('steps').innerHTML=['选择节点','核对资源','确认开服'].map((label,i)=>`<span class="${i<=step?'past':''}"><b>${i<step?'✓':i+1}</b>${label}</span>`).join('');
    $('back').hidden=step===0;
    $('proceed').disabled=false;
    $('proceed').textContent=['下一步','保存并检查','一键部署'][step];
    if(step===0) select();
    if(step===1) resources();
    if(step===2) {
      $('stage').innerHTML=diagram(picked,true);
      help('配置和监听端口已检查。首次部署将固定组成员和存档身份。启动后需等待副本确认和主用节点就绪。');
    }
  }

  $('stage').onclick=e=>{
    const b=e.target.closest('button');
    if(!b || b.disabled || step!==0 || submitting) return;
    if(b.dataset.size) {size=+b.dataset.size;choose()}
    else if(b.dataset.site!==undefined) {
      const i=+b.dataset.site;
      if(size===1) picked=[i];
      else if(picked.includes(i)) picked=picked.filter(j=>j!==i);
      else if(picked.length<size) picked.push(i);
      else return help('请先取消一个已选节点。');
    }
    draw();
  };
  $('back').onclick=()=>{if(step && !submitting){step--;draw()}};
  function changes() {
    return picked.flatMap(i=>{
      const n=nodes[i];
      const v=[1,1000,1000,100].map((unit,k)=>Math.round($('v-'+i+'-'+k).valueAsNumber*unit));
      if(v[1]*v[3]<10000*Math.max(1,n.cpuFloor)) throw Error(names[i]+' 的安全 CPU 预算至少需要 '+Math.max(1,n.cpuFloor)/1000+' 核。');
      return v.some((x,k)=>x!==n.next[k])?[{i,v,version:n.version}]:[];
    });
  }
  $('configure').onsubmit=async e=>{
    e.preventDefault();
    if(submitting || pair.busy() || $('proceed').disabled) return;
    if(step===0) {
      picked.sort((a,b)=>nodes[a].id-nodes[b].id);
      step=1;draw();return;
    }
    submitting=true;
    $('proceed').disabled=$('back').disabled=true;
    let attempted=false, failure='';
    const unchanged=()=>signature===identity() && revision(picked)===(step===1?frozen:prepared);
    try {
      if(!unchanged()) throw Error('节点或配置已变化，请返回上一步重新核对。');
      if(step===1) {
        const edits=changes();
        if(edits.length) {
          const lines=edits.map(({i,v})=>names[i]+' · '+v[2]/1000+' Mbps · '+v[1]/1000+' 核 · '+v[0]+' 线程 · 水位 '+v[3]/100+'%');
          if(!await confirmChange('保存节点配置并检查？',[...lines,'各节点独立保存。即使后续检查未通过，已保存的设置仍会保留。'])) return;
          attempted=true;
          for(const {i,v,version} of edits) {
            await api(i+'/save',version+'\n'+serialize(v));
            record([names[i]+' · 更新开服配置']);
          }
          await refresh();
          if(signature!==identity() || changes().length) throw Error('请重新核对各节点的最新配置。');
        }
        help('正在核对组成员、资源预算和端口…');
        prepared=revision(picked);
        await api('check',prepared);
        step=2;draw();
      } else {
        if(!await confirmChange('确认启动这组节点？',[picked.map(i=>names[i]).join(' · '),'成员和存档身份将固定。请保留各节点数据目录。'])) return;
        help('正在准备副本并检查连通性，请保持页面打开…');
        attempted=true;
        await api('deploy',prepared);
        record(['已提交启动 · '+picked.map(i=>names[i]).join(' · ')]);
        await refresh();
        done=true;
      }
    } catch(err) {
      if(attempted) {
        await refresh().catch(()=>{});
        step=0;
        done=true;
      }
      failure=err.message+(attempted?' 请核对已保存状态。若已准备副本，请恢复原节点连接后继续原组部署。':'');
    } finally {
      submitting=false;
      $('back').disabled=false;
      $('proceed').disabled=false;
      render(nodes,names);
      if(failure) help(failure);
    }
  };
  const identity=()=>JSON.stringify(nodes.map((n,i)=>[names[i],n?.id,n?.setup?.phase,n?.setup?.group,n?.setup?.match]));
  function render(list,labels) {
    const updated=list.some((n,i)=>n?.version!==nodes[i]?.version);
    nodes=list;names=labels;
    const all=sites();
    const link=document.querySelector('nav [data-page=setup]');
    link.hidden=!pair.portal() && !all.length && $('setup').hidden;
    drawGroups();
    if(pair.portal()) {$('guide').hidden=true;return}
    const count=all.filter(idle).length;
    $('discovered').textContent='已发现 '+all.length+' 个节点 · 可部署 '+count+' 个';
    if(submitting) return;
    const changed=identity()!==signature;
    if(changed || done) {
      signature=identity();
      size=pair.group() || all.filter(idle).length>=3 && sites().some(i=>idle(i)&&nodes[i].setup.partitions?.length)?3:1;
      step=0;choose();draw();
      done=false;
    } else if(updated && step===0) select();
    $('guide').hidden=!!pair.member() || all.length>0 && !count && !all.some(i=>nodes[i].setup.phase==='staged');
  }
  return {render,busy:()=>submitting};
}
