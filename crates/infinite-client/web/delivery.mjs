// Opt-in asset distribution. No media permissions, game tickets, host
// filesystem paths, or application messages on the peer data channel.
import { UploadGuard, UploadWindow, RECEIPT_BYTES } from './upload-guard.mjs';
import { OriginRate, Progress, slower } from './transfer-policy.mjs';

const delay=ms=>new Promise(resolve=>setTimeout(resolve,ms));
const CHUNK=16*1024, SLICE=2*1024;
const hidden=()=>Boolean(globalThis.document?.hidden);
const constrained=()=>globalThis.navigator?.connection?.saveData ||
  /2g/.test(globalThis.navigator?.connection?.effectiveType??'');

class Link {
  constructor(owner,peer) {
    this.owner=owner;
    this.peer=peer;
    this.started=performance.now();
    this.misses=0;
    this.speed=0;
    this.pc=new RTCPeerConnection({iceServers:owner.iceServers});
    this.pc.onconnectionstatechange=()=>{
      if (['failed','closed'].includes(this.pc.connectionState)) this.close();
    };
    if (peer.dial) this.channel(this.pc.createDataChannel('ie-blocks-1'));
    else this.pc.ondatachannel=e=>this.channel(e.channel);
  }

  async negotiate(message) {
    const pc=this.pc;
    if (message) {
      if (message.type!==(this.peer.dial?'answer':'offer') || pc.remoteDescription) return;
      await pc.setRemoteDescription({type:message.type,sdp:message.sdp});
      if (this.peer.dial) return;
    }
    await pc.setLocalDescription(await (this.peer.dial?pc.createOffer():pc.createAnswer()));
    for (let i=0;i<60 && !this.closed && pc.iceGatheringState!=='complete';i++) await delay(25);
    if (this.closed) return;
    const {type,sdp}=pc.localDescription;
    if (sdp.length>8192) return this.close();
    this.owner.signals.push({pair:this.peer.pair,type,sdp});
    this.owner.wake();
  }

  channel(dc) {
    if (dc.label!=='ie-blocks-1' || this.dc || !dc.ordered) {dc.close();this.close();return}
    this.dc=dc;
    dc.binaryType='arraybuffer';
    dc.onopen=()=>{
      if (this.closed) return;
      if (!this.result) this.result=['ready',0];
      // One optional sample per channel. No addresses leave the browser,
      // and the reader never waits for stats or a connectivity probe.
      void this.samplePath();
    };
    dc.onclose=dc.onerror=()=>this.close();
    dc.onmessage=({data})=>{
      if (typeof data==='string' && data.startsWith('rcv ')) {
        if (!/^rcv [1-9][0-9]{0,8}$/.test(data) ||
            !this.progress?.acknowledge(Number(data.slice(4)),performance.now())) this.close();
      } else if (typeof data==='string' && /^get[23]? [0-9a-f]{64}$/.test(data)) {
        if (this.sending) return this.close();
        this.progress=data.startsWith('get3 ')?new UploadWindow():null;
        this.send(data.slice(-64), data.startsWith('get ')?CHUNK:SLICE).catch(()=>this.close());
      } else if (this.receive) this.receive(data);
      else this.close();
    };
  }

  async samplePath() {
    try {
      const stats=await this.pc.getStats();
      for (const row of stats.values()) {
        if (row.type!=='transport' || !row.selectedCandidatePairId) continue;
        const pair=stats.get(row.selectedCandidatePairId);
        // One round trip already consumes a complete progress window.
        if (pair?.state==='succeeded' && Number.isFinite(pair.currentRoundTripTime) &&
            pair.currentRoundTripTime>=0.2) this.longPathUntil=performance.now()+30000;
        return;
      }
    } catch { /* Stats may be unavailable on older engines or after close. */ }
  }

