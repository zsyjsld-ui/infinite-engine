import {test} from 'node:test';
import assert from 'node:assert/strict';
import {assess,fleet,freshness,mapStatus,transportStatus} from './health.mjs';

import {installationScript} from './pair.mjs';

test('only a local single device field is substituted in the cloud-init download',()=>{
  const template='#!/usr/bin/python3\nMESH_KEY = ""\n';
  const key='tskey-auth-'+'z'.repeat(32);
  assert.equal(installationScript(template),template);
  assert.equal(installationScript(template,key),template.replace('""','"'+key+'"'));
  for(const invalid of ['not-a-key',key+'\nprint(1)',key+'"','x'.repeat(44)])
    assert.throws(()=>installationScript(template,invalid));
  assert.throws(()=>installationScript('#!/usr/bin/python3\n',key));
  assert.throws(()=>installationScript(template+'x'.repeat(16384),key));
});

const host = live=>({world:false,live:{storage:'Healthy',players:50,compute:4000,...live}});
const state = live=>assess(host(live)).result;

test('short host pressure gives scoped advice without masking storage failures',()=>{
  const machine={hosts:1,transport:{steal:true,burst:true,retransmit:true}};
  const brief=assess({...host({}),machine}).result;
  assert.equal(brief.label,'正在保护');
  assert.match(brief.title,/CPU 抢占.*出口突发.*TCP 重传/);
  assert.match(brief.action,/迁移分线/);
  assert.equal(assess({...host({failed:1}),machine}).result.title,'存档写入失败');
  assert.match(transportStatus({hosts:1,transport:{burst:true}}).action,/资源服/);
  assert.match(transportStatus({hosts:1,transport:{retransmit:true}}).action,/其他连接/);
  assert.match(transportStatus({hosts:1,transport:{recovering:true}}).title,/恢复/);
  for(const m of [null,{}, {hosts:1,transport:null}, {hosts:1,transport:{retryPeak:19}},
    {...machine,hosts:0}]) assert.equal(transportStatus(m),null);
});

test('healthy and standby nodes remain distinct from missing or unsampled nodes',()=>{
  assert.equal(state({}).color,'green');
  assert.equal(state({compute:null}).color,'grey');
  assert.equal(assess(null).result.title,'管理入口不可达');
  const candidate={world:true,replicas:['1','1','1']};
  assert.equal(assess(candidate).result.label,'待命');
  assert.equal(fleet([candidate],['B']).result.color,'red');
  assert.equal(fleet([candidate],['B'],{member:true}).result.color,'grey');
  assert.equal(fleet([host({}),candidate],['A','B']).result.color,'green');
  const setup={phase:'running',group:5,members:[1,2,3]};
  const group=[{...host({}),setup},{...candidate,setup,replicas:null}];
  assert.equal(fleet(group,['A','B'],{member:true}).result.color,'grey');
  assert.equal(fleet(group,['A','B']).result.color,'amber');
  assert.equal(fleet([host({})],['A'],{readOnly:true}).result.color,'amber');
});

test('prioritize archive integrity across nodes, irrespective of list order',()=>{
  const nodes=[host({busy:true}),host({warningKind:'DelayedAcks'}),host({failed:1})];
  const names=['A','B','C'];
  const before=fleet(nodes,names);
  assert.equal(before.result.index,2);
  assert.equal(before.result.title,'存档写入失败');
  assert.equal(before.result.color,'red');
  assert.match(before.result.action,/磁盘/);
  assert.equal(fleet(nodes.toReversed(),names.toReversed()).result.scope,'C');
  nodes[0].replicas=['1',null,null];
  assert.equal(fleet(nodes,names).result.rank,100);
  nodes[0].replicas=['1','1',null];
  assert.equal(fleet(nodes,names).result.index,2);
});

