import {explain} from './client-health.mjs';

const strategies = {
  balanced:'综合调节', cpu:'优先减轻动画计算', gpu:'优先降低绘制分辨率',
  assets:'优先处理当前资源', memory:'限制并发与纹理驻留', fixed:'固定画质',
};
const css = `
#health-result {box-sizing:border-box;background:#11252a;color:#e2f3ed;border:1px solid #46605d;
  width:min(560px,94vw);max-height:88vh;overflow:auto;border-radius:16px;padding:clamp(14px,4vw,26px);
  font:14px/1.55 system-ui,sans-serif;box-shadow:0 15px 60px #0006;user-select:text}
#health-result::backdrop {background:#060d12a8}
#health-result h2 {margin:0 0 6px;font-size:21px;color:#83e6d2}
#health-result p {margin:8px 0;color:#bdd4d1}
#health-result .readings {display:grid;grid-template-columns:repeat(3,minmax(0,1fr));gap:6px;margin:14px 0}
#health-result .reading {padding:10px;background:#1c363b;border-radius:9px;font-size:12px}
#health-result strong {display:block;color:#f3e4ad;font-size:clamp(16px,4vw,22px);font-variant-numeric:tabular-nums}
#health-result .actions {display:flex;flex-wrap:wrap;gap:8px;margin-top:16px}
#health-result button {font:inherit;color:inherit;padding:8px 12px;border:1px solid #46605d;background:#203d40;border-radius:7px}
#health-result button:last-child {margin-left:auto;background:#9be0c9;color:#102522}
#health-result table {width:100%;border-collapse:collapse;font-size:13px;font-variant-numeric:tabular-nums}
#health-result td,#health-result th {padding:5px 2px;text-align:right;border-bottom:1px solid #385253}
#health-result :is(td,th):first-child {text-align:left}
#health-result small {display:block;color:#a6c1bf;font-size:12px;margin-top:12px}
`;

function element(parent,tag,text,cls) {
  const node=document.createElement(tag);
  if (text!=null) node.textContent=text;
  if (cls) node.className=cls;
  parent.append(node);
  return node;
}

export function saveReport(report) {
  const url=URL.createObjectURL(new Blob([JSON.stringify(report,null,2)],{type:'application/json'}));
  const a=document.createElement('a');
  a.href=url;
  a.download='infinite-health.json';
  a.click();
  setTimeout(()=>URL.revokeObjectURL(url),1000);
}

function present(report,restart) {
  const panel=element(document.body,'dialog');
  panel.id='health-result';
  panel.setAttribute('aria-labelledby','health-title');
  panel.addEventListener('close',()=>panel.remove(),{once:true});
  panel.addEventListener('keydown',event=>event.stopPropagation());
  element(panel,'style',css);
  const labels=report.issues.map(code=>explain(code)[0]);
  element(panel,'h2',labels.join(' · ')).id='health-title';
  const modes=report.modes.map(x=>x==='3d'?'自由视角 3D':'经典 2.5D');
  element(panel,'p',modes.join(' / ')+'　'+(report.activeMs/1000).toFixed(1)+' 秒 · '+report.frames+' 帧');
  const metrics=element(panel,'div',null,'readings');
  for (const [name,value] of [['平均帧率',report.fps.toFixed(1)],['长帧 ≥50 ms',report.longFrames],
      ['最长连续长帧',report.longestRun]]) {
    element(element(metrics,'div',name,'reading'),'strong',value);
  }
  for (const advice of report.advice) element(panel,'p',advice);
  const table=element(panel,'table');
  const header=element(table,'tr');
  for (const label of ['耗时 · ms','中位数','P95','P99']) element(header,'th',label);
  for (const [key,name] of [['gap','帧间隔'],['cpu','主线程提交'],['gpu','GPU 绘制'],
      ['decode','数据包处理'],['uploadMs','纹理上传'],['clockMs','链路回执'],['jitterMs','回执抖动']]) {
    const row=element(table,'tr');
    element(row,'td',name);
    const h=report.timing[key];
    if (!h) element(row,'td','未采到').colSpan=3;
    else for (const p of ['p50','p95','p99']) {
      const value=h[p];
      element(row,'td',value>0 && value<0.1 ? value.toFixed(3) : value.toFixed(1));
    }
  }
  if (report.cpuLimitedFrames)
    element(panel,'p','主线程持续繁忙，已在 '+report.cpuLimitedFrames+' 帧中减少次要工作。');
  if (report.delayedFrames)
    element(panel,'p','有 '+report.delayedFrames+' 个长帧间隔超出上次提交耗时至少 80 ms。请结合浏览器性能跟踪检查后台任务和画面呈现。');
  const cut=report.transition;
  if (cut?.frames>1) {
    const checks=cut.fenceChecks ? ' · GPU 等待期间限制次要上传 '+cut.pacedFrames+' 帧' : '';
    element(panel,'p','最近切图至首帧提交 '+cut.firstSubmitMs.toFixed(1)+' ms · 前 '+cut.frames+
      ' 帧最长提交间隔 '+cut.peakSubmitGapMs.toFixed(1)+
      ' ms · ≥50 ms '+cut.longGaps+' 次'+checks);
  }
  const policy=Object.keys(report.strategies).map(k=>strategies[k]).join(' / ');
  element(panel,'p','采样策略　'+policy+' · 最低绘制比例 '+Math.round(report.minScale*100)+'%');
  const size=report.peakTextureBytes;
  const peak=size<1048576 ? Math.ceil(size/1024)+' KiB' : (size/1048576).toFixed(1)+' MiB';
  element(panel,'p','纹理峰值 '+peak+' · 驱逐 '+
    report.evictions+' 次 · 最大排队 '+report.peakQueue+' 项');
  if (report.peakBufferedBytes) element(panel,'p','发送排队峰值 '+(report.peakBufferedBytes/1024).toFixed(1)+' KiB');
  element(panel,'small','P95 表示约 95% 的样本耗时不超过该值。回执包含服务器处理和本机调度时间。纹理峰值仅估算 2.5D 图集、角色画布贴图和预加载纹理。报告只保存在本机。');
  const buttons=element(panel,'div',null,'actions');
  element(buttons,'button','重新体检').onclick=()=>{panel.close();restart();};
  element(buttons,'button','保存报告').onclick=()=>saveReport(report);
  element(buttons,'button','关闭').onclick=()=>panel.close();
  panel.showModal();
}