  async send(key,frame) {
    this.sending=true;
    const {owner,dc,progress}=this;
    try {
      const bytes=owner.canSend() && await owner.release.share(key,()=>!this.closed && owner.canSend());
      if (this.closed) return;
      if (!bytes || !owner.canSend()) {dc.send('miss');return}
      for (let offset=0;offset<bytes.length;) {
        // Timer resolution varies by browser. Batch at most two paced slices
        // after the initial probe and recheck permission before each send.
        const burst=frame===SLICE && offset>=64*1024 && owner.rate()>1024 ? 2*frame : frame;
        const end=Math.min(offset+burst,bytes.length);
        if (progress && !progress.permits(end-offset)) {
          const deadline=performance.now()+500;
          while (!this.closed && !progress.permits(end-offset)) {
            if (!owner.canSend() || performance.now()>=deadline) return this.close('drop');
            await delay(4);
          }
        }
        if (this.closed || !await owner.pace(end-offset,frame===SLICE,progress)) return this.close('drop');
        const until=performance.now()+500;
        while (!this.closed && dc.bufferedAmount>0) {
          if (!owner.canSend() || performance.now()>=until) return this.close('drop');
          await delay(10);
        }
        while (offset<end) {
          if (this.closed || !owner.canSend()) return this.close('drop');
          const part=bytes.subarray(offset,offset+frame);
          dc.send(part);
          progress?.record(part.length,performance.now());
          owner.guard.sent();
          owner.sentBytes+=part.length;
          offset+=part.length;
        }
      }
    } finally {this.sending=false}
  }

  get(key,size,partial,reference) {
    return new Promise(resolve=>{
      const out=new Uint8Array(size);
      // Keep the negotiated frame size fixed until this block finishes.
      const frame=this.peer.slices===true?SLICE:CHUNK;
      const receipts=frame===SLICE && this.peer.receipts===true;
      // Include a scheduling and round-trip margin. Equal nominal upload
      // and floor rates should not force the last frame to lose a race.
      const ramp=frame===SLICE && this.owner.floor>1024 ? Math.min(600,size/256) : 0;
      const deadline=performance.now()+Math.min(6000,Math.max(1000,500+9*size/(this.owner.floor||1024))+ramp);
      const progress=new Progress(performance.now());
      let used=0,timer;
      const exit=()=>{
        this.owner.earlyExits++;
        this.close('drop');
      };
      const finish=data=>{
        clearTimeout(timer);
        this.receive=this.cancel=null;
        resolve(data);
      };
      const renew=()=>{
        clearTimeout(timer);
        const now=performance.now();
        if (progress.check(now,used,size,reference)) return exit();
        const idle=reference && size-used>=CHUNK?400:600;
        timer=setTimeout(()=>{
          const now=performance.now();
          if (progress.check(now,used,size,reference)) exit();
          else if (now<deadline && now-progress.last<idle) renew();
          else this.close();
        },Math.max(0,Math.min(idle,deadline-now)));
      };
      this.cancel=()=>{
        if (used>=SLICE && used<size) partial?.(out.subarray(0,used));
        finish(null);
      };
      this.receive=data=>{
        if (data==='miss' && !used) {
          finish(null);
          if (++this.misses>=3) this.close('drop');
          return;
        }
        if (!(data instanceof ArrayBuffer) || data.byteLength!==Math.min(frame,size-used)) return this.close();
        out.set(new Uint8Array(data),used);
        used+=data.byteLength;
        if (receipts && used<size && used%RECEIPT_BYTES===0) {
          try {this.dc.send('rcv '+used)} catch {return this.close()}
        }
        if (used===size) finish(out);
        else renew();
      };
      renew();
      try {this.dc.send((receipts?'get3 ':frame===SLICE?'get2 ':'get ')+key)} catch {this.close()}
    });
  }

  checked(valid,size,ms) {
    if (this.closed) return;
    if (!valid) return this.close();
    this.misses=0;
    if (size>=CHUNK) {
      const kbps=Math.max(1,Math.min(8192,Math.round(8*size/Math.max(1,ms))));
      const now=performance.now();
      this.speed=this.speed && now<this.speedUntil?Math.floor((this.speed+kbps)/2):kbps;
      this.speedUntil=now+30000;
      this.result=['ok',this.speed];
    }
  }

  close(outcome='fail') {
    if (this.closed) return;
    this.closed=true;
    this.result=[outcome,0];
    this.cancel?.();
    this.pc.close();
  }
}