test('differentiate ACK delays from bandwidth limits and keep automatic recovery quiet',()=>{
  assert.match(state({warningKind:'DelayedAcks',warning:'old snapshot',saturated:true}).action,/丢包/);
  assert.match(state({warningKind:'LocalLimit'}).action,/资源服/);
  assert.match(state({warningKind:'SharedLimit'}).action,/同组/);
  assert.match(state({pressure:'Scheduling'}).action,/同机/);
  assert.match(state({pressure:'Connections'}).action,/分流/);
  assert.equal(state({effort:'Reduced'}).color,'blue');
  assert.equal(state({storage:'Recovering'}).color,'blue');
  assert.equal(state({thinned:true}).color,'blue');
  assert.equal(state({effort:'Paused'}).color,'amber');
  assert.equal(state({warning:'旧版节点告警'}).color,'amber');
  assert.equal(assess({...host({}),machine:{disk:true}}).result.color,'amber');
  assert.equal(state({storage:'Paused'}).color,'red');
  const recovery={pressure:'Bandwidth'};
  assert.equal(state({recovery}).title,'重连正在限速');
  assert.equal(state({warningKind:'DelayedAcks',recovery}).title,'多人网络确认延迟');
});

test('no green verdict survives a failed, paused, expired or rolled-back refresh',()=>{
  assert.equal(freshness(1000,13000,false,true),null);
  for(const args of [[1000,13001,false,true],[1000,2000,true,true],[1000,1100,false,false],[1000,100,false,true]]) {
    assert.equal(freshness(...args).color,'grey');
  }
});

import {hostButtons,hostAction} from './host.mjs';

test('host controls require maintenance for a primary and reject changes to the observed instance',()=>{
  const setup={phase:'running',group:'a',members:[1],epoch:'9',revision:'1'};
  const n={...host({epoch:'9',players:2}),id:1,setup};
  assert.match(hostButtons(n,0),/开始维护/);
  assert.doesNotMatch(hostButtons(n,0),/退出/);
  n.live.maintenance=true;
  assert.match(hostButtons(n,0),/保存并退出/);
  assert.equal(assess(n).result.title,'维护中');
  const a=hostAction([n],0,'leave');
  assert.equal(a.payload,'host/1/1/9/leave');
  assert.match(a.lines.join(''),/可能停服/);
  assert.ok(!a.valid({...n,setup:{...setup,epoch:'10'}}));
  assert.ok(!a.valid({...n,setup:{...setup,revision:'2'}}));
  assert.equal(hostButtons({...n,live:null},0),'');
});

test('parked, joining and unconfirmed stops are never presented as active or simply missing',()=>{
  const site=(phase,hostError=0)=>({id:2,setup:{phase,group:'a',members:[2],revision:'1',epoch:'0',hostError}});
  assert.match(hostButtons(site('parked'),1),/重新加入/);
  assert.equal(fleet([site('parked')],['B']).result.label,'已暂停');
  assert.equal(assess(site('retry')).result.color,'red');
  assert.match(assess(site('parked',423)).result.action,/端口/);
  assert.match(assess(site('joining')).result.title,/正在加入/);
  assert.match(fleet([site('draining')],['B']).result.title,/存档/);
});

import {aggregate,combatWait} from './host.mjs';

test('battle wait shows the slowest sampled live lane and drops stale observations',()=>{
  const q={p95Us:24520,samples:120,ageMs:800};
  const n={live:{combatQueue:q}};
  assert.equal(combatWait(n),'24.5 ms');
  n.setup={partitions:[
    {slot:1,epoch:'0',combatQueue:{...q,p95Us:600000}},
    {slot:2,epoch:'3',combatQueue:{...q,p95Us:41200}},
    {slot:3,epoch:'4',combatQueue:{...q,p95Us:60000,ageMs:10001}},
    {slot:4,epoch:'5',combatQueue:{...q,p95Us:70000,samples:2}},
    {slot:5,epoch:'6',combatQueue:q},
    {slot:6,epoch:'7'},
  ]};
  assert.equal(combatWait(n),'分线 2 · 41.2 ms');
  assert.equal(combatWait(n,true),'—');
  n.setup.partitions.length=1;
  assert.equal(combatWait(n),'暂无近期样本');
});

