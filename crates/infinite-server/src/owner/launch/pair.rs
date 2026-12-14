//! Opt-in, single-host pairing. A five-minute invitation is memory-only.
//! Each link gets an independent random credential scoped to the local node.
use super::*;
use base64ct::{Base64UrlUnpadded,Encoding};
mod control;
pub(in crate::owner) use control::portal::Portal;
mod disk;
mod workers;
pub(super) mod spread;
mod bootstrap;
pub(in crate::owner) use bootstrap::seed;
mod balance;
pub(super) use workers::{read_mark,write_mark,restore_worker};
mod transport;

type Secret=[u8;32];
const TTL:Duration=Duration::from_secs(300);
const CONFLICT:u16=409;

pub(super) struct Binding {
    pub(super) key:Secret,
    pub(super) tag:String,
    pub(super) offer:String,
    hub:u32,
}

#[derive(Clone)]
pub(in crate::owner) struct Peer {
    id:u32,
    addr:SocketAddr,
    key:Secret,
}

struct Code {
    worker:bool,
    key:Secret,
    generation:u64,
    expires:Instant,
}

struct Access {
    code:Option<Code>,
    remote:Option<Secret>,
    permit:bool,
    portal:control::portal::Gate,
    links:Vec<Peer>,
    workers:Vec<Peer>,
}

pub(in crate::owner) struct Pairing {
    site:Arc<Station>,
    node:Arc<Node>,
    addr:SocketAddr,
    access:Mutex<Access>,
    edit:Arc<AsyncMutex<()>>,
    provision:Mutex<Option<bootstrap::Provision>>,
    balance:Mutex<String>,
    control:std::sync::OnceLock<control::Control>,
}

fn invalid()->io::Error {io::Error::other("invalid pairing record")}
fn encode(data:&[u8])->String {Base64UrlUnpadded::encode_string(data)}
fn decode(s:&str)->io::Result<Secret> {
    let data=Base64UrlUnpadded::decode_vec(s).map_err(|_|invalid())?;
    data.try_into().map_err(|_|invalid())
}
fn random()->Result<Secret,u16> {
    let mut key=[0;32];
    getrandom::fill(&mut key).map_err(|_|500u16)?;
    Ok(key)
}

fn endpoint(name:&str)->io::Result<(u32,SocketAddr)> {
    let (id,address)=name.split_once('@').ok_or_else(invalid)?;
    let id=id.parse::<u32>().map_err(|_|invalid())?;
    let addr=address.parse::<SocketAddr>().map_err(|_|invalid())?;
    if id==0 || addr.port()==0 || !private(addr) || name!=format!("{id}@{addr}") {return Err(invalid())}
    Ok((id,addr))
}

// The login broker sees only a hash of the invitation, never the code itself.
pub(in crate::owner) fn admission_probe(code:&str)->Result<String,u16> {
    use sha2::{Digest,Sha256};
    let raw=code.trim().strip_prefix("IEH1-").ok_or(400u16)?;
    let worker=invite(&format!("IE1-{raw}"))?;
    Ok(format!("/internal/enroll/{}/{}/{}",worker.id,worker.addr.ip(),plan::hex(&Sha256::digest(worker.key))))
}

fn invite(code:&str)->Result<Peer,u16> {
    if code.len()>160 {return Err(400)}
    let (node,secret)=code.trim().strip_prefix("IE1-").and_then(|s|s.split_once('/')).ok_or(400u16)?;
    let (id,addr)=endpoint(node).map_err(|_|400u16)?;
    let key=decode(secret).map_err(|_|400u16)?;
    Ok(Peer {id,addr,key})
}

pub(super) fn restore(site:&Station)->io::Result<()> {disk::restore(site)}

impl Pairing {
    pub(in crate::owner) async fn open(node:Arc<Node>,port:u16)->io::Result<(Arc<Self>,TcpListener)> {
        let Source::Local(local)=&node.source else {return Err(invalid())};
        let site=local.station.clone().ok_or_else(invalid)?;
        let path=site.dir.join("pair-port");
        let pinned=existing(&path)?;
        let port=if let Some(s)=&pinned {
            let original=s.parse::<u16>().map_err(|_|invalid())?;
            if original==0 || (port!=0 && port!=original) {return Err(io::Error::other("pair port changed"))}
            original
        } else {port};
        let listener=TcpListener::bind(SocketAddr::new(site.address.ip(),port)).await?;
        let addr=listener.local_addr()?;
        if pinned.is_none() {create(&path,&addr.port().to_string())?}
        let mut permit=false;
        let remote=match disk::read(&site,"pair-access")?.as_deref() {
            None|Some("off")=>None,
            Some(key) if site.binding.get().is_some_and(|b|b.hub!=site.id())=>{
                let key=if let Some(k)=key.strip_prefix("allow/") {permit=true;k} else {key};
                Some(decode(key)?)
            }
            _=>return Err(invalid()),
        };
        let remote=workers::worker_key(&site)?.or(remote);
        let portal=control::portal::Gate::open(&site)?;
        let access=Mutex::new(Access {remote,permit,portal,links:disk::load_links(&site)?,workers:workers::load(&site)?,code:None});
        let pair=Arc::new(Self {site,node,addr,access,balance:Default::default(),provision:Default::default(),edit:Default::default(),control:Default::default()});
        pair.restore_control()?;
        Ok((pair,listener))
    }