export class AssetDelivery {
  constructor({managed=true,iceServers=[],uploadKbps=2048,fetcher=globalThis.fetch?.bind(globalThis)}={}) {
    this.onDemand=true;
    this.managed=managed;
    this.iceServers=iceServers;
    this.fetcher=fetcher;
    this.uploadKbps=Math.max(128,Math.min(8192,uploadKbps|0));
    this.guard=new UploadGuard(this.uploadKbps);
    this.sentBytes=this.next=0;
    this.origin=new OriginRate();
    this.bypassed=this.earlyExits=this.resumedBytes=0;
    this.received=new WeakMap();
    this.waiters=[];
    this.signals=[];
    this.links=new Map();
    this.floor=0;
    this.turn=this.sourceBytes=this.reportedSource=this.reportedPeer=0;
    this.mapTimes=[];
    this.participate(false,false);
  }

  async attach(release) {
    this.release=release;
    if (!this.managed) return;
    this.visibility=()=>{
      if (hidden()) {this.repair=true;this.reset()}
      else this.wake();
    };
    globalThis.document?.addEventListener('visibilitychange',this.visibility);
    this.network=()=>{
      this.origin.reset();
      for (const link of this.links.values()) link.speedUntil=0;
      this.interrupt();
      this.wake();
    };
    globalThis.navigator?.connection?.addEventListener?.('change',this.network);
    // Never hold boot or login waiting for another player.
    void this.poll();
  }

  participate(join,share=false) {
    if (this.join!==join || this.share!==share) {
      this.repair=this.links.size>0;
      this.reset();
    }
    this.join=Boolean(join);
    this.share=this.join && Boolean(share);
    this.wake();
  }

  rate() { return this.closed || !this.share || hidden()?0:this.guard.rate() }
  canSend() { return this.rate()>0 }

  status() {
    return {sharing:this.share,uploadKbps:this.rate(),sentBytes:this.sentBytes,
      combat:this.guard.now()<this.guard.battleUntil,
      earlyExits:this.earlyExits,bypassed:this.bypassed,resumedBytes:this.resumedBytes,
      originKbps:this.origin.measured(performance.now()),uploadCapKbps:this.guard.cap,
      connected:[...this.links.values()].filter(l=>!l.closed && l.dc?.readyState==='open').length};
  }

  interrupt() {
    if (!this.share || this.canSend()) return;
    for (const link of this.links.values()) if (link.sending) link.close('drop');
    this.next=0;
    if (this.advertised) {this.advertised=0;this.wake()}
  }

  connecting() {
    this.guard.connecting();
    this.interrupt();
  }

  combat() {
    this.guard.combat();
    this.interrupt();
  }

  gameFrame(link,gap,cpu,waiting) {
    if (!this.share) return;
    this.guard.observe(link,gap,cpu,waiting);
    if (this.advertised && !this.canSend()) this.interrupt();
  }

  async pace(bytes,sliced=true,progress=null) {
    const limit=this.rate();
    if (!limit) return false;
    const now=performance.now();
    if (!this.next || now-this.next>500) this.rampStart=now;
    // Reserve headroom for the first game echo on a shared uplink.
    const elapsed=now-this.rampStart;
    const probe=elapsed<500 ? 512 : elapsed<800 ? 768 :
      Math.min(2048,1024+256*Math.floor((elapsed-800)/250));
    // A legacy receiver cannot extend its original whole-block deadline.
    const rate=sliced?Math.min(limit,progress?.limit??probe):limit;
    // Carry small timer slips only for measured transfers. After a stall,
    // discard the credit instead of compensating with back-to-back sends.
    const interval=bytes*8/rate;
    const slip=now-this.next;
    const credit=progress && this.next && slip>0 && slip<interval ? Math.min(slip,.35*interval) : 0;
    this.next=Math.max(this.next,now)+interval-credit;
    const due=this.next;
    await delay(due-now);
    if (progress) progress.woke(due,performance.now());
    return this.canSend();
  }

  originResult(bytes,ms,used) {
    if (bytes) {
      this.origin.sample(bytes,ms,performance.now());
      this.resumedBytes+=used;
    } else this.origin.failed(performance.now());
  }

  checked(bytes,valid) {
    const result=this.received.get(bytes);
    if (!result) return;
    this.received.delete(bytes);
    result.link.checked?.(valid,bytes.length,result.ms);
  }