test('ingress counters count active partitions once and avoid stale or partial totals',()=>{
  const counters={base:512,limit:512,reduced:false,reductions:2,opens:900,recent:4,
    source:1,global:2,capacity:3,denied:4,active:0,bans:3,invalid:40,rate:2,untracked:0};
  const lane=(slot,ingress)=>({epoch:'42',slot,ingress,out:0,cpu:0,players:2});
  const n={setup:{partitions:[lane(1,counters),lane(2,{...counters,limit:256,reduced:true,active:1}),
    {...lane(3,counters),epoch:'0'}]},live:{ingress:counters}};
  aggregate(n);
  const g=n.live.ingress;
  assert.equal(g.base,1024);
  assert.equal(g.limit,768);
  assert.equal(g.recent,8);
  assert.deepEqual(g.lanes,[2]);
  assert.equal(g.active,1);
  assert.equal(assess(n).result.title,'已临时限制异常来源');
  n.setup.partitions[1].ingress=null;
  aggregate(n);
  assert.equal(n.live.ingress,null);
});

test('historical counts alone do not leave an incident after recovery',()=>{
  const past={recent:0,active:0,bans:48,rate:86,reductions:20,invalid:360,denied:99};
  assert.equal(state({ingress:past}).color,'green');
  assert.equal(state({ingress:{...past,reduced:true}}).color,'blue');
  assert.equal(state({ingress:{...past,recent:32}}).color,'amber');
  assert.equal(state({ingress:{...past,active:4},failed:1}).title,'存档写入失败');
});

test('partition totals share one uplink and expose a missing writer',()=>{
  const archive={pending:4,oldest:50,failed:0,waiting:3,rate:2,deferred:1,storage:'Healthy'};
  const shard={players:6,epoch:'5',out:500,cpu:2200,archive};
  const setup={phase:'running',group:'g',members:[1],partitions:[{...shard,slot:1},{...shard,slot:2}]};
  const n={id:1,setup,live:{recovery:{},target:2500},machine:{ceiling:4000}};
  aggregate(n);
  assert.equal(n.live.players,12);
  assert.equal(n.live.maps,2);
  assert.equal(n.live.out,1000);
  assert.equal(n.live.target,4000);
  assert.equal(n.live.pending,8);
  assert.equal(n.live.recovery.waiting,6);
  n.setup.partitions[1].epoch='0';
  assert.ok(fleet([n],['host']).issues.some(i=>i.title.includes('分线 2')));
});

test('replica diagnostics preserve priority and never report a blocked optional port as loss',()=>{
  const path={id:1,route:'unknown',state:'ready',udp:12,received:0};
  const report=(p,replicas=[1,1,1])=>assess({id:4,setup:{paths:[{...path,...p}]},replicas});
  assert.equal(report({}).issues.length,0);
  assert.equal(report({udp:5,received:1}).issues.length,0);
  assert.match(report({received:9}).result.title,/UDP 回包/);
  assert.match(report({state:'slow',route:'derp'}).result.action,/直连/);
  assert.match(report({state:'recovering'}).result.title,/节点 4 → 副本 1/);
  assert.match(report({state:'stale'}).result.title,/过期/);
  assert.match(report({state:'missing'},[1,null,null]).result.title,/不足两份/);
});

test('relocating a vote distinguishes an expected handoff from majority loss',()=>{
  const storage={hosts:[1,2],pending:true};
  const setup={phase:'running',members:[1],group:'a',storage};
  const n={...host({}),id:1,setup,replicas:['2',null,'2']};
  assert.equal(assess(n).result.title,'正在迁移存档副本');
  assert.equal(assess({...n,replicas:['2',null,null]}).result.title,'存档副本响应不足两份');
  storage.hosts.push(3);
  storage.pending=false;
  assert.equal(assess(n).result.title,'一份存档副本未响应');
  n.replicas=['2','2','2'];
  const other=id=>({...n,id,setup:{...setup,extra:true}});
  assert.equal(fleet([n,other(2),other(4)],['a','b','c']).result.title,'部分节点不可见');
  assert.equal(fleet([n,other(2),other(3)],['a','b','c']).result.color,'green');
});

import {entrySummary} from './health.mjs';

