use std::{collections::BTreeMap, fs::{self,File,OpenOptions}, io::{self,Read,Seek,SeekFrom,Write}, path::{Path,PathBuf}, sync::{Arc,Mutex,atomic::{AtomicBool,AtomicU64,Ordering}}, time::{Duration,SystemTime,UNIX_EPOCH}};
use crate::{Change,FrameKind,JournalMark,Limits,RecordKey,StoreError,decode_frame,encode_checkpoint,encode_transaction};

pub type Records=BTreeMap<RecordKey,Arc<[u8]>>;
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum IoStage{BeforeCreate,AfterWrite,AfterFileSync,BeforePublish,AfterPublish,BeforeDirectorySync,BeforePrune,AfterPrune,BeforeCleanup}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
#[cfg(feature="fault-injection")]
pub struct IoPoint{pub stage:IoStage,pub kind:FrameKind,pub sequence:u64}
#[cfg(feature="fault-injection")]
pub type FaultHook=Arc<dyn Fn(IoPoint)->io::Result<()>+Send+Sync>;
fn point(lock:&WriterLock,kind:FileKind,sequence:u64,stage:IoStage)->io::Result<()>{
 #[cfg(feature="fault-injection")]{let hook=lock.hook.lock().unwrap().clone();if let Some(hook)=hook{return hook(IoPoint{stage,sequence,kind:if kind==FileKind::Transaction{FrameKind::Transaction}else{FrameKind::Checkpoint}});}}
 let _=(lock,kind,sequence,stage);Ok(())
}
#[derive(Clone,Copy,Debug)]
pub struct JournalOptions {pub limits:Limits,pub max_log_files:usize,pub max_log_bytes:u64,pub max_live_bytes:usize}
impl Default for JournalOptions {fn default()->Self{Self{limits:Limits::default(),max_log_files:4096,max_log_bytes:256*1024*1024,max_live_bytes:128*1024*1024}}}
impl JournalOptions {fn validate(self)->Result<Self,JournalError>{self.limits.validate()?;let max=Self::default();if self.max_log_files==0||self.max_log_files>max.max_log_files||self.max_log_bytes==0||self.max_log_bytes>max.max_log_bytes||self.max_live_bytes==0||self.max_live_bytes>max.max_live_bytes{return Err(JournalError::InvalidOptions);}Ok(self)}}
#[derive(Debug)]
pub enum JournalError {Codec(StoreError),Io(io::Error),InvalidOptions,ForeignEntry,Locked,MissingCheckpoint,HighWater,LiveLimit,Stopped,CheckpointBusy,ForeignCheckpoint,
    /// The visible commit marker exists. Never retry/roll back as if nothing
    /// committed; stop the application and recover this history.
    Published{mark:JournalMark,error:io::Error},
    /// Failure to remove an owned incomplete file latches the writer too.
    Cleanup{primary:io::Error,cleanup:io::Error},
}
impl From<StoreError> for JournalError {fn from(e:StoreError)->Self{Self::Codec(e)}}
impl From<io::Error> for JournalError {fn from(e:io::Error)->Self{Self::Io(e)}}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Durability {DirectorySynced,ProcessCrashOnly}
#[derive(Clone,Copy,Debug)]
pub struct CommitReceipt {pub mark:JournalMark,pub bytes:usize,pub durability:Durability}
pub struct Recovered {pub mark:JournalMark,pub records:Records,pub live_bytes:usize,pub replayed:usize}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum FileKind{Transaction,Checkpoint,Temporary}
struct Entry{path:PathBuf,sequence:u64,kind:FileKind,bytes:u64}
fn file_name(sequence:u64,kind:FileKind)->String{format!("{sequence:020}.{}",if kind==FileKind::Transaction{"txn"}else{"checkpoint"})}
fn entries(directory:&Path,options:JournalOptions)->Result<Vec<Entry>,JournalError>{
 let metadata=fs::symlink_metadata(directory)?;if !metadata.is_dir()||metadata.file_type().is_symlink(){return Err(JournalError::ForeignEntry);}
 let mut result=Vec::new();let(mut log_count,mut log_bytes,mut snapshots,mut temps)=(0usize,0u64,0usize,0usize);
 let raw_max_files=options.max_log_files.saturating_mul(2);
 let raw_max_bytes=options.max_log_bytes.saturating_mul(2);
 for item in fs::read_dir(directory)? {let item=item?;let metadata=fs::symlink_metadata(item.path())?;if !metadata.is_file()||metadata.file_type().is_symlink(){return Err(JournalError::ForeignEntry);}let name=item.file_name();let name=name.to_str().ok_or(JournalError::ForeignEntry)?;if name=="writer.lock" {if metadata.len()>128{return Err(JournalError::ForeignEntry);}continue;}
  let(temp,base)=name.strip_suffix(".tmp").map_or((false,name),|n|(true,n));let(seq,extension)=base.split_once('.').ok_or(JournalError::ForeignEntry)?;if seq.len()!=20||!seq.bytes().all(|c|c.is_ascii_digit()){return Err(JournalError::ForeignEntry);}let sequence=seq.parse::<u64>().map_err(|_|JournalError::ForeignEntry)?;
  let kind=match extension{"txn"=>FileKind::Transaction,"checkpoint"=>FileKind::Checkpoint,_=>return Err(JournalError::ForeignEntry)};if kind==FileKind::Transaction&&sequence==0{return Err(JournalError::ForeignEntry);}let limit=if kind==FileKind::Transaction{options.limits.max_transaction_bytes}else{options.limits.max_checkpoint_bytes};if metadata.len()>limit as u64{return Err(JournalError::HighWater);}
  if temp{temps+=1;}else if kind==FileKind::Transaction{log_count+=1;log_bytes=log_bytes.checked_add(metadata.len()).ok_or(JournalError::HighWater)?;}else{snapshots+=1;}
  if temps>2||snapshots>2||log_count>raw_max_files||log_bytes>raw_max_bytes{return Err(JournalError::HighWater);}
  result.push(Entry{path:item.path(),sequence,kind:if temp{FileKind::Temporary}else{kind},bytes:metadata.len()});
 }
 result.sort_unstable_by_key(|e|e.sequence);
 let max_cp=result.iter().filter(|e|e.kind==FileKind::Checkpoint).map(|e|e.sequence).max();
 let(mut active_files,mut active_bytes)=(0usize,0u64);
 for e in &result{
  if e.kind==FileKind::Transaction&&max_cp.is_none_or(|cp|e.sequence>cp){
   active_files+=1;
   active_bytes=active_bytes.checked_add(e.bytes).ok_or(JournalError::HighWater)?;
  }
 }
 if active_files>options.max_log_files||active_bytes>options.max_log_bytes{return Err(JournalError::HighWater);}
 Ok(result)
}
fn read_frame(path:&Path,limit:usize)->Result<Vec<u8>,JournalError>{let mut f=File::open(path)?;let mut bytes=Vec::new();Read::by_ref(&mut f).take(limit as u64+1).read_to_end(&mut bytes)?;if bytes.len()>limit{return Err(JournalError::HighWater);}Ok(bytes)}
// Count one checkpoint envelope plus the encoded rows, including empty
// values. Keep both budgets incremental even while replaying a long WAL.
#[derive(Clone, Copy)]
struct LiveSize {
    values: usize,
    checkpoint: usize,
}

