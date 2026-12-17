//! Durable acceptor for a fixed group. Physical journal sequences include
//! promises and repairs. Logical sequences count application transactions only.
use crate::{critical, Change, FrameKind, Journal, JournalError, JournalMark, JournalOptions,
    Limits, RecordKey, Records, decode_frame, encode_checkpoint};
use std::{path::Path, sync::Arc, time::{Duration,Instant}};

const META: RecordKey = RecordKey { table:0,id:0 };
pub const IMAGE_LIMIT: usize = 40 * 1024 * 1024;
pub const QUIET: Duration = Duration::from_secs(4);
const MAGIC: &[u8] = b"IRV1";

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct State {
    pub promise: u128,
    pub accepted: u128,
    pub mark: JournalMark,
}

#[derive(Clone,Copy)]
pub struct Identity {
    pub history: [u8;16],
    pub group: [u8;32],
    pub member: u8,
    pub domain: &'static [u8],
}

fn options() -> JournalOptions {
    JournalOptions {
        max_live_bytes:32*1024*1024,
        limits:Limits { max_records:250_000,max_checkpoint_bytes:IMAGE_LIMIT,..Limits::default() },
        ..JournalOptions::default()
    }
}

fn metadata(id:Identity,s:State) -> Arc<[u8]> {
    let mut data = MAGIC.to_vec();
    data.extend(id.group);
    data.push(id.member);
    data.extend(s.promise.to_le_bytes());
    data.extend(s.accepted.to_le_bytes());
    data.extend(s.mark.sequence.to_le_bytes());
    data.extend(s.mark.digest);
    data.into()
}

#[derive(Debug)]
pub enum Error { Invalid, Fenced, Stale, Disk(JournalError) }
impl From<JournalError> for Error {
    fn from(e:JournalError) -> Self { Self::Disk(e) }
}

pub struct Voter {
    id: Identity,
    disk: Journal,
    state: State,
    contact: Option<Instant>,
    retired: Option<[u8;32]>,
}

pub fn image(mark:JournalMark, records:&Records) -> Result<Vec<u8>,Error> {
    let rows: Vec<_> = records.iter().map(|(&key,v)|Change { key,value:Some(v.clone()) }).collect();
    encode_checkpoint(mark,&rows,options().limits).map_err(|_|Error::Invalid)
}

/// Ranges in the canonical image of these rows, including the envelope.
/// Keep large values independent. For small rows, use stable key boundaries
/// so an insertion does not shift every subsequent block.
pub fn image_blocks(records: &Records) -> Vec<std::ops::Range<usize>> {
    const MIN: usize = 16 * 1024;
    const TARGET: usize = 64 * 1024;
    let mut start = crate::codec::HEADER;
    let mut at = start;
    let mut ranges = Vec::new();
    ranges.push(0..start);
    for (&key, value) in records {
        let row = Change { key, value: Some(value.clone()) };
        let size = crate::encoded_change_bytes(&row).expect("bounded replica row");
        // Multiplicative hash also distributes sequential or strided IDs.
        let anchor = key.id.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58 == 0;
        if at != start && (size >= MIN || (at - start >= MIN && anchor)) {
            ranges.push(start..at);
            start = at;
        }
        at += size;
        if size >= MIN || at - start >= TARGET {
            ranges.push(start..at);
            start = at;
        }
    }
    if at > start { ranges.push(start..at); }
    ranges.push(at..at + crate::codec::DIGEST);
    ranges
}

pub fn verify(bytes:&[u8], mark:JournalMark, domain:&[u8]) -> Result<Records,Error> {
    let frame = decode_frame(bytes,options().limits).map_err(|_|Error::Invalid)?;
    if frame.checkpoint_mark() != Ok(mark) { return Err(Error::Invalid); }
    let mut rows = Records::new();
    for c in frame.changes { rows.insert(c.key,c.value.ok_or(Error::Invalid)?); }
    critical::validate(&rows,mark.sequence,domain).map_err(|_|Error::Invalid)?;
    Ok(rows)
}

