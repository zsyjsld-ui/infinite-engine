//! Fixed three-member replicated critical state. One proposer at a time
//! appends to the highest accepted prefix. Only intersecting majorities can
//! authorize a writer, complete a read barrier, or confirm a new prefix.
use crate::critical_store::{CriticalClient,CriticalStore};
use infinite_store::{Change,Durability,JournalMark,Limits,Records,critical::{Backend,CriticalJournal,Error as TxError},
    replica::{self,Identity,State,Voter}};
use sha2::{Digest,Sha256};
use std::{collections::VecDeque,net::SocketAddr,path::Path,sync::{Arc,Mutex,atomic::{AtomicBool,Ordering}},time::Duration};
use tokio::{net::TcpListener,sync::{watch,Semaphore},task::{JoinHandle,JoinSet},time::{timeout,sleep}};
mod wire;
mod snapshot;
mod backup;
mod handoff;
mod stream;
pub use snapshot::SnapshotTransfers;
pub(crate) use wire::{read as read_frame, write as write_frame};
mod fence;
mod local_write;
pub(crate) use fence::Fence;
pub mod world;
pub(crate) mod players;
pub use players::{ArchiveRecoveryStats, Archives, ArchiveSpec};
use wire::*;

type Shared = Arc<local_write::LocalVoter>;
const BEAT: Duration = Duration::from_millis(650);
const RPC: Duration = Duration::from_secs(2);
pub(crate) const UPLOAD_SAMPLE:usize=12*1024;
const RECOVERY: Duration = Duration::from_secs(360);
// Two processes sharing the background half of a 1 Mbps game uplink
// can need over 25 minutes for an image at the 40 MiB limit.
const BULK_LIMIT: Duration = Duration::from_secs(30 * 60);
const RESTART: Duration = Duration::from_secs(45);

#[derive(Debug)]
pub enum Error {
    Configuration,
    Reconnecting(world::ReconnectRetry),
    Archive(String),
    Replica(replica::Error),
    Storage(crate::critical_store::Error),
    Transfer(crate::transfer::Error),
    NoMajority,
    Transport,
    Stopped,
}
impl From<std::io::Error> for Error { fn from(_:std::io::Error)->Self { Self::Transport } }
impl From<replica::Error> for Error { fn from(e:replica::Error)->Self { Self::Replica(e) } }

#[derive(Clone)]
pub struct Member {
    pub address: SocketAddr,
    pub key: [u8;32],
}

#[derive(Clone,Copy,PartialEq,Eq)]
pub enum Layout { Critical, Transfer, Players, World }
impl Layout {
    fn domain(self) -> &'static [u8] {
        match self { Self::Critical => b"", Self::Transfer => crate::transfer::DOMAIN, Self::Players => b"players-v1", Self::World => b"world-v1" }
    }
}

struct Tail {
    defer:Mutex<std::time::Instant>,
    // Weak references only. A candidate cannot keep a stopped voter alive.
    local: [Mutex<std::sync::Weak<local_write::LocalVoter>>; 3],
    moved: [std::sync::OnceLock<SocketAddr>;3],
    transfers: Mutex<SnapshotTransfers>,
    flow: Arc<stream::Flow>,
    slots:[Arc<Semaphore>;3],
    behind:[Mutex<Option<State>>;3],
}

#[derive(Clone)]
pub struct Group {
    history:[u8;16],
    layout:Layout,
    members:[Member;3],
    tag:[u8;32],
    tail:Arc<Tail>,
}

impl Group {
    pub fn new(history:[u8;16],layout:Layout,members:[Member;3]) -> Result<Self,Error> {
        if history == [0;16] { return Err(Error::Configuration); }
        let mut hash=Sha256::new().chain_update(b"quorum-v1").chain_update(history).chain_update(layout.domain());
        for (i,member) in members.iter().enumerate() {
            if member.key==[0;32] || members[..i].iter().any(|m|m.key==member.key || m.address==member.address) {
                return Err(Error::Configuration);
            }
            hash.update(member.key);
        }
        let tail=Arc::new(Tail {
            defer:Mutex::new(std::time::Instant::now()),
            moved:Default::default(),
            local:std::array::from_fn(|_|Mutex::new(std::sync::Weak::new())),
            transfers:Mutex::default(),
            flow:Arc::default(),
            slots:std::array::from_fn(|_|Arc::new(Semaphore::new(2))),
            behind:std::array::from_fn(|_|Mutex::new(None)),
        });
        Ok(Self { history,layout,members,tag:hash.finalize().into(),tail })
    }