    fn local(&self)->&Local {
        let Source::Local(local)=&self.node.source else {unreachable!()};
        local
    }

    fn credential(&self,mode:u8)->Result<Secret,u16> {
        let access=self.access.lock().unwrap();
        match mode {
            1|5=>access.code.as_ref().filter(|c|c.worker==(mode==5) && c.expires>Instant::now()).map(|c|c.key).ok_or(410),
            0=>access.remote.ok_or(403),
            _=>Err(400),
        }
    }

    pub(in crate::owner) fn nodes(&self)->Vec<Node> {
        let managed=self.managed_nodes();
        let access=self.access.lock().unwrap();
        let mut list=managed.unwrap_or_else(||access.links.iter().map(|p|Node {
            name:format!("配对节点 {:02}",p.id),source:Source::Paired(p.clone()),
        }).collect());
        list.extend(access.workers.iter().map(|p|Node {
            name:format!("接管宿主 {:02}",p.id),source:Source::Paired(p.clone()),
        }));
        list
    }

    pub(in crate::owner) fn info(&self)->String {
        let s=&self.site;
        let hub=s.binding.get().map_or(0,|b|b.hub);
        let access=self.access.lock().unwrap();
        let control=self.control_info(&access);
        let grant=access.portal.info();
        let code=access.code.as_ref().filter(|c|c.expires>Instant::now());
        let seconds=code.map_or(0,|c|c.expires.saturating_duration_since(Instant::now()).as_secs()+1);
        let generation=code.map_or(0,|c|c.generation);
        let links=access.links.iter().map(|p|p.id).collect::<Vec<_>>();
        let workers=access.workers.iter().map(|p|p.id).collect::<Vec<_>>();
        let extra=self.site.state.lock().unwrap().mounted.as_ref().is_some_and(Mounted::extra);
        let ticketed=s.ticketed.get().is_some();
        let expandable=self.expandable();
        let provisioning=self.provision_key().is_ok();
        let overlay=bootstrap::overlay(self.addr);
        let status=json_quote(&self.balance.lock().unwrap());
        format!(r#"{{"workers":{workers:?},"extra":{extra},"ticketed":{ticketed},"expandable":{expandable},"overlay":{overlay},"provisioning":{provisioning},"balance":{status},"control":{control},"grant":{grant},"id":{},"addr":"{}","hub":{hub},"fresh":{},"authorized":{},"links":{links:?},"seconds":{seconds},"generation":"{generation}"}}"#,
            s.id(),self.addr,s.fresh(),access.remote.is_some())
    }

    fn issue(&self,worker:bool)->Result<String,u16> {
        let s=&self.site;
        if worker {
            let state=s.state.lock().unwrap();
            if s.spread.holds(s.id()) || s.binding.get().is_some() || state.mounted.as_ref().is_some_and(|m|!m.extra() || m.phase!=Phase::Parked)
                || (state.socket.is_none() && state.mounted.is_none()) { return Err(CONFLICT) }
        } else if s.binding.get().map_or(!s.fresh(),|b|b.hub==s.id()) {return Err(CONFLICT)}
        let key=random()?;
        let generation=getrandom::u64().map_err(|_|500u16)?;
        self.access.lock().unwrap().code=Some(Code {worker,key,generation,expires:Instant::now()+TTL});
        let prefix=if worker {"IEH1"} else {"IE1"};
        Ok(format!("{generation}\n{prefix}-{}@{}/{}",s.id(),self.addr,encode(&key)))
    }

    fn bind(&self,hub:u32,key:Secret)->Result<(),u16> {
        let site=&self.site;
        if let Some(old)=site.binding.get() {
            return if old.hub==hub && old.key==key {Ok(())} else {Err(CONFLICT)}
        }
        if !site.fresh() || hub==0 || key==[0;32] {return Err(CONFLICT)}
        disk::save(site,"pair-group",&format!("{hub}/{}",encode(&key))).map_err(|_|500u16)?;
        site.bind_group(hub,key).map_err(|_|500u16)
    }

