//! One authenticated command per TCP connection. Bind both directions to
//! this connection's server challenge and bind replies to the request nonce.
use super::*;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::AeadInPlace};
use tokio::io::{AsyncReadExt,AsyncWriteExt};
use tokio::net::TcpStream;
use infinite_store::replica::IMAGE_LIMIT;

pub(super) const STATUS: u8 = 0;
pub(super) const PREPARE: u8 = 1;
pub(super) const FETCH: u8 = 2;
pub(super) const INSTALL: u8 = 3;
pub(super) const PULSE: u8 = 4;
pub(super) const APPEND: u8 = 5;
pub(super) const HOLD: u8 = 6;
pub(super) const FETCH_BLOCKS: u8 = 7;
pub(super) const INVENTORY: u8 = 8;
pub(super) const INSTALL_BLOCKS: u8 = 9;
pub(super) const SEALED: u8 = 12;
pub(super) const PATCH: u8 = 3;
pub(super) const NEED_FULL: u8 = 4;
pub(super) const YES: u8 = 1;
pub(super) const BEHIND: u8 = 2;

#[derive(Clone)]
pub(super) struct Request {
    pub kind:u8,
    pub term:u128,
    pub mark:JournalMark,
    pub body:Arc<Vec<u8>>,
    pub ranges:Option<Arc<Vec<std::ops::Range<usize>>>>,
}
impl Request {
    pub fn new(kind:u8,term:u128,mark:JournalMark) -> Self {
        Self { kind,term,mark,body:Arc::new(Vec::new()),ranges:None }
    }
    pub fn data(mut self, bytes:Vec<u8>) -> Self { self.body=Arc::new(bytes); self }
}

pub(super) struct Response {
    pub code:u8,
    pub synced:bool,
    pub state:State,
    pub body:Vec<u8>,
}

fn mark(history:[u8;16], data:&[u8]) -> JournalMark {
    JournalMark { history,sequence:u64::from_le_bytes(data[..8].try_into().unwrap()),
        digest:data[8..40].try_into().unwrap() }
}
fn nonce() -> Result<[u8;12],Error> {
    let mut bytes=[0;12];
    getrandom::fill(&mut bytes).map_err(|_|Error::Transport)?;
    Ok(bytes)
}

pub(crate) async fn write(socket:&mut TcpStream,key:&[u8;32],aad:&[u8],mut bytes:Vec<u8>) -> Result<[u8;12],Error> {
    let n=nonce()?;
    Aes256Gcm::new(key.into()).encrypt_in_place(Nonce::from_slice(&n),aad,&mut bytes)
        .map_err(|_|Error::Transport)?;
    socket.write_all(&n).await?;
    socket.write_u32(bytes.len() as u32).await?;
    socket.write_all(&bytes).await?;
    Ok(n)
}

pub(crate) async fn read(socket:&mut TcpStream,key:&[u8;32],aad:&[u8],max:usize,header_limit:Duration) -> Result<([u8;12],Vec<u8>),Error> {
    let mut n=[0;12];
    let header=async {
        socket.read_exact(&mut n).await?;
        socket.read_u32().await
    };
    let len=timeout(header_limit,header).await
        .map_err(|_|Error::Transport)?? as usize;
    if !(16..=max+16).contains(&len) { return Err(Error::Transport); }
    let mut bytes=Vec::new();
    while bytes.len()<len {
        let start=bytes.len();
        bytes.resize((start+65_536).min(len),0);
        timeout(Duration::from_secs(10),socket.read_exact(&mut bytes[start..])).await
            .map_err(|_|Error::Transport)??;
    }
    Aes256Gcm::new(key.into()).decrypt_in_place(Nonce::from_slice(&n),aad,&mut bytes)
        .map_err(|_|Error::Transport)?;
    Ok((n,bytes))
}

pub(super) async fn begin(group:&Group,index:usize,q:&Request) -> Result<(TcpStream,Vec<u8>),Error> {
    let (socket,aad,_)=timed_begin(group,index,q).await?;
    Ok((socket,aad))
}

async fn timed_begin(group:&Group,index:usize,q:&Request) -> Result<(TcpStream,Vec<u8>,std::time::Instant),Error> {
    let member=&group.members[index];
    let mut socket=TcpStream::connect(group.address(index)).await?;
    socket.set_nodelay(true)?;
    let mut challenge=[0;12];
    socket.read_exact(&mut challenge).await?;
    let mut aad=group.tag.to_vec();
    aad.push(index as u8);
    aad.extend(challenge);
    let mut bytes=Vec::with_capacity(73+q.body.len());
    bytes.push(q.kind);
    bytes.extend(q.term.to_le_bytes());
    bytes.extend(q.mark.sequence.to_le_bytes());
    bytes.extend(q.mark.digest);
    bytes.extend_from_slice(&q.body);
    let at=std::time::Instant::now();
    let n=write(&mut socket,&member.key,&aad,bytes).await?;
    aad.extend(n);
    Ok((socket,aad,at))
}

// Measure only the authenticated request/reply, after connect and challenge.
// STATUS ignores its body. A bounded padded request carries no journal data.
pub(super) async fn timed_status(group:&Group,index:usize,padding:usize)->Result<(State,Duration),Error>{
    let request=Request::new(STATUS,0,JournalMark::initial(group.history).unwrap()).data(vec![0;padding]);
    let (mut socket,aad,at)=timed_begin(group,index,&request).await?;
    let reply=response(group,index,&mut socket,&aad,0,RPC).await?;
    Ok((reply.state,at.elapsed()))
}

