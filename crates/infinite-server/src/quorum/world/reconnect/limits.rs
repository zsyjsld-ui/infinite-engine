use super::{system::Reading, Pressure};
use crate::{CapacityAssessment, CapacityPressure};
use std::{collections::VecDeque, time::{Duration,Instant}};

#[derive(Clone,Copy,Debug,Default,PartialEq,Eq,PartialOrd,Ord)]
pub(crate) enum Mode { #[default] Open, Slow, Returning }
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub(crate) enum Cause { #[default] None, Cpu, Egress, Latency, Storage, Connections }

#[derive(Clone,Copy,Debug,Default)]
pub(crate) struct Signal {
    pub mode:Mode,
    pub cause:Cause,
    pub used:u32,
    pub cpu:u32,
    pub tx:Option<u32>,
    pub host_cpu:Option<u32>,
}

impl Signal {
    pub(super) fn measure(read:Reading,m:crate::machine::Status,local:Option<CapacityAssessment>,
        pressure:Pressure)->Self {
        let tx=read.tx.unwrap_or(0).max(m.foreground_kbps);
        let used=((u64::from(tx)*100)/u64::from(m.ceiling_kbps.max(1))).min(100) as u32;
        let cpu=read.cpu.unwrap_or(0).max(local.map_or(0,|c|c.compute_bps/100)).min(100);
        let alert=local.and_then(|c|c.pressure);
        let delayed=local.filter(|c|c.players>=8).map_or(0,|c|c.delayed_players_bps);
        use CapacityPressure as P;
        use Mode::*;
        let (mode,cause)=if pressure==Pressure::Full {
            (Returning,Cause::Connections)
        } else if used>=100 || m.congested {
            (Returning,Cause::Egress)
        } else if cpu>=95 {
            (Returning,Cause::Cpu)
        } else if m.memory_pressure || m.disk_pressure || pressure==Pressure::Storage {
            (Slow,Cause::Storage)
        } else if used>=90 || matches!(alert,Some(P::Egress|P::SharedEgress)) {
            (Slow,Cause::Egress)
        } else if cpu>=85 || m.cpu_pressure || matches!(alert,Some(P::Cpu|P::Scheduling)) {
            (Slow,Cause::Cpu)
        } else if alert==Some(P::Network) || delayed>=2500 {
            // One slow route (or clients deliberately withholding ACKs) must
            // never exclude all new arrivals based on network samples alone.
            (Slow,Cause::Latency)
        } else if alert==Some(P::Connections) {
            (Slow,Cause::Connections)
        } else if pressure==Pressure::Cpu {
            (Slow,Cause::Cpu)
        } else if pressure==Pressure::Bandwidth {
            (Slow,Cause::Egress)
        } else {(Open,Cause::None)};
        Self{mode,cause,used,cpu,tx:read.tx,host_cpu:read.cpu}
    }
}

#[derive(Default)]
pub(super) struct Policy {
    pub current:Signal,
    rising:Option<u64>,
    hard:Option<u64>,
    recovering:Option<u64>,
    last:Option<u64>,
}

impl Policy {
    pub fn observe(&mut self,ms:u64,s:Signal) {
        use Mode::*;
        // Never treat a gap in observations as proof of sustained demand.
        if self.last.is_some_and(|last|ms.saturating_sub(last)>750) {
            self.rising=None;
            self.hard=None;
            self.recovering=None;
        }
        self.last=Some(ms);
        let old=self.current;
        // Oscillation around the hard limit still counts toward slow mode.
        let held=|start:&mut Option<u64>,active:bool,delay:u64| {
            if !active { *start=None; return false }
            ms.saturating_sub(*start.get_or_insert(ms))>=delay
        };
        let paced=held(&mut self.rising,s.mode>=Slow,1000);
        let guarded=held(&mut self.hard,s.mode==Returning,2000);
        let cooler=s.mode<old.mode && (old.mode==Returning || (s.cpu<78 && s.used<82));
        let mode=if held(&mut self.recovering,cooler,4000) {
            self.recovering=None;
            if old.mode==Returning {Slow} else {Open}
        } else if guarded {Returning}
        else if paced && old.mode==Open {Slow}
        else {old.mode};
        let cause=if mode==Open {Cause::None}
            else if s.mode>=mode {s.cause}
            else {old.cause};
        self.current=Signal{mode,cause,..s};
    }
}

// Classification records what the edge observed, not which network failed.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum End { Peer, Read, Send, Timeout, Queue, Route, Policy, Replaced, Shutdown, Other }
impl End {
    const NAMES:[&'static str;10]=["peer","read","send","timeout","queue","route","policy","replaced","shutdown","other"];
}

#[derive(Default)]
pub(super) struct History {
    // Only authenticated local sessions create a short return allowance.
    recent:VecDeque<(Instant,u64)>,
    minutes:VecDeque<(Instant,[u64;10])>,
}

impl History {
    pub fn permits(&self,now:Instant,account:u64)->bool {
        self.recent.iter().rev().take_while(|(t,_)|now.duration_since(*t)<Duration::from_secs(90))
            .any(|(_,id)|*id==account)
    }
    pub fn expire(&mut self,now:Instant) {
        while self.recent.front().is_some_and(|(at,_)|now.duration_since(*at)>=Duration::from_secs(90)) {
            self.recent.pop_front();
        }
    }
    pub fn finish(&mut self,now:Instant,account:Option<u64>,end:End) {
        if let Some(id)=account.filter(|_|!matches!(end,End::Policy|End::Replaced|End::Shutdown)) {
            if self.recent.len()>=4096 { self.recent.pop_front(); }
            self.recent.push_back((now,id));
        }
        if self.minutes.back().is_none_or(|(at,_)|now.duration_since(*at)>=Duration::from_secs(1)) {
            if self.minutes.len()>=120 {self.minutes.pop_front();}
            self.minutes.push_back((now,[0;10]));
        }
        self.minutes.back_mut().unwrap().1[end as usize]+=1;
    }
    pub fn counts(&self,now:Instant)->[u64;10] {
        let mut sums=[0;10];
        for (_,row) in self.minutes.iter().rev().take_while(|(t,_)|now.duration_since(*t)<Duration::from_secs(120)) {
            for (v,add) in sums.iter_mut().zip(row) { *v+=add; }
        }
        sums
    }
}

impl Signal {
    pub fn json(self,counts:[u64;10])->String {
        let exits=End::NAMES.iter().zip(counts).map(|(k,n)|format!(r#""{k}":{n}"#)).collect::<Vec<_>>().join(",");
        let show=|n:Option<u32>|n.map_or_else(||"null".to_owned(),|v|v.to_string());
        format!(r#"{{"mode":"{:?}","cause":"{:?}","used":{},"cpu":{},"tx":{},"hostCpu":{},"ends":{{{exits}}}}}"#,
            self.mode,self.cause,self.used,self.cpu,show(self.tx),show(self.host_cpu))
    }
}
