// Opt-in asset distribution. No media permissions, game tickets, host
// filesystem paths, or application messages on the peer data channel.
const delay=ms=>new Promise(resolve=>setTimeout(resolve,ms));
const CHUNK=16*1024;
const hidden=()=>Boolean(globalThis.document?.hidden);
const constrained=()=>globalThis.navigator?.connection?.saveData ||
  /2g/.test(globalThis.navigator?.connection?.effectiveType??'');

class Link {
  constructor(owner,peer) {
    this.owner=owner;
    this.peer=peer;
    this.started=performance.now();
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
    dc.onclose=dc.onerror=()=>this.close();
    dc.onmessage=({data})=>{
      if (typeof data==='string' && /^get [0-9a-f]{64}$/.test(data)) {
        if (this.sending) return this.close();
        this.send(data.slice(4)).catch(()=>this.close());
      } else if (this.receive) this.receive(data);
      else this.close();
    };
  }

  async send(key) {
    this.sending=true;
    const {owner,dc}=this;
    try {
      const bytes=owner.canSend() && await owner.release.share(key);
      if (!bytes) {dc.send('miss');return}
      for (let offset=0;offset<bytes.length;offset+=CHUNK) {
        while (!this.closed && dc.bufferedAmount>128*1024) await delay(15);
        if (this.closed || !owner.canSend()) return this.close();
        const part=bytes.subarray(offset,offset+CHUNK);
        await owner.pace(part.length);
        if (this.closed || !owner.canSend()) return this.close();
        dc.send(part);
      }
    } finally {this.sending=false}
  }

  get(key,size) {
    return new Promise(resolve=>{
      const out=new Uint8Array(size);
      // Include a scheduling and round-trip margin. Equal nominal upload
      // and floor rates should not force the last frame to lose a race.
      const deadline=performance.now()+Math.min(6000,Math.max(1000,500+9*size/(this.owner.floor||1024)));
      let used=0,timer;
      const finish=data=>{
        clearTimeout(timer);
        this.receive=this.cancel=null;
        resolve(data);
      };
      const renew=()=>{
        clearTimeout(timer);
        timer=setTimeout(()=>this.close(),Math.max(0,Math.min(600,deadline-performance.now())));
      };
      this.cancel=()=>finish(null);
      this.receive=data=>{
        if (data==='miss' && !used) return finish(null);
        if (!(data instanceof ArrayBuffer) || data.byteLength!==Math.min(CHUNK,size-used)) return this.close();
        out.set(new Uint8Array(data),used);
        used+=data.byteLength;
        if (used===size) finish(out);
        else renew();
      };
      renew();
      try {this.dc.send('get '+key)} catch {this.close()}
    });
  }

  close() {
    if (this.closed) return;
    this.closed=true;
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
    this.next=0;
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

  canSend() { return !this.closed && this.share && !hidden() && !constrained() }
  async pace(bytes) {
    const now=performance.now();
    this.next=Math.max(this.next,now)+bytes*8/this.uploadKbps;
    await delay(this.next-now);
  }

  reset() {
    for (const link of this.links.values()) link.close();
    this.links.clear();
    this.signals.length=0;
    this.generation=(this.generation??0)+1;
  }
  close() {
    this.closed=true;
    clearTimeout(this.timer);
    this.reset();
    globalThis.document?.removeEventListener('visibilitychange',this.visibility);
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
    const payload={version:this.release.version,join,share:this.canSend(),session:this.session,
      signals:this.signals.splice(0,2),report:report.some(Boolean)?report:undefined};
    let interval=join?2000:5000;
    try {
      const response=await this.fetcher('/session/assets',{method:'POST',credentials:'same-origin',
        redirect:'error',cache:'no-store',referrerPolicy:'no-referrer',headers:{'Content-Type':'application/json'},
        body:JSON.stringify(payload),signal:controller.signal});
      if (!response.ok) throw Error('No rendezvous');
      const row=await response.json();
      if (this.closed || epoch!==this.generation) return;
      if (row.left) {this.session=this.ticket=undefined;this.reset();return}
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
        if (link) link.negotiate(m).catch(()=>link.close());
      }
    } catch {
      interval=5000;
      this.ticket=undefined;
      this.repair=true;
      this.reset();
    } finally {
      clearTimeout(timer);
      this.busy=false;
      this.wake(this.signals.length || epoch!==this.generation && this.ticket ? 600:interval);
    }
  }

  async request(key,size) {
    if (this.closed || !this.join || hidden() || constrained()) return null;
    // All: one origin lane always makes progress. Floor: try direct peers
    // first, with bounded waits and no duplicate speculative origin requests.
    if (!this.floor && this.turn++%3===0) return null;
    const tried=new Set();
    const start=performance.now();
    while (this.join && !hidden()) {
      const links=[...this.links.values()].filter(l=>l.peer?.serves!==false && !tried.has(l) && !l.closed && l.dc?.readyState==='open');
      if (!links.length) return null;
      const ready=links.find(l=>!l.receive);
      if (ready) {
        tried.add(ready);
        const value=await ready.get(key,size);
        if (value) return value;
      } else {
        if (!this.floor || performance.now()-start>=Math.min(3000,500+9*size/this.floor)) return null;
        await delay(20);
      }
      if (performance.now()-start>=3000) return null;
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
      '<p style="font-size:13px;color:#ccdceb">直连可能向对方显示网络地址。分享会使用上行流量，合计上限约 2 Mbps。离开前台后暂停。</p></section>'+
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
    const open=()=>{
      if (typeof dialog.showModal==='function') dialog.showModal();
      else {dialog.setAttribute('open','');dialog.style.zIndex=99999}
    };
    let ready;
    const initial=new Promise(resolve=>{ready=resolve});
    dialog.oncancel=e=>{e.preventDefault();if (!done.disabled) done.click()};
    done.onclick=()=>{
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