impl LiveSize {
    const EMPTY: Self = Self { values: 0, checkpoint: crate::TRANSACTION_ENVELOPE_BYTES };

    fn after(mut self, records: &Records, changes: &[Change], options: JournalOptions) -> Result<Self, JournalError> {
        let mut count = records.len();
        for change in changes {
            if let Some(old) = records.get(&change.key) {
                let row = crate::codec::encoded_row_bytes(change.key, Some(old.len()))
                    .ok_or(JournalError::LiveLimit)?;
                self.values -= old.len();
                self.checkpoint -= row;
                count -= 1;
            }
            if let Some(value) = &change.value {
                let row = crate::encoded_change_bytes(change).ok_or(JournalError::LiveLimit)?;
                self.values = self.values.checked_add(value.len()).ok_or(JournalError::LiveLimit)?;
                self.checkpoint = self.checkpoint.checked_add(row).ok_or(JournalError::LiveLimit)?;
                count += 1;
            }
        }
        if count > options.limits.max_records || self.values > options.max_live_bytes {
            return Err(JournalError::LiveLimit);
        }
        Ok(self)
    }
}
fn apply(records:&mut Records,changes:&[Change]){for change in changes{if let Some(value)=&change.value{records.insert(change.key,Arc::clone(value));}else{records.remove(&change.key);}}}
/// Read-only, all-or-error recovery. A truncated published transaction is
/// corruption, not an ignorable tail. Only precisely named .tmp files are ignored.
pub fn recover(directory:impl AsRef<Path>,options:JournalOptions)->Result<Recovered,JournalError>{
 recover_sized(directory.as_ref(), options).map(|(state, _)| state)
}