  reset() {
    for (const link of this.links.values()) link.close();
    this.links.clear();
    this.dispatch();
    this.signals.length=0;
    this.generation=(this.generation??0)+1;
  }
  close() {
    this.closed=true;
    clearTimeout(this.timer);
    this.reset();
    globalThis.document?.removeEventListener('visibilitychange',this.visibility);
    if (this.network) globalThis.navigator?.connection?.removeEventListener?.('change',this.network);
  }

  mapLoaded(ms) {
    if (this.mapTimes.length<8) this.mapTimes.push(Math.min(600000,Math.max(1,Math.round(ms))));
    this.wake();
  }

  wake(ms=400) {
    if (!this.managed || !this.release || this.closed || hidden()) return;
    clearTimeout(this.timer);
    this.timer=setTimeout(()=>this.poll(),ms);
  }

  async poll() {
    if (this.closed || hidden() || this.busy) return;
    this.busy=true;
    clearTimeout(this.timer);
    const join=this.join && !this.repair && !constrained() && typeof RTCPeerConnection==='function';
    if (!join && this.links.size) this.reset();
    const epoch=this.generation;
    const controller=new AbortController();
    const timer=setTimeout(()=>controller.abort(),2500);
    const peer=this.release.counters.peerBytes,source=this.sourceBytes;
    const report=[peer-this.reportedPeer,source-this.reportedSource,this.mapTimes[0]??0];
    const budget=this.advertised=join?this.rate():0;
    const payload={version:this.release.version,join,share:budget>0,session:this.session,
      signals:this.signals.splice(0,2),report:report.some(Boolean)?report:undefined};
    // Older rendezvous servers have a strict request schema. Negotiate first.
    if (join && this.slices) {
      payload.slices=true;
      if (this.receipts) payload.receipts=true;
    }
    if (join && this.selection) {
      const results=[];
      for (const [pair,link] of this.links) {
        if (link.result) results.push([pair,...link.result]);
        link.result=null;
      }
      payload.quality={budget,results};
    }
    let interval=join?2000:5000;
    try {
      // Prefer browser offers across native/browser pairs. Older brokers
      // ignore the header and continue to use the same strict JSON schema.
      const headers={'Content-Type':'application/json'};
      if (join) {
        headers['X-Infinite-Offer']='1';
        headers['X-Infinite-Supply']=budget && this.release.pack?'pack':'auto';
        const kbps=this.origin.measured(performance.now());
        if (report[1]>=32768 && kbps) headers['X-Infinite-Origin-Kbps']=String(kbps);
      }
      if (budget) headers['X-Infinite-Stripes']='1';
      const response=await this.fetcher('/session/assets',{method:'POST',credentials:'same-origin',
        redirect:'error',cache:'no-store',referrerPolicy:'no-referrer',headers,
        body:JSON.stringify(payload),signal:controller.signal});
      if (!response.ok) throw Error('No rendezvous');
      const row=await response.json();
      if (this.closed || epoch!==this.generation) return;
      if (row.left) {this.session=this.ticket=undefined;this.reset();return}
      this.selection=row.selection===1;
      this.slices=row.slices===true;
      this.receipts=row.receipts===true;
      this.session=row.session;
      this.ticket=row.ticket;
      this.floor=row.floor;
      this.reportedPeer=peer;
      this.reportedSource=source;
      if (report[2]) this.mapTimes.shift();
      if (!join) {this.repair=false;return}
      for (const [pair,link] of this.links) {
        if (!row.peers.some(p=>p.pair===pair)) {link.close();this.links.delete(pair)}
        else if (link.closed || link.dc?.readyState!=='open' && performance.now()-link.started>15000) {
          if (this.selection) {
            link.close();
            continue;
          }
          this.reset();
          this.repair=true;
          return;
        }
      }
      for (const p of row.peers.slice(0,2)) {
        if (this.links.has(p.pair)) this.links.get(p.pair).peer=p;
        else {
          const link=new Link(this,p);
          this.links.set(p.pair,link);
          if (p.dial) link.negotiate().catch(()=>link.close());
        }
      }
      for (const m of row.signals) {
        const link=this.links.get(m.pair);
        if (link && !link.closed) link.negotiate(m).catch(()=>link.close());
      }
    } catch {
      interval=5000;
      this.ticket=undefined;
      this.slices=this.receipts=false;
      this.repair=true;
      this.reset();
    } finally {
      clearTimeout(timer);
      this.busy=false;
      this.wake(this.signals.length || epoch!==this.generation && this.ticket ? 600:interval);
    }
  }