    // Partition zero uses the base group. Each additional channel has
    // independent history, tickets, journal, voters and election fence.
    pub(crate) fn partition(&self,index:u16)->Result<Self,Error> {
        if index==0 {return Ok(self.clone())}
        let derive=|key:&[u8]|-> [u8;32] {
            Sha256::new().chain_update(b"split-world-v1").chain_update(index.to_le_bytes()).chain_update(key).finalize().into()
        };
        let mut members=self.members.clone();
        for m in &mut members {
            m.address.set_port(m.address.port().checked_add(index).ok_or(Error::Configuration)?);
            m.key=derive(&m.key);
        }
        Self::new(derive(&self.history)[..16].try_into().unwrap(),self.layout,members)
    }

    // A hint delays only future candidacy. It cannot elect a writer or
    // prolong authority. A missing coordinator cannot leave a permanent pin.
    pub(crate) fn defer_election(&self,delay:Duration) {
        *self.tail.defer.lock().unwrap()=std::time::Instant::now()+delay;
    }

    fn deferred(&self)->bool {
        std::time::Instant::now()<*self.tail.defer.lock().unwrap()
    }

    /// Register the physical game uplink, including on a voter-only node.
    /// World hosts automatically supply their configured capacity.
    pub fn set_node_capacity(&self, capacity: infinite_cluster::NodeCapacity) {
        self.tail.flow.configure(capacity.safe_egress_ceiling_kbps());
    }

    /// Diagnostic samples, never a grant of authority. A missing answer
    /// can be due to transport, authentication or storage failure.
    pub async fn inspect(&self) -> [Option<State>;3] {
        self.inspect_timed().await.map(|sample|sample.map(|s|s.0))
    }

    pub(crate) async fn inspect_timed(&self)->[Option<(State,Duration)>;3] {
        let mut samples=[None;3];
        let mut jobs=JoinSet::new();
        for index in 0..3 {
            let group=self.clone();
            jobs.spawn(async move {(index,timeout(RPC,timed_status(&group,index,0)).await)});
        }
        while let Some(result)=jobs.join_next().await {
            if let Ok((index,Ok(Ok(reply))))=result { samples[index]=Some(reply); }
        }
        samples
    }

    pub(crate) async fn inspect_one(&self,index:usize)->Option<Duration> {
        timeout(RPC,timed_status(self,index,0)).await.ok()?.ok().map(|v|v.1)
    }

    pub(crate) async fn upload_time(&self,index:usize)->Option<Duration> {
        timeout(RPC,timed_status(self,index,UPLOAD_SAMPLE)).await.ok()?.ok().map(|v|v.1)
    }

    pub(crate) fn diagnostic_key(&self,index:usize)->[u8;32] {
        Sha256::new().chain_update(b"owner-datagram-v1").chain_update(self.tag)
            .chain_update(self.members[index].key).finalize().into()
    }

    fn identity(&self,index:usize) -> Result<Identity,Error> {
        if index>=3 { return Err(Error::Configuration); }
        Ok(Identity { history:self.history,group:self.tag,member:index as u8,domain:self.layout.domain() })
    }

    /// Bootstrap once on each independent host. Never initialize a blank
    /// voter over a missing or lost member of a running group.
    pub fn create_replica(&self,index:usize,dir:impl AsRef<Path>,listener:TcpListener)
        -> Result<Replica,Error>
    {
        let id=self.identity(index)?;
        self.serve_replica(listener,id,self.members[index].key,Voter::create(dir,id)?)
    }

