//! The browser always talks to this one loopback console. Keep the
//! authenticated, sorted roster stable even when all paths are down.
use super::*;
use aes_gcm::{Aes256Gcm,KeyInit};
use tokio::time::timeout;

const FILE:&str="portal-links";
const PROBE:Duration=Duration::from_millis(950);
const READ:Duration=Duration::from_millis(1500);

pub(in crate::owner) struct Portal {
    dir:PathBuf,
    pub(in crate::owner) starter:Option<(u16,Key)>,
    cipher:Aes256Gcm,
    edit:Arc<AsyncMutex<()>>,
    fleet:Mutex<Option<Arc<Fleet>>>,
}

struct Fleet {
    group:String,
    members:[Peer;3],
    last:AsyncMutex<Option<Health>>,
}

#[derive(Clone)]
struct Health {
    sampled:Instant,
    online:Vec<u32>,
    gateway:u32,
    primary:u32,
}

impl Fleet {
    fn parse(text:&str)->io::Result<Self> {
        let (group,records)=text.split_once('/').ok_or_else(invalid)?;
        decode(group)?;
        let mut list=Vec::new();
        for line in records.split(',') {
            let (name,key)=line.split_once('/').ok_or_else(invalid)?;
            let (id,addr)=endpoint(name)?;
            let key=decode(key)?;
            if list.iter().any(|p:&Peer|p.addr==addr || p.id==id || p.key==key) {return Err(invalid())}
            list.push(Peer {id,addr,key});
        }
        list.sort_by_key(|p|p.id);
        Ok(Self {group:group.into(),members:list.try_into().map_err(|_|invalid())?,last:Default::default()})
    }

    fn peer(&self,id:u32)->Option<&Peer> {self.members.iter().find(|p|p.id==id)}

    async fn health(&self)->Health {
        // Coalesce concurrent reads, but never use this cache as a vote.
        let mut cache=self.last.lock().await;
        if let Some(view)=cache.as_ref().filter(|v|v.sampled.elapsed()<Duration::from_millis(1250)) {
            return view.clone()
        }
        let sampled=Instant::now();
        let mut jobs=JoinSet::new();
        for member in &self.members {
            let p=member.clone();
            jobs.spawn(async move {(p.id,p.portal(4,"status/",PROBE).await)});
        }
        let mut reports=Vec::new();
        while let Some(result)=jobs.join_next().await {
            if let Ok((id,Ok(reply)))=result {
                if let Ok(leader)=reply.parse::<u32>() {
                    if leader==0 || self.peer(leader).is_some() {reports.push((id,leader));}
                }
            }
        }
        reports.sort();
        let online=reports.iter().map(|r|r.0).collect::<Vec<_>>();
        let mut primary=0;
        for &(_,leader) in &reports {
            if leader==0 {continue}
            if primary!=0 && primary!=leader {primary=0;break}
            primary=leader;
        }
        // Prefer the elected site, then another gateway with the same view.
        // Without a leader, retain read access to responsive sites.
        let gateway=reports.iter().find(|r|r.0==primary && r.1==primary)
            .or_else(||reports.iter().find(|r|r.1==primary)).or(reports.first()).map_or(0,|r|r.0);
        let view=Health {sampled,online,gateway,primary};
        *cache=Some(view.clone());
        view
    }

    async fn request(&self,index:usize,action:&str,body:&str)->Result<String,u16> {
        let target=self.members.get(index).ok_or(404u16)?;
        let view=self.health().await;
        let request=format!("{action}/{}/{body}",target.id);
        let gateway=self.peer(view.gateway).ok_or(503u16)?;
        if matches!(action,"live"|"save") {
            if view.primary==0 {return Err(503)}
            // The recipient routes through the current lease holder. A
            // lost acknowledgement must never cause an automatic replay.
            return gateway.portal(4,&request,Duration::from_secs(6)).await
        }
        if !matches!(action,"state"|"log"|"incidents"|"preview") {return Err(403)}
        let first=if view.online.contains(&target.id) {target} else {gateway};
        let result=first.portal(4,&request,READ).await;
        if !matches!(result,Err(502|504)) {return result}
        let alternate=if gateway.id!=first.id {Some(gateway)} else {
            self.members.iter().find(|p|p.id!=first.id && view.online.contains(&p.id))
        };
        match alternate {
            Some(p)=>p.portal(4,&request,READ).await,
            None=>result,
        }
    }
}