  // Reserve a free lane before waking its oldest eligible reader. Polling
  // allowed a new request to steal that lane while the older one slept.
  dispatch() {
    for (let i=0;i<this.waiters.length;) {
      const job=this.waiters[i];
      let best=null,top=0,busy=false,bypassed=false;
      const now=performance.now();
      const reference=this.origin.reference(this.floor,now);
      const protect=job.size>=32768 && reference>=768 &&
        now<this.guard.battleUntil && now<this.guard.holdUntil;
      if (!this.closed && this.join && !hidden() && !constrained()) {
        for (const l of this.links.values()) {
          if (l.closed || l.peer?.serves===false || l.dc?.readyState!=='open' || job.tried.has(l)) continue;
          const kbps=l.peer?.kbps || 2048;
          const speed=l.speedUntil<=now?0:l.speed;
          // During a game stall in combat, prefer a proven link or the
          // fallback over trial transfers on a newly opened, distant peer.
          if (protect && !speed && now<l.longPathUntil) {
            bypassed=true;
            continue;
          }
          const rate=Math.min(speed||8192,kbps);
          if ((l.peer?.kbps && job.size*8/kbps>job.timeout) || slower(job.size,rate,reference)) {
            bypassed=true;
            continue;
          }
          if (l.reserved || l.receive) {busy=true;continue}
          const score=rate/(1+(l.misses||0));
          if (score>top) {best=l;top=score}
        }
      }
      const left=job.until-performance.now();
      if (!best && busy && this.floor && left>0) {
        if (!job.timer) job.timer=setTimeout(()=>this.dispatch(),Math.ceil(left));
        i++;
        continue;
      }
      clearTimeout(job.timer);
      this.waiters.splice(i,1);
      if (best) best.reserved=true;
      else if (bypassed) this.bypassed++;
      job.resolve(best);
    }
  }

  stripe() {
    if (!this.join || this.rate()<768 || constrained() || this.origin.measured(performance.now())>=1350)
      return null;
    for (const link of this.links.values()) {
      const p=link.peer;
      if (!link.closed && link.dc?.readyState==='open' && p?.serves && p.kbps>=768 &&
          Number.isInteger(p.stripe) && p.stripe>=0 && p.stripe<33554432) return p.stripe;
    }
    return null;
  }

  async request(key,size,partial,route) {
    if (this.closed || !this.join || hidden() || constrained()) return null;
    if (route==='origin' || (!this.floor && size>=32768 && this.origin.measured(performance.now())>=1350))
      return null;
    if (!route && !this.floor && this.turn++%3===0) return null;
    const tried=new Set(),epoch=this.generation;
    const timeout=Math.min(6000,Math.max(1000,500+9*size/(this.floor||1024)));
    const now=performance.now();
    const until=now+Math.min(this.origin.measured(now)?180:3000,timeout);
    while (this.join && epoch===this.generation && tried.size<2) {
      const link=await new Promise(resolve=>{
        this.waiters.push({size,tried,timeout,until,resolve});
        this.dispatch();
      });
      if (!link) return null;
      try {
        if (link.closed || epoch!==this.generation) return null;
        tried.add(link);
        const at=performance.now();
        let prefix;
        const reference=this.origin.reference(this.floor,at);
        const value=await link.get(key,size,bytes=>{prefix=bytes},reference);
        if (prefix && partial) {
          partial(prefix);
          return null;
        }
        if (value) {
          this.received.set(value,{link,ms:performance.now()-at});
          return value;
        }
      } finally {
        link.reserved=false;
        this.dispatch();
      }
      if (performance.now()>=until) return null;
    }
    return null;
  }
}