test('shared entry pressure identifies affected slots without summing host counters',()=>{
  const make=(slot,mode)=>({slot,epoch:'3',players:10,out:400,cpu:100,
    entry:{mode,cause:'Egress',tx:4280,hostCpu:82,ends:{read:2,peer:8}}});
  const n={setup:{partitions:[make(1,'Slow'),make(3,'Returning'),{...make(4,'Returning'),epoch:'0'}]},live:{}};
  aggregate(n);
  assert.deepEqual(n.live.entry.ends,{read:4,peer:16});
  assert.deepEqual(n.live.entry.lanes,[3]);
  assert.match(assess(n).result.title,/分线 3 已暂停新增/);
  const summary=entrySummary(n.live.entry).flat().join(' ');
  assert.match(summary,/4.28 Mbps/);
  assert.match(summary,/读端中断 4/);
  assert.equal(assess(n).issues.filter(i=>i.title.includes('中断')).length,1);
  assert.equal(state({entry:{mode:'Open',ends:{peer:200,replaced:125}}}).rank,0);
  assert.deepEqual(entrySummary(null),[]);
});

test('map failure wins over ingress and bandwidth advice even when role storage is healthy',()=>{
  const rows=[[2,18,1,'Application',65000,10,false],[3,19,1,'Confirmed',0,0,false]];
  const bad=host({checkpoints:{count:2,blocked:1,rows},warningKind:'LocalLimit',
    ingress:{active:1,recent:40,reduced:true}});
  assert.ok(assess(bad).issues.some(i=>i.title==='已临时限制异常来源'));
  const issue=fleet([host({}),bad],['A','B']).result;
  assert.equal(issue.index,1);
  assert.equal(issue.color,'red');
  assert.match(issue.title,/地图 18.*槽位 2.*采集出错/);
  assert.match(issue.action,/1 分 5 秒前.*连续失败 10 次.*暂缓升级/);
  const name=issue.title;
  rows[0][4]=90000;
  assert.equal(assess(bad).result.title,name);
  for(const state of ['Application','Missing','InvalidSize','Overdue','Unavailable','Unconfirmed']) {
    const m=mapStatus([2,18,1,state,null,1,true]);
    assert.equal(m.color,'red');
    assert.ok(m.action);
    assert.match(m.detail,/尚无确认/);
  }
  assert.equal(mapStatus([2,18,1,'Skipped',null,0,false]).label,'未提供快照');
  assert.equal(mapStatus([2,18,1,'Skipped',3000,0,false]).label,'沿用上次');
  assert.equal(state({checkpoints:{count:1,blocked:0,rows:[rows[1]]}}).color,'green');
});

import {backupSummary,offsiteSummary,historyView,drillSummary,acceptanceSummary,browserSummary} from './releases.mjs';

test('retained points filter by local date and never change a missing recovery selection',()=>{
  const older='a'.repeat(24),latest='b'.repeat(24);
  const at=Math.floor(new Date(2026,11,18,15,5).getTime()/1000);
  const h={used:1024,available:4*2**30,cap:200*2**30,points:[[at,latest,0],[at-86400,older,10]]};
  assert.equal(historyView(h).row[1],latest);
  assert.equal(historyView(h,'2').row[1],older);
  assert.equal(historyView(h,'held').held,true);
  assert.match(historyView(h,'','2026-12-17').command,new RegExp('--point '+older+'$'));
  assert.equal(historyView(h,'0','',older).command,'');
  assert.equal(historyView(h,'','2026-12-15').points.length,0);
  assert.match(historyView(h).space,/200.0 GiB.*4.0 GiB/);
  assert.equal(historyView({...h,points:[[at,'bad id',1]]}).command,'');
});

test('a new offsite receipt cannot make an old snapshot recent',()=>{
  const ok={age:110,confirmedAge:10,sent:0};
  assert.match(offsiteSummary(ok),/1 分 50 秒.*10 秒前确认.*0 B/);
  assert.match(offsiteSummary({...ok,age:901}),/来源备份过旧/);
  assert.match(offsiteSummary({...ok,age:950,confirmedAge:901}),/未收到确认/);
  assert.match(offsiteSummary(ok,true),/待核实/);
  assert.match(offsiteSummary({unknown:true}),/待核实/);
  assert.match(offsiteSummary(null),/尚无/);
});

test('failed storage and damaged backup checks cannot turn green',()=>{
  for(const [reason,pattern] of [['space',/空间不足.*配额/],['damaged',/校验异常.*vault.py check/]]) {
    const info=backupSummary({ok:false,active:false,at:100,age:0,reason});
    assert.equal(info.recent,false);
    assert.match(info.risk,pattern);
    assert.match(info.risk,/暂停版本切换/);
  }
});