impl Portal {
    pub(in crate::owner) fn open(dir:PathBuf,key:&Key)->io::Result<Arc<Self>> {
        fs::create_dir_all(&dir)?;
        let dir=dir.canonicalize()?;
        let secret=decode_hex(key.expose())?;
        let cipher=Aes256Gcm::new((&plan::derive(&secret,b"portal-local-v1",FILE)).into());
        let fleet=disk::unseal(&dir,FILE,&cipher)?.map(|data|Fleet::parse(&data).map(Arc::new)).transpose()?;
        // Explicit loopback SSH tunnel to a single storage host. Independent
        // of portal grants, never available to an installed quorum portal.
        let starter=existing(&dir.join("starter.link"))?.map(|raw|{
            let (port,secret)=raw.trim().split_once('/').ok_or_else(invalid)?;
            let port=port.parse::<u16>().map_err(|_|invalid())?;
            let login=Key::parse(secret)?;
            if fleet.is_some() || port==0 || login.expose()==key.expose(){return Err(invalid())}
            Ok((port,login))
        }).transpose()?;
        Ok(Arc::new(Self {dir,cipher,starter,edit:Default::default(),fleet:Mutex::new(fleet)}))
    }

    fn current(&self)->Option<Arc<Fleet>> {self.fleet.lock().unwrap().clone()}

    pub(in crate::owner) async fn join(self:&Arc<Self>,code:&str)->Result<String,u16> {
        let edit=self.edit.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        if code.len()>220 {return Err(400)}
        let (name,rest)=code.trim().strip_prefix("IEP1-").and_then(|s|s.split_once('/')).ok_or(400u16)?;
        let (id,addr)=endpoint(name).map_err(|_|400u16)?;
        let (group,key)=rest.split_once('/').ok_or(400u16)?;
        decode(group).map_err(|_|400u16)?;
        let issuer=Peer {id,addr,key:decode(key).map_err(|_|400u16)?};
        let previous=self.current();
        if previous.as_ref().is_some_and(|f|f.group!=group || f.peer(id).is_none_or(|p|p.addr!=addr)) {
            return Err(CONFLICT)
        }
        let data=issuer.portal(3,group,Duration::from_secs(12)).await?;
        let text=format!("{group}/{data}");
        let fleet=Fleet::parse(&text).map_err(|_|422u16)?;
        if fleet.peer(id).is_none_or(|p|p.addr!=addr) || previous.is_some_and(|old|
            old.members.iter().zip(&fleet.members).any(|(a,b)|a.id!=b.id || a.addr!=b.addr)) {
            return Err(CONFLICT)
        }
        let this=self.clone();
        tokio::task::spawn_blocking(move || {
            let _edit=edit;
            disk::seal(&this.dir,FILE,&this.cipher,&text).map_err(|_|500u16)?;
            *this.fleet.lock().unwrap()=Some(Arc::new(fleet));
            Ok("ok".into())
        }).await.map_err(|_|500u16)?
    }