    /// Replace a lost disk only after permanently retiring the previous
    /// instance. Require two *other* identities and a matching accepted head.
    /// If the survivors diverge or are busy, leave the new directory absent.
    pub async fn rebuild_replica(&self,index:usize,dir:impl AsRef<Path>,listener:TcpListener)
        -> Result<Replica,Error>
    {
        let id=self.identity(index)?;
        let (a,b)=((index+1)%3,(index+2)%3);
        let probe=Request::new(STATUS,0,JournalMark::initial(self.history).map_err(|_|Error::Configuration)?);
        let pair=async {
            let (x,y)=tokio::try_join!(call(self,a,&probe),call(self,b,&probe))?;
            let s=x.state;
            if s!=y.state || s.promise!=s.accepted || s.accepted==0 { return Err(Error::NoMajority); }
            let request=Request::new(FETCH,s.promise,s.mark);
            let (left,right)=tokio::try_join!(stream::pull(self,a,&request,s),stream::pull(self,b,&request,s))?;
            if left.code!=YES || right.code!=YES || left.state!=s || right.state!=s
                || left.body!=right.body { return Err(Error::NoMajority); }
            Ok((s,left.body))
        };
        let (state,data)=timeout(BULK_LIMIT,pair).await.map_err(|_|Error::Transport)??;
        let path=dir.as_ref().to_owned();
        let voter=tokio::task::spawn_blocking(move ||Voter::rebuild(path,id,state,&data))
            .await.map_err(|_|Error::Stopped)??;
        self.serve_replica(listener,id,self.members[index].key,voter)
    }

    pub async fn open_replica(&self,index:usize,dir:impl AsRef<Path>,listener:TcpListener)
        -> Result<Replica,Error>
    {
        let id=self.identity(index)?;
        let path=dir.as_ref().to_owned();
        let open=async {
            loop {
                let path=path.clone();
                let result=tokio::task::spawn_blocking(move || Voter::open(path,id)).await.map_err(|_|Error::Stopped)?;
                match result {
                    Err(replica::Error::Disk(infinite_store::JournalError::Locked)) =>
                        sleep(Duration::from_millis(500)).await,
                    other => return other.map_err(Error::from),
                }
            }
        };
        let voter=timeout(RESTART,open).await.map_err(|_|Error::Transport)??;
        self.serve_replica(listener,id,self.members[index].key,voter)
    }
    fn serve_replica(&self,listener:TcpListener,id:Identity,key:[u8;32],voter:Voter) -> Result<Replica,Error> {
        let shared=Arc::new(local_write::LocalVoter::new(voter,self.layout));
        *self.tail.local[id.member as usize].lock().unwrap()=Arc::downgrade(&shared);
        Replica::serve(listener,id,key,shared,self.tail.flow.clone())
    }
}

/// Each replica owns its own local journal. No player-facing listener.
pub struct Replica { task:JoinHandle<()>, pub(crate) index:usize }
impl Replica {
    fn serve(listener:TcpListener,id:Identity,key:[u8;32],shared:Shared,flow:Arc<stream::Flow>) -> Result<Self,Error> {
        let task=tokio::spawn(async move {
            let mut jobs=JoinSet::new();
            let snapshots=Arc::new(stream::Station::new(flow));
            loop {
                tokio::select! {
                    _=jobs.join_next(), if !jobs.is_empty()=>{}
                    conn=listener.accept(), if jobs.len()<4=>{
                        let Ok((socket,_))=conn else { sleep(BEAT).await; continue };
                        let shared=shared.clone();
                        let snapshots=snapshots.clone();
                        jobs.spawn(async move {
                            if let Ok(Err(Error::Replica(e)))=timeout(BULK_LIMIT,wire::handle(socket,id,key,shared,snapshots)).await {
                                eprintln!("存档副本 {} 拒绝处理，请核对磁盘和日志。{e:?}",id.member);
                            }
                        });
                    }
                }
            }
        });
        Ok(Self { task,index:id.member as usize })
    }

    pub async fn shutdown(mut self) {
        self.task.abort();
        let _=(&mut self.task).await;
    }
}
impl Drop for Replica { fn drop(&mut self) { self.task.abort(); } }

struct Round {
    yes: Vec<(usize,State)>,
    highest: u128,
    synced: bool,
}

impl Group {
    async fn round(&self,request:Request) -> Result<Round,Error> {
        self.contact(request,[true;3]).await
    }

    async fn contact(&self,request:Request,send_body:[bool;3]) -> Result<Round,Error> {
        let limit=if request.kind!=INSTALL { RPC }
            else if request.body.len() >= 128*1024 { BULK_LIMIT } else { RECOVERY };
        self.contact_until(request,send_body,limit).await
    }

