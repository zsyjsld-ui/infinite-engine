//! Rebuild disposable map caches from the protected role images. Transfer
//! each map to the host at most once per active generation.
use super::*;
use crate::{OfflineArchive, critical_store::{Operation,Transaction,Update,RecordKey,Confirmation}};
use infinite_cluster::{MapId,ChannelId};
use std::{collections::{BTreeMap,BTreeSet},path::PathBuf};

#[derive(Clone,Copy)]
pub struct ArchiveSpec {
    pub slot:u16,
    pub map:MapId,
    pub channel:ChannelId,
    pub hash:[u8;32],
}

impl ArchiveSpec {
    fn binding(&self)->Vec<u8> {
        let mut b=self.map.0.to_le_bytes().to_vec();
        b.extend(self.channel.0.to_le_bytes());
        b.extend(self.hash);
        b
    }
}

#[derive(Clone)]
pub struct Archives {
    ready:Arc<Mutex<BTreeMap<u16,OfflineArchive>>>,
    alive:Arc<AtomicBool>,
}
impl Archives {
    pub fn take(&self,slot:u16)->Option<OfflineArchive> {
        if !self.alive.load(Ordering::Acquire) { return None; }
        self.ready.lock().ok()?.remove(&slot)
    }
}

pub(crate) struct Backup {
    db:CriticalClient,
    slot:u16,
    sequence:u64,
    versions:BTreeMap<u64,u64>,
    pub(crate) alive:Arc<AtomicBool>,
}

impl Backup {
    pub(crate) fn check(&self)->Result<(),String> {
        if self.alive.load(Ordering::Acquire) { Ok(()) } else { Err("archive authority lost".into()) }
    }
    fn commit(&mut self, updates:Vec<Update>)->Result<u64,String> {
        self.check()?;
        let sequence=self.sequence.checked_add(1).ok_or("archive sequence exhausted")?;
        let op=Operation { stream:u64::from(self.slot),sequence };
        let tx=Transaction::new(op,updates,Arc::from([])).map_err(|e|format!("archive transaction: {e:?}"))?;
        let ack=self.db.try_commit(tx).and_then(|p|p.blocking_wait()).map_err(|e|format!("archive quorum: {e:?}"))?;
        self.sequence=sequence;
        match ack {
            Confirmation::Committed { receipt,.. }|Confirmation::Replayed(receipt)=>Ok(receipt.revision)
        }
    }

    pub(crate) fn save(&mut self,rows:Vec<(u64,Vec<u8>)>)->Result<(),String> {
        let mut iter=rows.into_iter().peekable();
        while iter.peek().is_some() {
            let mut bytes=0;
            let mut group=Vec::new();
            while let Some((_,data))=iter.peek() {
                if bytes+data.len()>65_536 { break; }
                bytes+=data.len();
                let (id,data)=iter.next().unwrap();
                group.push(Update { key:RecordKey { table:self.slot,id },
                    expected_revision:*self.versions.get(&id).unwrap_or(&0), value:Some(data.into()) });
            }
            if group.is_empty() { return Err("replicated role exceeds frame limit".into()); }
            let ids:Vec<_>=group.iter().map(|u|u.key.id).collect();
            let version=self.commit(group)?;
            for id in ids { self.versions.insert(id,version); }
        }
        Ok(())
    }
}

impl Group {
    /// Use a dedicated, existing local parent for per-term caches.
    pub fn archives(&self,root:PathBuf,specs:Vec<ArchiveSpec>)->Result<Failover<Archives>,Error> {
        let mut slots=BTreeSet::new();
        let mut maps=BTreeSet::new();
        if self.layout!=Layout::Players || specs.is_empty() || !root.is_dir()
            || specs.iter().any(|s| s.slot==0 || s.slot==u16::MAX || !slots.insert(s.slot)
                || !maps.insert((s.map.0,s.channel.0))) { return Err(Error::Configuration); }
        let history=self.history;
        Ok(self.supervise(move |log| {
            let (specs,root,slots)=(specs.clone(),root.clone(),slots.clone());
            async move {
                let term=log.backend().term;
                let alive=log.backend().alive.clone();
                let rows=log.backend().rows.clone();
                let owner=CriticalStore::start(log).map_err(Error::Storage)?;
                let db=owner.client();
                let ready=tokio::task::spawn_blocking(move || {
                    let mut archives=BTreeMap::new();
                    for key in rows.keys() {
                        let slot=match key.table {
                            0 if key.id==0=>continue,
                            0|u16::MAX=>u16::try_from(key.id).map_err(|_|Error::Configuration)?,
                            t=>t,
                        };
                        if !slots.contains(&slot) { return Err(Error::Configuration); }
                    }
                    for spec in specs {
                        let id=u64::from(spec.slot);
                        let header=RecordKey { table:u16::MAX,id };
                        let stream=RecordKey { table:0,id };
                        let binding=spec.binding();
                        let sequence=match (rows.get(&header),rows.get(&stream)) {
                            (None,None)=>0,
                            (Some(b),Some(r)) if b.get(9..)==Some(binding.as_slice())=>
                                u64::from_le_bytes(r[8..16].try_into().unwrap()),
                            _=>return Err(Error::Configuration),
                        };
                        let mut backup=Backup { db:db.clone(),slot:spec.slot,sequence,
                            versions:BTreeMap::new(),alive:alive.clone() };
                        if sequence==0 {
                            backup.commit(vec![Update {key:header,expected_revision:0,value:Some(binding.into())}])
                                .map_err(Error::Archive)?;
                        }
                        let lo=RecordKey { table:spec.slot,id:0 };
                        let mut roles=Vec::new();
                        for (key,bytes) in rows.range(lo..=RecordKey { id:u64::MAX,..lo }) {
                            if bytes.len()<=9 || sequence==0 { return Err(Error::Configuration); }
                            backup.versions.insert(key.id,u64::from_le_bytes(bytes[..8].try_into().unwrap()));
                            roles.push((key.id,bytes.clone()));
                        }
                        let dir=root.join(format!("{term:032x}-{}",spec.slot));
                        let archive=OfflineArchive::from_replica(&dir,history,spec,roles,backup).map_err(Error::Archive)?;
                        archives.insert(spec.slot,archive);
                    }
                    Ok::<_,Error>(Archives { ready:Arc::new(Mutex::new(archives)),alive })
                }).await.map_err(|_|Error::Stopped)??;
                Ok((owner,ready))
            }
        }))
    }
}
