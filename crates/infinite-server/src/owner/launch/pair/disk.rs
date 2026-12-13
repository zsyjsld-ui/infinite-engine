//! Pairing records live alongside the immutable site, never in the public
//! panel or a player save. Bind each ciphertext to its site and filename.
use super::*;
use aes_gcm::{Aes256Gcm,KeyInit,aead::{Aead,Payload}};

fn cipher(site:&Station)->Aes256Gcm {
    let key=plan::derive(&site.config.edge.cluster_secret,b"pair-store-v1",&site.offer);
    Aes256Gcm::new((&key).into())
}

pub(super) fn read(site:&Station,name:&str)->io::Result<Option<String>> {
    unseal(&site.dir,name,&cipher(site))
}

pub(super) fn unseal(dir:&Path,name:&str,cipher:&Aes256Gcm)->io::Result<Option<String>> {
    let Some(data)=existing(&dir.join(name))? else {return Ok(None)};
    let bytes=Base64UrlUnpadded::decode_vec(&data).map_err(|_|invalid())?;
    if bytes.len()<28 {return Err(invalid())}
    let plain=cipher.decrypt((&bytes[..12]).into(),Payload {msg:&bytes[12..],aad:name.as_bytes()})
        .map_err(|_|invalid())?;
    String::from_utf8(plain).map(Some).map_err(|_|invalid())
}

pub(super) fn save(site:&Station,name:&str,text:&str)->io::Result<()> {
    seal(&site.dir,name,&cipher(site),text)
}

pub(super) fn seal(dir:&Path,name:&str,cipher:&Aes256Gcm,text:&str)->io::Result<()> {
    let mut nonce=[0u8;12];
    getrandom::fill(&mut nonce).map_err(|_|invalid())?;
    let data=cipher.encrypt((&nonce).into(),Payload {msg:text.as_bytes(),aad:name.as_bytes()})
        .map_err(|_|invalid())?;
    let encoded=Base64UrlUnpadded::encode_string(&[&nonce[..],&data].concat());
    let path=dir.join(name);
    let tmp=dir.join(format!("pair-{}.tmp",plan::hex(&nonce)));
    let mut options=fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options,0o600);
    let mut file=options.open(&tmp)?;
    let result=(||{
        file.write_all(encoded.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp,path)?;
        #[cfg(unix)]
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {let _=fs::remove_file(tmp);}
    result
}

impl Station {
    pub(super) fn id(&self)->u32 {self.config.edge.node_id.0}

    pub(super) fn link_key(&self)->Secret {
        plan::derive(&self.config.edge.cluster_secret,b"paired-group-v1",&self.offer)
    }

    pub(super) fn fresh(&self)->bool {
        self.state.lock().unwrap().socket.is_some()
    }

    // Caller holds the deployment slot while changing membership credentials.
    pub(super) fn bind_group(&self,hub:u32,key:Secret)->io::Result<()> {
        if hub==0 || key==[0;32] || (hub==self.id() && key!=self.link_key()) {return Err(invalid())}
        let mut config=self.config.clone();
        config.edge.cluster_secret=key;
        let tag=plan::manifest_tag(&config,self.manifest);
        let offer=plan::sign(&config,&tag,self.address,self.nonce);
        let state=self.state.lock().unwrap();
        state.socket.as_ref().ok_or_else(invalid)?.update(&offer);
        self.binding.set(Binding {hub,key,tag,offer}).map_err(|_|invalid())
    }
}

pub(super) fn restore(site:&Station)->io::Result<()> {
    if let Some(record)=read(site,"pair-group")? {
        let (hub,secret)=record.split_once('/').ok_or_else(invalid)?;
        site.bind_group(hub.parse().map_err(|_|invalid())?,decode(secret)?)?;
    } else if site.dir.join("pair-access").try_exists()? || site.dir.join("pair-links").try_exists()? {
        return Err(invalid())
    }
    Ok(())
}

pub(super) fn load_links(site:&Station)->io::Result<Vec<Peer>> {
    let Some(data)=read(site,"pair-links")? else {return Ok(Vec::new())};
    if site.binding.get().is_none_or(|b|b.hub!=site.id()) {return Err(invalid())}
    let mut list=Vec::new();
    for line in data.lines() {
        let (node,key)=line.split_once('/').ok_or_else(invalid)?;
        let (id,addr)=endpoint(node)?;
        if id==site.id() || list.len()>=2 || list.iter().any(|p:&Peer|p.id==id || p.addr==addr) {
            return Err(invalid());
        }
        list.push(Peer {id,addr,key:decode(key)?});
    }
    Ok(list)
}

pub(super) fn save_links(site:&Station,list:&[Peer])->io::Result<()> {
    let data=list.iter().map(|p|format!("{}@{}/{}",p.id,p.addr,encode(&p.key))).collect::<Vec<_>>().join("\n");
    save(site,"pair-links",&data)
}
