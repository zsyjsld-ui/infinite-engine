//! Bounded ownership transfer to a serialized journal worker. A second worker
//! prepares at most one immutable checkpoint while commits continue.
use std::{collections::BTreeMap,io,sync::{Arc,atomic::{AtomicBool,AtomicU8,AtomicU64,Ordering},mpsc::{self,Receiver,SyncSender,TrySendError,TryRecvError,RecvTimeoutError}},thread::{self,JoinHandle},time::{Duration,Instant}};
use crate::{Change,CommitReceipt,Journal,JournalError,JournalMark,Limits,PreparedCheckpoint,encoded_transaction_bytes,journal::CheckpointPruneJob};
const QUEUED:u8=0;const CLAIMED:u8=1;const CANCELLED:u8=2;const FINISHED:u8=3;

/// Automatic background high-watermark compaction policy preventing unattended 24x7 journals
/// from hitting `JournalOptions::max_log_files` (`4096`) or `max_log_bytes` (`256 MiB`).
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct AutoCheckpointPolicy{
 pub trigger_log_files:usize,
 pub trigger_log_bytes:u64,
}
impl AutoCheckpointPolicy{
 pub const fn disabled()->Self{Self{trigger_log_files:0,trigger_log_bytes:0}}
 pub const fn default_24x7()->Self{Self{trigger_log_files:512,trigger_log_bytes:32*1024*1024}}
 #[inline]
 pub const fn should_trigger(&self,retained_files:usize,retained_bytes:u64)->bool{
  (self.trigger_log_files>0&&retained_files>=self.trigger_log_files)
   ||(self.trigger_log_bytes>0&&retained_bytes>=self.trigger_log_bytes)
 }
}
impl Default for AutoCheckpointPolicy{fn default()->Self{Self::disabled()}}

#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct JournalTelemetrySnapshot{
 pub retained_log_files:usize,
 pub retained_log_bytes:u64,
 pub checkpoint_sequence:u64,
 pub auto_checkpoints_completed:u64,
 pub checkpoint_in_progress:bool,
}

#[derive(Default)]
struct SharedTelemetry{
 retained_log_files:AtomicU64,
 retained_log_bytes:AtomicU64,
 checkpoint_sequence:AtomicU64,
 auto_checkpoints_completed:AtomicU64,
 checkpoint_in_progress:AtomicBool,
}
impl SharedTelemetry{
 fn refresh_from_journal(&self,j:&Journal){
  self.retained_log_files.store(j.retained_log_files()as u64,Ordering::Relaxed);
  self.retained_log_bytes.store(j.retained_log_bytes(),Ordering::Relaxed);
 }
 fn snapshot(&self)->JournalTelemetrySnapshot{
  JournalTelemetrySnapshot{
   retained_log_files:self.retained_log_files.load(Ordering::Relaxed)as usize,
   retained_log_bytes:self.retained_log_bytes.load(Ordering::Relaxed),
   checkpoint_sequence:self.checkpoint_sequence.load(Ordering::Acquire),
   auto_checkpoints_completed:self.auto_checkpoints_completed.load(Ordering::Acquire),
   checkpoint_in_progress:self.checkpoint_in_progress.load(Ordering::Acquire),
  }
 }
}

#[derive(Clone,Copy,Debug)]
pub struct ServiceOptions{pub outstanding:usize,pub retained_bytes:usize}
impl Default for ServiceOptions{fn default()->Self{Self{outstanding:256,retained_bytes:32*1024*1024}}}
#[derive(Debug)]
pub enum ServiceError {
    InvalidOptions,
    Spawn(io::Error),
    WorkerLost,
    Journal(JournalError),
    /// A staged batch could not be submitted during shutdown.
    Submission(SubmitError),
}