    async fn contact_until(&self,request:Request,send_body:[bool;3],limit:Duration) -> Result<Round,Error> {
        let mut work=JoinSet::new();
        let data=matches!(request.kind,PULSE|APPEND);
        let mut may_detach=data;
        let request=Arc::new(request);
        for (i,include) in send_body.into_iter().enumerate() {
            let g=self.clone();
            let q=if include { request.clone() }
                else { Arc::new(Request::new(request.kind,request.term,request.mark)) };
            // Old connections to a failed host may still be timing out when
            // its replacement is already needed for the current majority.
            // Always try it, but cap detached calls at two per member.
            let permit=if data { self.tail.slots[i].clone().try_acquire_owned().ok() } else { None };
            if permit.is_none() { may_detach=false; }
            work.spawn(async move {
                let _permit=permit;
                let answer=timeout(limit,snapshot::send(&g,i,&q)).await;
                if data {
                    if let Ok(Ok(reply))=&answer {
                        if reply.code==BEHIND {
                            *g.tail.behind[i].lock().unwrap()=Some(reply.state);
                        }
                    }
                }
                (i,answer)
            });
        }
        let mut r=Round { yes:Vec::new(),highest:0,synced:true };
        while !work.is_empty() {
            // Do not leave a healthy third copy behind just because its
            // response trailed the second one slightly.
            let wait=if r.yes.len()>=2 { Duration::from_millis(25) } else { limit };
            let Ok(Some(next))=timeout(wait,work.join_next()).await else { break };
            if let Ok((i,Ok(Ok(reply))))=next {
                r.highest=r.highest.max(reply.state.promise);
                match reply.code {
                    YES => {
                        r.yes.push((i,reply.state));
                        r.synced &= reply.synced;
                    }
                    _ => {}
                }
            }
        }
        if r.yes.len()<2 { return Err(Error::NoMajority); }
        if may_detach { work.detach_all(); }
        Ok(r)
    }
}

// A quorum that accepts a prefix intersects every later successful prepare.
// Within a term, append only to the last confirmed prefix. After an uncertain
// append abandon the entire term, including this process's cached view.
struct Mirror {
    group: Group,
    term: u128,
    mark: JournalMark,
    rows: Records,
    recent:VecDeque<Request>,
    recent_bytes:usize,
    alive: Arc<Fence>,
    repairing: Arc<AtomicBool>,
    runtime: tokio::runtime::Handle,
}

impl Group {
    async fn acquire(&self) -> Result<Mirror,Error> {
        let empty=JournalMark::initial(self.history).map_err(|_|Error::Configuration)?;
        let current=self.round(Request::new(STATUS,0,empty)).await?;
        let counter=(current.highest>>64).checked_add(1).filter(|n|*n<=u64::MAX as u128)
            .ok_or(Error::Stopped)?;
        let term=(counter<<64) | u128::from(getrandom::u64().map_err(|_|Error::Transport)?);
        // A prepare is never retried with the same term. The voter requires
        // strict increase, even for simultaneous contenders with identical IDs.
        let votes=self.round(Request::new(PREPARE,term,empty)).await?;
        let &(source,best)=votes.yes.iter().max_by_key(|(_,s)|(s.accepted,s.mark.sequence)).unwrap();
        if votes.yes.iter().any(|(_,s)| s.promise!=term ||
            (s.accepted==best.accepted && s.mark.sequence==best.mark.sequence && s.mark!=best.mark)) {
            return Err(Error::Stopped);
        }
        // On low-bandwidth links a snapshot can outlive the election
        // timeout. Refresh only existing promises while recovering. This
        // never grants read or write authority, and stops with this future.
        let hold=async {
            loop {
                sleep(BEAT).await;
                let _=self.round(Request::new(HOLD,term,empty)).await;
            }
        };
        tokio::select! {
            result=self.restore(term,source,best,votes)=>result,
            _=hold=>unreachable!(),
        }
    }

    async fn restore(&self,term:u128,source:usize,best:State,votes:Round) -> Result<Mirror,Error> {
        let mut send=[false;3];
        for &(i,s) in &votes.yes { send[i]=s.mark!=best.mark; }
        let (rows,install)=timeout(BULK_LIMIT,
            snapshot::recover(self,source,best,&votes,send.contains(&true)))
            .await.map_err(|_|Error::Transport)??;
        if self.contact(install,send).await?.highest>term { return Err(Error::NoMajority); }
        let start=fence::Start::now();
        if self.round(Request::new(PULSE,term,best.mark)).await?.highest>term {
            return Err(Error::NoMajority);
        }
        Ok(Mirror { group:self.clone(),term,mark:best.mark,rows,recent:VecDeque::new(),recent_bytes:0,
            alive:Arc::new(Fence::new(self.layout,start)), repairing:Arc::new(AtomicBool::new(false)),
            runtime:tokio::runtime::Handle::current() })
    }
}