test('backup age comes from the last verified batch and progress estimates only this lane',()=>{
  const b={ok:true,active:true,at:100,age:300,transfer:{
    stage:'transfer',lane:2,count:4,sent:1024,reused:1048576,remaining:2200,rate:1024}};
  const info=backupSummary(b,9999);
  assert.ok(info.recent);
  assert.match(info.transfer,/分线 2\/4.*复用 1.0 MiB.*本线约剩 3 秒/);
  assert.match(info.risk,/5 分 0 秒.*可能丢失/);
  for(const age of [301,-1]) assert.equal(backupSummary({...b,age}).recent,false);
  assert.equal(backupSummary({...b,ok:false}).recent,false);
  assert.equal(backupSummary({at:100,ok:true},401).recent,false);
  assert.equal(backupSummary().recent,false);
  b.transfer.rate=0;
  assert.match(backupSummary(b).transfer,/估算/);
  for(const stage of ['paused','retry','verify']) {
    b.transfer.stage=stage;
    assert.doesNotMatch(backupSummary(b).transfer,/约剩|估算/);
  }
});

test('rehearsal distinguishes an actual boot from history and blocked attempts',()=>{
  const d={status:'passed',ms:6321,estimateMs:7200,samples:3,lanes:4,at:120,point:100,next:86400};
  const ok=drillSummary(d);
  assert.equal(ok.tone,'green');
  assert.match(ok.detail,/8 秒.*4 条分线/);
  assert.match(ok.time,/上次演练.*备份.*下次检查/);
  assert.match(ok.tip,/7 秒.*3 次.*不含.*切换/);
  for(const state of [{historical:true},{status:'failed',stage:'restore'},
                      {status:'waiting',stage:'version'},{status:'running'}]) {
    const view=drillSummary({...d,...state});
    assert.notEqual(view.tone,'green');
    assert.doesNotMatch(view.detail,/预计恢复/);
  }
  assert.match(drillSummary({status:'failed',stage:'isolation'}).tip,/命名空间/);
  assert.match(drillSummary({status:'waiting',stage:'transfer'}).tip,/异地备份.*自动重试/);
  const delayed=drillSummary({status:'waiting',stage:'capacity',reason:'memory',availableMiB:777,requiredMiB:1280});
  assert.equal(delayed.label,'待演练');
  assert.match(delayed.tip,/777 MiB.*1280 MiB.*自动重试/);
});

test('pressure and separate entry checks give the owner actionable, scoped results',()=>{
  const row={firstMs:1000,p95:33,reconnectMs:1300,entryMs:213,resumeEntryMs:395};
  const metrics={classic:row,'3d':row};
  assert.match(browserSummary({status:'passed',mode:'local',storage:'memory',metrics}),/内存盘.*临时环境已清理/);
  assert.match(browserSummary({status:'passed',mode:'local',storage:'disk',metrics}),/临时磁盘目录/);
  assert.match(browserSummary({status:'passed',mode:'split',metrics}),/独立登录.*WSS.*213 毫秒.*395 毫秒/s);
  const bad={status:'failed',mode:'split',stage:'capacity'};
  assert.match(browserSummary({...bad,reason:'memory',availableMiB:201,requiredMiB:512}),/保护.*201 MiB.*512 MiB/);
  assert.match(browserSummary({...bad,reason:'steal'}),/抢占/);
  assert.match(browserSummary({...bad,stage:'cleanup',reason:'health'}),/分线未恢复健康/);
  assert.match(browserSummary({...bad,stage:'socket'}),/回程隧道/);
});

