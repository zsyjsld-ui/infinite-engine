use super::*;
use crate::quorum::{ArchiveSpec,players::Backup};

impl OfflineArchive {
    pub(crate) fn from_replica(dir:&Path,history:[u8;16],spec:ArchiveSpec,
        rows:Vec<(u64,Arc<[u8]>)>,backup:Backup)->Result<Self,String>
    {
        let mut archive=Self::create(dir,history,spec.map,spec.channel,spec.hash)?;
        let disk=archive.disk.as_mut().unwrap();
        disk.mark_replica_cache()?;
        for chunk in rows.chunks(BATCH) {
            backup.check()?;
            let mut jobs=Vec::with_capacity(chunk.len());
            for (id,bytes) in chunk {
                // The critical value includes a revision and the present flag.
                let data=&bytes[9..];
                if data.len()<=29 { return Err("invalid replicated role".into()); }
                let word=|i:usize|u64::from_le_bytes(data[i..i+8].try_into().unwrap());
                let realm=u32::from_le_bytes(data[17..21].try_into().unwrap());
                let home=match (data[16],realm) {
                    (0,0)=>None,(1,r)=>Some(r),
                    _=>return Err("invalid replicated role origin".into()),
                };
                let state=OfflinePlayer::decode_snapshot(&data[29..],word(21)).ok_or("invalid replicated role")?;
                jobs.push(Write { checkpoint:false,id:*id,identity:ShardAccount::from_parts(word(8),home),
                    token:ControlToken { id:*id,epoch:word(0) },clock_ms:0,queued_at:Instant::now(),
                    state:Arc::new(state),pending:None });
            }
            for (id,entry) in disk.save(&jobs)? { archive.cold.insert(id,entry); }
        }
        archive.authority=Some(backup.alive.clone());
        disk.backup=Some(backup);
        archive.metadata_bytes=disk.metadata_bytes();
        Ok(archive)
    }
}
