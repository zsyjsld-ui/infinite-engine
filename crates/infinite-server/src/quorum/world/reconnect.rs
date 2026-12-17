//! Two independent clocks: limit the work to mint a grant, then pace
//! verified hellos before a disk lookup. Neither builds credit during a stall.
use super::*;
use crate::{EgressHealth,StorageHealth,StoragePhase,TickHealth};
use std::{collections::{BTreeMap,BTreeSet,VecDeque},sync::atomic::AtomicU64,time::Instant};
use tokio::sync::{Mutex as AsyncMutex,Notify};

use crate::machine::system;
mod limits;
pub(crate) use limits::{End,Mode};
use limits::{History,Policy,Signal};

const SAMPLE_MS:u64=250;
const WAIT:Duration=Duration::from_millis(1200);
const BASE_BYTES:u64=8192;
const MAX_BYTES:u64=256*1024;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Pressure { Healthy, Cpu, Storage, Bandwidth, Full }

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Retry {
    pub retry_ms:u64,
    pub waiting:usize,
}

#[derive(Clone,Copy,Debug)]
pub struct Stats {
    pub pressure:Pressure,
    pub open_maps:usize,
    pub total_maps:usize,
    pub grants_per_second:u64,
    pub estimated_start_bytes:u64,
    pub waiting:usize,
    pub queue_limit:usize,
    pub peak_waiting:usize,
    pub signing:usize,
    pub issued:u64,
    pub deferred:u64,
    pub hello_timeouts:u64,
}

struct Waiter {
    account:u64,
    ready:oneshot::Sender<()>,
}

struct State {
    stats:Stats,
    policy:Policy,
    history:History,
    // Only nonempty lanes participate in rotation. FIFO within each map.
    lanes:BTreeMap<u16,VecDeque<Waiter>>,
    turn:VecDeque<u16>,
    accounts:BTreeSet<u64>,
    last:Option<u64>,
    healthy:u32,
    last_wave:u64,
    missed:u64,
    deferred_since_sample:u64,
    retry_ms:u64,
    retry_rate:u64,
    max_rate:u64,
    tick_ms:u64,
    sign_limit:usize,
}

impl State {
    fn new(config:&Config)->Self {
        let edge=&config.edge;
        let n=config.maps.len();
        let max_rate=(u64::from(edge.capacity.safe_cpu_ceiling_mcpu())/20).clamp(1,120);
        let sign_limit=edge.worker_threads.get().saturating_mul(2).clamp(2,16);
        Self {
            policy:Policy::default(),history:History::default(),
            stats:Stats {
                pressure:Pressure::Healthy,open_maps:n.div_ceil(4),total_maps:n,
                grants_per_second:max_rate.min(8),estimated_start_bytes:BASE_BYTES,
                waiting:0,queue_limit:(edge.max_connections/4).clamp(4,128),
                peak_waiting:0,signing:0,issued:0,deferred:0,hello_timeouts:0,
            },
            lanes:BTreeMap::new(),turn:VecDeque::new(),accounts:BTreeSet::new(),
            last:None,healthy:0,last_wave:0,missed:0,deferred_since_sample:0,
            retry_ms:1000,retry_rate:max_rate.min(8),max_rate,tick_ms:edge.tick_interval_ms.max(10),sign_limit,
        }
    }

    fn sample(&mut self,now:u64,egress:EgressHealth,tick:TickHealth,storage:StorageHealth,
        full:bool,peak:u64) {
        let s=&mut self.stats;
        let missed=tick.missed_deadlines.saturating_sub(self.missed);
        self.missed=tick.missed_deadlines;
        if peak>0 {
            s.estimated_start_bytes=peak.max(s.estimated_start_bytes*7/8).clamp(BASE_BYTES,MAX_BYTES);
        }
        // Spend at most half of measured spare capacity on new arrivals.
        // Estimate only: established sessions keep their reliable traffic.
        let spare=u64::from(egress.target_kbps.saturating_sub(egress.payload_kbps));
        let link=(spare*1000/16/s.estimated_start_bytes).max(1);
        let ceiling=link.min(self.max_rate);
        let pressure=if full { Pressure::Full }
            else if storage.protecting() || storage.memory.blocked || storage.checkpoint_overdue()
                || storage.peak_read_ms>=100 || storage.failed_archives!=0 { Pressure::Storage }
            else if tick.under_pressure || missed>=2 || tick.last_work_us>=self.tick_ms.saturating_mul(850) {
                Pressure::Cpu
            } else if egress.saturated || egress.coordinate_stride>=crate::egress::BURST_STRIDE ||
                spare*10<u64::from(egress.target_kbps) || egress.target_kbps==0 {
                Pressure::Bandwidth
            } else { Pressure::Healthy };
        let severe=full || storage.phase==StoragePhase::Paused || storage.memory.blocked ||
            storage.failed_archives!=0 || egress.saturated || missed>=5;
        let previous=s.grants_per_second;
        s.pressure=pressure;
        if pressure!=Pressure::Healthy {
            self.healthy=0;
            s.grants_per_second=if severe { 1 } else { (previous/2).max(1).min(ceiling) };
        } else {
            self.healthy=self.healthy.saturating_add(1);
            let increase=if self.healthy>=2 { previous.div_ceil(4) } else { 0 };
            s.grants_per_second=(previous+increase).min(ceiling);
        }
        // Stagger entry, not image validation. Never permanently strand a
        // later slot on a slow machine: allow slow probes after four seconds.
        let elapsed=now.saturating_sub(self.last_wave);
        if s.open_maps<s.total_maps && ((elapsed>=500 && self.healthy>=2) || elapsed>=4000) {
            s.open_maps=(s.open_maps+s.total_maps.div_ceil(4)).min(s.total_maps);
            self.last_wave=now;
        }
        // A healthy worker can roughly double its rate in the next second.
        // Use that forecast for hints only. Actual dispatch always follows
        // the measured rate, including the first turn after a stall.
        self.retry_rate=if pressure==Pressure::Healthy {
            (s.grants_per_second*2).min(ceiling)
        } else { s.grants_per_second };
        let burst=s.deferred.saturating_sub(self.deferred_since_sample);
        self.deferred_since_sample=s.deferred;
        self.retry_ms=(self.retry_ms*3/4).max(burst.saturating_mul(1000)/self.retry_rate).clamp(1000,8000);
    }

