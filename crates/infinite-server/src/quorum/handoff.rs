//! Move a logical member once. History, key, election identity and the
//! majority rule are invariant. A learner is never attached to a listener
//! until the old voter's own journal irrevocably names this destination.
use super::*;
use std::{fs,path::PathBuf};

impl Group {
    pub(super) fn address(&self,i:usize)->SocketAddr {
        self.tail.moved[i].get().copied().unwrap_or(self.members[i].address)
    }

    pub(crate) fn relocated(&self,i:usize)->bool {self.tail.moved[i].get().is_some()}

    pub(crate) fn route_vote(&self,i:usize,addr:SocketAddr)->Result<(),Error> {
        if self.layout!=Layout::World || !(1..=2).contains(&i) || addr.port()==0 ||
            (0..3).any(|k|k!=i && self.address(k)==addr) {return Err(Error::Configuration)}
        if *self.tail.moved[i].get_or_init(||addr)!=addr {return Err(Error::Configuration)}
        Ok(())
    }

    pub(crate) fn seal(&self,i:usize,tag:[u8;32])->Result<(),Error> {
        if self.layout!=Layout::World || !(1..=2).contains(&i) || self.relocated(i) {
            return Err(Error::Configuration)
        }
        let link=self.tail.local[i].lock().unwrap().upgrade().ok_or(Error::Stopped)?;
        link.lock().map_err(|_|Error::Stopped)?.retire_to(tag)?;
        Ok(())
    }

    pub(crate) fn seal_state(&self,i:usize)->Option<[u8;32]> {
        self.tail.local[i].lock().ok()?.upgrade()?.lock().ok()?.retired_to()
    }

    // Pre-copy while all three original votes are still available. Keep a
    // verified, unserved journal on disk so retries need at most one lane in RAM.
    pub(crate) async fn learn_vote(&self,i:usize,path:PathBuf,seal:Option<[u8;32]>)->Result<(),Error>{
        if self.layout!=Layout::World || !(1..=2).contains(&i) || self.relocated(i) {
            return Err(Error::Configuration)
        }
        let id=self.identity(i)?;
        let dir=path.clone();
        let existing=tokio::task::spawn_blocking(move || {
            if !dir.try_exists()? {return Ok::<_,Error>(None)}
            let v=Voter::open(dir,id)?;
            if v.retired_to().is_some(){return Err(Error::Stopped)}
            Ok(Some(v))
        }).await.map_err(|_|Error::Stopped)??;
        if existing.is_some() && seal.is_none(){return Ok(())}
        let blank=JournalMark::initial(self.history).map_err(|_|Error::Configuration)?;
        let request=match seal {
            Some(tag)=>Request::new(SEALED,0,blank).data(tag.to_vec()),
            None=>Request::new(STATUS,0,blank),
        };
        let head=timeout(RPC,call(self,i,&request)).await.map_err(|_|Error::Transport)??;
        let s=head.state;
        if (seal.is_some() && head.code!=YES) || s.accepted==0 || s.promise!=s.accepted {
            return Err(Error::NoMajority)
        }
        let mut basis=None;
        if let Some(v)=existing.as_ref() {
            let prev=v.state()?;
            if prev==s {return Ok(())}
            if prev.promise>s.promise || prev.mark.sequence>s.mark.sequence ||
                (prev.mark.sequence==s.mark.sequence && prev.mark!=s.mark) {return Err(Error::Stopped)}
            let rows=v.snapshot(prev.promise,prev.mark)?;
            basis=Some(tokio::task::spawn_blocking(move ||snapshot::blocks::Base::new(prev.mark,&rows))
                .await.map_err(|_|Error::Stopped)??);
        }
        let query=match basis.as_ref().and_then(|b|b.manifest()) {
            Some(hashes)=>Request::new(FETCH_BLOCKS,s.promise,s.mark).data(hashes),
            None=>Request::new(FETCH,s.promise,s.mark),
        };
        let reply=timeout(BULK_LIMIT,stream::pull(self,i,&query,s)).await.map_err(|_|Error::Transport)??;
        if reply.state!=s {return Err(Error::NoMajority)}
        tokio::task::spawn_blocking(move || {
            let data=match reply.code {
                YES=>reply.body,
                PATCH=>basis.as_ref().and_then(|b|b.apply(&reply.body)).ok_or(Error::Transport)?,
                _=>return Err(Error::NoMajority),
            };
            if let Some(mut v)=existing {
                v.install_owned(s.promise,s.mark,data)?;
                if v.state()?!=s {return Err(Error::Stopped)}
            } else {
                let staging=path.with_extension(format!("{:016x}.tmp",getrandom::u64().map_err(|_|Error::Stopped)?));
                drop(Voter::rebuild(&staging,id,s,&data)?);
                fs::rename(staging,&path)?;
                #[cfg(unix)]
                fs::File::open(path.parent().unwrap())?.sync_all()?;
            }
            Ok(())
        }).await.map_err(|_|Error::Stopped)?
    }
}