impl Mirror {
    fn round(&mut self, q:Request) -> Result<Round,TxError> {
        if self.stopped() { return Err(TxError::Stopped); }
        let mut start=fence::Start::now();
        match self.runtime.block_on(self.group.write_or_round(q,&self.alive,&mut start)) {
            Ok(r) if r.highest<=self.term && self.alive.renew(start) => Ok(r),
            _ => {
                self.alive.revoke();
                Err(TxError::Stopped)
            }
        }
    }

    fn repair(&self) {
        if self.repairing.load(Ordering::Acquire) { return; }
        let Some((index,peer))=self.group.tail.behind.iter().enumerate().find_map(|(i,slot)| {
            slot.lock().unwrap().take().map(|s|(i,s))
        }) else { return };
        if peer.promise>self.term || (peer.accepted==self.term && peer.mark==self.mark) { return; }
        let (group,flag,term,head)=(self.group.clone(),self.repairing.clone(),self.term,self.mark);
        // A short outage should cost just the missing transactions. Match
        // the complete predecessor digest, never a sequence number alone.
        let start=self.recent.iter().position(|q|peer.accepted==term && q.mark==peer.mark);
        let frames=start.map(|i|self.recent.range(i..).cloned().collect::<Vec<_>>());
        let permit = if frames.is_none() {
            let Some(slot) = group.tail.flow.repair() else {
                self.group.tail.behind[index].lock().unwrap().get_or_insert(peer);
                return;
            };
            Some(slot)
        } else { None };
        self.repairing.store(true,Ordering::Release);
        let rows=frames.is_none().then(||self.rows.clone());
        self.runtime.spawn(async move {
            let _permit = permit;
            if let Some(frames)=frames {
                for request in frames {
                    let result=timeout(RPC,call(&group,index,&request)).await;
                    if !matches!(result,Ok(Ok(reply)) if reply.code==YES) { break; }
                }
            } else if let Some(rows)=rows {
                if let Ok(Ok(request))=tokio::task::spawn_blocking(move || {
                    let data=replica::image(head,&rows)?;
                    Ok::<_,Error>(snapshot::install(term,head,data,&rows))
                }).await {
                    let _=timeout(BULK_LIMIT,snapshot::repair(&group,index,&request)).await;
                }
            }
            flag.store(false,Ordering::Release);
        });
    }
}

impl Backend for Mirror {
    fn records(&self) -> &Records { &self.rows }
    fn mark(&self) -> JournalMark { self.mark }
    fn stopped(&self) -> bool { !self.alive.valid() }
    fn heartbeat(&self) -> Option<Duration> { Some(BEAT) }
    fn barrier(&mut self) -> Result<(),TxError> {
        self.round(Request::new(PULSE,self.term,self.mark))?;
        self.repair();
        Ok(())
    }
    fn publish(&mut self,changes:&[Change]) -> Result<Durability,TxError> {
        let (frame,next)=infinite_store::encode_transaction(self.mark,changes,Limits::default())
            .map_err(|_|TxError::Oversize)?;
        let request=Request::new(APPEND,self.term,self.mark).data(frame);
        let result=self.round(request.clone())
            .map_err(|_|TxError::Uncertain(Arc::new(infinite_store::JournalError::Stopped)))?;
        for c in changes {
            self.rows.insert(c.key,c.value.as_ref().expect("versioned row").clone());
        }
        self.mark=next;
        self.recent_bytes+=request.body.len();
        self.recent.push_back(request);
        while self.recent_bytes>4*1024*1024 || self.recent.len()>256 {
            self.recent_bytes-=self.recent.pop_front().unwrap().body.len();
        }
        self.repair();
        Ok(if result.synced { Durability::DirectorySynced } else { Durability::ProcessCrashOnly })
    }
    fn close(self) -> Result<(),TxError> { Ok(()) }
}

impl Drop for Mirror {
    fn drop(&mut self) { self.alive.revoke(); }
}

/// A session is a hint for routing. The actual read and write paths still
/// require fresh quorums. Never authorize an external side effect by term alone.
#[derive(Clone)]
pub struct Session<C> {
    pub term:u128,
    pub client:C,
    alive:Arc<Fence>,
}

pub struct Failover<C> {
    retiring: Arc<AtomicBool>,
    state:watch::Receiver<Option<Session<C>>>,
    task:JoinHandle<()>,
}