impl Voter {
    pub fn create(dir:impl AsRef<Path>,id:Identity) -> Result<Self,Error> {
        let mark = JournalMark::initial(id.history).map_err(|_|Error::Invalid)?;
        let state = State { promise:0, accepted:0, mark };
        let disk = Journal::create_with_records(dir,id.history,Records::from([(META,metadata(id,state))]),options())?;
        Ok(Self { id,disk,state,retired:None,contact:None })
    }

    /// Seed a permanently replaced member from a common accepted image.
    /// The controller must obtain this state from both surviving voters.
    pub fn rebuild(dir:impl AsRef<Path>,id:Identity,state:State,bytes:&[u8]) -> Result<Self,Error> {
        if state.promise!=state.accepted || state.promise==0 || state.mark.history!=id.history {
            return Err(Error::Invalid);
        }
        let mut rows=verify(bytes,state.mark,id.domain)?;
        rows.insert(META,metadata(id,state));
        let disk=Journal::create_with_records(dir,id.history,rows,options())?;
        Ok(Self { id,disk,state,retired:None,contact:Some(Instant::now()) })
    }

    pub fn open(dir:impl AsRef<Path>,id:Identity) -> Result<Self,Error> {
        let disk = Journal::open_with_lease_recovery(dir,options(),Duration::from_secs(30))?;
        let raw = disk.records().get(&META).ok_or(Error::Invalid)?;
        if disk.mark().history != id.history || !matches!(raw.len(),109|141) { return Err(Error::Invalid); }
        let state = State {
            promise:u128::from_le_bytes(raw[37..53].try_into().unwrap()),
            accepted:u128::from_le_bytes(raw[53..69].try_into().unwrap()),
            mark:JournalMark { history:id.history,sequence:u64::from_le_bytes(raw[69..77].try_into().unwrap()),
                digest:raw[77..109].try_into().unwrap() },
        };
        if state.accepted > state.promise || metadata(id,state).as_ref() != &raw[..109] { return Err(Error::Invalid); }
        // A reboot must not shorten the exclusion period for a world
        // that may still be serving from its previous quorum proof.
        let contact=(state.promise!=0 && id.domain==b"world-v1").then(Instant::now);
        let retired=if raw.len()==141 {
            let tag:[u8;32]=raw[109..].try_into().unwrap();
            if tag==[0;32] || state.promise==0 || state.promise!=state.accepted {return Err(Error::Invalid)}
            Some(tag)
        } else {None};
        let voter = Self { id,disk,state,contact,retired };
        critical::validate(&voter.rows(),state.mark.sequence,id.domain).map_err(|_|Error::Invalid)?;
        Ok(voter)
    }

    pub fn state(&self) -> Result<State,Error> {
        if self.disk.stopped() { return Err(Error::Fenced); }
        Ok(self.state)
    }

    /// One-way handoff of a logical vote to a named destination. The seal
    /// shares the voter's durable journal and survives loss of controller
    /// progress. The old disk can still supply the exact immutable image.
    pub fn retire_to(&mut self, tag:[u8;32]) -> Result<(),Error> {
        let s=self.state()?;
        if tag==[0;32] || s.promise==0 || s.promise!=s.accepted {return Err(Error::Fenced)}
        if let Some(old)=self.retired {
            return if old==tag {Ok(())} else {Err(Error::Fenced)}
        }
        let mut raw=metadata(self.id,s).to_vec();
        raw.extend(tag);
        self.disk.commit(self.disk.mark(),&[Change {key:META,value:Some(raw.into())}])?;
        self.retired=Some(tag);
        Ok(())
    }

    pub fn retired_to(&self)->Option<[u8;32]> {self.retired}

    pub fn available(&self) -> bool {
        self.retired.is_none() && self.contact.is_none_or(|t| t.elapsed() >= QUIET)
    }

    fn rows(&self) -> Records {
        let mut rows = self.disk.records().clone();
        rows.insert(META,critical::initial_records(self.id.domain)[&META].clone());
        rows
    }

    fn persist(&mut self,next:State,mut changes:Vec<Change>) -> Result<(),Error> {
        if self.disk.retained_log_files() >= 512 || self.disk.retained_log_bytes() >= 32*1024*1024 {
            self.disk.checkpoint_with_paced_prune()?;
        }
        changes.insert(0,Change { key:META,value:Some(metadata(self.id,next)) });
        self.disk.commit(self.disk.mark(),&changes)?;
        self.state = next;
        self.contact = Some(Instant::now());
        Ok(())
    }

