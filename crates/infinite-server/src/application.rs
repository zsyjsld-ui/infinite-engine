//! Bounded trusted application ingress. Never exposed as a player wire command.
//! Portal/game rules decide the destination and current control token; the
//! simulation owner validates and applies the operation before its next step.
use std::time::Instant;
use infinite_core::{GridPosition,Tick};
use infinite_runtime::{ControlToken,MovementRuntime,RuntimeError};
use tokio::sync::{mpsc,oneshot};

pub const APPLICATION_CAPACITY:usize=128;
pub const APPLICATION_PER_TICK:usize=16;
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum ApplicationSendError{Full,Closed}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct RelocationReceipt{pub revision:u32,pub tick:Tick}
pub type RelocationReply=oneshot::Receiver<Result<RelocationReceipt,RuntimeError>>;
struct Relocation{token:ControlToken,position:GridPosition,queued:Instant,reply:oneshot::Sender<Result<RelocationReceipt,RuntimeError>>}
#[derive(Clone)]
pub struct ApplicationHandle{tx:mpsc::Sender<Relocation>}
pub struct ApplicationInbox{rx:mpsc::Receiver<Relocation>,closed:bool}
pub fn application_channel()->(ApplicationHandle,ApplicationInbox){let(tx,rx)=mpsc::channel(APPLICATION_CAPACITY);(ApplicationHandle{tx},ApplicationInbox{rx,closed:false})}
impl ApplicationHandle{
    /// Never waits for queue space. A dropped reply cancels only while the
    /// request is still queued; once taken, loss of a reply is not a rollback.
    /// Do not blindly retry an uncertain result: relocation is not idempotent.
    pub fn try_relocate(&self,token:ControlToken,position:GridPosition)->Result<RelocationReply,ApplicationSendError>{
        let(tx,rx)=oneshot::channel();self.tx.try_send(Relocation{token,position,queued:Instant::now(),reply:tx}).map_err(|e|match e{mpsc::error::TrySendError::Full(_)=>ApplicationSendError::Full,mpsc::error::TrySendError::Closed(_)=>ApplicationSendError::Closed})?;Ok(rx)
    }
}
#[derive(Default)]
pub(crate) struct ApplicationBatch{
    pub dequeued:u64,pub relocated:u64,pub rejected:u64,pub cancelled:u64,pub depth:usize,pub max_wait_us:u64,
    replies:Vec<(oneshot::Sender<Result<RelocationReceipt,RuntimeError>>,Result<u32,RuntimeError>)>,
}
impl ApplicationInbox{
    pub(crate) fn drain(&mut self,runtime:&mut MovementRuntime)->ApplicationBatch{
        let mut b=ApplicationBatch::default();if self.closed{return b;}b.depth=self.rx.len();
        for _ in 0..APPLICATION_PER_TICK{
            let request=match self.rx.try_recv(){Ok(r)=>r,Err(mpsc::error::TryRecvError::Empty)=>break,Err(mpsc::error::TryRecvError::Disconnected)=>{self.closed=true;break;}};
            b.dequeued+=1;b.max_wait_us=b.max_wait_us.max(request.queued.elapsed().as_micros().min(u128::from(u64::MAX))as u64);
            if request.reply.is_closed(){b.cancelled+=1;continue;}
            let result=runtime.relocate(request.token,request.position);if result.is_ok(){b.relocated+=1;}else{b.rejected+=1;}
            b.replies.push((request.reply,result));
        }b
    }
}
impl ApplicationBatch{
    /// Only acknowledge after the owner's simulation step succeeded. A failed
    /// step drops the batch and closes replies without claiming application.
    pub(crate) fn finish(self,tick:Tick){for(reply,result)in self.replies{let _=reply.send(result.map(|revision|RelocationReceipt{revision,tick}));}}
}

#[cfg(test)]
mod tests{
 use super::*;use infinite_core::CollisionMap;use infinite_runtime::Config;use std::num::NonZeroU32;
 fn setup()->(MovementRuntime,ControlToken){let n=|v|NonZeroU32::new(v).unwrap();let mut r=MovementRuntime::new(CollisionMap::new(GridPosition{x:0,y:0},n(32),n(32),n(256)).unwrap(),Config::default()).unwrap();let t=ControlToken{id:1,epoch:10};r.attach(t,GridPosition{x:512,y:512},3200).unwrap();(r,t)}
 #[test]
 fn capacity_and_per_tick_budget_are_bounded_and_receipts_follow_successful_steps(){
  let(mut r,t)=setup();let(h,mut inbox)=application_channel();let mut replies=Vec::new();
  for _ in 0..APPLICATION_CAPACITY{replies.push(h.try_relocate(t,GridPosition{x:1024,y:1024}).unwrap());}
  assert!(matches!(h.try_relocate(t,GridPosition{x:512,y:512}),Err(ApplicationSendError::Full)));
  for round in 0..APPLICATION_CAPACITY/APPLICATION_PER_TICK{let b=inbox.drain(&mut r);assert_eq!(b.dequeued,APPLICATION_PER_TICK as u64);assert_eq!(b.depth,APPLICATION_CAPACITY-round*APPLICATION_PER_TICK);assert_eq!(b.relocated,APPLICATION_PER_TICK as u64);
   for reply in &mut replies[round*APPLICATION_PER_TICK..(round+1)*APPLICATION_PER_TICK]{assert!(matches!(reply.try_recv(),Err(oneshot::error::TryRecvError::Empty)));}
   r.step().unwrap();b.finish(r.tick());for(i,reply)in replies[round*APPLICATION_PER_TICK..(round+1)*APPLICATION_PER_TICK].iter_mut().enumerate(){let v=reply.try_recv().unwrap().unwrap();assert_eq!(v.tick,r.tick());assert_eq!(v.revision,(round*APPLICATION_PER_TICK+i+1)as u32);}
  }
  assert_eq!(inbox.drain(&mut r).dequeued,0);drop(inbox);assert!(matches!(h.try_relocate(t,GridPosition{x:512,y:512}),Err(ApplicationSendError::Closed)));
 }
 #[test]
 fn cancellation_and_failed_destinations_do_not_mutate_or_consume_revision(){
  let(mut r,t)=setup();let(h,mut inbox)=application_channel();let before=r.view(1).unwrap();drop(h.try_relocate(t,GridPosition{x:2000,y:2000}).unwrap());
  let mut invalid=h.try_relocate(t,GridPosition{x:-10000,y:-10000}).unwrap();let mut stale=h.try_relocate(ControlToken{id:1,epoch:9},GridPosition{x:2000,y:2000}).unwrap();
  let b=inbox.drain(&mut r);assert_eq!((b.dequeued,b.relocated,b.rejected,b.cancelled),(3,0,2,1));assert_eq!(r.view(1).unwrap(),before);r.step().unwrap();b.finish(r.tick());assert!(invalid.try_recv().unwrap().is_err());assert!(matches!(stale.try_recv().unwrap(),Err(RuntimeError::Epoch)));
 }
 #[test]
 fn dropped_unfinished_batch_does_not_report_success(){let(mut r,t)=setup();let(h,mut inbox)=application_channel();let mut reply=h.try_relocate(t,GridPosition{x:2000,y:2000}).unwrap();drop(inbox.drain(&mut r));assert!(matches!(reply.try_recv(),Err(oneshot::error::TryRecvError::Closed)));}
}
