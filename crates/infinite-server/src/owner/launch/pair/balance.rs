//! Single-flight, best-effort placement. Only a partition's own quorum can
//! authorize a new writer. Placement hints are short lived even on failure.
use super::*;
use std::collections::BTreeMap;

#[derive(Clone,Copy,Default,Debug)]
struct Load {
    epoch:u64,
    cpu:u64,
    net:u64,
    players:u64,
}
#[derive(Debug)]
struct Sample {
    id:u32, cpu:u64, net:u64, accepting:bool, cost:Option<u64>,
    loads:Vec<Load>,
}

impl Sample {
    fn pressure(&self,skip:Option<usize>,add:Load)->u64 {
        let (mut cpu,mut net,mut players)=(add.cpu,add.net,add.players);
        for (i,l) in self.loads.iter().enumerate() {
            if Some(i)==skip {continue}
            cpu+=l.cpu;
            net+=l.net;
            players+=l.players;
        }
        // Keep a small preference for the host with fewer players even
        // when motion thinning temporarily masks its actual bandwidth.
        (cpu*10000/self.cpu).max(net*10000/self.net)+players.min(400)*3
    }

    fn encode(&self,with_paths:bool)->String {
        // A legacy coordinator still sees the local admission decision.
        let accepts=self.accepting && self.cost.is_some();
        let mut result=format!("{}/{}/{}",self.cpu,self.net,accepts as u8);
        if with_paths {
            result.push('/');
            result.push_str(&self.cost.map_or("-".into(),|v|v.to_string()));
        }
        for l in &self.loads {
            result.push_str(&format!("/{},{},{},{}",l.epoch,l.cpu,l.net,l.players));
        }
        result
    }

    fn parse(id:u32,s:&str,count:usize)->Option<Self>{
        let mut parts=s.split('/');
        let cpu=parts.next()?.parse().ok()?;
        let net=parts.next()?.parse().ok()?;
        let accepting=match parts.next()? {"1"=>true,"0"=>false,_=>return None};
        if cpu==0 || net==0 {return None}
        let cost=match parts.next()? {
            "-" if !accepting=>None,
            value=>Some(value.parse::<u64>().ok().filter(|&v|v<=2000)?),
        };
        let mut loads=Vec::new();
        for part in parts {
            let nums=part.split(',').map(str::parse::<u64>).collect::<Result<Vec<_>,_>>().ok()?;
            let [epoch,cpu,net,players]=nums[..] else {return None};
            if cpu>u32::MAX as u64 || net>u32::MAX as u64 || players>u32::MAX as u64 {return None}
            loads.push(Load{epoch,cpu,net,players});
        }
        (loads.len()==count).then_some(Self{id,cpu,net,accepting,cost,loads})
    }
}

impl Station {
    pub(super) fn storage_ready(&self)->bool {
        self.sample().is_some_and(|s|s.accepting && s.cost.is_some())
    }