pub(super) async fn call(group:&Group,index:usize,q:&Request) -> Result<Response,Error> {
    timeout(RECOVERY, single(group,index,q)).await.map_err(|_|Error::Transport)?
}

async fn single(group:&Group,index:usize,q:&Request) -> Result<Response,Error> {
    let (mut socket,aad)=begin(group,index,q).await?;
    let max = match q.kind {
        FETCH | FETCH_BLOCKS => IMAGE_LIMIT,
        INVENTORY => snapshot::MAX_MANIFEST,
        _ => 0,
    };
    response(group,index,&mut socket,&aad,max,RECOVERY).await
}

pub(super) async fn response(group:&Group,index:usize,socket:&mut TcpStream,aad:&[u8],
    max:usize,wait:Duration) -> Result<Response,Error>
{
    let (_,mut bytes)=read(socket,&group.members[index].key,aad,73+max,wait).await?;
    if bytes.len()<73 { return Err(Error::Transport); }
    let state=State { promise:u128::from_le_bytes(bytes[1..17].try_into().unwrap()),
        accepted:u128::from_le_bytes(bytes[17..33].try_into().unwrap()),
        mark:mark(group.history,&bytes[33..73]) };
    let code=bytes[0];
    bytes.drain(..73);
    Ok(Response { code:code & 0x7f,synced:code & 0x80 != 0,state,body:bytes })
}

pub(super) async fn handle(mut socket:TcpStream,id:Identity,key:[u8;32],voter:Shared,
    snapshots:Arc<stream::Station>) -> Result<(),Error> {
    socket.set_nodelay(true)?;
    let challenge=nonce()?;
    socket.write_all(&challenge).await?;
    let mut aad=id.group.to_vec();
    aad.push(id.member);
    aad.extend(challenge);
    let (n,mut bytes)=timeout(RECOVERY,read(&mut socket,&key,&aad,IMAGE_LIMIT+57,RPC))
        .await.map_err(|_|Error::Transport)??;
    aad.extend(n);
    if bytes.len()<57 { return Err(Error::Transport); }
    let kind=bytes[0];
    let term=u128::from_le_bytes(bytes[1..17].try_into().unwrap());
    let head=mark(id.history,&bytes[17..57]);
    bytes.drain(..57);
    if matches!(kind,stream::PULL|stream::PUSH) {
        let q=Request::new(kind,term,head).data(bytes);
        return stream::serve(socket,key,aad,voter,snapshots,q).await;
    }
    timeout(RECOVERY, handle_single(socket,key,aad,voter,snapshots,Request::new(kind,term,head).data(bytes)))
        .await.map_err(|_|Error::Transport)?
}

async fn handle_single(mut socket:TcpStream,key:[u8;32],aad:Vec<u8>,voter:Shared,
    snapshots:Arc<stream::Station>,q:Request) -> Result<(),Error> {
    let Request {kind,term,mark:head,body:bytes,..}=q;
    // Bound peak assembly memory when multiple candidates contact the same
    // voter. Heartbeats and promises never wait for this permit. Keep it
    // through blocking work even if the caller disconnects or times out.
    let permit=if matches!(kind,FETCH|FETCH_BLOCKS|INVENTORY|INSTALL_BLOCKS)
        || (kind==INSTALL && !bytes.is_empty()) {
        Some(snapshots.permit.clone().acquire_owned().await.map_err(|_|Error::Stopped)?)
    } else { None };
    let out=tokio::task::spawn_blocking(move || {
        let _permit=permit;
        let (code,state,body) = respond(&voter,kind,term,head,&bytes)?;
        Ok::<_,Error>(reply(code,state,&body))
    }).await.map_err(|_|Error::Stopped)??;
    write(&mut socket,&key,&aad,out).await?;
    Ok(())
}

pub(super) fn reply(code:u8,state:State,body:&[u8])->Vec<u8> {
    let mut out=Vec::with_capacity(89+body.len());
    out.push(code | if cfg!(unix) { 0x80 } else { 0 });
    out.extend(state.promise.to_le_bytes());
    out.extend(state.accepted.to_le_bytes());
    out.extend(state.mark.sequence.to_le_bytes());
    out.extend(state.mark.digest);
    out.extend_from_slice(body);
    out
}

pub(super) fn respond(voter: &Shared, kind: u8, term: u128, head: JournalMark, bytes: &[u8])
    -> Result<(u8, State, Vec<u8>), Error>
{
    if matches!(kind, FETCH_BLOCKS | INVENTORY | INSTALL_BLOCKS) {
        return snapshot::respond(voter, kind, term, head, bytes);
    }
    let mut v=voter.lock().map_err(|_|Error::Stopped)?;
    let mut body=Vec::new();
    let result=match kind {
        SEALED if bytes.len()==32 && v.retired_to().is_some_and(|tag|tag==bytes) => Ok(()),
        STATUS if v.retired_to().is_some() => return Err(Error::Stopped),
        STATUS => if v.available() { Ok(()) } else { Err(replica::Error::Fenced) },
        PREPARE => v.prepare(term),
        HOLD => v.hold(term),
        FETCH => v.fetch(term,head).map(|data| body=data),
        INSTALL => v.install(term,head,bytes),
        PULSE => v.pulse(term,head),
        APPEND => voter.append(&mut v,term,head,bytes),
        _ => return Err(Error::Transport),
    };
    let code=match result {
        Ok(()) => YES,
        Err(replica::Error::Stale) => BEHIND,
        Err(replica::Error::Fenced) => 0,
        Err(e) => return Err(Error::Replica(e)),
    };
    Ok((code,v.state()?,body))
}