    /// Strictly increasing even across a reboot. A timeout is only an
    /// election trigger. The on-disk promise fences all older writers.
    pub fn prepare(&mut self,term:u128) -> Result<(),Error> {
        if term <= self.state()?.promise || !self.available() { return Err(Error::Fenced); }
        self.persist(State { promise:term,..self.state },Vec::new())
    }

    /// Suppress needless elections during the current recovery only.
    pub fn hold(&mut self,term:u128) -> Result<(),Error> {
        if self.retired.is_some() || term==0 || self.state()?.promise!=term { return Err(Error::Fenced); }
        self.contact=Some(Instant::now());
        Ok(())
    }

    /// Clone immutable values under the voter lock. Encoding and hashing can
    /// then run outside the lock without mixing in concurrent transactions.
    pub fn snapshot(&self, term: u128, mark: JournalMark) -> Result<Records, Error> {
        if term != self.state()?.promise || mark != self.state.mark { return Err(Error::Fenced); }
        Ok(self.rows())
    }

    pub fn fetch(&self,term:u128,mark:JournalMark) -> Result<Vec<u8>,Error> {
        image(mark,&self.snapshot(term,mark)?)
    }

    /// A newly elected proposer installs the highest accepted prefix it
    /// observed. An existing proposer may only repair forward in its term.
    pub fn install(&mut self,term:u128,mark:JournalMark,bytes:&[u8]) -> Result<(),Error> {
        self.publish_image(term,mark,bytes)
    }

    /// Consume a staged transfer. Release its encoded data before the disk
    /// journal allocates a replacement checkpoint with local metadata.
    pub fn install_owned(&mut self,term:u128,mark:JournalMark,bytes:Vec<u8>) -> Result<(),Error> {
        self.publish_image(term,mark,bytes)
    }

    fn publish_image(&mut self,term:u128,mark:JournalMark,bytes:impl AsRef<[u8]>) -> Result<(),Error> {
        if self.retired.is_some() {return Err(Error::Fenced)}
        let old = self.state()?;
        if term == 0 || term < old.promise || mark.history != self.id.history { return Err(Error::Fenced); }
        if old.accepted == term && mark != old.mark && mark.sequence <= old.mark.sequence {
            return Err(Error::Stale);
        }
        let next = State { promise:term,accepted:term,mark };
        if old.mark == mark {
            if old != next { self.persist(next,Vec::new())?; }
        } else {
            if bytes.as_ref().is_empty() { return Err(Error::Stale); }
            let mut rows = verify(bytes.as_ref(),mark,self.id.domain)?;
            drop(bytes);
            rows.insert(META,metadata(self.id,next));
            self.disk.install_replica(rows)?;
            self.state = next;
        }
        self.contact = Some(Instant::now());
        Ok(())
    }

    pub fn pulse(&mut self,term:u128,mark:JournalMark) -> Result<(),Error> {
        let s = self.state()?;
        if self.retired.is_some() || s.promise > term || term == 0 { return Err(Error::Fenced); }
        if s.promise != term || s.accepted != term || s.mark != mark { return Err(Error::Stale); }
        self.contact = Some(Instant::now());
        Ok(())
    }

    pub fn append(&mut self,term:u128,bytes:&[u8]) -> Result<(),Error> {
        if self.retired.is_some() {return Err(Error::Fenced)}
        let old = self.state()?;
        if term == 0 || old.promise > term { return Err(Error::Fenced); }
        if old.accepted != term { return Err(Error::Stale); }
        let frame = decode_frame(bytes,options().limits).map_err(|_|Error::Invalid)?;
        if frame.kind != FrameKind::Transaction || frame.changes.is_empty()
            || frame.changes.iter().any(|c|c.key==META || c.value.is_none()) { return Err(Error::Invalid); }
        let mark = frame.successor(old.mark).map_err(|_|Error::Stale)?;
        self.persist(State { mark,..old },frame.changes)
    }
}

