//! A starter retains its original live voters. Only the SSH-side administrator
//! can request an agreed image. Never serve a live journal or a local path.
use super::*;
use infinite_store::{JournalMark, replica::{State as Head, IMAGE_LIMIT}};
use sha2::{Digest,Sha256};

const BLOCK:usize=64*1024;
// A small row can take a 64 KiB group just past the target. Keep it whole.
const STABLE_BLOCK:usize=80*1024;
type Checked<T>=Result<T,u16>;

pub(super) struct Capture {
    id:String,
    data:Vec<u8>,
    stable:bool,
    ends:Vec<usize>,
}

impl Capture {
    fn new(mut data:Vec<u8>,image:&[u8],blocks:Vec<std::ops::Range<usize>>,stable:bool)->Self {
        let offset=data.len();
        data.extend_from_slice(image);
        let mut ends=Vec::new();
        if stable {
            // Join the variable IEB1 line to the replica envelope. Restart
            // splitting at every record boundary, even after oversized rows.
            for r in blocks {
                let mut start=offset+r.start;
                let end=offset+r.end;
                while end-start>STABLE_BLOCK {
                    start+=STABLE_BLOCK;
                    ends.push(start);
                }
                ends.push(end);
            }
        } else {
            ends.extend((BLOCK..data.len()).step_by(BLOCK));
            ends.push(data.len());
        }
        Self{id:checksum(&data),data,stable,ends}
    }

    fn block(&self,n:usize)->Checked<&[u8]> {
        let end=*self.ends.get(n).ok_or(409u16)?;
        let start=if n==0 {0} else {self.ends[n-1]};
        Ok(&self.data[start..end])
    }

    fn index(&self,prefix:&str,lane:usize,seq:u64)->Checked<String> {
        // IEB2 only describes the transfer. The file and restore index stay IEB1.
        let tag=if self.stable {"IEB2"} else {"IEB1"};
        let mut index=format!("{tag}{} {lane} {seq} {} {}\n",&prefix[4..],self.data.len(),self.id);
        for n in 0..self.ends.len() {
            let block=self.block(n)?;
            if self.stable {index.push_str(&format!("{} ",block.len()));}
            index.push_str(&checksum(block));
            index.push('\n');
        }
        Ok(index)
    }
}

pub(super) fn decode<const N:usize>(s:&str)->Checked<[u8;N]> {
    if s.len()!=N*2 || !s.bytes().all(|v|v.is_ascii_hexdigit()) {return Err(422)}
    let mut bytes=[0;N];
    for (i,b) in bytes.iter_mut().enumerate() {
        *b=u8::from_str_radix(&s[i*2..i*2+2],16).map_err(|_|422u16)?;
    }
    Ok(bytes)
}

fn checksum(bytes:&[u8])->String {plan::hex(&Sha256::digest(bytes))}

impl Station {
    fn backup_prefix(&self,m:&Mounted)->String {
        format!("IEB1 {} {} {} {}",m.plan.label,plan::hex(&self.manifest),m.groups.len(),
            plan::hex(&m.group.history_id()))
    }

    // Bind an export to the installed manifest and all ordered lane histories.
    pub(super) fn backup_id(&self,m:&Mounted)->String {
        let mut key=self.backup_prefix(m);
        for group in &m.groups {
            key.push(' ');
            key.push_str(&plan::hex(&group.history_id()));
        }
        checksum(key.as_bytes())
    }

    pub(in crate::owner) async fn capture(self:&Arc<Self>,input:&str,stable:bool)->Checked<String> {
        let (label,n)=input.split_once('/').ok_or(400u16)?;
        let lane=n.parse::<usize>().map_err(|_|400u16)?;
        let guard=self.exporting.clone().try_lock_owned().map_err(|_|409u16)?;
        let (lane_group,prefix)={
            let state=self.state.lock().unwrap();
            let m=state.mounted.as_ref().filter(|m|m.plan.starter() && !m.extra()
                && m.plan.label==label && matches!(m.phase,Phase::Running|Phase::Parked)).ok_or(409u16)?;
            let g=m.groups.get(lane).ok_or(400u16)?;
            (g.clone(),self.backup_prefix(m))
        };
        let confirmed=if lane_group.relocated(1) {lane_group.inspect().await} else {[None;3]};
        let out=self.export.clone();
        tokio::task::spawn_blocking(move || {
            let _guard=guard;
            // Only one image in memory, no per-request accumulation.
            out.lock().unwrap().take();
            let image=lane_group.capture(confirmed).map_err(|_|503u16)?;
            let s=image.head;
            let header=format!("{prefix} {lane} {} {} {} {}\n",plan::hex(&s.mark.history),s.mark.sequence,
                s.accepted,plan::hex(&s.mark.digest)).into_bytes();
            let capture=Capture::new(header,&image.bytes,image.blocks,stable);
            drop(image.bytes);
            let index=capture.index(&prefix,lane,s.mark.sequence)?;
            *out.lock().unwrap()=Some(capture);
            Ok(index)
        }).await.map_err(|_|500u16)?
    }

    pub(in crate::owner) fn block(&self,input:&str,stable:bool)->Checked<Vec<u8>> {
        let (id,n)=input.split_once('/').ok_or(400u16)?;
        let at=n.parse::<usize>().map_err(|_|400u16)?;
        let export=self.export.lock().unwrap();
        let c=export.as_ref().filter(|c|c.id==id && c.stable==stable).ok_or(409u16)?;
        Ok(c.block(at)?.to_vec())
    }
}

fn folder(dir:&Path)->PathBuf {dir.parent().unwrap().join("recover")}