    // Never let a timeout release the configuration slot while its disk
    // changes are in flight. Validate the same code again at consumption.
    async fn accept(self:&Arc<Self>,credential:Secret,body:&str)->Result<String,u16> {
        let (id,data)=body.split_once('/').ok_or(400u16)?;
        let hub=id.parse::<u32>().map_err(|_|400u16)?;
        if hub==self.site.id() || hub==0 {return Err(CONFLICT)}
        let (authority,link)=data.split_once('/').ok_or(400u16)?;
        let authority=decode(authority).map_err(|_|400u16)?;
        let link=decode(link).map_err(|_|400u16)?;
        let edit=self.edit.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let mut saved=self.local().saved.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let this=self.clone();
        tokio::task::spawn_blocking(move || {
            let _edit=edit;
            if this.credential(1)?!=credential {return Err(410u16)}
            this.access.lock().unwrap().code=None;
            this.bind(hub,authority)?;
            disk::save(&this.site,"pair-access",&encode(&link)).map_err(|_|500u16)?;
            let mut access=this.access.lock().unwrap();
            access.remote=Some(link);
            access.permit=false;
            access.portal.cancel();
            saved.revision=saved.revision.wrapping_add(1);
            Ok("ok".into())
        }).await.map_err(|_|500u16)?
    }

    pub(in crate::owner) async fn change(self:&Arc<Self>,action:&str,input:&str)->Result<String,u16> {
        if action=="provision" {return self.provision(input)}
        if action=="cancel-provision" { *self.provision.lock().unwrap()=None;return Ok("ok".into()) }
        if action=="extend" {return self.extend(input).await}
        if action=="unlink" {return self.unlink(input).await}
        if action=="detach" {return self.detach_worker(self.credential(0)?,input).await}
        if action.starts_with("portal-") {return self.grant_change(action,input).await}
        if input.is_empty() {
            match action {
                "enable"=>return self.enable().await,
                "permit"|"withdraw"=>return self.permit(action=="permit").await,
                _=>{}
            }
        }
        let edit=self.edit.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let mut saved=self.local().saved.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let mut links=self.access.lock().unwrap().links.clone();
        match action {
            "issue"|"issue-host" if input.is_empty()=>return self.issue(action=="issue-host"),
            "cancel"=>{
                let mut access=self.access.lock().unwrap();
                if access.code.as_ref().is_some_and(|c|c.generation.to_string()!=input) {return Err(CONFLICT)}
                access.code=None;
                return Ok("ok".into())
            }
            "revoke" if input.is_empty() && self.site.binding.get().is_some_and(|b|b.hub!=self.site.id())=>{
                let this=self.clone();
                return tokio::task::spawn_blocking(move || {
                    let _edit=edit;
                    disk::save(&this.site,"pair-access","off").map_err(|_|500u16)?;
                    let mut access=this.access.lock().unwrap();
                    access.code=None;
                    access.portal.cancel();
                    access.remote=None;
                    access.permit=false;
                    Ok("ok".into())
                }).await.map_err(|_|500u16)?
            }
            "forget" if !self.installed()=>{
                let id=input.parse::<u32>().map_err(|_|400u16)?;
                let n=links.len();
                links.retain(|p|p.id!=id);
                if links.len()==n {return Err(CONFLICT)}
            }
            "add"=>{
                let peer=invite(input)?;
                let s=&self.site;
                if self.installed() {
                    // Only refresh the original link to a withdrawn member.
                    links.retain(|p|p.id!=peer.id || p.addr!=peer.addr);
                    if links.len()!=1 {return Err(CONFLICT)}
                }
                if peer.id==s.id() || self.addr==peer.addr || links.len()>=2 ||
                    links.iter().any(|p|p.id==peer.id || p.addr==peer.addr) ||
                    s.binding.get().map_or(!s.fresh(),|b|b.hub!=s.id()) {return Err(CONFLICT)}
                let key=random()?;
                peer.claim(s,&key).await?;
                links.push(Peer {key,..peer});
                links.sort_by_key(|p|p.id);
            }
            _=>return Err(400),
        }
        let this=self.clone();
        tokio::task::spawn_blocking(move || {
            let _edit=edit;
            this.bind(this.site.id(),this.site.link_key())?;
            disk::save_links(&this.site,&links).map_err(|_|500u16)?;
            let mut access=this.access.lock().unwrap();
            access.code=None;
            access.links=links;
            saved.revision=saved.revision.wrapping_add(1);
            Ok("ok".into())
        }).await.map_err(|_|500u16)?
    }
}

#[cfg(test)]
mod tests;
