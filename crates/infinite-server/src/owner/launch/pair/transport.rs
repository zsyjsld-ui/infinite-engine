//! The pair listener serves one enrolled node. It never forwards HTTP,
//! or player traffic. Control messages have a separate, fixed RPC allowlist.
use super::*;
use crate::quorum::{read_frame,write_frame};
use tokio::{io::{AsyncReadExt,AsyncWriteExt},net::TcpStream,time::timeout};

const MAGIC:&[u8;8]=b"IE-PAIR1";
const HELLO:Duration=Duration::from_secs(3);

fn random()->Result<[u8;16],u16> {
    let mut n=[0;16];
    getrandom::fill(&mut n).map_err(|_|500u16)?;
    Ok(n)
}

struct Exchange {
    socket:TcpStream,
    key:Secret,
    context:Vec<u8>,
}

impl Exchange {
    fn new(socket:TcpStream,secret:&Secret,addr:SocketAddr,challenge:[u8;16],client:[u8;16],mode:u8)->Self {
        let context=[&MAGIC[..],&[mode],&challenge,&client,addr.to_string().as_bytes()].concat();
        Self {socket,key:plan::derive(secret,b"owner-link-v1",&encode(&context)),context}
    }
    // Extend associated data with each authenticated frame nonce. A reply
    // cannot be reflected as a command or replayed on another connection.
    async fn send(&mut self,body:&str)->Result<(),u16> {
        let nonce=write_frame(&mut self.socket,&self.key,&self.context,body.as_bytes().to_vec()).await.map_err(|_|502u16)?;
        self.context.extend(nonce);
        Ok(())
    }
    async fn receive_slow(&mut self)->Result<String,u16> {
        let (_,data)=read_frame(&mut self.socket,&self.key,&self.context,256,Duration::from_secs(21)).await.map_err(|_|502u16)?;
        String::from_utf8(data).map_err(|_|502)
    }
    async fn receive(&mut self,limit:usize)->Result<String,u16> {
        let (n,data)=read_frame(&mut self.socket,&self.key,&self.context,limit,HELLO).await.map_err(|_|502u16)?;
        self.context.extend(n);
        String::from_utf8(data).map_err(|_|502)
    }
}

impl Peer {
    async fn exchange(&self,mode:u8,body:&str,site:Option<&Station>,sender:u32)->Result<String,u16> {
        // Mode 8 is only for single-host storage groups. The proof travels
        // over the management tunnel, never in the worker roster.
        let (expected_login,body)=if mode==8 {body.split_once('\n').ok_or(422u16)?} else {("",body)};
        let mut socket=TcpStream::connect(self.addr).await.map_err(|_|502u16)?;
        let _=socket.set_nodelay(true);
        let mut hello=[0;24];
        socket.read_exact(&mut hello).await.map_err(|_|502u16)?;
        if &hello[..8]!=MAGIC {return Err(502)}
        let mut client=random()?;
        if mode==2 {
            client[..4].copy_from_slice(&sender.to_be_bytes());
        }
        socket.write_all(&[&[mode][..],&client].concat()).await.map_err(|_|502u16)?;
        let mut stream=Exchange::new(socket,&self.key,self.addr,hello[8..].try_into().unwrap(),client,mode);
        // The issuer proves possession of the current code before receiving
        // any group material. An unrelated service cannot elicit credentials.
        let challenge=encode(&stream.context);
        let proof=stream.receive(180).await.map_err(|_|if matches!(mode,1|3|5|8) {410u16} else {502})?;
        let (id,fields)=proof.split_once('/').ok_or(502u16)?;
        if id!=self.id.to_string() {return Err(422)}
        if let Some(site)=site {
            let (hash,binding)=fields.split_once('/').ok_or(502u16)?;
            let (manifest,tag)=hash.split_once('+').unwrap_or((hash,""));
            if encode(&site.manifest)!=manifest || tag!=expected_login {return Err(422)}
            // A replacement invitation may only reconnect to the original
            // management group. Never disclose its key to a new site once
            // immutable membership has been committed.
            let expected=if matches!(mode,5|8) {workers::proof(body,&challenge)?}
                else {encode(&plan::derive(&site.link_key(),b"rejoin",&challenge))};
            if binding!="-" && binding!=expected {return Err(CONFLICT)}
            let state=site.state.lock().unwrap();
            if matches!(mode,5|8) {
                let m=state.mounted.as_ref().ok_or(CONFLICT)?;
                if m.plan.starter()!=(mode==8) {return Err(422)}
                if m.extra() || m.plan.ids.contains(&self.id) || m.plan.addresses.len()!=3 {return Err(CONFLICT)}
            } else if let Some(m)=&state.mounted {
                if binding!=expected || !m.plan.ids.contains(&self.id) {return Err(CONFLICT)}
            } else if state.socket.is_none() {return Err(CONFLICT)}
        }
        stream.send(body).await?;
        let reply=if matches!(mode,5|7|8) {
            // Both bootstrap and its callback wait for voter checks.
            // Each is bounded by its own outer timeout and a small reply.
            stream.receive_slow().await?
        } else {stream.receive(32768).await?};
        let (code,data)=reply.split_once('/').ok_or(502u16)?;
        match code.parse::<u16>() {
            Ok(200)=>Ok(data.into()),
            Ok(e @ (400|409|410|422|423|500|503))=>Err(e),
            _=>Err(502),
        }
    }

    pub(super) async fn enroll_host(&self,site:&Station,starter:bool,tag:&str,data:&str)->Result<String,u16> {
        let request=if starter {format!("{tag}\n{data}")} else {data.into()};
        timeout(Duration::from_secs(10),self.exchange(if starter {8} else {5},&request,Some(site),0)).await.map_err(|_|504u16)?
    }

