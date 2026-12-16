// Runs against a trusted HTTPS test site or an ephemeral loopback site. No
// deployment key, browser profile, screenshot or session data is persisted.
import {createRequire} from 'node:module';
import {setTimeout as sleep} from 'node:timers/promises';
import {performance} from 'node:perf_hooks';

let stage='environment', view, browser;
const check=ok=>{if(!ok) throw Error('check failed')};
const elapsed=start=>Math.max(1,Math.round(performance.now()-start));

async function scene(cfg,mode) {
  view=mode;
  const origin=cfg.origin;
  const url=origin+(mode==='classic'?'/classic/':'/3d/');
  const context=await browser.newContext({
    viewport:{width:1280,height:720},deviceScaleFactor:1,serviceWorkers:'block',
  });
  try {
    const local=cfg.local===true;
    if(local) {
      check(/^http:\/\/127\.0\.0\.1:[1-9]\d{0,4}$/.test(origin));
    } else check(origin.startsWith('https://'));
    if(cfg.assets) await context.route('**/*',route=>{
      const request=route.request(),url=new URL(request.url());
      if(url.origin!==origin) return route.abort();
      if(!url.pathname.startsWith('/assets/')) return route.continue();
      return route.continue({headers:{...request.headers(),'X-Infinite-Preview':cfg.assets}});
    });
    await context.addCookies([{name:local?'infinite-preview':'__Host-infinite',value:cfg.cookie,
      url:origin+'/',httpOnly:true,secure:!local,sameSite:'Strict'}]);
    if(cfg.socketCookie) {
      const game=new URL(cfg.games[0]);
      check(!local && game.protocol==='wss:' && game.hostname!==new URL(origin).hostname);
      await context.addCookies([{name:'__Host-infinite-ws',value:cfg.socketCookie,
        url:'https://'+game.host+'/',httpOnly:true,secure:true,sameSite:'Strict'}]);
    }
    // Keep the native socket. Retain only a way to interrupt it.
    await context.addInitScript(()=>{
      const Native=WebSocket;
      let current;
      window.WebSocket=class extends Native {
        constructor(...args) {super(...args);current=this}
      };
      Object.defineProperty(window,'__interruptGame',{value:()=>current?.close(4000)});
      Object.defineProperty(window,'WebTransport',{value:undefined});
    });
    const page=await context.newPage();
    const network=await context.newCDPSession(page);
    await network.send('Network.enable');
    const entry=[];
    let error, grants=0, connected=0, lease, epoch, last, closed=0, issued;
    const fail=reason=>{error??=reason};
    page.on('pageerror',()=>fail('script'));
    page.on('crash',()=>fail('script'));
    page.on('response',response=>{
      const path=new URL(response.url());
      if(path.pathname!=='/session') return;
      if(path.origin!==origin || response.status()!==200) return fail('login');
      const headers=response.headers();
      if(headers['x-infinite-build']!==cfg.build) return fail('version');
      if(!headers['cache-control']?.includes('no-store')) return fail('login');
      issued=performance.now();
      grants++;
    });
    page.on('websocket',ws=>{
      const target=new URL(ws.url());
      if(target.pathname!=='/line/'+cfg.slot+'/ws') return;
      if(target.search || target.hash || !cfg.games.includes(target.origin) || target.protocol!==(local?'ws:':'wss:')) return fail('socket');
      if(!grants || grants!==connected+1) return fail('login');
      let sent=false, welcome=false;
      last=ws;
      // Report an unreachable game relay before a retry is mistaken for
      // a duplicated session grant. The deliberate disconnect happens later.
      ws.on('socketerror',()=>{if(!welcome) fail('socket')});
      ws.on('close',()=>{closed++;if(!welcome) fail('socket')});
      ws.on('framesent',({payload:p})=>{
        if(sent) return;
        sent=true;
        if(!Buffer.isBuffer(p) || p.length!==76 || p.toString('ascii',0,4)!=='NC01' ||
          p[4]!==7 || p.readBigUInt64LE(8)!==BigInt(cfg.account) ||
          lease===p.readBigUInt64LE(16)) return fail('ticket');
        lease=p.readBigUInt64LE(16);
      });
      ws.on('framereceived',({payload:p})=>{
        if(welcome) return;
        if(!sent || !Buffer.isBuffer(p) || p.length<96 || p.toString('ascii',0,4)!=='NB01' ||
          p[4]!==128 || p.readBigUInt64LE(16)!==BigInt(cfg.account) ||
          p.readBigUInt64LE(8)<=(epoch??0n)) return fail('ticket');
        epoch=p.readBigUInt64LE(8);
        welcome=true;
        entry.push(elapsed(issued));
        connected++;
      });
    });
    const assertHealthy=()=>{
      if(error) {stage=error;check(false)}
      check(page.url()===url);
    };
    async function ready(round) {
      const until=performance.now()+20000;
      let first;
      while(performance.now()<until) {
        assertHealthy();
        const r=await page.evaluate(()=>{
          // Exercise a new player's direct download. Never opt the test
          // account into peer connections or select files on the host.
          const prompt=document.querySelector('dialog[data-infinite-delivery][open]');
          if (prompt && !prompt.querySelector('input:checked')) prompt.querySelector('button')?.click();
          const d=window.infiniteDiagnostics?.(),v=d?.renderer;
          return {version:d?.loader?.assets?.version,projection:v?.projection,
            epoch:d?.lastSample?.epoch,tick:d?.lastSample?.tick,frames:d?.metrics.frames,
            drawn:v?.drawCalls>0,failed:v?.failures?.length||d?.loader?.assets?.corrupt,
            error:!!document.getElementById('error').textContent,
            visible:getComputedStyle(document.getElementById('loading')).display==='none'};
        });
        if(r.version && r.version!==cfg[mode] || r.failed) {stage='assets';check(false)}
        stage=round===2?'reconnect':!r.version?'assets':!grants?'login':!connected?'socket':'display';
        check(!r.error);
        if(connected===round && grants===round && closed===round-1 && !last.isClosed() &&
            r.version===cfg[mode] && r.projection===mode && r.visible && r.drawn &&
            r.epoch===String(epoch) && r.tick!=null) {
          first??=r;
          if(r.frames>first.frames && r.tick!==first.tick) return;
        }
        await sleep(80);
      }
      check(false);
    }
    stage='page';
    const start=performance.now();
    const doc=await page.goto(url,{waitUntil:'domcontentloaded',timeout:15000});
    check(doc?.status()===200);
    await ready(1);
    const firstMs=elapsed(start);
    stage='display';
    // Probe the actual composite (including a separate 3D canvas), away
    // from the diagnostic HUD. Draw calls alone cannot detect a blank view.
    async function picture() {
      const png=await page.screenshot({clip:{x:384,y:216,width:512,height:288},timeout:4000,
        style:'body > :not(canvas):not(:has(canvas)) { visibility:hidden !important }'});
      check(await page.evaluate(async bytes=>{
        const bitmap=await createImageBitmap(new Blob([Uint8Array.from(atob(bytes),x=>x.charCodeAt(0))]));
        const c=new OffscreenCanvas(128,72).getContext('2d');
        c.drawImage(bitmap,0,0,128,72);
        bitmap.close();
        const data=c.getImageData(0,0,128,72).data;
        // A single HUD corner or a spinner must not count as the scene.
        const varied=new Set();
        for(let i=4;i<data.length;i+=4) {
          const distance=Math.abs(data[i]-data[i-4])+Math.abs(data[i+1]-data[i-3])+Math.abs(data[i+2]-data[i-2]);
          if(distance>12 && i%512) varied.add(Math.floor(i/128)%4+4*Math.floor(i/(512*18)));
        }
        return varied.size>=3;
      },png.toString('base64')));
    }
    await picture();
    stage='performance';
    const p95=await page.evaluate(async()=>{
      const end=performance.now()+8000, gaps=[];
      let prev,frames;
      while(performance.now()<end && gaps.length<40) {
        const now=await new Promise(requestAnimationFrame);
        const n=window.infiniteDiagnostics().metrics.frames;
        if(frames===n) continue;
        if(prev) gaps.push(now-prev);
        prev=now;frames=n;
      }
      return gaps.length<40 ? 0 : Math.ceil(gaps.sort((a,b)=>a-b)[37]);
    });
    check(p95>0);
    assertHealthy();
    stage='reconnect';
    check(connected===1 && closed===0);
    await context.setOffline(true);
    await page.evaluate(()=>window.__interruptGame());
    await sleep(650);
    const resume=performance.now();
    await context.setOffline(false);
    await network.send('Network.emulateNetworkConditions',{
      offline:false,latency:120,downloadThroughput:625000,uploadThroughput:125000,
    });
    await ready(2);
    const reconnectMs=elapsed(resume);
    stage='display';
    await picture();
    assertHealthy();
    check(connected===2 && closed===1 && !last.isClosed());
    const metrics={firstMs,p95,reconnectMs};
    if(cfg.socketCookie) Object.assign(metrics,{entryMs:entry[0],resumeEntryMs:entry[1]});
    return metrics;
  } finally {
    await context.close();
  }
}

async function main() {
  let input='';
  for await(const chunk of process.stdin) {input+=chunk;check(input.length<=8192)}
  const cfg=JSON.parse(input);
  const {chromium}=createRequire(import.meta.url)('playwright');
  browser=await chromium.launch({headless:true,chromiumSandbox:true,channel:cfg.channel,timeout:15000});
  const result={};
  for(const mode of ['classic','3d']) result[mode]=await scene(cfg,mode);
  return result;
}

let result;
try {result=await main()}
catch {result={stage,view}}
finally {await browser?.close().catch(()=>{})}
process.stdout.write(JSON.stringify(result));
