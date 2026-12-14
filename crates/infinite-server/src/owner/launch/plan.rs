//! Only an enrolled host can contribute an address. Every recipient checks
//! the same manifest, unique identities, stable order and its own membership.
use super::*;
use hmac::{Hmac,Mac};
use sha2::Sha256;
use crate::quorum::{Layout,Member};

fn mac(secret: &[u8;32], domain: &[u8], input: &str) -> Hmac<Sha256> {
    let mut m=Hmac::<Sha256>::new_from_slice(secret).unwrap();
    m.update(b"infinite-setup-v1");
    m.update(domain);
    m.update(input.as_bytes());
    m
}

pub(super) fn derive(secret: &[u8;32], domain: &[u8], input: &str) -> [u8;32] {
    mac(secret,domain,input).finalize().into_bytes().into()
}

pub(super) fn hex(bytes:&[u8]) -> String {
    bytes.iter().map(|x|format!("{x:02x}")).collect()
}

fn unhex(s:&str) -> Result<[u8;32],u16> {
    if s.len()!=64 || !s.bytes().all(|b|b.is_ascii_hexdigit()) {return Err(400)}
    let mut result=[0;32];
    for (i,b) in result.iter_mut().enumerate() {
        *b=u8::from_str_radix(&s[2*i..2*i+2],16).map_err(|_|400u16)?;
    }
    Ok(result)
}

pub(super) fn manifest_tag(config:&Config, manifest:[u8;32]) -> String {
    hex(&derive(&config.edge.cluster_secret,b"manifest",&hex(&manifest)))
}

pub(super) fn sign(config:&Config,tag:&str,address:SocketAddr,nonce:u128) -> String {
    let data=format!("{},{address},{nonce},{tag}",config.edge.node_id.0);
    let proof=derive(&config.edge.cluster_secret,b"address",&data);
    format!("{data},{}",hex(&proof))
}

pub(super) struct Plan {
    pub text:String,
    pub ids:Vec<u32>,
    pub index:usize,
    pub addresses:Vec<SocketAddr>,
    pub label:String,
}

impl Plan {
    pub fn check(site:&Station, input:&str)->Result<Self,u16> {
        let members:Vec<_>=input.split(';').collect();
        if !matches!(members.len(),1|3) || input.len()>2048 { return Err(400); }
        // A paired peer must never silently start an independent history.
        if members.len()==1 && site.split && site.binding.get().is_some() {return Err(409)}
        let mut ids=Vec::new();
        let mut addresses=Vec::new();
        let mut nonces=Vec::new();
        let secret=site.authority();
        for member in &members {
            let (data,sig)=member.rsplit_once(',').ok_or(400u16)?;
            mac(secret,b"address",data).verify_slice(&unhex(sig)?).map_err(|_|422u16)?;
            let cols=data.split(',').collect::<Vec<_>>();
            if cols.len()!=4 || cols[3]!=site.manifest_tag() {return Err(422)}
            let id=cols[0].parse::<u32>().map_err(|_|400u16)?;
            let addr=cols[1].parse::<SocketAddr>().map_err(|_|400u16)?;
            if ids.last().is_some_and(|last|*last>=id) || addresses.contains(&addr) ||
                nonces.contains(&cols[2]) {return Err(422)}
            ids.push(id);
            addresses.push(addr);
            nonces.push(cols[2]);
        }
        let index=members.iter().position(|m|*m==site.signed_offer()).ok_or(422u16)?;
        // One physical host with three stable routes for remote workers.
        if site.split && ids.len()==1 {
            for offset in [8,16] {
                let mut a=addresses[0];
                a.set_port(a.port().checked_add(offset).ok_or(422u16)?);
                addresses.push(a);
            }
        }
        let label=hex(&derive(secret,b"label",input)[..6]);
        Ok(Self {text:input.into(),ids,addresses,index,label})
    }

    pub fn starter(&self)->bool {self.ids.len()==1 && self.addresses.len()==3}

    pub async fn reserve_extra(&self,lanes:usize,reopen:bool)->Result<Vec<(usize,usize,TcpListener)>,u16> {
        let mut extra=Vec::new();
        if self.starter() {
            for index in 1..3 {
                let (head,rest)=partitions::reserve(self.addresses[index],lanes,reopen).await.map_err(|_|423u16)?;
                for (lane,listener) in std::iter::once(head).chain(rest).enumerate() {
                    extra.push((lane,index,listener));
                }
            }
        }
        Ok(extra)
    }

    pub fn with_history(&self,site:&Station,history:[u8;16])->Result<Group,u16>{
        if !self.starter() {return Err(409)}
        self.build(site.authority(),history,&self.addresses)
    }

    pub fn group(&self, site:&Station, extra:&[TcpListener])->Result<Group,u16> {
        let secret=site.authority();
        let mut history=[0;16];
        history.copy_from_slice(&derive(secret,b"history",&self.text)[..16]);
        if let Some(h)=existing(&site.dir.join("source-history")).map_err(|_|500u16)? {
            if !self.starter() {return Err(409)}
            history=super::archive::decode(&h)?;
        }
        let mut addresses=self.addresses.clone();
        for socket in extra {addresses.push(socket.local_addr().map_err(|_|500u16)?)}
        self.build(secret,history,&addresses)
    }

    fn build(&self,secret:&[u8;32],history:[u8;16],addresses:&[SocketAddr])->Result<Group,u16> {
        if addresses.len()!=3 {return Err(422)}
        let members=std::array::from_fn(|i|Member {
            address:addresses[i],key:derive(secret,&[i as u8],&self.text),
        });
        Group::new(history,Layout::World,members).map_err(|_|422)
    }
}