    pub(in crate::owner) fn names(&self)->String {
        let Some(f)=self.current() else {return "[]".into()};
        let items=f.members.iter().map(|p|format!(r#""服务器 {:02}""#,p.id)).collect::<Vec<_>>();
        format!("[{}]",items.join(","))
    }

    // Only an explicitly installed Unix companion can run release jobs.
    // Never pass a URL, filename, command line or credentials from the browser.
    pub(in crate::owner) async fn releases(&self, input:Option<&str>)->Result<String,u16> {
        #[cfg(unix)]
        {
            use tokio::io::{AsyncReadExt,AsyncWriteExt};
            use tokio::net::UnixStream;
            let path=self.dir.join("release.sock");
            if !path.exists() && input.is_none() {return Ok("null".into())}
            let _lock=self.edit.try_lock().map_err(|_|409u16)?;
            let request=if let Some(body)=input {
                let group=release_group(body).ok_or(400u16)?;
                if let Some((port,key))=&self.starter {
                    let state=timeout(READ,http::relay(*port,key,"GET","0/state","")).await.map_err(|_|504u16)??;
                    if !state.contains(&format!(r#""group":"{group}""#)) || !state.contains(r#""starter":true"#) {return Err(409)}
                } else {
                let fleet=self.current().ok_or(403u16)?;
                let view=fleet.health().await;
                if view.primary==0 || view.online.len()<2 {return Err(503)}
                // Resolve the group from independently authenticated state.
                let (a,b,c)=tokio::join!(fleet.request(0,"state",""),fleet.request(1,"state",""),fleet.request(2,"state",""));
                let marker=format!(r#""group":"{group}""#);
                if [a,b,c].iter().filter(|state|state.as_ref().is_ok_and(|v|v.contains(&marker))).count()<2 {
                    return Err(409)
                }
                }
                body
            } else {"status"};
            let reply=timeout(Duration::from_secs(2),async {
                let mut socket=UnixStream::connect(path).await?;
                socket.write_all(request.as_bytes()).await?;
                socket.shutdown().await?;
                let mut reply=String::new();
                socket.take(65537).read_to_string(&mut reply).await?;
                Ok::<_,io::Error>(reply)
            }).await.map_err(|_|504u16)?.map_err(|_|503u16)?;
            if reply=="busy" {return Err(409)}
            if reply.len()>65536 || !reply.starts_with('{') || !reply.ends_with('}') {return Err(503)}
            Ok(reply)
        }
        #[cfg(not(unix))]
        if input.is_none() {Ok("null".into())} else {Err(403)}
    }

    pub(in crate::owner) async fn info(&self)->String {
        let Some(f)=self.current() else {
            return r#"{"portal":true,"configured":false,"control":{"installed":false,"primary":0}}"#.into()
        };
        let Health {online,gateway,primary,..}=f.health().await;
        let members=f.members.each_ref().map(|p|p.id);
        format!(r#"{{"portal":true,"configured":true,"members":{members:?},"online":{online:?},"gateway":{gateway},"control":{{"installed":true,"primary":{primary}}}}}"#)
    }

    pub(in crate::owner) async fn request(&self,index:usize,action:&str,body:&str)->Result<String,u16> {
        timeout(Duration::from_secs(8),self.current().ok_or(503u16)?.request(index,action,body))
            .await.map_err(|_|504u16)?
    }
}

#[cfg(any(unix,test))]
fn release_group(body:&str)->Option<&str> {
    if body.len()>132 {return None}
    let fields=body.split('/').collect::<Vec<_>>();
    let [group,nonce,op,tag]=fields[..] else {return None};
    if group.len()!=12 || nonce.len()!=32 || !group.bytes().chain(nonce.bytes()).all(|b|b.is_ascii_hexdigit()) {
        return None
    }
    match op {
        "delivery" if matches!(tag,"all"|"auto") || (tag.len()<=6 && !tag.starts_with('0') &&
            tag.bytes().all(|b|b.is_ascii_digit()) && tag.parse::<u32>().is_ok_and(|n|(256..=100000).contains(&n)))=>Some(group),
        "protect" if tag.len()==24 && tag.bytes().all(|b|b.is_ascii_digit() || (b'a'..=b'f').contains(&b))=>Some(group),
        "rollback"|"recover" if tag=="-"=>Some(group),
        "publish"|"rollout" if tag.len()<=64 && tag.as_bytes().first()?.is_ascii_alphanumeric() &&
            tag.bytes().all(|b|b.is_ascii_alphanumeric() || b"._-".contains(&b))=>Some(group),
        _=>None,
    }
}

#[test]
fn release_commands_never_accept_paths_or_free_form_arguments() {
    let head="123456789abc/0123456789abcdef0123456789abcdef";
    for op in ["protect/0123456789abcdef01234567","publish/v2.1","rollout/v2.1","recover/-","rollback/-","delivery/all","delivery/auto","delivery/2048"] {
        assert_eq!(release_group(&format!("{head}/{op}")),Some("123456789abc"));
    }
    for op in ["protect/0123","protect/0123456789abcdef0123456Z","unprotect/0123456789abcdef01234567","publish/..","rollout/x/y","publish/-a","rollback/v2","run/foo","publish/a b","delivery/AUTO","delivery/auto/0","delivery/0","delivery/0256","delivery/100001","delivery/+500","recover/-\\n"] {
        assert!(release_group(&format!("{head}/{op}")).is_none());
    }
}

fn decode_hex(s:&str)->io::Result<Secret> {
    let mut key=[0;32];
    for (i,b) in key.iter_mut().enumerate() {
        *b=u8::from_str_radix(&s[2*i..2*i+2],16).map_err(|_|invalid())?;
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::owner::launch::pair::tests::{deployed,await_primary,portal_code};
    use crate::owner::launch::tests::Lab;

    #[tokio::test]
    async fn independent_path_loss_to_primary_uses_secondary_without_reordering() {
        let lab=Lab::new();
        let [a,b,c]=deployed(&lab).await;
        for site in [&b,&c] {site.pair.change("permit","").await.unwrap();}
        a.pair.change("enable","").await.unwrap();
        await_primary(&[&a,&b,&c],&[3]).await;
        let portal=Portal::open(a.pair.site.dir.join("client"),&Key::generate().unwrap()).unwrap();
        portal.join(&portal_code(&a).await).await.unwrap();
        let fleet=portal.current().unwrap();
        let mut members=fleet.members.clone();
        // Only the operator's direct path is stuck. The leader remains
        // healthy and reachable on the inter-site network.
        let silent=TcpListener::bind("127.0.0.1:0").await.unwrap();
        members[2].addr=silent.local_addr().unwrap();
        let partial=Fleet {group:fleet.group.clone(),members,last:Default::default()};
        let h=partial.health().await;
        assert_eq!((h.gateway,h.primary,h.online),(1,3,vec![1,2]));
        let state=partial.request(2,"state","").await.unwrap();
        assert!(state.contains(r#""id":3,"world""#));
        let v=a.pair.local().saved.lock().await.revision;
        let cmd=format!("{v}\n{}",crate::DeploymentProfile::new(1,2000,None,7200).unwrap());
        partial.request(2,"save",&cmd).await.unwrap();
        assert_eq!(a.pair.local().saved.lock().await.revision,v.wrapping_add(1));
        assert_eq!(fleet.health().await.gateway,3);
    }
}