pub(crate) const COMMIT_OVERHEAD_BYTES: usize = 128;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum SubmitError{Full,Oversize,Closed,TicketExhausted}
#[derive(Debug)]
pub struct RejectedCommit{pub reason:SubmitError,pub changes:Vec<Change>}
#[derive(Clone,Debug)]
pub struct Ticket{id:u64,state:Arc<AtomicU8>}
impl Ticket{
 pub fn id(&self)->u64{self.id}
 /// Linearizes against worker claim. True means no commit will begin for this
 /// ticket; false means it may already be published and must not be rolled back.
 pub fn cancel(&self)->bool{match self.state.compare_exchange(QUEUED,CANCELLED,Ordering::AcqRel,Ordering::Acquire){Ok(_)=>true,Err(state)=>state==CANCELLED}}
}
#[derive(Debug)]
pub enum CompletionKind{Commit(Result<CommitReceipt,JournalError>),Checkpoint(Result<JournalMark,JournalError>),Cancelled}
#[derive(Debug)]
pub struct Completion{pub ticket:u64,pub kind:CompletionKind}
pub struct Shutdown{pub completions:Vec<Completion>,pub worker:Result<(),ServiceError>}
enum CommandKind{Commit{expected:Option<JournalMark>,changes:Vec<Change>},Checkpoint}
enum Command {
    Write { ticket: Ticket, kind: CommandKind },
    CheckTables { tables: Vec<u16>, reply: mpsc::Sender<[u8; 32]> },
}