    fn regulate(&mut self,now:u64,signal:Signal) {
        self.history.expire(Instant::now());
        self.policy.observe(now,signal);
        let cap=match self.policy.current.mode { Mode::Open=>return,Mode::Slow=>2,Mode::Returning=>1 };
        self.stats.grants_per_second=self.stats.grants_per_second.min(cap);
        self.retry_rate=self.retry_rate.min(cap);
    }

    fn blocked(&self,account:u64)->bool {
        self.policy.current.mode==Mode::Returning && !self.history.permits(Instant::now(),account)
    }

    fn defer(&mut self)->Error {
        let s=&mut self.stats;
        s.deferred=s.deferred.saturating_add(1);
        // Include this burst immediately. A synchronized wave can finish
        // arriving long before the next sampling window.
        let burst=s.deferred.saturating_sub(self.deferred_since_sample);
        let backlog=(s.waiting as u64+1).max(burst);
        let retry_ms=self.retry_ms.max(backlog.saturating_mul(1000)/self.retry_rate).clamp(1000,8000);
        Error::Reconnecting(Retry {retry_ms,waiting:s.waiting})
    }

    fn enqueue(&mut self,index:usize,player:Admission,ready:oneshot::Sender<()>)->Result<(),Error> {
        let s=&self.stats;
        // Avoid accepting a long queue that cannot drain within WAIT.
        let capacity=s.queue_limit.min(s.grants_per_second as usize+1);
        let limit=if s.total_maps>1 { capacity.div_ceil(2) } else { capacity };
        if self.blocked(player.account) || index>=s.open_maps || s.pressure==Pressure::Full || s.waiting>=capacity ||
            self.lanes.get(&player.slot).is_some_and(|lane|lane.len()>=limit) ||
            !self.accounts.insert(player.account) { return Err(self.defer()); }
        let lane=self.lanes.entry(player.slot).or_default();
        if lane.is_empty() { self.turn.push_back(player.slot); }
        lane.push_back(Waiter {account:player.account,ready});
        self.stats.waiting+=1;
        self.stats.peak_waiting=self.stats.peak_waiting.max(self.stats.waiting);
        Ok(())
    }

    fn spacing(&self)->u64 { 1000u64.div_ceil(self.stats.grants_per_second) }

    fn dispatch(&mut self,now:u64)->Result<Waiter,u64> {
        if self.turn.is_empty() || self.stats.signing>=self.sign_limit || self.stats.pressure==Pressure::Full {
            return Err(SAMPLE_MS);
        }
        if let Some(last)=self.last {
            let wait=(last+self.spacing()).saturating_sub(now);
            if wait!=0 { return Err(wait); }
        }
        let slot=self.turn.pop_front().unwrap();
        let lane=self.lanes.get_mut(&slot).unwrap();
        let waiter=lane.pop_front().unwrap();
        if lane.is_empty() { self.lanes.remove(&slot); } else { self.turn.push_back(slot); }
        self.last=Some(now);
        self.stats.waiting-=1;
        self.stats.signing+=1;
        Ok(waiter)
    }

    fn release(&mut self,player:Admission) {
        self.accounts.remove(&player.account);
        if let Some(lane)=self.lanes.get_mut(&player.slot) {
            if let Some(i)=lane.iter().position(|w|w.account==player.account) {
                lane.remove(i);
                self.stats.waiting-=1;
                if lane.is_empty() {
                    self.lanes.remove(&player.slot);
                    self.turn.retain(|slot|*slot!=player.slot);
                }
                return;
            }
        }
        self.stats.signing-=1;
    }
}

pub(crate) struct Gate {
    state:Mutex<State>,
    wake:Notify,
    last_hello:AsyncMutex<Option<Instant>>,
    peak:AtomicU64,
}