    fn sample(&self)->Option<Sample>{
        if !self.split {return None}
        let machine=crate::machine::status();
        if machine.disk_pressure || machine.memory_pressure || machine.waiting_for_peers {return None}
        let accepting=!machine.congested && !machine.cpu_pressure;
        let state=self.state.lock().unwrap();
        let m=state.mounted.as_ref().filter(|m|m.phase==Phase::Running)?;
        let svc=m.service.as_ref()?;
        let cpu=u64::from(svc.cpu).max(1);
        let net=u64::from(svc.net).max(1);
        let mut loads=Vec::new();
        for (i,lane) in svc.lanes.iter().enumerate() {
            let mut l=Load::default();
            if let Some(s)=lane.active() {
                let host=s.client.host()?;
                let storage=host.storage_health();
                if s.client.checkpoint_health().iter().any(|c|c.blocks_release()) ||
                    host.in_maintenance() || host.world_stopping() || storage.failed_archives>0 ||
                    storage.checkpoint_overdue() || storage.phase!=crate::capacity::StoragePhase::Healthy {return None}
                let demand=self.config.maps[i].demand;
                let measured=host.owner_capacity().0.map_or(0,|v|u64::from(v.compute_bps)*cpu/10000);
                l.epoch=s.client.epoch();
                l.cpu=u64::from(demand.cpu_millicores).max(measured).max(1);
                l.net=u64::from(demand.egress_kbps).max(u64::from(host.egress_health().payload_kbps));
                l.players=host.online_sessions().try_into().ok()?;
                if l.players>u32::MAX as u64 {return None}
            }
            loads.push(l);
        }
        let cost=if m.plan.starter() && !m.extra() && !self.spread.moved(1) {Some(0)}
            else {self.paths.lock().unwrap().placement(&m.plan.label)};
        Some(Sample{id:self.id(),cpu,net,accepting,cost,loads})
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct Move {from:u32,to:u32,index:usize,epoch:u64}

fn choose(nodes:&[Sample])->Option<(Move,u64,u64)> {
    let mut best=None;
    let mut merit=0;
    for a in nodes {
        let before=a.pressure(None,Load::default());
        let sources=a.loads.iter().filter(|l|l.epoch!=0).count();
        for (index,&load) in a.loads.iter().enumerate() {
            if load.epoch==0 || load.players!=0 ||
                nodes.iter().filter(|s|s.loads[index].epoch!=0).count()!=1 {continue}
            let after=a.pressure(Some(index),Load::default());
            for b in nodes {
                if !b.accepting || a.id==b.id || b.loads[index].epoch!=0 {continue}
                let Some(cost)=b.cost else {continue};
                let target=b.pressure(None,load);
                if target>8500 {continue}
                let spread=sources>b.loads.iter().filter(|l|l.epoch!=0).count()+1;
                let gain=before.saturating_sub(after.max(target));
                if gain==0 || (!spread && (before<7000 || gain<1000)) {continue}
                // Charge the destination for its worst replica path in the
                // same basis-point units as the projected load improvement.
                let score=(gain+if spread {500}else{0}).saturating_sub(cost);
                if score>merit {
                    best=Some((Move{from:a.id,to:b.id,index,epoch:load.epoch},before,after));
                    merit=score;
                }
            }
        }
    }
    best
}

impl Local {
    pub(in crate::owner) async fn shift(&self,body:&str,valid:impl FnOnce()->bool)->Result<String,u16>{
        let site=self.station.clone().filter(|s|s.split).ok_or(CONFLICT)?;
        let guard=site.changes.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let args=body.split('/').collect::<Vec<_>>();
        let ["shift",id,group,idx,epoch,task]=args[..] else {return Err(400)};
        if id!=self.id.to_string() {return Err(CONFLICT)}
        let idx=idx.parse::<usize>().map_err(|_|400u16)?;
        let (g,world)={
            let state=site.state.lock().unwrap();
            let m=state.mounted.as_ref().filter(|m|m.phase==Phase::Running && m.plan.label==group).ok_or(CONFLICT)?;
            let lane=m.service.as_ref().and_then(|s|s.lanes.get(idx)).ok_or(CONFLICT)?;
            (m.groups[idx].clone(),lane.active().map(|a|a.client))
        };
        if epoch!=world.as_ref().map_or(0,World::epoch).to_string() {return Err(CONFLICT)}
        if task=="ready" && g.inspect().await.iter().any(Option::is_none) {return Err(503)}
        if !valid() {return Err(503)}
        match (task,world) {
            ("hold",None)=>g.defer_election(Duration::from_secs(14)),
            ("ready",None) if site.sample().is_some_and(|s|s.accepting && s.cost.is_some())=>g.defer_election(Duration::ZERO),
            ("move",Some(w))=>{
                if site.sample().is_none() {return Err(CONFLICT)}
                w.maintenance_mode(true)?;
                let host=w.host().ok_or(CONFLICT)?;
                if !host.idle_after_pause() || w.reconnect_stats().waiting!=0 {
                    let _=w.maintenance_mode(false);
                    return Err(CONFLICT)
                }
                // Keep the original instance and repeat only its drain on
                // ambiguous storage failure. Never transfer an unconfirmed save.
                tokio::spawn(async move {
                    let _guard=guard;
                    loop {
                        g.defer_election(Duration::from_secs(14));
                        if w.release_partition().await.is_ok() {break}
                        if w.host().is_none() {break}
                        tokio::time::sleep(Duration::from_secs(3)).await;
                    }
                });
            }
            _=>return Err(CONFLICT),
        }
        Ok("ok".into())
    }
}

impl Pairing {
    pub(super) fn survey(&self,with_paths:bool)->Result<String,u16>{
        self.site.sample().map(|s|s.encode(with_paths)).ok_or(CONFLICT)
    }

    async fn send_hint(self:&Arc<Self>,peers:&BTreeMap<u32,Peer>,id:u32,group:&str,mv:Move,verb:&str)->Result<(),u16>{
        let epoch=if verb=="move" {mv.epoch} else {0};
        let text=format!("shift/{id}/{group}/{}/{epoch}/{verb}",mv.index);
        if id==self.site.id() || self.installed() && self.control.get().is_some_and(|c|c.contains(id)) {
            self.manage(id,"live",&text).await?;
        } else {
            peers.get(&id).ok_or(CONFLICT)?.call("live",&text).await?;
        }
        Ok(())
    }

    pub(super) async fn balance(self:Arc<Self>) {
        let mut streak=None;
        let mut last=None::<(Instant,Move)>;
        loop {
            tokio::time::sleep(Duration::from_secs(4)).await;
            if !self.expandable() || self.site.spread.pending() {streak=None;continue}
            let Some(group)=self.site.state.lock().unwrap().mounted.as_ref().map(|m|m.plan.label.clone()) else {streak=None;continue};
            let peers:BTreeMap<_,_>={
                let a=self.access.lock().unwrap();
                a.links.iter().chain(&a.workers).map(|p|(p.id,p.clone())).collect()
            };
            let count=self.site.config.maps.len();
            let mut nodes=self.site.sample().into_iter().collect::<Vec<_>>();
            let mut jobs=tokio::task::JoinSet::new();
            for peer in peers.values().cloned() {
                jobs.spawn(async move {Sample::parse(peer.id,&peer.call("survey","2").await.ok()?,count)});
            }
            while let Some(result)=jobs.join_next().await {
                if let Ok(Some(s))=result {nodes.push(s)}
            }
            nodes.sort_by_key(|s|s.id);
            let status=|v:String|*self.balance.lock().unwrap()=v;
            if let Some((start,mv))=last {
                if start.elapsed()<Duration::from_secs(90) {
                    let new=nodes.iter().find(|n|n.loads[mv.index].epoch>mv.epoch);
                    let slot=self.site.config.maps[mv.index].archive.slot;
                    status(match new {
                        Some(n)=>format!("分线 {slot} 已在节点 {} 接管，冷却中",n.id),
                        None=>format!("分线 {slot} 等待确认新代次，请保持副本在线"),
                    });
                    continue;
                }
            }
            let Some((mv,before,after))=choose(&nodes) else {
                streak=None;
                status(if nodes.len()<2 {"等待至少两台健康宿主".into()}else if nodes.iter().any(|n|n.cost.is_none()) {"部分节点线路待确认，暂停向其自动分配".into()}else{"自动均衡中，保留在线玩家所在分线".into()});
                continue
            };
            let sampled=match streak {Some((prev,n)) if prev==mv=>n+1,_=>1};
            streak=Some((mv,sampled));
            let slot=self.site.config.maps[mv.index].archive.slot;
            status(format!("分线 {slot} · 节点 {} → {} · 源机估算压力 {:.1}% → {:.1}% · 观察 {sampled}/3",
                mv.from,mv.to,before as f64/100.0,after as f64/100.0));
            if sampled<3 {continue}
            streak=None;
            if self.send_hint(&peers,mv.to,&group,mv,"ready").await.is_err() {continue}
            let mut ok=true;
            for n in &nodes {
                if n.id!=mv.from && n.id!=mv.to && self.send_hint(&peers,n.id,&group,mv,"hold").await.is_err() {ok=false;break}
            }
            if ok && self.send_hint(&peers,mv.from,&group,mv,"move").await.is_ok() {
                last=Some((Instant::now(),mv));
                status(format!("分线 {slot} 正在确认存档与交接"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefer_healthier_path_and_check_admission_at_the_receiver() {
        let idle=Load{epoch:5,cpu:150,net:500,players:0};
        let node=|id,cost|Sample{id,cost,cpu:1500,net:4000,accepting:true,
            loads:if id==1 {vec![idle,idle]} else {vec![Load::default();2]}};
        let blocked=node(2,None);
        assert!(choose(&[node(1,Some(10)),node(2,None)]).is_none());
        assert!(blocked.encode(false).starts_with("1500/4000/0/"));
        assert!(Sample::parse(2,&blocked.encode(false),2).is_none());
        let held=Sample::parse(2,&blocked.encode(true),2).unwrap();
        assert!(!held.accepting && held.cost.is_none());
        let fast=node(3,Some(45));
        assert!(Sample::parse(3,&node(3,Some(2001)).encode(true),2).is_none());
        let best=choose(&[node(1,None),node(2,Some(230)),held,Sample::parse(3,&fast.encode(true),2).unwrap()]).unwrap();
        assert_eq!(best.0.to,3);
        assert!(choose(&[node(1,Some(1)),node(2,Some(1900))]).is_none());
    }

    #[test]
    fn no_occupied_channel_or_saturated_receiver_and_no_ping_pong(){
        let busy=Load{epoch:7,cpu:200,net:750,players:31};
        let idle=Load{epoch:5,cpu:200,net:750,players:0};
        let node=|id,loads|Sample{id,loads,cpu:1500,net:4000,accepting:true,cost:Some(0)};
        let mut a=node(1,vec![busy,idle]);
        a.accepting=false; // A pressured node can still shed idle work.
        let mut b=node(2,vec![Load::default();2]);
        b.accepting=false;
        assert!(choose(&[a,b]).is_none());
        let a=node(1,vec![busy,idle]);
        let b=node(2,vec![Load::default();2]);
        assert_eq!(choose(&[a,b]).unwrap().0.index,1);
        let a=node(1,vec![busy,busy]);
        let b=node(2,vec![Load::default();2]);
        assert!(choose(&[a,b]).is_none());
        let a=node(1,vec![busy,Load::default()]);
        let b=node(2,vec![Load::default(),idle]);
        assert!(choose(&[a,b]).is_none());
        let mut b=node(2,vec![Load::default();2]);
        b.net=800;
        assert!(choose(&[node(1,vec![busy,idle]),b]).is_none());
    }
}