test('a skipped browser check never implies the public entry passed',()=>{
  assert.equal(browserSummary(undefined),'');
  assert.match(browserSummary({status:'disabled'}),/未配置/);
  assert.match(browserSummary({status:'skipped'}),/未运行/);
  assert.match(browserSummary({status:'running'}),/HTTPS.*WSS/);
  const sample={firstMs:1254,p95:34,reconnectMs:2211};
  const metrics={classic:sample,'3d':{...sample,firstMs:1680}};
  assert.match(browserSummary({status:'passed',metrics}),/2.5D.*1.25 秒.*34 毫秒.*3D.*1.68 秒/s);
  assert.match(browserSummary({status:'running',mode:'local'}),/本机临时环境.*未测公网.*开服/);
  assert.match(browserSummary({status:'passed',mode:'public',metrics}),/临时 HTTPS 入口.*临时环境已清理/);
  assert.match(browserSummary({status:'failed',mode:'local',stage:'endpoint'}),/回环端口/);
  assert.match(browserSummary({status:'failed',mode:'public',stage:'cleanup'}),/未正常结束/);
  for(const stage of ['page','socket']) {
    const message=browserSummary({status:'failed',mode:'local',stage});
    assert.match(message,/本机.*未测公网.*临时/);
    assert.doesNotMatch(message,/HTTPS|WSS|证书/);
  }
  const bad={status:'failed',stage:'performance',view:'3d',metric:'p95',metrics,previous:12};
  assert.match(browserSummary(bad),/3D.*未通过.*P95 34 毫秒.*上次 12/);
  assert.match(browserSummary({...bad,stage:'version'}),/目标程序不符/);
});

test('release checks separate tested content from deployment and name the failing step',()=>{
  const check={status:'running',scope:'backup',ms:18342,at:123};
  assert.match(acceptanceSummary(check,'next').detail,/异地备份.*线上服务继续运行/);
  const good=acceptanceSummary({...check,status:'passed',scope:'synthetic'},'v2');
  assert.match(good.title,/最近验收通过.*v2/);
  assert.match(good.detail,/隔离测试存档.*19 秒.*断线重连/);
  assert.match(good.detail,/未验证版本回退/);
  assert.match(acceptanceSummary({...check,status:'passed',probe:'save-roundtrip-v1'},'v2').detail,
    /原版已读回目标版存档/);
  for(const [stage,reason] of Object.entries({login:'登录',enter:'进图',map:'切图',rollback:'保留现用版本',
    reconnect:'重连',save:'读回',resume:'恢复',changed:'发生变化'})) {
    const result=acceptanceSummary({...check,status:'failed',stage},'v2');
    assert.match(result.title,/未通过/);
    assert.ok(result.detail.includes(reason) && result.detail.includes('停服前拦截'));
  }
});

import {deliverySummary} from './releases.mjs';

test('live origin status separates pending settings, shortfall, anonymous sources and client samples',()=>{
  const state={online:true,applied:true,target:5000,active:4,liveFloor:2048,anonymous:1,used:2340};
  assert.equal(deliverySummary({online:false}).badge,'未连接');
  assert.equal(deliverySummary({...state,applied:false}).badge,'等待生效');
  const constrained=deliverySummary(state);
  assert.equal(constrained.badge,'带宽不足');
  assert.match(constrained.load,/匿名来源/);
  assert.match(constrained.alert,/1250 kbps/);
  const normal=deliverySummary({...state,liveFloor:0,exchange:{sourceBytes:1,peerBytes:1048576,p95:1400,samples:3,uploaders:2}});
  assert.match(normal.usage,/全员供给/);
  assert.match(normal.peers,/1.0 MiB.*1.40 秒/);
  const slow=deliverySummary({...state,liveFloor:0,slowReceipts:true,originMedian:211,
    originPlayers:23,exchange:{sourceBytes:1,peerBytes:2,uploaders:4}});
  assert.equal(slow.badge,'回源偏慢');
  assert.equal(slow.tone,'amber');
  assert.match(slow.alert,/211 kbps.*代理/);
  assert.match(slow.peers,/23 个账号/);
});

test('automatic delivery identifies actual supply, explains pressure and suppresses obsolete reasons',()=>{
  const d={online:true,auto:true,applied:true,target:4400,active:5,liveFloor:1024,
    used:2990,total:4280,reason:'出口持续繁忙，优先互传并按人补给'};
  const limited=deliverySummary(d);
  assert.match(limited.usage,/自动.*按需托底.*1024/);
  assert.match(limited.reason,/持续繁忙/);
  assert.match(limited.load,/总发送 4.3 Mbps/);
  assert.match(limited.alert,/880 kbps.*均分/);
  assert.match(deliverySummary({...d,liveFloor:0}).usage,/自动.*全员供给/);
  assert.equal(deliverySummary({...d,auto:false}).reason,'');
  assert.equal(deliverySummary({...d,applied:false}).reason,'');
});
