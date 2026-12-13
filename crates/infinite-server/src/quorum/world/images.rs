//! Two sets of chunks per slot. Publication changes a single pointer after
//! the complete inactive set has committed. An interrupted write can never
//! replace the last visible snapshot with a mixture of old and new chunks.
use super::*;
use crate::critical_store::{Operation,Transaction,Update,Confirmation};
use std::collections::BTreeMap;

pub(super) const LIMIT:usize=2*1024*1024;
const CHUNK:usize=64*1024-9;
const TABLE:u16=u16::MAX-1;
const STREAM:u64=u64::MAX;
pub(super) const CONTROL:RecordKey=RecordKey { table:TABLE,id:0 };

fn base(slot:u16)->u64 { u64::from(slot)<<8 }
fn bank(slot:u16,revision:u64)->u64 { base(slot)+1+(revision%2)*64 }
fn invalid()->Error { Error::Archive("invalid replicated world image".into()) }

pub(super) struct Images {
    db:CriticalClient,
    sequence:u64,
    // Only world metadata and image chunks. Never retain old role images.
    rows:BTreeMap<u64,(u64,Arc<[u8]>)>,
}

impl Images {
    pub fn open(db:CriticalClient,rows:&Records,manifest:[u8;32])->Result<Self,Error> {
        let mut cache:BTreeMap<u64,(u64,Arc<[u8]>)>=BTreeMap::new();
        for (key,data) in rows.range(CONTROL..=RecordKey {id:u64::MAX,..CONTROL}) {
            if data.len()<=9 { return Err(invalid()); }
            let revision=u64::from_le_bytes(data[..8].try_into().unwrap());
            cache.insert(key.id,(revision,Arc::from(&data[9..])));
        }
        let sequence=match (rows.get(&RecordKey {table:0,id:STREAM}),cache.get(&0)) {
            (None,None) if cache.is_empty()=>0,
            (Some(raw),Some((_,value))) if value.len()==60 && value[..32]==manifest=>
                u64::from_le_bytes(raw[8..16].try_into().unwrap()),
            _=>return Err(Error::Configuration),
        };
        Ok(Self {db,sequence,rows:cache})
    }

    fn get(&self,id:u64)->Result<&[u8],Error> {
        self.rows.get(&id).map(|(_,bytes)|bytes.as_ref()).ok_or_else(invalid)
    }

    async fn put(&mut self,id:u64,bytes:Arc<[u8]>)->Result<(),Error> {
        let sequence=self.sequence.checked_add(1).ok_or(Error::Stopped)?;
        let update=Update { key:RecordKey {table:TABLE,id},
            expected_revision:self.rows.get(&id).map_or(0,|row|row.0),value:Some(bytes.clone()) };
        let tx=Transaction::new(Operation { stream:STREAM,sequence },vec![update],Arc::from([]))
            .map_err(|_|Error::Configuration)?;
        let version=match self.db.commit(tx).await.map_err(Error::Storage)? {
            Confirmation::Committed {receipt,..}|Confirmation::Replayed(receipt)=>receipt.revision,
        };
        self.rows.insert(id,(version,bytes));
        self.sequence=sequence;
        Ok(())
    }

    pub async fn bind(&mut self,manifest:[u8;32],node:NodeId,term:u128)->Result<u64,Error> {
        let epoch=self.sequence.checked_add(1).ok_or(Error::Stopped)?;
        let mut data=manifest.to_vec();
        data.extend(epoch.to_le_bytes());
        data.extend(node.0.to_le_bytes());
        data.extend(term.to_le_bytes());
        self.put(0,data.into()).await?;
        Ok(epoch)
    }

    pub fn read(&self,slot:u16,authority:Authority)->Result<Option<MapImage>,Error> {
        if !self.rows.contains_key(&base(slot)) { return Ok(None); }
        let header=self.get(base(slot))?;
        if header.len()!=44 { return Err(invalid()); }
        let revision=u64::from_le_bytes(header[..8].try_into().unwrap());
        let size=u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
        if !(1..=LIMIT).contains(&size) || revision==0 { return Err(invalid()); }
        let mut bytes=Vec::with_capacity(size);
        for i in 0..size.div_ceil(CHUNK) {
            let chunk=self.get(bank(slot,revision)+i as u64)?;
            if chunk.len()!=CHUNK.min(size-bytes.len()) { return Err(invalid()); }
            bytes.extend(chunk);
        }
        let digest=header[12..].try_into().unwrap();
        let image=MapImage { stamp:ImageStamp {authority,revision,digest},bytes };
        if !image.verify() { return Err(invalid()); }
        Ok(Some(image))
    }

    pub async fn save(&mut self,slot:u16,bytes:&[u8])->Result<(),Error> {
        if !(1..=LIMIT).contains(&bytes.len()) { return Err(invalid()); }
        let digest:[u8;32]=Sha256::digest(bytes).into();
        let revision=if let Some((_,old))=self.rows.get(&base(slot)) {
            if old.len()!=44 { return Err(invalid()); }
            if old[12..]==digest { return Ok(()); }
            u64::from_le_bytes(old[..8].try_into().unwrap()).checked_add(1).ok_or(Error::Stopped)?
        } else { 1 };
        for (i,chunk) in bytes.chunks(CHUNK).enumerate() {
            let id=bank(slot,revision)+i as u64;
            if !self.rows.get(&id).is_some_and(|r|r.1.as_ref()==chunk) {
                self.put(id,Arc::from(chunk)).await?;
            }
        }
        let mut header=revision.to_le_bytes().to_vec();
        header.extend((bytes.len() as u32).to_le_bytes());
        header.extend(digest);
        self.put(base(slot),header.into()).await
    }
}
