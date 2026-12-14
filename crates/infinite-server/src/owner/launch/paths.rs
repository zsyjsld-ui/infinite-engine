//! Only measure immutable, enrolled replica paths. All placement data is
//! advisory. No probe grants a lease or changes a voter's journal.
use super::*;
use crate::machine;
mod datagram;
pub(super) use datagram::listen;
mod route;

const FRESH: Duration = Duration::from_secs(15);
const RATE_AGE: Duration = Duration::from_secs(150);
const WINDOW: u16 = 12;
#[cfg(test)]
mod tests;

#[derive(Default)]
struct PathState {
    id: u32,
    at: Option<Instant>,
    // Microseconds preserve sub-millisecond samples on a LAN.
    srtt: u64,
    deviation: u64,
    samples: u16,
    misses: u16,
    udp: u16,
    received: u16,
    impaired: bool,
    bad: u8,
    good: u8,
    rate: Option<(Instant,u32,u8)>,
    route: Option<(Instant,&'static str)>,
}

fn push(window:&mut u16, bits:&mut u16, ok:bool) {
    *window=(*window+1).min(WINDOW);
    *bits=((*bits<<1) | u16::from(ok)) & ((1<<WINDOW)-1);
}

impl PathState {
    fn update(&mut self,at:Instant,latency:Option<Duration>,udp:Option<bool>,rate:Option<u32>) {
        if self.at.is_some_and(|v| at.duration_since(v)>FRESH) {
            *self=Self{id:self.id,..Self::default()};
        }
        self.at=Some(at);
        push(&mut self.samples,&mut self.misses,latency.is_none());
        if let Some(ok)=udp {push(&mut self.udp,&mut self.received,ok);}
        if let Some(kbps)=rate {
            self.rate=Some(match self.rate.filter(|(t,_,_)|at.duration_since(*t)<=RATE_AGE) {
                Some((_,old,n))=>(at,old.midpoint(kbps),n.saturating_add(1)),
                None=>(at,kbps,1),
            });
        }
        let Some(elapsed)=latency else {
            self.good=0;
            self.bad=self.bad.saturating_add(1);
            self.impaired=true;
            return;
        };
        let us=elapsed.as_micros().clamp(1,2_000_000) as u64;
        if self.srtt==0 {
            self.srtt=us;
        } else {
            self.deviation=(self.deviation*3+self.srtt.abs_diff(us))/4;
            self.srtt=(self.srtt*7+us)/8;
        }
        // Quarantine after sustained delay or variation. One late response
        // should not block placement for a minute while the EWMA decays.
        let slow=us>=180_000 || (self.deviation>=60_000 && us>=100_000);
        self.bad=if slow {self.bad.saturating_add(1)} else {0};
        self.good=if !slow && us<=140_000 {self.good.saturating_add(1)} else {0};
        if self.bad>=2 {self.impaired=true;}
        if self.good>=3 {self.impaired=false;}
    }

    fn route(&self)->&'static str {
        self.route.filter(|(at,_)|at.elapsed()<Duration::from_secs(65)).map_or("unknown",|(_,v)|v)
    }

    fn speed(&self)->Option<(u32,u8)> {
        self.rate.filter(|(at,_,_)|at.elapsed()<RATE_AGE).map(|(_,v,n)|(v,n))
    }

    fn reason(&self)->&'static str {
        if !self.at.is_some_and(|t|t.elapsed()<=FRESH) {return "stale"}
        if self.misses&1!=0 {return "missing"}
        if self.impaired {return if self.good!=0 {"recovering"} else {"slow"}}
        if self.samples<2 {return "warming"}
        "ready"
    }

    fn penalty(&self)->u64 {
        let relay=match self.route() {"derp"=>160,"peer"=>80,_=>0};
        let loss=if self.udp>=6 && self.received!=0 {
            400*(self.udp as u64-self.received.count_ones() as u64)/self.udp as u64
        } else {0};
        let rate=match self.speed() {
            Some((v,2..)) if v<500=>300,
            Some((v,2..)) if v<1000=>120,
            _=>0,
        };
        (self.srtt/1000*3+self.deviation/1000*5+relay+loss+rate+
            u64::from(self.misses.count_ones())*90).min(2000)
    }

    fn json(&self)->String {
        let kbps=self.speed().map_or("null".into(),|(v,_)|v.to_string());
        let rtt=if self.srtt==0 {"null".into()}else{self.srtt.div_ceil(1000).to_string()};
        format!(r#"{{"id":{},"state":"{}","route":"{}","rtt":{rtt},"jitter":{},"checked":{},"failed":{},"udp":{},"received":{},"upload":{kbps}}}"#,
            self.id,self.reason(),self.route(),self.deviation.div_ceil(1000),self.samples,
            self.misses.count_ones(),self.udp,self.received.count_ones())
    }
}

#[derive(Default)]
pub(super) struct History {
    group:String,
    hops:Vec<PathState>,
}

impl History {
    pub(super) fn json(&self,group:&str)->String {
        if group!=self.group {return "[]".into()}
        format!("[{}]",self.hops.iter().map(PathState::json).collect::<Vec<_>>().join(","))
    }

    pub(super) fn placement(&self,group:&str)->Option<u64> {
        if group!=self.group || self.hops.is_empty() || self.hops.iter().any(|h|h.reason()!="ready") {return None}
        self.hops.iter().map(PathState::penalty).max()
    }
}