// Only shared projections need this check. Hash the ordered rows of the
// claimed tables on demand, without retaining a second copy of the journal.
pub(crate) fn table_digest(rows: &crate::Records, tables: &[u16]) -> [u8; 32] {
    use crate::RecordKey;
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    for &table in tables {
        let start = RecordKey { table, id: 0 };
        let end = RecordKey { table, id: u64::MAX };
        for (key, value) in rows.range(start..=end) {
            digest.update(table.to_le_bytes());
            digest.update(key.id.to_le_bytes());
            digest.update((value.len() as u64).to_le_bytes());
            digest.update(value);
        }
    }
    digest.finalize().into()
}
struct Reservation{bytes:usize,ticket:Ticket}
pub struct JournalService{status:crate::JournalStatus,sender:Option<SyncSender<Command>>,receiver:Receiver<Completion>,worker:Option<JoinHandle<Result<(),JournalError>>>,pending:BTreeMap<u64,Reservation>,bytes:usize,next:u64,options:ServiceOptions,limits:Limits,mark:JournalMark,lost:bool,telemetry:Arc<SharedTelemetry>}
fn complete(sender:&mpsc::Sender<Completion>,ticket:&Ticket,kind:CompletionKind){ticket.state.store(FINISHED,Ordering::Release);let _=sender.send(Completion{ticket:ticket.id,kind});}
struct PendingPrune{
 opt_ticket:Option<Ticket>,
 mark:JournalMark,
 worker:JoinHandle<Result<(),JournalError>>,
}
fn record_auto_outcome(
 telemetry:&SharedTelemetry,
 result:&Result<JournalMark,JournalError>,
 auto_error:&mut Option<JournalError>,
 auto_failures:&mut u32,
 auto_backoff_until:&mut Option<Instant>,
 journal_stopped:bool,
){
 match result{
  Ok(_)=>{
   telemetry.auto_checkpoints_completed.fetch_add(1,Ordering::AcqRel);
   *auto_failures=0;
   *auto_backoff_until=None;
   if !journal_stopped{*auto_error=None;}
  }
  Err(_)=>{
   *auto_failures=auto_failures.saturating_add(1);
   let backoff_ms=(200u64<<(*auto_failures).min(7)).min(30_000);
   *auto_backoff_until=Some(Instant::now()+Duration::from_millis(backoff_ms));
  }
 }
}
fn finish_settled_prune(
 journal:&mut Journal,
 sender:&mpsc::Sender<Completion>,
 telemetry:&SharedTelemetry,
 opt_ticket:Option<Ticket>,
 mark:JournalMark,
 prune_result:Result<(),JournalError>,
 auto_error:&mut Option<JournalError>,
 auto_failures:&mut u32,
 auto_backoff_until:&mut Option<Instant>,
){
 let result=match prune_result{
  Ok(())=>{
   telemetry.checkpoint_sequence.store(mark.sequence,Ordering::Release);
   Ok(mark)
  }
  Err(e)=>{journal.fail_stop();Err(e)}
 };
 telemetry.refresh_from_journal(journal);
 telemetry.checkpoint_in_progress.store(false,Ordering::Release);
 match opt_ticket{
  Some(ticket)=>complete(sender,&ticket,CompletionKind::Checkpoint(result)),
  None=>{
   record_auto_outcome(telemetry,&result,auto_error,auto_failures,auto_backoff_until,journal.stopped());
   if let Err(e)=result{if auto_error.is_none(){*auto_error=Some(e);}}
  }
 }
}
fn settle_prune_job(
 journal:&mut Journal,
 sender:&mpsc::Sender<Completion>,
 telemetry:&SharedTelemetry,
 pending:PendingPrune,
 auto_error:&mut Option<JournalError>,
 auto_failures:&mut u32,
 auto_backoff_until:&mut Option<Instant>,
){
 let prune_result=match pending.worker.join(){
  Ok(res)=>res,
  Err(_)=>Err(JournalError::Stopped),
 };
 finish_settled_prune(
  journal,
  sender,
  telemetry,
  pending.opt_ticket,
  pending.mark,
  prune_result,
  auto_error,
  auto_failures,
  auto_backoff_until,
 );
}
fn settle_checkpoint_job(
 journal:&mut Journal,
 sender:&mpsc::Sender<Completion>,
 telemetry:&SharedTelemetry,
 opt_ticket:Option<Ticket>,
 job:JoinHandle<Result<PreparedCheckpoint,JournalError>>,
 prune_slot:&mut Option<PendingPrune>,
 auto_error:&mut Option<JournalError>,
 auto_failures:&mut u32,
 auto_backoff_until:&mut Option<Instant>,
){
 let publish_res:Result<(JournalMark,CheckpointPruneJob),JournalError>=match job.join(){
  Ok(Ok(prepared))=>{
   let mark=prepared.mark();
   journal.finish_checkpoint_publish(prepared).map(|p|(mark,p))
  }
  Ok(Err(e))=>Err(e),
  Err(_)=>{journal.fail_stop();Err(JournalError::Stopped)}
 };
 telemetry.refresh_from_journal(journal);
 match publish_res{
  Ok((mark,prune_job))=>{
   let job_holder=Arc::new(std::sync::Mutex::new(Some(prune_job)));
   let worker_holder=Arc::clone(&job_holder);
   match thread::Builder::new().name("infinite-checkpoint-prune".into()).spawn(move||{
    worker_holder.lock().unwrap().take().expect("prune job present").run()
   }){
    Ok(worker)=>{
     *prune_slot=Some(PendingPrune{opt_ticket,mark,worker});
    }
    Err(_)=>{
     let sync_res=job_holder.lock().unwrap().take().expect("unclaimed prune job").run();
     finish_settled_prune(
      journal,
      sender,
      telemetry,
      opt_ticket,
      mark,
      sync_res,
      auto_error,
      auto_failures,
      auto_backoff_until,
     );
    }
   }
  }
  Err(e)=>{
   telemetry.checkpoint_in_progress.store(false,Ordering::Release);
   match opt_ticket{
    Some(ticket)=>complete(sender,&ticket,CompletionKind::Checkpoint(Err(e))),
    None=>{
     let err_res:Result<JournalMark,JournalError>=Err(JournalError::Stopped);
     record_auto_outcome(telemetry,&err_res,auto_error,auto_failures,auto_backoff_until,journal.stopped());
     if auto_error.is_none(){*auto_error=Some(e);}
    }
   }
  }
 }
}
fn work(mut journal:Journal,receiver:Receiver<Command>,sender:mpsc::Sender<Completion>,auto_policy:AutoCheckpointPolicy,telemetry:Arc<SharedTelemetry>)->Result<(),JournalError>{
 telemetry.refresh_from_journal(&journal);
 let mut checkpoint:Option<(Option<Ticket>,JoinHandle<Result<PreparedCheckpoint,JournalError>>)>=None;
 let mut prune:Option<PendingPrune>=None;
 let mut auto_error:Option<JournalError>=None;
 let mut auto_failures:u32=0;
 let mut auto_backoff_until:Option<Instant>=None;
 let mut last_heartbeat=Instant::now();
 let mut disconnected=false;
 loop{
  if last_heartbeat.elapsed()>=Duration::from_millis(500){
   let _=journal.refresh_lock_heartbeat();
   last_heartbeat=Instant::now();
  }
  if prune.as_ref().is_some_and(|p|p.worker.is_finished()){
   let p=prune.take().unwrap();
   settle_prune_job(&mut journal,&sender,&telemetry,p,&mut auto_error,&mut auto_failures,&mut auto_backoff_until);
  }
  if prune.is_none()&&checkpoint.as_ref().is_some_and(|(_,job)|job.is_finished()){
   let(opt_ticket,job)=checkpoint.take().unwrap();
   settle_checkpoint_job(&mut journal,&sender,&telemetry,opt_ticket,job,&mut prune,&mut auto_error,&mut auto_failures,&mut auto_backoff_until);
  }
  if disconnected{if checkpoint.is_none()&&prune.is_none(){break;}thread::sleep(Duration::from_millis(5));continue;}
  let command=match receiver.recv_timeout(Duration::from_millis(5)){Ok(c)=>c,Err(RecvTimeoutError::Timeout)=>continue,Err(RecvTimeoutError::Disconnected)=>{disconnected=true;continue;}};
  let (ticket, kind) = match command {
      Command::Write { ticket, kind } => (ticket, kind),
      Command::CheckTables { tables, reply } => {
          if !journal.stopped() {
              let _ = reply.send(table_digest(journal.records(), &tables));
          }
          continue;
      }
  };
  if ticket.state.compare_exchange(QUEUED,CLAIMED,Ordering::AcqRel,Ordering::Acquire).is_err(){complete(&sender,&ticket,CompletionKind::Cancelled);continue;}
  match kind{
   CommandKind::Commit{expected,changes}=>{
    let result=journal.commit(expected.unwrap_or_else(||journal.mark()),&changes);
    telemetry.refresh_from_journal(&journal);
    complete(&sender,&ticket,CompletionKind::Commit(result));
    let backoff_ready=auto_backoff_until.is_none_or(|until|Instant::now()>=until);
    if checkpoint.is_none()&&prune.is_none()&&!journal.stopped()&&backoff_ready&&auto_policy.should_trigger(journal.retained_log_files(),journal.retained_log_bytes()){
     if let Ok(Some(job))=journal.begin_checkpoint(){
      if let Ok(worker)=thread::Builder::new().name("infinite-auto-checkpoint".into()).spawn(move||job.prepare()){
       telemetry.checkpoint_in_progress.store(true,Ordering::Release);
       checkpoint=Some((None,worker));
      }
     }
    }
   }
   CommandKind::Checkpoint=>{
    if checkpoint.as_ref().is_some_and(|(t,_)|t.is_none()){
     let(opt_t,job)=checkpoint.take().unwrap();
     settle_checkpoint_job(&mut journal,&sender,&telemetry,opt_t,job,&mut prune,&mut auto_error,&mut auto_failures,&mut auto_backoff_until);
    }
    if prune.as_ref().is_some_and(|p|p.opt_ticket.is_none()){
     let p=prune.take().unwrap();
     settle_prune_job(&mut journal,&sender,&telemetry,p,&mut auto_error,&mut auto_failures,&mut auto_backoff_until);
    }
    if checkpoint.is_some()||prune.is_some(){complete(&sender,&ticket,CompletionKind::Checkpoint(Err(JournalError::CheckpointBusy)));continue;}
    match journal.begin_checkpoint(){
     Ok(Some(job))=>match thread::Builder::new().name("infinite-checkpoint".into()).spawn(move||job.prepare()){
      Ok(worker)=>{telemetry.checkpoint_in_progress.store(true,Ordering::Release);checkpoint=Some((Some(ticket),worker));}
      Err(e)=>complete(&sender,&ticket,CompletionKind::Checkpoint(Err(e.into())))
     },
     Ok(None)=>complete(&sender,&ticket,CompletionKind::Checkpoint(Ok(journal.mark()))),
     Err(e)=>complete(&sender,&ticket,CompletionKind::Checkpoint(Err(e)))
    }
   }
  }
 }
 let close_res=journal.close();
 if let Some(err)=auto_error{Err(err)}else{close_res}
}
impl JournalService{
 pub fn start(journal:Journal,options:ServiceOptions)->Result<Self,ServiceError>{
  Self::start_inner(journal,options,AutoCheckpointPolicy::disabled(),||{})
 }
 pub fn start_with_auto_checkpoint(journal:Journal,options:ServiceOptions,auto_policy:AutoCheckpointPolicy)->Result<Self,ServiceError>{
  Self::start_inner(journal,options,auto_policy,||{})
 }
 fn start_inner(mut journal:Journal,options:ServiceOptions,auto_policy:AutoCheckpointPolicy,before:impl FnOnce()+Send+'static)->Result<Self,ServiceError>{
  if options.outstanding==0||options.outstanding>1024||options.retained_bytes==0||options.retained_bytes>256*1024*1024{return Err(ServiceError::InvalidOptions);}
  journal.drain_background_checkpoint().map_err(ServiceError::Journal)?;
  let status=journal.status();let mark=journal.mark();let limits=journal.limits();
  let telemetry=Arc::new(SharedTelemetry::default());
  telemetry.refresh_from_journal(&journal);
  let worker_tel=Arc::clone(&telemetry);
  let(sender,commands)=mpsc::sync_channel(options.outstanding);let(completions,receiver)=mpsc::channel();let worker=thread::Builder::new().name("infinite-journal".into()).spawn(move||{before();work(journal,commands,completions,auto_policy,worker_tel)}).map_err(ServiceError::Spawn)?;
  Ok(Self{status,sender:Some(sender),receiver,worker:Some(worker),pending:BTreeMap::new(),bytes:0,next:1,options,limits,mark,lost:false,telemetry})
 }
 pub fn telemetry(&self)->JournalTelemetrySnapshot{self.telemetry.snapshot()}
 pub fn outstanding(&self)->usize{self.pending.len()}
 pub fn retained_bytes(&self)->usize{self.bytes}
 pub fn max_transaction_bytes(&self)->usize{self.limits.max_transaction_bytes}
 pub(crate) fn max_record_bytes(&self)->usize{self.limits.max_record_bytes}
 // Reject fresh reservations once the journal stops. Already staged batches
 // can still drain through the worker and receive their individual errors.
 pub(crate) fn accepting(&self)->bool{!self.status.stopped()&&self.sender.is_some()&&!self.lost&&self.next!=u64::MAX}
 pub fn max_transaction_records(&self)->usize{self.limits.max_transaction_records}
 pub fn max_commit_reservation_bytes(&self)->usize{self.options.retained_bytes}
 /// Latest commit confirmed by a polled receipt, not a speculative queue head.
 pub fn confirmed_mark(&self)->JournalMark{self.mark}
 pub(crate) fn admit(&self,bytes:usize)->Result<(),SubmitError>{if self.sender.is_none()||self.lost{return Err(SubmitError::Closed);}if self.next==u64::MAX{return Err(SubmitError::TicketExhausted);}if bytes>self.options.retained_bytes{return Err(SubmitError::Oversize);}if self.pending.len()==self.options.outstanding||bytes>self.options.retained_bytes-self.bytes{return Err(SubmitError::Full);}Ok(())}
 // Startup inspection travels through the same FIFO as writes, but does
 // not consume a client ticket or interfere with the completion stream.
 pub(crate) fn inspect_tables(&self, tables: &[u16]) -> Option<Receiver<[u8; 32]>> {
     let (reply, receiver) = mpsc::channel();
     self.sender.as_ref()?.try_send(Command::CheckTables {
         tables: tables.to_vec(), reply,
     }).ok()?;
     Some(receiver)
 }
 fn enqueue(&mut self,kind:CommandKind,bytes:usize)->Result<Ticket,(SubmitError,CommandKind)>{
  if let Err(e)=self.admit(bytes){return Err((e,kind));}let ticket=Ticket{id:self.next,state:Arc::new(AtomicU8::new(QUEUED))};let command=Command::Write{ticket:ticket.clone(),kind};
  if let Err(e) = self.sender.as_ref().unwrap().try_send(command) {
      let (reason, rejected) = match e {
          TrySendError::Full(c) => (SubmitError::Full, c),
          TrySendError::Disconnected(c) => { self.lost = true; (SubmitError::Closed, c) }
      };
      let Command::Write { kind, .. } = rejected else { unreachable!() };
      return Err((reason, kind));
  }
  self.next+=1;self.bytes+=bytes;self.pending.insert(ticket.id,Reservation{bytes,ticket:ticket.clone()});Ok(ticket)
 }
 /// None uses FIFO journal order. Some additionally checks an exact base mark.
 /// The host owns business reservations until receipt and must not expose asset
 /// grants on acceptance alone. Rejection returns the original immutable set.
 pub fn try_commit(&mut self,expected:Option<JournalMark>,changes:Vec<Change>)->Result<Ticket,RejectedCommit>{
  let mut bytes=changes.capacity().checked_mul(std::mem::size_of::<Change>()).and_then(|n|n.checked_add(COMMIT_OVERHEAD_BYTES));let mut oversize=changes.len()>self.limits.max_transaction_records;
  for change in &changes{if let Some(value)=&change.value{oversize|=value.len()>self.limits.max_record_bytes;bytes=bytes.and_then(|n|n.checked_add(value.len()));}}
  let wire_bytes=encoded_transaction_bytes(&changes);
  oversize|=wire_bytes.is_none_or(|n|n>self.limits.max_transaction_bytes);
  if oversize||bytes.is_none(){return Err(RejectedCommit{reason:SubmitError::Oversize,changes});}
  self.enqueue(CommandKind::Commit{expected,changes},bytes.unwrap()).map_err(|(reason,kind)|{let CommandKind::Commit{changes,..}=kind else{unreachable!()};RejectedCommit{reason,changes}})
 }
 pub fn try_checkpoint(&mut self)->Result<Ticket,SubmitError>{self.enqueue(CommandKind::Checkpoint,128).map_err(|(e,_)|e)}
 pub fn try_poll(&mut self)->Result<Option<Completion>,ServiceError>{
  match self.receiver.try_recv(){Ok(completion)=>{let Some(reservation)=self.pending.remove(&completion.ticket)else{self.lost=true;return Err(ServiceError::WorkerLost);};self.bytes-=reservation.bytes;
   // A published but unsynced transaction has a recovery mark, not a confirmed one.
   if let CompletionKind::Commit(Ok(receipt)) = &completion.kind {
    if receipt.mark.sequence > self.mark.sequence { self.mark = receipt.mark; }
   }
   Ok(Some(completion))},Err(TryRecvError::Empty)=>Ok(None),Err(TryRecvError::Disconnected)=>{if self.pending.is_empty(){Ok(None)}else{self.lost=true;Err(ServiceError::WorkerLost)}}}
 }
 /// Blocking lifecycle operation, never a tick-path flush. Drain all accepted
 /// work and return every unpolled receipt even if the worker/close failed.
 pub fn shutdown(mut self)->Shutdown{
  let mut worker=self.finish_worker();
  let mut completions=Vec::new();
  loop{match self.try_poll(){Ok(Some(c))=>completions.push(c),Ok(None)=>break,Err(e)=>{worker=Err(e);break;}}}
  Shutdown{completions,worker}
 }
 /// Finish accepted disk work while keeping its receipts available to a group-commit coordinator.
 pub fn finish_worker(&mut self)->Result<(),ServiceError>{
  self.sender.take();
  match self.worker.take().map(|worker|worker.join()){
   Some(Ok(Err(e)))=>Err(ServiceError::Journal(e)),
   Some(Err(_))=>Err(ServiceError::WorkerLost),
   _=>Ok(()),
  }
 }
}
impl Drop for JournalService{fn drop(&mut self){if let Some(worker)=self.worker.take(){for p in self.pending.values(){p.ticket.cancel();}self.sender.take();let _=worker.join();}}}