impl<C:Clone> Failover<C> {
    pub fn active(&self) -> Option<Session<C>> {
        self.state.borrow().as_ref().filter(|s|s.alive.valid()).cloned()
    }
    pub async fn wait_active(&mut self,limit:Duration) -> Result<Session<C>,Error> {
        timeout(limit,async {
            loop {
                self.state.borrow_and_update();
                if let Some(s)=self.active() { return Ok(s); }
                self.state.changed().await.map_err(|_|Error::Stopped)?;
            }
        }).await.map_err(|_|Error::NoMajority)?
    }
    pub async fn shutdown(mut self) {
        self.stop();
        let _=(&mut self.task).await;
    }
}
impl<C> Failover<C> {
    fn stop(&self) {
        if let Some(s)=self.state.borrow().as_ref() { s.alive.revoke(); }
        self.task.abort();
    }
}
impl<C> Drop for Failover<C> { fn drop(&mut self) { self.stop(); } }

impl Group {
    fn supervise<C,S,F,Fut>(&self,start:F) -> Failover<C>
    where C:Clone+Send+Sync+'static, S:Send+'static,
        F:Fn(CriticalJournal<Mirror>) -> Fut + Send + 'static,
        Fut:Future<Output=Result<(S,C),Error>> + Send + 'static
    {
        let (tx,state)=watch::channel(None);
        let group=self.clone();
        let retiring=Arc::new(AtomicBool::new(false));
        let leave=retiring.clone();
        let task=tokio::spawn(async move {
            while !leave.load(Ordering::Acquire) {
                if group.deferred() {sleep(Duration::from_millis(150)).await;continue}
                match group.acquire().await {
                    Ok(_) if leave.load(Ordering::Acquire)=>break,
                    Ok(_) if group.deferred()=>continue,
                    Ok(mirror)=>{
                        let (term,alive)=(mirror.term,mirror.alive.clone());
                        let Ok(log)=CriticalJournal::from_backend(mirror,group.layout.domain()) else { break };
                        match start(log).await {
                            Ok((owner,client)) if alive.valid()=>{
                                eprintln!("存档副本多数已确认，开始服务，代次 {term}");
                                tx.send_replace(Some(Session { term,client,alive:alive.clone() }));
                                while alive.valid() { sleep(Duration::from_millis(100)).await; }
                                tx.send_replace(None);
                                drop(owner);
                                eprintln!("存档失去多数确认，已停止原代次读写，等待重新接管");
                            }
                            Ok(_)=>{},
                            Err(error)=>eprintln!("存档接管启动失败。{error:?}"),
                        }
                    }
                    Err(Error::NoMajority)=>{}
                    Err(e)=>eprintln!("存档接管暂缓。{e:?}"),
                }
                let delay=getrandom::u64().unwrap_or(0)%600;
                sleep(Duration::from_millis(700+delay)).await;
            }
        });
        Failover { state,task,retiring }
    }

    pub fn critical(&self) -> Result<Failover<CriticalClient>,Error> {
        if self.layout!=Layout::Critical { return Err(Error::Configuration); }
        Ok(self.supervise(|log| async move {
            let owner=CriticalStore::start(log).map_err(Error::Storage)?;
            let client=owner.client();
            Ok((owner,client))
        }))
    }

    /// Start the transfer listener only while this process owns the group.
    /// Use a stable service endpoint for the independent transfer peers.
    pub fn transfers<F,Fut>(&self,bind:SocketAddr,links:Vec<crate::transfer::Link>,propose:F)
        -> Result<Failover<crate::transfer::TransferClient>,Error>
    where F:Fn(crate::transfer::Reader,crate::transfer::Delivery)->Fut + Send+Sync+Clone+'static,
          Fut:Future<Output=Result<Vec<infinite_store::critical::Update>,crate::transfer::Error>>+Send+'static
    {
        if self.layout!=Layout::Transfer { return Err(Error::Configuration); }
        let history=self.history;
        Ok(self.supervise(move |log| {
            let (links,propose)=(links.clone(),propose.clone());
            async move {
                let listener=TcpListener::bind(bind).await?;
                let mut owner=crate::transfer::TransferStore::start_replica(log,history,links)
                    .map_err(Error::Transfer)?;
                owner.serve(listener,propose).map_err(Error::Transfer)?;
                let client=owner.client();
                Ok((owner,client))
            }
        }))
    }
}

#[cfg(test)]
mod tests;