fn index(dir:&Path,manifest:[u8;32],count:usize)->Checked<(String,Vec<String>,[u8;16])>{
    let root=folder(dir);
    if root.is_symlink() {return Err(422)}
    let list=existing(&root.join("index")).map_err(|_|422u16)?.ok_or(422u16)?;
    let mut lines=list.lines();
    let header=lines.next().ok_or(422u16)?;
    let fields=header.split(' ').collect::<Vec<_>>();
    let ["IEB1",group,m,n,h]=fields[..] else {return Err(422)};
    decode::<6>(group)?;
    if m!=plan::hex(&manifest) || n!=count.to_string(){return Err(422)}
    let hashes=lines.map(str::to_owned).collect::<Vec<_>>();
    if hashes.len()!=count {return Err(422)}
    for hash in &hashes {decode::<32>(hash)?;}
    Ok((header.to_string(),hashes,decode(h)?))
}

pub(super) fn origin(dir:&Path,manifest:[u8;32],count:usize)->Checked<[u8;16]> {
    Ok(index(dir,manifest,count)?.2)
}

fn read(dir:&Path,lane:usize,header:&str,hash:&str,g:&Group)->Checked<(Head,Vec<u8>)> {
    let file=folder(dir).join(format!("{lane}.ieb"));
    let meta=fs::symlink_metadata(&file).map_err(|_|422u16)?;
    if !meta.is_file() || meta.len()>IMAGE_LIMIT as u64+512 {return Err(422)}
    let bytes=fs::read(file).map_err(|_|422u16)?;
    if checksum(&bytes)!=hash {return Err(422)}
    let cut=bytes.iter().position(|b|*b==b'\n').ok_or(422u16)?;
    let row=std::str::from_utf8(&bytes[..cut]).map_err(|_|422u16)?;
    let rest=row.strip_prefix(&format!("{header} {lane} ")).ok_or(422u16)?;
    let fields=rest.split(' ').collect::<Vec<_>>();
    let [h,n,t,d]=fields[..] else {return Err(422)};
    let term=t.parse::<u128>().map_err(|_|422u16)?;
    let mark=JournalMark{history:decode(h)?,sequence:n.parse().map_err(|_|422u16)?,digest:decode(d)?};
    if term==0 || g.history_id()!=mark.history {return Err(422)}
    let image=bytes[cut+1..].to_vec();
    infinite_store::replica::verify(&image,mark,b"world-v1").map_err(|_|422u16)?;
    Ok((Head{promise:term,accepted:term,mark},image))
}

pub(super) fn restore(dir:&Path,manifest:[u8;32],groups:Vec<Group>)->Checked<()> {
    let (prefix,hashes,history)=index(dir,manifest,groups.len())?;
    if history!=groups[0].history_id(){return Err(422)}
    // Fail before creating any voters if even the last channel is damaged.
    for (lane,g) in groups.iter().enumerate() {read(dir,lane,&prefix,&hashes[lane],g)?;}
    create(&dir.join("source-history"),&plan::hex(&history)).map_err(|_|500u16)?;
    for (lane,g) in groups.iter().enumerate(){
        let (state,image)=read(dir,lane,&prefix,&hashes[lane],g)?;
        g.seed(dir,lane,state,&image).map_err(|_|500u16)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinite_store::{RecordKey,Records,replica};
    use std::collections::HashSet;

    #[test]
    fn stable_archive_survives_sequence_rollover_and_record_growth() {
        compare_layouts(256);
    }

    #[test]
    #[ignore = "12 MiB transfer comparison"]
    fn archive_transfer_volume() {
        compare_layouts(3072);
    }

    fn compare_layouts(records:u64) {
        let mut rows=Records::new();
        for id in 0..records {
            rows.insert(RecordKey{table:2,id},id.to_le_bytes().repeat(512).into());
        }
        let mut seen:[HashSet<[u8;32]>;2]=Default::default();
        for (seq,len) in [(98,0),(99,4096),(100,4096),(101,4097)] {
            if len!=0 {rows.insert(RecordKey{table:2,id:0},vec![seq as u8;len].into());}
            let mark=JournalMark{history:[1;16],sequence:seq,digest:[seq as u8;32]};
            let image=replica::image(mark,&rows).unwrap();
            let header=format!("IEB1 {:012x} {:064x} 4 {:032x} 0 {:032x} {seq} 3 {seq:064x}\n",1,2,1,1).into_bytes();
            let mut sent=[0;2];
            for (i,stable) in [false,true].into_iter().enumerate() {
                let c=Capture::new(header.clone(),&image,replica::image_blocks(&rows),stable);
                assert_eq!(c.ends.last(),Some(&c.data.len()));
                for n in 0..c.ends.len() {
                    let block=c.block(n).unwrap();
                    assert!(!block.is_empty() && block.len()<=STABLE_BLOCK);
                    if seen[i].insert(Sha256::digest(block).into()) {sent[i]+=block.len();}
                }
            }
            println!("seq={seq} fixed={} stable={}",sent[0],sent[1]);
            if seq>=100 {
                assert!(sent[0]>=image.len());
                assert!(sent[1]<=STABLE_BLOCK+512);
            }
        }
    }

    #[test]
    fn oversized_ranges_restart_at_the_next_record() {
        let n=2*STABLE_BLOCK+1;
        let c=Capture::new(vec![0;20],&vec![1;n+16],vec![0..8,8..n+8,n+8..n+16],true);
        assert_eq!(c.ends,[28,28+STABLE_BLOCK,28+2*STABLE_BLOCK,28+n,36+n]);
        assert!(c.block(usize::MAX).is_err());
    }
}