#[cfg(test)]
mod tests{
 use super::*;use crate::{recover,JournalOptions,RecordKey};use std::{fs,path::PathBuf,sync::Barrier};
 #[test]
 fn cancellation_before_claim_is_definitive_and_keeps_unpolled_reservation(){
  let root=PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/server-core/m6/test-data");fs::create_dir_all(&root).unwrap();let stamp=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();let path=root.join(format!("cancel-{}-{stamp}",std::process::id()));let options=JournalOptions::default();let journal=Journal::create(&path,[9;16],options).unwrap();let gate=Arc::new(Barrier::new(2));let child=gate.clone();let mut service=JournalService::start_inner(journal,ServiceOptions{outstanding:2,retained_bytes:4096},AutoCheckpointPolicy::disabled(),move||{child.wait();}).unwrap();
  let ticket=service.try_commit(None,vec![Change{key:RecordKey{table:1,id:1},value:Some(b"never".as_slice().into())}]).unwrap();let checkpoint=service.try_checkpoint().unwrap();assert!(ticket.cancel());assert!(ticket.cancel());assert!(checkpoint.cancel());assert_eq!(service.outstanding(),2);let denied=service.try_commit(None,Vec::new()).unwrap_err();assert_eq!(denied.reason,SubmitError::Full);gate.wait();let result=service.shutdown();result.worker.unwrap();assert_eq!(result.completions.len(),2);assert!(result.completions.iter().all(|r|matches!(r.kind,CompletionKind::Cancelled)));assert_eq!(recover(path,options).unwrap().mark.sequence,0);
 }
 #[test]
 fn completed_unpolled_receipt_still_blocks_admission(){
  let root=PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/server-core/m6/test-data");fs::create_dir_all(&root).unwrap();let stamp=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();let path=root.join(format!("unpolled-{}-{stamp}",std::process::id()));let journal=Journal::create(&path,[10;16],JournalOptions::default()).unwrap();let mut s=JournalService::start(journal,ServiceOptions{outstanding:1,retained_bytes:1024}).unwrap();
  let ticket=s.try_commit(None,Vec::new()).unwrap();
  let until=std::time::Instant::now()+Duration::from_secs(10);
  while ticket.state.load(Ordering::Acquire)!=FINISHED{
   assert!(std::time::Instant::now()<until);
   thread::sleep(Duration::from_millis(1));
  }
  // complete() marks the ticket finished before sending the receipt. The
  // reservation must survive that gap and stay held until a successful poll.
  let receipt=loop{
   assert_eq!(s.outstanding(),1);
   assert_eq!(s.try_commit(None,Vec::new()).unwrap_err().reason,SubmitError::Full);
   if let Some(receipt)=s.try_poll().unwrap(){break receipt;}
   assert!(std::time::Instant::now()<until,"finished ticket did not deliver its receipt");
   thread::sleep(Duration::from_millis(1));
  };
  assert_eq!(receipt.ticket,ticket.id);
  assert!(matches!(receipt.kind,CompletionKind::Commit(Ok(_))));
  assert_eq!(s.outstanding(),0);
  s.shutdown().worker.unwrap();
 }
 #[test]
 fn auto_checkpoint_policy_survives_beyond_max_log_files_unattended(){
  let root=PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/server-core/m6/test-data");
  fs::create_dir_all(&root).unwrap();
  let stamp=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
  let path=root.join(format!("auto-cp-{}-{stamp}",std::process::id()));
  let j_opts=JournalOptions{max_log_files:32,..JournalOptions::default()};
  let journal=Journal::create(&path,[0x55;16],j_opts).unwrap();
  let mut s=JournalService::start_with_auto_checkpoint(
   journal,
   ServiceOptions{outstanding:64,retained_bytes:4*1024*1024},
   AutoCheckpointPolicy{trigger_log_files:8,trigger_log_bytes:0},
  ).unwrap();

  // Commit 120 transactions (> 3.7x `max_log_files = 32`!) WITHOUT any manual `try_checkpoint()`!
  let mut confirmed=0usize;
  for i in 1..=120u64{
   loop{
    match s.try_commit(None,vec![Change{key:RecordKey{table:1,id:i},value:Some(i.to_le_bytes().as_slice().into())}]) {
     Ok(_)=>break,
     Err(r) if r.reason==SubmitError::Full=>{
      while let Some(c)=s.try_poll().unwrap(){if matches!(c.kind,CompletionKind::Commit(Ok(_))){confirmed+=1;}}
      thread::sleep(Duration::from_millis(1));
     }
     Err(e)=>panic!("unexpected submit error: {:?}",e.reason),
    }
   }
   while let Some(c)=s.try_poll().unwrap(){
    match c.kind{
     CompletionKind::Commit(Ok(_))=>confirmed+=1,
     other=>panic!("unexpected completion: {other:?}"),
    }
   }
  }
  let tel_before_shut=s.telemetry();
  let out=s.shutdown();
  out.worker.unwrap();
  for c in out.completions{
   if matches!(c.kind,CompletionKind::Commit(Ok(_))){confirmed+=1;}
  }
  assert_eq!(confirmed,120);
  let rec=recover(&path,j_opts).unwrap();
  assert_eq!(rec.mark.sequence,120);
  assert_eq!(rec.records.len(),120);
  assert!(rec.replayed<32,"auto-checkpoint must prune historical .txn files (replayed={})",rec.replayed);
  let _=tel_before_shut;
  let _=fs::remove_dir_all(&path);
 }
 #[test]
 fn synchronous_prune_fallback_unlinks_old_checkpoint_and_latches_failure(){
  let root=PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/server-core/m6/test-data");
  fs::create_dir_all(&root).unwrap();
  let stamp=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
  let path=root.join(format!("sync-prune-fallback-{}-{stamp}",std::process::id()));
  let mut journal=Journal::create(&path,[0x66;16],JournalOptions::default()).unwrap();
  journal.commit(journal.mark(),&[Change{key:RecordKey{table:1,id:1},value:Some(b"ok".as_slice().into())}]).unwrap();
  let prepared=journal.begin_checkpoint().unwrap().unwrap().prepare().unwrap();
  let mark=prepared.mark();
  let prune_job=journal.finish_checkpoint_publish(prepared).unwrap();
  assert!(path.join("00000000000000000000.checkpoint").exists());
  assert!(path.join("00000000000000000001.checkpoint").exists());

  let (tx,rx)=mpsc::channel();
  let telemetry=SharedTelemetry::default();
  telemetry.checkpoint_in_progress.store(true,Ordering::Release);
  let mut auto_error=None;
  let mut auto_failures=0;
  let mut auto_backoff=None;

  // Synchronous fallback execution (`spawn` `Err(_)` branch): must remove `0.checkpoint` & `1.txn`.
  let sync_res=prune_job.run();
  finish_settled_prune(&mut journal,&tx,&telemetry,None,mark,sync_res,&mut auto_error,&mut auto_failures,&mut auto_backoff);
  assert!(!path.join("00000000000000000000.checkpoint").exists());
  assert!(!path.join("00000000000000000001.txn").exists());
  assert!(!journal.stopped());
  assert_eq!(telemetry.checkpoint_sequence.load(Ordering::Acquire),1);

  // Also verify error branch latches `journal.fail_stop()` and records backoff.
  finish_settled_prune(&mut journal,&tx,&telemetry,None,mark,Err(JournalError::Stopped),&mut auto_error,&mut auto_failures,&mut auto_backoff);
  assert!(journal.stopped());
  assert!(auto_error.is_some());
  assert_eq!(auto_failures,1);
  let _=rx;
  journal.close().unwrap();
  let _=fs::remove_dir_all(&path);
 }
}