#[cfg(all(test,feature="fault-injection"))]
mod tests {
    use super::*;
    use crate::{IoStage,critical::{CriticalJournal,Transaction,Update,Operation}};
    use std::fs;

    #[test]
    fn interrupted_seal_cannot_authorize_two_destinations() {
        let root=std::env::temp_dir().join(format!("replica-seal-{}",std::process::id()));
        fs::create_dir(&root).unwrap();
        let id=Identity {history:[3;16],group:[6;32],member:1,domain:b""};
        for stage in [IoStage::BeforePublish,IoStage::AfterPublish,IoStage::BeforeDirectorySync] {
            let dir=root.join(format!("{stage:?}"));
            let mut v=Voter::create(&dir,id).unwrap();
            let mark=v.state().unwrap().mark;
            let bytes=v.fetch(0,mark).unwrap();
            v.prepare(1).unwrap();
            assert!(v.retire_to([9;32]).is_err());
            v.install(1,mark,&bytes).unwrap();
            v.disk.set_fault_hook(Some(Arc::new(move |p| {
                if p.stage==stage {return Err(std::io::Error::other("seal interrupted"))}
                Ok(())
            })));
            assert!(matches!(v.retire_to([9;32]),Err(Error::Disk(_))));
            assert!(v.state().is_err());
            drop(v);
            let mut v=Voter::open(&dir,id).unwrap();
            assert_eq!(v.retired_to(),(stage!=IoStage::BeforePublish).then_some([9;32]));
            v.retire_to([9;32]).unwrap();
            assert!(v.retire_to([8;32]).is_err());
            assert!(v.prepare(2).is_err());
            assert!(v.install(1,mark,&bytes).is_err());
            assert_eq!(v.fetch(1,mark).unwrap(),bytes);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replacement_checkpoint_is_atomic_and_preserves_the_fence() {
        let root=std::env::temp_dir().join(format!("replica-repair-{}",std::process::id()));
        fs::create_dir(&root).unwrap();
        let id=Identity { history:[8;16],group:[1;32],member:2,domain:b"" };
        let mut log=CriticalJournal::create(root.join("source"),id.history).unwrap();
        let tx=Transaction::new(Operation { stream:2,sequence:1 },vec![Update {
            key:RecordKey { table:1,id:12 },expected_revision:0,value:Some(Arc::from([7]))
        }],Arc::from([])).unwrap();
        log.commit(&tx).unwrap();
        let head=log.backend().mark();
        let bytes=image(head,log.backend().records()).unwrap();
        drop(log);
        let mut damaged=bytes.clone();
        *damaged.last_mut().unwrap()^=1;
        for (stage,published) in [
            (IoStage::AfterWrite,false),(IoStage::AfterFileSync,false),(IoStage::BeforePublish,false),
            (IoStage::AfterPublish,true),(IoStage::BeforeDirectorySync,true),
            (IoStage::BeforePrune,true),(IoStage::AfterPrune,true),
        ] {
            let dir=root.join(format!("{stage:?}"));
            let mut voter=Voter::create(&dir,id).unwrap();
            voter.prepare(10).unwrap();
            let old=voter.state().unwrap();
            assert!(matches!(voter.install(10,head,&damaged),Err(Error::Invalid)));
            assert_eq!(voter.state().unwrap(),old);
            voter.disk.set_fault_hook(Some(Arc::new(move |point| {
                if point.stage==stage { return Err(std::io::Error::other("interrupted repair")); }
                Ok(())
            })));
            assert!(matches!(voter.install(10,head,&bytes),Err(Error::Disk(_))),"{stage:?}");
            drop(voter);
            let mut reopened=Voter::open(dir,id).unwrap();
            let expected=if published { State { promise:10,accepted:10,mark:head } } else { old };
            assert_eq!(reopened.state().unwrap(),expected,"{stage:?}");
            assert!(matches!(reopened.prepare(9),Err(Error::Fenced)));
            reopened.install(10,head,&bytes).unwrap();
            assert_eq!(reopened.fetch(10,head).unwrap(),bytes);
        }
        fs::remove_dir_all(root).unwrap();
    }
}
