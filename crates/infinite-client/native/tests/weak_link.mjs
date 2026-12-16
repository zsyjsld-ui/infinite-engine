// Independent from the production UI. Each run uses a fresh local origin.
import { SpriteView } from './web/renderer.mjs';
import { crowdScene, battleFrame } from './examples/crowd-view.mjs';
import { AssetDelivery } from './web/delivery.mjs';
import { AssetRelease } from './web/asset-release.mjs';

const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
const tick = () => new Promise(requestAnimationFrame);
const now = () => performance.now();
const api = async path => {
  const response = await fetch(path);
  if (!response.ok) throw Error(path);
  return response.json();
};

function summarize(frames, samples, battle) {
  const rtt = samples.filter(([at]) => at >= battle).map(([,ms]) => ms);
  if (rtt.length < 20 || frames.length < 30) throw Error('insufficient foreground samples ('+frames.length+' frames, '+rtt.length+' replies)');
  const first = rtt[0];
  rtt.sort((a,b) => a-b);
  const slow = frames.sort((a,b) => b-a).slice(0,Math.ceil(frames.length/100));
  return {
    firstCombatMs:first, combatP95Ms:rtt[Math.ceil(.95*rtt.length)-1],
    minimumFps:1000/slow[0], lowFps:1000*slow.length/slow.reduce((a,b) => a+b,0)
  };
}

async function measure() {
  const config = await api('/init');
  const canvas = document.querySelector('canvas');
  let cur = crowdScene(100,true);
  const view = new SpriteView(canvas,cur.scene);
  const gl = view.gl;
  const info = gl.getExtension('WEBGL_debug_renderer_info');
  const gpu = gl.getParameter(info?.UNMASKED_RENDERER_WEBGL ?? gl.RENDERER);
  const link = {clockMs:64,jitterMs:0,samples:0,echo:0};
  const delivery = new AssetDelivery({fetcher:(url,o) => fetch(url,{
    ...o,headers:{...o.headers,Authorization:'Bearer '+config.token}
  })});
  const socket = new WebSocket('ws://127.0.0.1:'+config.port+'/');
  await new Promise((resolve,reject) => {
    socket.onopen=resolve;
    socket.onerror=()=>reject(Error('WebSocket unavailable'));
  });
  const frames = [], samples = [];
  let start, previous, last=64, animation, error;
  const timer = setInterval(()=>socket.send(String(now())),50);
  socket.onmessage = m => {
    const at = Number(m.data), rtt = now()-at;
    if (start && at>=start) samples.push([at,rtt]);
    link.clockMs=link.clockMs*.75+rtt*.25;
    link.jitterMs=link.jitterMs*.75+Math.abs(last-rtt)*.25;
    link.samples++;
    link.echo++;
    last=rtt;
  };
  function draw() {
    const at = now(), gap = previous ? at-previous : 16;
    previous=at;
    const data=battleFrame(cur.options,cur.scene.spawn,at);
    view.draw(cur.scene.spawn,at,data);
    if (view.combatStats.input!==302 || view.combatStats.particlesIn!==1600 ||
        document.hidden || gl.isContextLost()) error='invalid foreground workload';
    if (start) frames.push(gap);
    link.buffered=socket.bufferedAmount;
    delivery.gameFrame(link,gap,now()-at,false);
    animation=requestAnimationFrame(draw);
  }
  const upload = config.mode==='tx';
  const visibility=()=>{if(document.hidden) error='test page went into background'};
  document.addEventListener('visibilitychange',visibility);
  try {
    animation=requestAnimationFrame(draw);
    await wait(1050);
    delivery.connecting();
    delivery.participate(config.on,config.on && upload);
    const release=await AssetRelease.open(config.pin,{delivery});
    await release.importPack(await (await fetch('/browser.iepack')).blob());
    if (config.on) {
      const deadline=now()+15000;
      while (!(delivery.status().connected && (await api('/status')).connected)) {
        if (now()>deadline) throw Error('no direct connection');
        await wait(120);
      }
    } else await wait(1800);
    await wait(350);
    if (config.on && upload && !delivery.rate()) throw Error('upload guard not ready');
    start=now();
    const load=upload ? api('/load') : release.read('/map.bin').then(async buffer=>{
      const bytes = new Uint8Array(buffer);
      if (!bytes.every((x,i)=>x===(i&255))) throw Error('map data');
      cur=crowdScene(100,true);
      cur.scene.spawn.x+=bytes[7];
      view.switchScene(cur.scene);
      await tick();
      await tick();
    });
    const completed=load.then(()=>({elapsed:now()-start}),failure=>({failure}));
    // In the slow sender case give the native receiver time to exit first.
    await wait(upload && config.slow ? 1400 : 450);
    const battle=now();
    delivery.combat();
    socket.send(String(battle));
    const stopped=delivery.status();
    const {elapsed:waitMs,failure}=await completed;
    if (failure) throw failure;
    await wait(Math.max(550,3500-waitMs));
    const report=await api('/done');
    const after=delivery.status();
    if (error) throw Error(error);
    if (stopped.uploadKbps || after.uploadKbps || stopped.sentBytes!==after.sentBytes)
      throw Error('combat did not suspend upload');
    if (!config.on && (report.origin!==262144 || report.paths.some(x=>x.bytes)))
      throw Error('invalid origin control');
    const verified=release.snapshot().peerBytes+report.native.peer_bytes;
    if (config.on && (report.paths[upload?0:1].bytes<2048 || !verified))
      throw Error('no verified peer contribution');
    const earlyExits=upload?report.native.early_exits:after.earlyExits;
    const resumed=upload?report.native.resumed_bytes:after.resumedBytes;
    const senderCap=upload?after.uploadCapKbps:report.native.upload_cap_kbps;
    const repaired=earlyExits===1 && resumed>0 && resumed===verified && resumed+report.origin===262144;
    if (config.on && config.slow && !repaired) throw Error('early exit or verified suffix repair failed');
    // A real game queue can also activate the guard in the default profile.
    // Only a confirmed cap below the origin, plus exact repair, qualifies.
    const protectedExit=!config.fast && !upload && senderCap===512 && repaired;
    if (config.pressure && !protectedExit) throw Error('upload pressure was not relieved');
    if (config.on && !config.slow && !upload && !protectedExit && (earlyExits || report.origin))
      throw Error('unexpected origin fallback '+JSON.stringify({
        earlyExits,waitMs,verified,origin:report.origin,paths:report.paths,
        uploadKbps:report.native.upload_kbps,cap:report.native.upload_cap_kbps
      }));
    return {gpu, ...summarize(frames,samples,battle),
      [upload?'nativeReadMs':'mapChangeMs']:waitMs, verifiedPeerBytes:verified,
      earlyExits,resumed,senderCap,protectedExit,originKbps:upload?report.native.origin_kbps:after.originKbps,
      originBytes:report.origin, paths:report.paths};
  } finally {
    cancelAnimationFrame(animation);
    document.removeEventListener('visibilitychange',visibility);
    clearInterval(timer);
    socket.close();
    delivery.close();
  }
}

const output=document.querySelector('pre');
measure().then(metrics=>{
  output.textContent='PASS\n'+JSON.stringify(metrics,(_,n)=>typeof n==='number'?Number(n.toFixed(2)):n,2);
},error=>{ output.textContent='FAIL · '+error.message; });
