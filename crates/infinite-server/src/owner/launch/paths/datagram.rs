//! Optional small signed echo on the private base voter port. No
//! discovery, forwarding, credentials or game state travel over UDP.
use super::*;
use hmac::{Hmac,Mac};
use sha2::Sha256;
use tokio::net::UdpSocket;

fn signature(key:&[u8;32],peer:SocketAddr,nonce:&[u8],kind:u8)->Hmac<Sha256> {
    let mut mac=Hmac::new_from_slice(key).unwrap();
    mac.update(&[kind]);
    mac.update(peer.to_string().as_bytes());
    mac.update(nonce);
    mac
}

pub(super) async fn sample(local:SocketAddr,addr:SocketAddr,key:[u8;32])->Option<bool>{
    let socket=UdpSocket::bind(SocketAddr::new(local.ip(),0)).await.ok()?;
    socket.connect(addr).await.ok()?;
    let src=socket.local_addr().ok()?;
    let mut packet=[0u8;48];
    getrandom::fill(&mut packet[..16]).ok()?;
    let tag=signature(&key,src,&packet[..16],0).finalize().into_bytes();
    packet[16..].copy_from_slice(&tag);
    socket.send(&packet).await.ok()?;
    let mut data=[0;49];
    let n=tokio::time::timeout(Duration::from_millis(750),socket.recv(&mut data)).await;
    Some(matches!(n,Ok(Ok(48))) && data[..16]==packet[..16] &&
        signature(&key,src,&packet[..16],1).verify_slice(&data[16..48]).is_ok())
}

pub(in crate::owner::launch) async fn listen(site:Arc<Station>) {
    let (key,addr)=loop {
        // A starter can acquire a vote later. Wait for the final three-host
        // route, including when a worker sees two remote voters mid-move.
        if let Some(target)=site.monitored_groups().1.filter(|t|t.peers.len()==2 && t.local_vote.is_some()) {
            let index=target.local_vote.unwrap();
            // Never take an intended player port, even before activation.
            let game=site.config.edge.bind_addr.port();
            if game!=0 && (game..=game.saturating_add(7)).contains(&site.address.port()) {return}
            break (target.base.diagnostic_key(index),site.address)
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    let Ok(socket)=UdpSocket::bind(addr).await else {return};
    let mut data=[0;49];
    let mut quota=32;
    let mut start=Instant::now();
    loop {
        let Ok((n,src))=socket.recv_from(&mut data).await else {
            // A single oversized packet may be a receive error on Windows.
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue
        };
        if start.elapsed()>=Duration::from_secs(1) {quota=32;start=Instant::now();}
        if quota==0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue
        }
        quota-=1;
        if n!=48 || !private(src) || signature(&key,src,&data[..16],0).verify_slice(&data[16..48]).is_err() {continue}
        let tag=signature(&key,src,&data[..16],1).finalize().into_bytes();
        data[16..48].copy_from_slice(&tag);
        let _=socket.send_to(&data[..48],src).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn echo_requires_a_matching_key_direction_and_source() {
        let addr:SocketAddr="127.0.0.1:0".parse().unwrap();
        let socket=UdpSocket::bind(addr).await.unwrap();
        let peer=socket.local_addr().unwrap();
        let task=tokio::spawn(async move {
            for mode in 0..4 {
                let mut bytes=[0;49];
                let (size,src)=socket.recv_from(&mut bytes).await.unwrap();
                assert_eq!(size,48);
                signature(&[1;32],src,&bytes[..16],0).verify_slice(&bytes[16..48]).unwrap();
                let from=if mode==2 {addr} else {src};
                let key=if mode==3 {[9;32]} else {[1;32]};
                let tag=signature(&key,from,&bytes[..16],u8::from(mode!=1)).finalize().into_bytes();
                bytes[16..48].copy_from_slice(&tag);
                socket.send_to(&bytes[..48],src).await.unwrap();
            }
        });
        for expected in [true,false,false,false] {
            assert_eq!(sample(addr,peer,[1;32]).await,Some(expected));
        }
        task.await.unwrap();
    }
}
