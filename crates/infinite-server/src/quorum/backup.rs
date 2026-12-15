//! Read an agreed local prefix without starting an election or extending a lease.
use super::*;

pub(crate) struct ArchiveImage {
    pub head: State,
    pub bytes: Vec<u8>,
    pub blocks: Vec<std::ops::Range<usize>>,
}

impl Group {
    pub(crate) fn history_id(&self) -> [u8;16] { self.history }

    pub(crate) fn capture(&self,confirmed:[Option<State>;3]) -> Result<ArchiveImage,Error> {
        if self.layout!=Layout::World {return Err(Error::Configuration)}
        let mut samples=Vec::with_capacity(2);
        for (index,link) in self.tail.local.iter().enumerate() {
            let Some(v)=link.lock().unwrap().upgrade() else {continue};
            let Ok(guard)=v.try_lock() else {continue};
            let Ok(s)=guard.state() else {continue};
            if guard.retired_to().is_some() || s.accepted==0 || s.promise!=s.accepted {continue}
            let rows=guard.snapshot(s.promise,s.mark)?;
            drop(guard);
            let local=samples.iter().any(|(prior,data)|*prior==s && *data==rows);
            // With only the first local voter left, require a second identity
            // to report this exact accepted journal prefix over the signed RPC.
            if local || (index==0 && self.relocated(1) && confirmed[1..].contains(&Some(s))) {
                drop(samples);
                let bytes=replica::image(s.mark,&rows)?;
                if !local {replica::verify(&bytes,s.mark,self.layout.domain())?;}
                return Ok(ArchiveImage {head:s,bytes,blocks:replica::image_blocks(&rows)})
            }
            samples.push((s,rows));
        }
        Err(Error::NoMajority)
    }

    // During explicit disaster recovery provision only new directories,
    // using the recorded history and newly generated member credentials.
    pub(crate) fn seed(&self,dir:&Path, lane:usize, s:State, image:&[u8])->Result<(),Error>{
        if self.layout!=Layout::World || self.history!=s.mark.history {return Err(Error::Configuration)}
        for index in 0..3 {
            let path=dir.join(if lane==0 {format!("voter-{index}")} else {format!("partition-{lane}-voter-{index}")});
            drop(Voter::rebuild(path,self.identity(index)?,s,image)?);
        }
        Ok(())
    }
}