struct Target {
    label:String,
    peers:Vec<(usize,u32,SocketAddr)>,
    local:SocketAddr,
    local_vote:Option<usize>,
    base:Group,
    cap:u32,
}

impl Station {
    fn monitored_groups(&self)->(Vec<Group>,Option<Target>) {
        let state=self.state.lock().unwrap();
        let Some(m)=state.mounted.as_ref() else {return (Vec::new(),None)};
        (m.groups.clone(),self.target(m))
    }

    fn target(&self,m:&Mounted)->Option<Target> {
        if m.plan.ids.len()!=3 && !(m.plan.starter() && (m.extra() || self.spread.moved(1))) {return None}
        let (ids,addresses)=self.spread.routes(&m.plan.ids,&m.plan.addresses);
        let peers=ids.iter().zip(&addresses).enumerate()
            .filter_map(|(i,(&id,&addr))|(id!=self.config.edge.node_id.0).then_some((i,id,addr))).collect();
        let cap=m.service.as_ref().map_or(0,|s|s.net);
        let local_vote=ids.iter().position(|&id|id==self.config.edge.node_id.0);
        Some(Target{local_vote,label:m.plan.label.clone(),peers,local:self.address,base:m.group.clone(),cap})
    }
}

async fn poll_replicas(groups:Vec<Group>)->([Option<u64>;3],[Option<Duration>;3]) {
    let mut probes=JoinSet::new();
    for group in groups {probes.spawn(async move {group.inspect_timed().await});}
    let mut data=[Some(u64::MAX);3];
    let mut worst=[Some(Duration::ZERO);3];
    while let Some(reply)=probes.join_next().await {
        let Ok(states)=reply else {return ([None;3],[None;3])};
        for (i,item) in states.into_iter().enumerate() {
            data[i]=data[i].zip(item).map(|(n,(s,_))|n.min(s.mark.sequence));
            worst[i]=worst[i].zip(item).map(|(n,(_,rtt))|n.max(rtt));
        }
    }
    (data,worst)
}

fn upload_kbps(padded:Duration,plain:Duration,cap:u32)->u32 {
    let added=padded.saturating_sub(plain).as_micros().max(1);
    (crate::quorum::UPLOAD_SAMPLE as u128*8*1000/added).clamp(1,u128::from(cap.max(1))) as u32
}

async fn observe(site:&Station,target:&Target,times:[Option<Duration>;3],round:u64) {
    let mut probes=JoinSet::new();
    let machine=machine::status();
    // One bounded upload sample per machine every four rounds, rotated
    // between peers. Never run a saturation test against the live group.
    let spare=target.cap.saturating_sub(machine.foreground_kbps);
    let measure=round%4==1 && spare.min(machine.bulk_kbps)>=512 && !machine.congested && !machine.cpu_pressure &&
        !machine.disk_pressure && !machine.memory_pressure && !machine.waiting_for_peers;
    for (n,&(i,id,addr)) in target.peers.iter().enumerate() {
        let local=target.local;
        let group=target.base.clone();
        let cap=target.cap;
        let rate=measure && (round/4) as usize%target.peers.len()==n;
        probes.spawn(async move {
            let time=times[i];
            let (udp,speed)=tokio::join!(
                datagram::sample(local,addr,group.diagnostic_key(i)),
                async {
                    if !rate || !time.is_some_and(|v|v<Duration::from_millis(180)) {return None}
                    // Use the base port for both measurements, even if
                    // another channel was the slowest one this round.
                    tokio::time::timeout(Duration::from_millis(1800),async {
                        let plain=group.inspect_one(i).await?;
                        if plain>=Duration::from_millis(180) {return None}
                        let padded=group.upload_time(i).await?;
                        Some(upload_kbps(padded,plain,cap))
                    }).await.ok()?
                }
            );
            (id,time,udp,speed)
        });
    }
    let mut results=Vec::new();
    while let Some(r)=probes.join_next().await {
        if let Ok(item)=r {results.push(item)}
    }
    if results.len()!=target.peers.len(){return}
    let mut history=site.paths.lock().unwrap();
    if history.group!=target.label || history.hops.iter().map(|h|h.id).ne(target.peers.iter().map(|p|p.1)) {
        history.group=target.label.clone();
        history.hops=target.peers.iter().map(|&(_,id,_)|PathState{id,..Default::default()}).collect();
    }
    for hop in &mut history.hops {
        if let Some(&(_,delay,udp,rate))=results.iter().find(|r|r.0==hop.id) {
            hop.update(Instant::now(),delay,udp,rate);
        }
    }
}

pub(in crate::owner) async fn monitor(node:Arc<Node>){
    let Source::Local(local)=&node.source else {return};
    let mut round=0;
    let mut next_route=Instant::now();
    loop {
        let station=local.station.as_ref();
        let (groups,target)=station.map_or_else(
            ||(local.group.clone().into_iter().collect(),None),
            |s|s.monitored_groups()
        );
        if groups.is_empty() {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        let at=tokio::time::Instant::now();
        let (data,times)=poll_replicas(groups).await;
        *local.replicas.lock().unwrap()=Some((Instant::now(),data));
        if let (Some(s),Some(target))=(station,target) {
            observe(s,&target,times,round).await;
            if next_route<=Instant::now() {
                route::refresh(s,&target);
                next_route=Instant::now()+Duration::from_secs(30);
            }
            round+=1;
        }
        tokio::time::sleep_until(at+Duration::from_secs(5)).await;
    }
}