// The host opts into this panel. There is deliberately no download-all action.
export function playerDelivery(policy) {
  const managed=policy==='managed';
  if (!managed && policy!=='local') throw Error('请核对资源分发配置');
  const stun=document.querySelector('meta[name="infinite-stun"]')?.content;
  if (stun && !/^stun:[a-z0-9.-]+:\d{1,5}$/i.test(stun)) throw Error('请检查直连服务器设置');
  const delivery=new AssetDelivery({managed,iceServers:stun?[{urls:stun}]:[]});
  const attach=delivery.attach.bind(delivery);
  delivery.attach=async release=>{
    const dialog=document.createElement('dialog');
    dialog.dataset.infiniteDelivery=policy;
    dialog.style.cssText='color:#ecf5ff;background:#192737;border:1px solid #44617c;border-radius:16px;padding:22px;width:min(82vw,360px);line-height:1.6';
    dialog.innerHTML='<strong style="font-size:18px">地图资源</strong>'+
      '<p>可导入已有资源包，缺少的内容会在进图时获取。选择的文件在本页面有效。</p>'+
      '<label style="display:block;cursor:pointer;text-align:center;background:#334b65;border-radius:8px;padding:10px">选择资源包'+
      '<input type="file" style="position:absolute;width:1px;height:1px;opacity:0"></label>'+
      '<small style="display:block;overflow-wrap:anywhere"></small>'+
      '<p role="status"></p><section hidden><label><input type="checkbox"> 允许从玩家直连获取</label>'+
      '<label style="display:block"><input type="checkbox" disabled> 也分享已校验的公开资源</label>'+
      '<div data-share-state style="font-size:13px;color:#9be4d0"></div>'+
      '<p style="font-size:13px;color:#ccdceb">直连可能向对方显示网络地址。分享最高约 2 Mbps。战斗、网络拥堵、切到后台或识别到移动网络时暂停。部分浏览器无法识别移动网络，流量有限时请勿开启分享。</p></section>'+
      '<button style="width:100%;padding:10px 18px;border-radius:8px">继续</button>';
    document.body.append(dialog);
    const [file,join,send]=dialog.querySelectorAll('input');
    const status=dialog.querySelector('[role=status]'),done=dialog.querySelector('button');
    if (managed) {
      dialog.querySelector('section').hidden=false;
      join.disabled=typeof RTCPeerConnection!=='function';
      if (join.disabled) dialog.querySelector('section').textContent='当前浏览器不支持直连，缺块将从资源服获取。';
    }
    join.onchange=()=>{send.disabled=!join.checked;if (!join.checked) send.checked=false};
    file.onchange=async()=>{
      if (!file.files.length) return;
      file.disabled=done.disabled=true;
      status.textContent='正在读取目录…';
      try {
        const {count,bytes}=await release.importPack(file.files[0]);
        dialog.querySelector('small').textContent=file.files[0].name;
        status.textContent='可复用 '+count+' 块，约 '+(bytes/1048576).toFixed(1)+' MiB，使用时逐块校验。';
      } catch {status.textContent='资源包无法识别或版本不匹配。可重新选择，也可以直接继续。'}
      finally {file.value='';file.disabled=done.disabled=false}
    };
    const sharing=dialog.querySelector('[data-share-state]');
    let timer;
    const refresh=()=>{
      const s=delivery.status();
      sharing.textContent=!s.sharing?'':s.combat?'正在战斗，分享已暂停':
        s.uploadKbps?'当前分享上限 '+s.uploadKbps+' kbps':'正在保护本机体验，分享已暂停';
    };
    const open=()=>{
      if (sharing && managed) {
        refresh();
        timer=setInterval(refresh,1000);
      }
      if (typeof dialog.showModal==='function') dialog.showModal();
      else {dialog.setAttribute('open','');dialog.style.zIndex=99999}
    };
    let ready;
    const initial=new Promise(resolve=>{ready=resolve});
    dialog.oncancel=e=>{e.preventDefault();if (!done.disabled) done.click()};
    done.onclick=()=>{
      clearInterval(timer);
      delivery.participate(managed && join.checked,send.checked);
      if (dialog.close) dialog.close(); else dialog.removeAttribute('open');
      ready();
    };
    const button=document.createElement('button');
    button.textContent='资源设置';
    button.onclick=open;
    document.querySelector('nav')?.append(button);
    open();
    await initial;
    await attach(release);
  };
  return delivery;
}