// A small, visible busy signal can keep the desktop compositor updating
// independently when 2D submissions take several refresh periods. No extra
// game frames or timers. Bound each animation in case the host stops drawing.
export function pressureSignal(button,view,{animatePressure, navigator=globalThis.navigator,
    reduced=globalThis.matchMedia?.('(prefers-reduced-motion: reduce)')}={}) {
  const platform=navigator?.userAgentData?.platform ?? navigator?.platform;
  const animate=animatePressure ?? (platform==='Windows' || platform==='Win32');
  const title=button.title;
  let anchor, dot, animation, failed=false, until=0, checkAt=0;
  function stop() {
    animation?.cancel();
    animation=null;
    anchor?.remove();
    anchor=dot=null;
    button.title=title;
    until=checkAt=0;
  }
  return function update(now) {
    // Two repeated overruns give the compositor an earlier start than
    // quality relief. Bridge a brief sampler reset during a live map cut.
    const budget=view.resourceBudget;
    const eligible=view.adaptiveQuality && now!=null && !view.worldRenderer && !view.pixelLevel &&
      !view.cache?.gpuBusy && !view.health.issues?.includes('gpu') && !button.ownerDocument.hidden;
    if (eligible && budget.overruns>=2 && budget.lastCost>=24) until=now+450;
    if (!eligible || !(now<until)) {
      if (dot) stop();
      return;
    }
    if (!dot) {
      anchor=button.ownerDocument.createElement('span');
      anchor.setAttribute('aria-hidden','true');
      anchor.style.cssText='position:relative;display:inline-block;width:0;vertical-align:top;pointer-events:none';
      dot=button.ownerDocument.createElement('i');
      dot.style.cssText='position:absolute;left:1px;top:-3px;width:6px;height:6px;border-radius:50%;background:#ffc669';
      anchor.append(dot);
      button.title='主线程繁忙。'+title;
    }
    if (anchor.parentNode!==button) button.append(anchor);
    // Avoid querying live media and animation state on every game frame.
    if (!animate || failed || !dot.animate || now<checkAt) return;
    checkAt=now+250;
    if (reduced?.matches || navigator?.connection?.saveData || navigator?.userAgentData?.mobile) {
      animation?.cancel();
      animation=null;
    } else if (!animation || animation.playState==='finished') {
      try {
        animation=dot.animate([{opacity:1},{opacity:.35}],{duration:700,iterations:6,direction:'alternate'});
      } catch { failed=true; }
    }
  };
}

// Refresh from the existing render loop. No polling timer or extra RAF loop.
export function attachHealth(button, view, beforeOpen, options) {
  if (!button || !view?.health) return null;
  const health=view.health;
  let label;
  function refresh() {
    const run=health.run;
    const next=run ? '体检 '+Math.ceil((run.duration-run.stats.elapsed)/1000)+' 秒 · 取消' :
      health.report ? '查看体检结果' : '一键体检';
    if (next!==label) button.textContent=label=next;
    signal(view.lastDrawNow);
  }
  function start() {
    health.start();
    refresh();
  }
  button.title='在前台采集 10 秒，建议正常移动或战斗';
  const signal=pressureSignal(button,view,options);
  button.onclick=()=>{
    if (health.run) {
      health.cancel();
      refresh();
    } else if (health.report) {
      beforeOpen?.();
      present(health.report,start);
    } else start();
  };
  refresh();
  return refresh;
}
