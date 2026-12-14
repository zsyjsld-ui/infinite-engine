//! Check the replica path separately from the management tunnel. While
//! unmounted, hold the original socket and return only an offer fingerprint.
//! The signed quorum protocol takes over the same socket on promotion.
use super::*;
use sha2::{Digest,Sha256};
use tokio::{io::{AsyncReadExt,AsyncWriteExt},net::TcpStream,sync::oneshot,time::timeout};

pub(super) struct Ready {
    signature:Arc<Mutex<[u8;32]>>,
    stop:oneshot::Sender<()>,
    task:tokio::task::JoinHandle<TcpListener>,
}

impl Ready {
    pub fn listen(socket:TcpListener, offer:&str)->Self {
        let signature=Arc::new(Mutex::new(Sha256::digest(offer.as_bytes()).into()));
        let digest=signature.clone();
        let (stop,mut signal)=oneshot::channel();
        let task=tokio::spawn(async move {
            loop {
                tokio::select! {
                    _=&mut signal=>return socket,
                    conn=socket.accept()=>{
                        if let Ok((mut stream,_))=conn {
                            let fingerprint:[u8;32]=*digest.lock().unwrap();
                            let _=timeout(Duration::from_millis(250),stream.write_all(&fingerprint)).await;
                        } else {tokio::time::sleep(Duration::from_millis(100)).await}
                    }
                }
            }
        });
        Self {stop,task,signature}
    }

    pub fn update(&self,offer:&str) {
        *self.signature.lock().unwrap()=Sha256::digest(offer.as_bytes()).into();
    }

    pub async fn take(self)->Result<TcpListener,u16> {
        let _=self.stop.send(());
        self.task.await.map_err(|_|500)
    }
}

pub(super) async fn fingerprint(addr:SocketAddr)->io::Result<[u8;32]> {
    let mut socket=TcpStream::connect(addr).await?;
    let mut data=[0;32];
    socket.read_exact(&mut data).await?;
    Ok(data)
}

impl Plan {
    pub(super) async fn preflight(&self,site:&Station)->Result<(),u16> {
        if self.ids.len()==1 {
            let held=site.state.lock().unwrap().reserved.len()+1;
            if held==site.config.maps.len() {self.reserve_extra(held,false).await?;}
            return Ok(())
        }
        let mut jobs=JoinSet::new();
        for (i,(&addr,offer)) in self.addresses.iter().zip(self.text.split(';')).enumerate() {
            if i==self.index {continue}
            let expected=Sha256::digest(offer.as_bytes());
            jobs.spawn(async move {
                let reply=timeout(Duration::from_secs(1),fingerprint(addr)).await;
                (i,matches!(reply,Ok(Ok(data)) if data[..]==expected[..]))
            });
        }
        let mut missing=Vec::new();
        while let Some(item)=jobs.join_next().await {
            let (i,ok)=item.map_err(|_|500u16)?;
            if !ok {missing.push(i)}
        }
        // A retry may encounter voters already created by an earlier attempt.
        if !missing.is_empty() {
            let statuses=self.group(site,&[])?.inspect().await;
            if missing.iter().any(|&i|statuses[i].is_none()) {return Err(503)}
        }
        Ok(())
    }
}