// A cancelled future drops its slot. A blocking grant keeps the slot until
// the OS work actually finishes, even after its caller has disappeared.
pub(super) struct Pass { gate:Arc<Gate>,player:Admission }
impl Drop for Pass {
    fn drop(&mut self) {
        self.gate.state.lock().unwrap().release(self.player);
        self.gate.wake.notify_one();
    }
}

impl Gate {
    pub(super) fn new(config:&Config)->Arc<Self> {
        Arc::new(Self {state:Mutex::new(State::new(config)),wake:Notify::new(),
            last_hello:AsyncMutex::new(None),peak:AtomicU64::new(0)})
    }
    pub(super) fn stats(&self)->Stats { self.state.lock().unwrap().stats }
    pub(super) fn defer(&self)->Error { self.state.lock().unwrap().defer() }
    pub(super) fn signal(&self)->Signal { self.state.lock().unwrap().policy.current }
    pub(crate) fn entry_json(&self)->String {
        let (policy,counts)={
            let s=self.state.lock().unwrap();
            (s.policy.current,s.history.counts(Instant::now()))
        };
        policy.json(counts)
    }
    pub(crate) fn finished(&self,account:Option<u64>,end:End) {
        self.state.lock().unwrap().history.finish(Instant::now(),account,end);
    }
    pub(super) fn issued(&self) { self.state.lock().unwrap().stats.issued+=1; }

    pub(super) async fn enter(self:&Arc<Self>,index:usize,player:Admission)->Result<Pass,Error> {
        let (tx,rx)=oneshot::channel();
        self.state.lock().unwrap().enqueue(index,player,tx)?;
        let pass=Pass {gate:self.clone(),player};
        self.wake.notify_one();
        match timeout(WAIT,rx).await {
            // Pressure can change while a request waits in the FIFO.
            Ok(Ok(()))=>{
                let mut state=self.state.lock().unwrap();
                if state.blocked(player.account) {Err(state.defer())} else {Ok(pass)}
            },
            Ok(Err(_))=>Err(Error::Stopped),
            Err(_)=>Err(self.state.lock().unwrap().defer()),
        }
    }

    pub(super) async fn run(&self,host:&UnifiedEdgeHost,fence:&Fence,flow:&super::stream::Flow) {
        let origin=Instant::now();
        let mut sample=0;
        loop {
            if !fence.ready() || host.world_stopping() { return; }
            let now=origin.elapsed().as_millis() as u64;
            if now>=sample {
                let (egress,full)=host.recovery_load();
                let (tick,storage)=(host.tick_health(),host.storage_health());
                flow.observe(egress, tick.under_pressure || storage.protecting() || full);
                let (reading,machine,capacity)=(system::read(),host.machine_load(),host.capacity_assessment());
                let mut state=self.state.lock().unwrap();
                state.sample(now,egress,tick,storage,full,self.peak.swap(0,Ordering::Relaxed));
                let signal=Signal::measure(reading,machine,capacity,state.stats.pressure);
                state.regulate(now,signal);
                sample=now+SAMPLE_MS;
            }
            let next=self.state.lock().unwrap().dispatch(now);
            match next {
                Ok(waiter)=>{ let _=waiter.ready.send(()); }
                Err(delay)=>tokio::select! {
                    _=self.wake.notified()=>{},
                    _=sleep(Duration::from_millis(delay.min(sample-now)))=>{},
                }
            }
        }
    }

    /// A batch of delayed valid tickets may arrive together. Pace both
    /// transports in one FIFO *before* cold reads or simulation locks.
    pub(crate) async fn hello(&self)->bool {
        let work=async {
            let mut last=self.last_hello.lock().await;
            while let Some(at)=*last {
                let spacing=self.state.lock().unwrap().spacing();
                let delay=Duration::from_millis(spacing).saturating_sub(at.elapsed());
                if delay.is_zero() { break; }
                sleep(delay.min(Duration::from_millis(SAMPLE_MS))).await;
            }
            *last=Some(Instant::now());
        };
        if timeout(WAIT,work).await.is_ok() { return true; }
        self.state.lock().unwrap().stats.hello_timeouts+=1;
        false
    }
}

/// Sample only the first 750 ms of outgoing state, including the welcome.
#[derive(Default)]
pub(crate) struct StartBytes { start:Option<Instant>,bytes:u64,done:bool }
impl StartBytes {
    pub(crate) fn record(&mut self,gate:Option<&Arc<Gate>>,bytes:u64) {
        if self.done { return; }
        let Some(gate)=gate else { self.done=true; return };
        let start=self.start.get_or_insert_with(Instant::now);
        if start.elapsed()>=Duration::from_millis(750) { self.done=true; return; }
        self.bytes=self.bytes.saturating_add(bytes);
        gate.peak.fetch_max(self.bytes.saturating_add(1024),Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
impl Gate {
    pub(super) fn protect_for_test(&self) {
        let mut s=self.state.lock().unwrap();
        let hard=Signal{mode:Mode::Returning,cause:limits::Cause::Egress,used:100,..Default::default()};
        for i in 0..=8 { s.regulate(i*250,hard); }
    }
}
