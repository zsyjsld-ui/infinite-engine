//! Read an agreed local prefix without starting an election or extending a lease.
use super::*;

impl Group {
    pub(crate) fn history_id(&self) -> [u8;16] { self.history }

    pub(crate) fn capture(&self) -> Result<(State,Vec<u8>),Error> {
        if self.layout!=Layout::World {return Err(Error::Configuration)}
        let mut samples=Vec::with_capacity(2);
        for link in &self.tail.local {
            let Some(v)=link.lock().unwrap().upgrade() else {continue};
            let Ok(guard)=v.try_lock() else {continue};
            let Ok(s)=guard.state() else {continue};
            if s.accepted==0 || s.promise!=s.accepted {continue}
            let rows=guard.snapshot(s.promise,s.mark)?;
            drop(guard);
            for (prior,data) in &samples {
                if *prior==s && *data==rows {
                    let image=replica::image(s.mark,&rows)?;
                    return Ok((s,image))
                }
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
