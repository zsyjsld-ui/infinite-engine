//! The pair listener serves one enrolled node. It never forwards HTTP,
//! accepts player traffic or delegates to a different management console.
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
    async fn receive(&mut self,limit:usize)->Result<String,u16> {
        let (n,data)=read_frame(&mut self.socket,&self.key,&self.context,limit,HELLO).await.map_err(|_|502u16)?;
        self.context.extend(n);
        String::from_utf8(data).map_err(|_|502)
    }
}

impl Peer {
    async fn exchange(&self,first:bool,body:&str,site:Option<&Station>)->Result<String,u16> {
        let mut socket=TcpStream::connect(self.addr).await.map_err(|_|502u16)?;
        let _=socket.set_nodelay(true);
        let mut hello=[0;24];
        socket.read_exact(&mut hello).await.map_err(|_|502u16)?;
        if &hello[..8]!=MAGIC {return Err(502)}
        let client=random()?;
        socket.write_all(&[&[first as u8][..],&client].concat()).await.map_err(|_|502u16)?;
        let mut stream=Exchange::new(socket,&self.key,self.addr,hello[8..].try_into().unwrap(),client,first as u8);
        // The issuer proves possession of the current code before receiving
        // any group material. An unrelated service cannot elicit credentials.
        let challenge=encode(&stream.context);
        let proof=stream.receive(180).await.map_err(|_|if first {410u16} else {502})?;
        let (id,fields)=proof.split_once('/').ok_or(502u16)?;
        if id!=self.id.to_string() {return Err(422)}
        if let Some(site)=site {
            let (hash,binding)=fields.split_once('/').ok_or(502u16)?;
            if encode(&site.manifest)!=hash {return Err(422)}
            // A replacement invitation may only reconnect to the original
            // management group. Never disclose its key to a new site once
            // immutable membership has been committed.
            let expected=encode(&plan::derive(&site.link_key(),b"rejoin",&challenge));
            if binding!="-" && binding!=expected {return Err(CONFLICT)}
            let state=site.state.lock().unwrap();
            if let Some(m)=&state.mounted {
                if binding!=expected || !m.plan.ids.contains(&self.id) {return Err(CONFLICT)}
            } else if state.socket.is_none() {return Err(CONFLICT)}
        }
        stream.send(body).await?;
        let reply=stream.receive(32768).await?;
        let (code,data)=reply.split_once('/').ok_or(502u16)?;
        match code.parse::<u16>() {
            Ok(200)=>Ok(data.into()),
            Ok(e @ (400|409|410|422|423|500|503))=>Err(e),
            _=>Err(502),
        }
    }

    pub(in crate::owner) async fn call(&self,action:&str,body:&str)->Result<String,u16> {
        timeout(Duration::from_secs(6),self.exchange(false,&format!("{action}/{body}"),None))
            .await.map_err(|_|504u16)?
    }

    pub(super) async fn claim(&self,site:&Station,key:&Secret)->Result<(),u16> {
        let data=format!("{}/{}/{}",site.id(),encode(&site.link_key()),encode(key));
        let result=timeout(Duration::from_secs(8),self.exchange(true,&data,Some(site))).await.map_err(|_|504u16)??;
        if result!="ok" {return Err(502)}
        Ok(())
    }
}

impl Pairing {
    async fn connection(self:Arc<Self>,mut socket:TcpStream)->Result<(),u16> {
        let _=socket.set_nodelay(true);
        let random=random()?;
        socket.write_all(&[&MAGIC[..],&random].concat()).await.map_err(|_|502u16)?;
        let mut request=[0;17];
        timeout(HELLO,socket.read_exact(&mut request)).await.map_err(|_|504u16)?.map_err(|_|502u16)?;
        let credential=self.credential(request[0])?;
        let mut stream=Exchange::new(socket,&credential,self.addr,random,request[1..].try_into().unwrap(),request[0]);
        let binding=if request[0]==1 {
            self.site.binding.get().map(|b|encode(&plan::derive(&b.key,b"rejoin",&encode(&stream.context))))
        } else {None};
        stream.send(&format!("{}/{}/{}",self.site.id(),encode(&self.site.manifest),binding.as_deref().unwrap_or("-"))).await?;
        let body=timeout(HELLO,stream.receive(16432)).await.map_err(|_|504u16)??;
        let result=if request[0]==1 {
            self.accept(credential,&body).await
        } else {
            if self.credential(0)?!=credential {return Err(403)}
            let (action,input)=body.split_once('/').ok_or(400u16)?;
            let local=self.local();
            match action {
                "state"|"live"|"save"|"preview"=>local.handle(action,input).await,
                "offer"|"validate"|"stage"|"verify"|"activate"=>local.setup(action,input).await,
                _=>Err(403),
            }
        };
        stream.send(&match result {Ok(s)=>format!("200/{s}"),Err(e)=>format!("{e}/")}).await
    }

    pub(in crate::owner) async fn run(self:Arc<Self>,listener:TcpListener) {
        let mut work=JoinSet::new();
        loop {
            tokio::select! {
                _=work.join_next(), if !work.is_empty()=>{},
                conn=listener.accept()=>{
                    let Ok((socket,_))=conn else {break};
                    if work.len()>=16 {continue}
                    let this=self.clone();
                    work.spawn(async move {let _=timeout(Duration::from_secs(12),this.connection(socket)).await;});
                }
            }
        }
    }
}