fn recover_sized(directory: &Path, options: JournalOptions) -> Result<(Recovered, LiveSize), JournalError> {
 let options=options.validate()?;let list=entries(directory,options)?;let checkpoint=list.iter().filter(|e|e.kind==FileKind::Checkpoint).max_by_key(|e|e.sequence).ok_or(JournalError::MissingCheckpoint)?;
 let bytes=read_frame(&checkpoint.path,options.limits.max_checkpoint_bytes)?;let frame=decode_frame(&bytes,options.limits)?;if frame.kind!=FrameKind::Checkpoint||frame.sequence!=checkpoint.sequence{return Err(JournalError::ForeignEntry);}let mut mark=frame.checkpoint_mark()?;let mut records=Records::new();let mut live=LiveSize::EMPTY.after(&records,&frame.changes,options)?;apply(&mut records,&frame.changes);let mut replayed=0;
 for e in list.iter().filter(|e|e.kind==FileKind::Transaction&&e.sequence>checkpoint.sequence){let bytes=read_frame(&e.path,options.limits.max_transaction_bytes)?;let frame=decode_frame(&bytes,options.limits)?;if frame.kind!=FrameKind::Transaction||frame.sequence!=e.sequence{return Err(JournalError::ForeignEntry);}let next=frame.successor(mark)?;live=live.after(&records,&frame.changes,options)?;apply(&mut records,&frame.changes);mark=next;replayed+=1;}
 Ok((Recovered{mark,records,live_bytes:live.values,replayed},live))
}
fn sync_directory(path:&Path)->io::Result<Durability>{
 #[cfg(unix)] {File::open(path)?.sync_all()?;Ok(Durability::DirectorySynced)}
 #[cfg(not(unix))] {let _=path;Ok(Durability::ProcessCrashOnly)}
}
fn now_unix_ms()->u64{
 SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis()as u64
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct WriterLockLease{
 pub pid:u32,
 pub lease_nonce:u64,
 pub heartbeat_unix_ms:u64,
}
fn parse_lock_lease(bytes:&[u8],fallback_ms:u64)->Option<WriterLockLease>{
 let text=std::str::from_utf8(bytes).ok()?.trim();
 if let Some(rest)=text.strip_prefix("IWLOCK1 "){
  let mut pid=None;let mut nonce=None;let mut hb=None;
  for part in rest.split_whitespace(){
   if let Some(v)=part.strip_prefix("pid="){pid=v.parse::<u32>().ok();}
   else if let Some(v)=part.strip_prefix("nonce="){nonce=v.parse::<u64>().ok();}
   else if let Some(v)=part.strip_prefix("hb_ms="){hb=v.parse::<u64>().ok();}
  }
  return Some(WriterLockLease{pid:pid?,lease_nonce:nonce?,heartbeat_unix_ms:hb?});
 }
 let pid=text.parse::<u32>().ok()?;
 Some(WriterLockLease{pid,lease_nonce:0,heartbeat_unix_ms:fallback_ms})
}
pub fn inspect_writer_lock(directory:impl AsRef<Path>)->Result<Option<WriterLockLease>,JournalError>{
 let lock_path=directory.as_ref().join("writer.lock");
 let bytes=match fs::read(&lock_path){
  Ok(b)=>b,
  Err(e) if e.kind()==io::ErrorKind::NotFound=>return Ok(None),
  Err(e)=>return Err(JournalError::Io(e)),
 };
 let mtime_ms=fs::metadata(&lock_path).ok().and_then(|m|m.modified().ok()).and_then(|t|t.duration_since(UNIX_EPOCH).ok()).map_or(0,|d|d.as_millis()as u64);
 parse_lock_lease(&bytes,mtime_ms).map(Some).ok_or(JournalError::ForeignEntry)
}
// The directory inode survives removal and recreation of writer.lock. Keep
// its advisory lock for the entire writer lifetime, including checkpoint jobs.
#[cfg(unix)]
fn lock_directory(directory: &Path) -> Result<File, JournalError> {
    let directory = File::open(directory)?;
    match fs2::FileExt::try_lock_exclusive(&directory) {
        Ok(()) => Ok(directory),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Err(JournalError::Locked),
        Err(error) => Err(JournalError::Io(error)),
    }
}

struct WriterLock {
    #[cfg(unix)]
    _directory_lock: File,
    path: PathBuf,
    file: Mutex<Option<File>>,
    pid: u32,
    lease_nonce: u64,
    owned: bool,
    stopped: Arc<AtomicBool>,
    #[cfg(feature="fault-injection")]
    hook: std::sync::Mutex<Option<FaultHook>>,
}
impl WriterLock{
 fn acquire(directory:&Path)->Result<Self,JournalError>{
  static NEXT_NONCE:AtomicU64=AtomicU64::new(1);
  let path=directory.join("writer.lock");
  #[cfg(unix)]
  let directory_lock = lock_directory(directory)?;
  let mut options = OpenOptions::new();
  options.read(true).write(true).create_new(true);
  #[cfg(windows)]
  {
      // Allow heartbeat readers, but deny writes and deletion until close.
      use std::os::windows::fs::OpenOptionsExt;
      options.share_mode(1); // FILE_SHARE_READ
  }
  let mut file = options.open(&path).map_err(|error| {
      if error.kind() == io::ErrorKind::AlreadyExists
          || (cfg!(windows) && error.raw_os_error() == Some(32))
      {
          JournalError::Locked
      } else {
          JournalError::Io(error)
      }
  })?;
  let pid=std::process::id();
  let now_ms=now_unix_ms();
  let seq=NEXT_NONCE.fetch_add(1,Ordering::Relaxed);
  let lease_nonce=(u64::from(pid)<<32)^(now_ms.wrapping_mul(0x9E37_79B9_7F4A_7C15))^seq;
  write!(file,"IWLOCK1 pid={pid} nonce={lease_nonce} hb_ms={now_ms:020}\n")?;
  file.sync_all()?;
  Ok(Self {
      #[cfg(unix)]
      _directory_lock: directory_lock,
      path, file: Mutex::new(Some(file)), pid, lease_nonce,
      owned: true, stopped: Arc::new(AtomicBool::new(false)),
      #[cfg(feature="fault-injection")]
      hook: std::sync::Mutex::new(None),
  })
 }
 fn refresh_heartbeat(&self)->io::Result<()>{
  if let Ok(mut guard)=self.file.lock(){
   if let Some(file)=guard.as_mut(){
    let hb=now_unix_ms();
    file.seek(SeekFrom::Start(0))?;
    // Never expose an empty marker to a concurrent reader during refresh.
    write!(file,"IWLOCK1 pid={} nonce={} hb_ms={hb:020}\n",self.pid,self.lease_nonce)?;
    file.flush()?;
   }
  }
  Ok(())
 }
 fn release(&mut self)->io::Result<()>{
  if self.owned{
   if let Ok(mut guard)=self.file.lock(){let _=guard.take();}
   fs::remove_file(&self.path)?;
   self.owned=false;
  }
  Ok(())
 }
}
impl Drop for WriterLock{fn drop(&mut self){let _=self.release();}}
/// Wall time inside individual transaction filesystem operations. Includes
/// descheduling during the call. Unreached operations and unsupported directory
/// syncs are zero. The outer commit also includes encoding and bookkeeping.
#[derive(Clone, Copy, Debug, Default)]
pub struct CommitTiming {
    pub create_write: Duration,
    pub file_sync: Duration,
    pub rename: Duration,
    pub directory_sync: Duration,
}

fn timed<T>(slot: Option<&mut Duration>, op: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let Some(slot) = slot else { return op() };
    let start = std::time::Instant::now();
    let result = op();
    *slot += start.elapsed();
    result
}

fn publish(
    lock: &WriterLock,
    directory: &Path,
    sequence: u64,
    kind: FileKind,
    bytes: &[u8],
    mark: JournalMark,
    mut timing: Option<&mut CommitTiming>,
) -> Result<Durability, JournalError> {
    let name = file_name(sequence, kind);
    let target = directory.join(&name);
    if target.try_exists()? {
        return Err(JournalError::ForeignEntry);
    }
    let temporary = directory.join(format!("{name}.tmp"));
    point(lock, kind, sequence, IoStage::BeforeCreate)?;
    // An open failure does not give us ownership of the temporary file.
    let mut file = timed(timing.as_deref_mut().map(|t| &mut t.create_write), || {
        OpenOptions::new().write(true).create_new(true).open(&temporary)
    })?;
    let result = (|| {
        timed(timing.as_deref_mut().map(|t| &mut t.create_write), || file.write_all(bytes))?;
        point(lock, kind, sequence, IoStage::AfterWrite)?;
        timed(timing.as_deref_mut().map(|t| &mut t.file_sync), || file.sync_all())?;
        point(lock, kind, sequence, IoStage::AfterFileSync)?;
        drop(file);
        point(lock, kind, sequence, IoStage::BeforePublish)?;
        timed(timing.as_deref_mut().map(|t| &mut t.rename), || fs::rename(&temporary, &target))
    })();
    if let Err(primary) = result {
        if let Err(cleanup) = point(lock, kind, sequence, IoStage::BeforeCleanup)
            .and_then(|_| fs::remove_file(&temporary))
        {
            return Err(JournalError::Cleanup { primary, cleanup });
        }
        return Err(JournalError::Io(primary));
    }
    point(lock, kind, sequence, IoStage::AfterPublish)
        .and_then(|_| point(lock, kind, sequence, IoStage::BeforeDirectorySync))
        .and_then(|_| {
            #[cfg(unix)]
            { timed(timing.map(|t| &mut t.directory_sync), || sync_directory(directory)) }
            #[cfg(not(unix))]
            { sync_directory(directory) }
        })
        .map_err(|error| JournalError::Published { mark, error })
}
/// An immutable committed snapshot. Its lease keeps the exclusive writer lock
/// alive even if the caller drops the Journal while this job is running.
pub struct CheckpointJob {directory:PathBuf,lock:Arc<WriterLock>,mark:JournalMark,records:Vec<Change>,limits:Limits}
pub struct PreparedCheckpoint {temporary:Option<PathBuf>,target:PathBuf,lock:Arc<WriterLock>,mark:JournalMark}
mod prune;
pub(crate) use prune::CheckpointPruneJob;
impl CheckpointJob {
 pub fn mark(&self)->JournalMark{self.mark}
 /// Encode and fsync on a checkpoint worker. Does not publish or prune logs.
 pub fn prepare(self)->Result<PreparedCheckpoint,JournalError>{
  let bytes=encode_checkpoint(self.mark,&self.records,self.limits)?;let target=self.directory.join(file_name(self.mark.sequence,FileKind::Checkpoint));if target.try_exists()?{return Err(JournalError::ForeignEntry);}
  let temporary=self.directory.join(format!("{}.tmp",file_name(self.mark.sequence,FileKind::Checkpoint)));
  point(&self.lock,FileKind::Checkpoint,self.mark.sequence,IoStage::BeforeCreate)?;let mut file=OpenOptions::new().write(true).create_new(true).open(&temporary)?;
  let result=file.write_all(&bytes).and_then(|_|point(&self.lock,FileKind::Checkpoint,self.mark.sequence,IoStage::AfterWrite)).and_then(|_|file.sync_all()).and_then(|_|point(&self.lock,FileKind::Checkpoint,self.mark.sequence,IoStage::AfterFileSync));drop(file);
  if let Err(primary)=result{if let Err(cleanup)=point(&self.lock,FileKind::Checkpoint,self.mark.sequence,IoStage::BeforeCleanup).and_then(|_|fs::remove_file(&temporary)){self.lock.stopped.store(true,Ordering::Release);return Err(JournalError::Cleanup{primary,cleanup});}return Err(JournalError::Io(primary));}
  Ok(PreparedCheckpoint{temporary:Some(temporary),target,lock:self.lock,mark:self.mark})
 }
}
impl PreparedCheckpoint{pub fn mark(&self)->JournalMark{self.mark}}
impl Drop for PreparedCheckpoint{fn drop(&mut self){if let Some(path)=&self.temporary{if point(&self.lock,FileKind::Checkpoint,self.mark.sequence,IoStage::BeforeCleanup).and_then(|_|fs::remove_file(path)).is_err(){self.lock.stopped.store(true,Ordering::Release);}}}}
mod background;
/// Read-only failure signal. Does not keep the writer lock alive or
/// indicate whether the journal was closed normally.
#[derive(Clone)]
pub struct JournalStatus(Arc<AtomicBool>);
impl JournalStatus {
    pub fn stopped(&self) -> bool { self.0.load(Ordering::Acquire) }
}
pub struct Journal {background:background::Pending,directory:PathBuf,options:JournalOptions,lock:Arc<WriterLock>,mark:JournalMark,records:Records,size:LiveSize,logs:BTreeMap<u64,u64>,log_bytes:u64,checkpoint_sequence:u64}
impl Journal {
 #[cfg(feature="fault-injection")]
 pub fn set_fault_hook(&mut self,hook:Option<FaultHook>){*self.lock.hook.lock().unwrap()=hook;}
 pub fn refresh_lock_heartbeat(&self)->io::Result<()>{self.lock.refresh_heartbeat()}
 /// Creates a new directory exclusively; existing saves are never initialized
 /// over. The parent must already exist and be application-owned.
 pub fn create(directory:impl AsRef<Path>,history:[u8;16],options:JournalOptions)->Result<Self,JournalError>{Self::create_with_records(directory,history,Records::new(),options)}
 /// Seed a new synthetic/application-owned store with one initial checkpoint.
 /// This is not a migration/import of an existing game's save format.
 pub fn create_with_records(directory:impl AsRef<Path>,history:[u8;16],records:Records,options:JournalOptions)->Result<Self,JournalError>{
  let options=options.validate()?;let mark=JournalMark::initial(history)?;
  let changes:Vec<_>=records.iter().map(|(&key,value)|Change{key,value:Some(Arc::clone(value))}).collect();
  let size=LiveSize::EMPTY.after(&Records::new(),&changes,options)?;let bytes=encode_checkpoint(mark,&changes,options.limits)?;
  let directory=directory.as_ref();fs::create_dir(directory)?;let absolute=fs::canonicalize(directory)?;let directory=absolute.as_path();let lock=Arc::new(WriterLock::acquire(directory)?);
  publish(&lock,directory,0,FileKind::Checkpoint,&bytes,mark,None)?;if let Some(parent)=directory.parent(){sync_directory(parent)?;}
  Ok(Self{background:Default::default(),directory:directory.to_owned(),options,lock,mark,records,size,logs:BTreeMap::new(),log_bytes:0,checkpoint_sequence:0})
 } /// A stale writer.lock is not automatically stolen. After process failure the
 /// operator must establish that its owner has exited before removing that lock.
 pub fn open(directory:impl AsRef<Path>,options:JournalOptions)->Result<Self,JournalError>{let options=options.validate()?;let directory=directory.as_ref();let metadata=fs::symlink_metadata(directory)?;if !metadata.is_dir()||metadata.file_type().is_symlink(){return Err(JournalError::ForeignEntry);}let absolute=fs::canonicalize(directory)?;let directory=absolute.as_path();let lock=Arc::new(WriterLock::acquire(directory)?);let (recovered,size)=recover_sized(directory,options)?;let list=entries(directory,options)?;let checkpoint_sequence=list.iter().filter(|e|e.kind==FileKind::Checkpoint).map(|e|e.sequence).max().unwrap();let mut logs=BTreeMap::new();let mut log_bytes=0;for e in list {if e.kind==FileKind::Temporary||(e.kind==FileKind::Transaction&&e.sequence<=checkpoint_sequence)||(e.kind==FileKind::Checkpoint&&e.sequence<checkpoint_sequence){fs::remove_file(e.path)?;}else if e.kind==FileKind::Transaction{log_bytes+=e.bytes;logs.insert(e.sequence,e.bytes);}}sync_directory(directory)?;Ok(Self{background:Default::default(),directory:directory.to_owned(),options,lock,mark:recovered.mark,records:recovered.records,size,logs,log_bytes,checkpoint_sequence})}
 /// Reclaim an unchanged, expired marker only if no live writer holds the
 /// local OS lock. A paused process can miss heartbeats indefinitely.
 pub fn open_with_lease_recovery(
     directory: impl AsRef<Path>,
     options: JournalOptions,
     stale_lease_timeout: Duration,
 ) -> Result<Self, JournalError> {
     let dir = directory.as_ref();
     match Self::open(dir, options) {
         Err(JournalError::Locked) => {}
         result => return result,
     }
     {
         #[cfg(unix)]
         let _recovery_guard = lock_directory(dir)?;
         if !cfg!(any(unix, windows)) {
             return Err(JournalError::Locked);
         }
         if let Some(lease) = inspect_writer_lock(dir)? {
             let min_stale_ms = stale_lease_timeout.as_millis().clamp(1, u128::from(u64::MAX)) as u64;
             if now_unix_ms().saturating_sub(lease.heartbeat_unix_ms) < min_stale_ms {
                 return Err(JournalError::Locked);
             }
             if inspect_writer_lock(dir)? != Some(lease) {
                 return Err(JournalError::Locked);
             }
             // On Windows an existing writer's open handle denies deletion.
             fs::remove_file(dir.join("writer.lock")).map_err(|_| JournalError::Locked)?;
         }
     }
     // Competing recovery attempts must still win the ordinary exclusive open.
     Self::open(dir, options)
 }
 pub fn mark(&self)->JournalMark{self.mark}
 pub fn records(&self)->&Records{&self.records}
 pub fn retained_log_bytes(&self)->u64{self.log_bytes}
 pub fn retained_log_files(&self)->usize{self.logs.len()}
 pub fn status(&self)->JournalStatus{JournalStatus(self.lock.stopped.clone())}
 pub fn stopped(&self)->bool{self.lock.stopped.load(Ordering::Acquire)}
 pub(crate) fn limits(&self)->Limits{self.options.limits}
 pub(crate) fn fail_stop(&mut self){self.lock.stopped.store(true,Ordering::Release);}
 pub fn commit(&mut self,expected:JournalMark,changes:&[Change])->Result<CommitReceipt,JournalError>{
  self.commit_inner(expected, changes, None)
 }

 /// Identical commit and error semantics, with fresh per-call timings even on failure.
 pub fn commit_timed(
     &mut self,
     expected: JournalMark,
     changes: &[Change],
 ) -> (Result<CommitReceipt, JournalError>, CommitTiming) {
     let mut timing = CommitTiming::default();
     let result = self.commit_inner(expected, changes, Some(&mut timing));
     (result, timing)
 }

 fn commit_inner(&mut self,expected:JournalMark,changes:&[Change],timing:Option<&mut CommitTiming>)->Result<CommitReceipt,JournalError>{
  if self.stopped(){return Err(JournalError::Stopped);}if expected!=self.mark{return Err(StoreError::ChainMismatch.into());}
  let(bytes,next)=encode_transaction(self.mark,changes,self.options.limits)?;
  let size = self.size.after(&self.records, changes, self.options)?;
  // Older journals may have accepted an oversized prefix. Replay it, and
  // permit strictly shrinking repairs even if multiple transactions are needed.
  if size.checkpoint > self.options.limits.max_checkpoint_bytes && size.checkpoint >= self.size.checkpoint {
      return Err(JournalError::LiveLimit);
  }
  if self.logs.len()>=self.options.max_log_files||self.log_bytes+bytes.len()as u64>self.options.max_log_bytes{return Err(JournalError::HighWater);}
  let _=self.lock.refresh_heartbeat();
  let result=publish(&self.lock,&self.directory,next.sequence,FileKind::Transaction,&bytes,next,timing);
  let published=result.is_ok()||matches!(result,Err(JournalError::Published{..}));if published{apply(&mut self.records,changes);self.size=size;self.mark=next;self.logs.insert(next.sequence,bytes.len()as u64);self.log_bytes+=bytes.len()as u64;}
  match result{Ok(durability)=>Ok(CommitReceipt{mark:next,bytes:bytes.len(),durability}),Err(e)=>{self.fail_stop();Err(e)}}
 }
 /// Capture only committed records. There may be one outstanding preparation;
 /// later commits can proceed while another thread encodes/writes this snapshot.
 pub fn begin_checkpoint(&mut self)->Result<Option<CheckpointJob>,JournalError>{
  if self.stopped(){return Err(JournalError::Stopped);}if self.background_checkpoint_pending()||Arc::strong_count(&self.lock)!=1{return Err(JournalError::CheckpointBusy);}
  if self.checkpoint_sequence==self.mark.sequence&&self.logs.is_empty(){return Ok(None);}
  let records=self.records.iter().map(|(&key,value)|Change{key,value:Some(Arc::clone(value))}).collect();
  Ok(Some(CheckpointJob{directory:self.directory.clone(),lock:Arc::clone(&self.lock),mark:self.mark,records,limits:self.options.limits}))
 }
 pub(crate) fn finish_checkpoint_publish(&mut self,mut prepared:PreparedCheckpoint)->Result<CheckpointPruneJob,JournalError>{
  if !Arc::ptr_eq(&self.lock,&prepared.lock){return Err(JournalError::ForeignCheckpoint);}
  if self.stopped(){return Err(JournalError::Stopped);}
  if prepared.mark.history!=self.mark.history||prepared.mark.sequence>self.mark.sequence||prepared.mark.sequence<=self.checkpoint_sequence{return Err(JournalError::ForeignCheckpoint);}
  if prepared.target.try_exists()?{self.fail_stop();return Err(JournalError::ForeignEntry);}
  if let Err(e)=point(&self.lock,FileKind::Checkpoint,prepared.mark.sequence,IoStage::BeforePublish).and_then(|_|fs::rename(prepared.temporary.as_ref().unwrap(),&prepared.target)){self.fail_stop();return Err(e.into());}
  prepared.temporary=None;
  if let Err(error)=point(&self.lock,FileKind::Checkpoint,prepared.mark.sequence,IoStage::AfterPublish).and_then(|_|point(&self.lock,FileKind::Checkpoint,prepared.mark.sequence,IoStage::BeforeDirectorySync)).and_then(|_|sync_directory(&self.directory)){self.fail_stop();return Err(JournalError::Published{mark:prepared.mark,error});}
  // Freeze the exact durable prefix. No directory scan racing new commits
  // and no assumption that an installed replica has a contiguous old log.
  let previous = self.checkpoint_sequence;
  let covered = self.logs.range(..=prepared.mark.sequence).map(|(&seq,_)|seq).collect();
  self.checkpoint_sequence=prepared.mark.sequence;
  self.logs.retain(|&sequence,_|sequence>self.checkpoint_sequence);
  self.log_bytes=self.logs.values().sum();
  Ok(CheckpointPruneJob{directory:self.directory.clone(),lock:Arc::clone(&self.lock),checkpoint_sequence:self.checkpoint_sequence,previous,covered})
 }
 /// Publish on the serialized journal owner. An older captured sequence is
 /// valid: prune only its prefix, never transactions committed during prepare.
 pub fn finish_checkpoint(&mut self,prepared:PreparedCheckpoint)->Result<(),JournalError>{
  let prune_job=self.finish_checkpoint_publish(prepared)?;
  if let Err(e)=prune_job.run(){self.fail_stop();return Err(e);}
  Ok(())
 }
 /// Replace a replica's complete state at a fresh physical sequence.
 /// Publish one fsynced checkpoint before pruning any earlier prefix.
 pub(crate) fn install_replica(&mut self, records: Records) -> Result<(),JournalError> {
    self.drain_background_checkpoint()?;
    if self.stopped() { return Err(JournalError::Stopped); }
    if Arc::strong_count(&self.lock) != 1 { return Err(JournalError::CheckpointBusy); }
    let rows: Vec<_> = records.iter().map(|(&key,value)| Change { key,value:Some(value.clone()) }).collect();
    let size = LiveSize::EMPTY.after(&Records::new(),&rows,self.options)?;
    let seq = self.mark.sequence.checked_add(1).ok_or(StoreError::SequenceExhausted)?;
    // Include the previous physical mark and every new row in this chain.
    let bytes = encode_checkpoint(self.mark,&rows,self.options.limits)?;
    let digest = bytes[bytes.len()-32..].try_into().unwrap();
    drop(bytes);
    let mark = JournalMark { sequence:seq, digest, ..self.mark };
    let prepared = CheckpointJob { directory:self.directory.clone(),lock:self.lock.clone(),
        mark,records:rows,limits:self.options.limits }.prepare()?;
    self.mark = mark;
    if let Err(e) = self.finish_checkpoint(prepared) { self.fail_stop(); return Err(e); }
    self.records = records;
    self.size = size;
    Ok(())
 }

 pub fn checkpoint(&mut self)->Result<(),JournalError>{
  if let Some(job)=self.begin_checkpoint()?{let prepared=job.prepare()?;self.finish_checkpoint(prepared)?;}Ok(())
 }
 pub fn close(mut self)->Result<(),JournalError>{self.drain_background_checkpoint()?;let mut lock=Arc::try_unwrap(self.lock).map_err(|_|JournalError::CheckpointBusy)?;lock.release()?;Ok(())}
}