    pub(in crate::owner) async fn call(&self,action:&str,body:&str)->Result<String,u16> {
        timeout(Duration::from_secs(6),self.exchange(0,&format!("{action}/{body}"),None,0))
            .await.map_err(|_|504u16)?
    }

    pub(super) async fn control(&self,sender:u32,action:&str,body:&str)->Result<String,u16> {
        timeout(Duration::from_secs(6),self.exchange(2,&format!("{action}/{body}"),None,sender))
            .await.map_err(|_|504u16)?
    }

    pub(super) async fn portal(&self,mode:u8,body:&str,limit:Duration)->Result<String,u16> {
        timeout(limit,self.exchange(mode,body,None,0)).await.map_err(|_|504u16)?
    }

    pub(super) async fn claim(&self,site:&Station,key:&Secret)->Result<(),u16> {
        let data=format!("{}/{}/{}",site.id(),encode(&site.link_key()),encode(key));
        let result=timeout(Duration::from_secs(8),self.exchange(1,&data,Some(site),0)).await.map_err(|_|504u16)??;
        if result!="ok" {return Err(502)}
        Ok(())
    }
}

impl Pairing {
    async fn connection(self:Arc<Self>,mut socket:TcpStream)->Result<(),u16> {
        let source=socket.peer_addr().map_err(|_|502u16)?.ip();
        let _=socket.set_nodelay(true);
        let random=random()?;
        socket.write_all(&[&MAGIC[..],&random].concat()).await.map_err(|_|502u16)?;
        let mut request=[0;17];
        timeout(HELLO,socket.read_exact(&mut request)).await.map_err(|_|504u16)?.map_err(|_|502u16)?;
        let sender=u32::from_be_bytes(request[1..5].try_into().unwrap());
        let key=||match request[0] {
            2=>self.control_key(sender),
            6=>workers::receipt_key(&self.site),
            7=>self.provision_key(),
            8=>self.credential(5),
            mode @ (3|4)=>self.grant_key(mode),
            mode=>self.credential(mode),
        };
        let credential=key()?;
        let mut stream=Exchange::new(socket,&credential,self.addr,random,request[1..].try_into().unwrap(),request[0]);
        let binding=if request[0]==1 {
            self.site.binding.get().map(|b|encode(&plan::derive(&b.key,b"rejoin",&encode(&stream.context))))
        } else if matches!(request[0],5|8) {
            match disk::read(&self.site,"game-host").map_err(|_|500u16)?.as_deref() {
                None=>None,
                Some(value) if value.starts_with("off/")=>None,
                Some(data)=>Some(workers::proof(data,&encode(&stream.context))?),
            }
        } else {None};
        let admission=if request[0]==8 {
            self.site.ticketed.get().map(|key|format!("+{}",plan::hex(&key.worker_proof(&credential)))).unwrap_or_default()
        } else {String::new()};
        stream.send(&format!("{}/{}{admission}/{}",self.site.id(),encode(&self.site.manifest),binding.as_deref().unwrap_or("-"))).await?;
        // A relayed 16 KiB preview also carries a grant tag and RPC name.
        let limit=if request[0]==2 {16512} else {16432};
        let body=timeout(HELLO,stream.receive(limit)).await.map_err(|_|504u16)??;
        let result=if request[0]==7 {
            self.redeem_host(credential,source,&body).await
        } else if request[0]==6 {
            if body!="receipt" || key()?!=credential {return Err(403)}
            Ok("removed".into())
        } else if matches!(request[0],5|8) {
            self.receive_worker(credential,&body).await
        } else if request[0]==3 {
            self.redeem(credential,&body).await
        } else if request[0]==1 {
            self.accept(credential,&body).await
        } else {
            if key()?!=credential {return Err(403)}
            let (action,input)=body.split_once('/').ok_or(400u16)?;
            if request[0]==4 {
                self.portal_request(credential,action,input).await
            } else if request[0]==2 {
                self.control_request(sender,action,input).await
            } else {
                match action {
                    "survey" if matches!(input,""|"2")=>self.survey(input=="2"),
                    "storage"=>self.storage_request(credential,input).await,
                    "unlink-host"=>self.detach_worker(credential,input).await,
                    "control-check"|"control-stage"|"control-probe"|"control-arm"=>
                        self.install(action,input,Some(credential)).await,
                    "state"|"log"|"incidents"|"preview"=>self.local().handle(action,input).await,
                    "save"|"live"=>self.legacy(action,input,Some(credential)).await,
                    "offer"|"validate"|"stage"|"verify"|"activate" if !self.installed()=>
                        self.local().setup(action,input).await,
                    _=>Err(403),
                }
            }
        };
        stream.send(&match result {Ok(s)=>format!("200/{s}"),Err(e)=>format!("{e}/")}).await
    }

    pub(in crate::owner) async fn run(self:Arc<Self>,listener:TcpListener) {
        let mut work=JoinSet::new();
        work.spawn(self.clone().heartbeat());
        work.spawn(paths::monitor(self.node.clone()));
        work.spawn(paths::listen(self.site.clone()));
        if self.site.split {
            work.spawn(self.clone().balance());
            work.spawn(self.clone().distribute_votes());
        }
        loop {
            tokio::select! {
                _=work.join_next(), if !work.is_empty()=>{},
                conn=listener.accept()=>{
                    let Ok((socket,_))=conn else {break};
                    if work.len()>=19 {continue}
                    let this=self.clone();
                    work.spawn(async move {let _=timeout(Duration::from_secs(22),this.connection(socket)).await;});
                }
            }
        }
    }
}
