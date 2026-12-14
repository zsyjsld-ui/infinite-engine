use super::*;

async fn aligned(groups:&[Group])->bool {
    let mut jobs=JoinSet::new();
    for g in groups.iter().cloned(){jobs.spawn(async move {
        let votes=g.inspect().await;
        votes[0].is_some_and(|s|s.accepted>0 && s.accepted==s.promise) &&
            votes[0]==votes[1] && votes[0]==votes[2]
    });}
    while let Some(reply)=jobs.join_next().await {
        if !matches!(reply,Ok(true)){return false}
    }
    true
}

async fn send(p:&Peer,op:&str,index:usize,r:&Record)->ResultCode<()>{
    if p.call("storage",&format!("{op}/{index}/{}",r.text())).await?=="ok" {Ok(())} else {Err(503)}
}

impl Pairing {
    async fn choose_storage(&self,workers:&[Peer],label:&str)->ResultCode<Record>{
        if !self.site.storage_ready(){return Err(503)}
        let mut hosts=vec![self.site.address.ip()];
        let mut seats=Vec::new();
        // A worker must support the new protocol and its advertised storage
        // ports must belong to the same authenticated pairing interface.
        for p in workers {
            let row=p.call("storage",&format!("info/{label}")).await?;
            let t=Target::parse(&row).map_err(|_|422u16)?;
            if t.id!=p.id || t.address.ip()!=p.addr.ip(){return Err(CONFLICT)}
            if !hosts.contains(&p.addr.ip()) && seats.len()<2 {
                hosts.push(p.addr.ip());
                seats.push(t);
            }
        }
        Ok(Record{label:label.into(),targets:seats.try_into().map_err(|_|CONFLICT)?,done:0})
    }

    async fn advance(&self,peers:&[Peer],mut r:Record)->ResultCode<()> {
        let s=&self.site;
        let groups=s.checked(&r)?;
        let index=r.done+1;
        let target=peers.iter().find(|p|r.seat(p.id)==Some(index)).ok_or(CONFLICT)?;
        let status=|text|*s.spread.status.lock().unwrap()=text;
        let interrupted=groups.iter().any(|g|g.seal_state(index).is_some());
        if !interrupted {
            status("正在预复制，原副本继续投票");
            send(target,"warm",index,&r).await?;
            status("核对分线及各机到新副本端口的连通性");
            probe(&r,index,groups.len()).await?;
            for peer in peers {
                if peer.id!=target.id {send(peer,"probe",index,&r).await?;}
            }
            if !s.storage_ready() || !aligned(&groups).await {return Err(503)}
        }
        // Once any seal is durable, only resume this exact move. The next
        // seat cannot start until every connection uses the first route
        // and all lanes have caught up to the same accepted prefix.
        status("等待原副本封存及新机校验");
        let copy=groups.clone();
        let record=r.clone();
        tokio::task::spawn_blocking(move || {
            for (lane,g) in copy.iter().enumerate(){g.seal(index,record.tag(index,lane))?;}
            Ok::<_,crate::quorum::Error>(())
        }).await.map_err(|_|500u16)?.map_err(|_|503u16)?;
        send(target,"take",index,&r).await?;
        status("新副本已启动，正在逐台确认路由");
        for peer in peers {
            if peer.id!=target.id {send(peer,"route",index,&r).await?;}
        }
        r.done=index;
        s.spread.save(s,&r)?;
        r.apply(&groups)?;
        {
            let mut state=s.state.lock().unwrap();
            let m=state.mounted.as_mut().ok_or(CONFLICT)?;
            m._voters.retain(|v|v.index!=index);
        }
        status("等待三份副本追平");
        Ok(())
    }

    pub(in crate::owner::launch::pair) async fn distribute_votes(self:Arc<Self>){
        let s=&self.site;
        let mut stable=0;
        let mut last=String::new();
        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;
            if !self.expandable(){continue}
            let label={
                let state=s.state.lock().unwrap();
                let Some(m)=state.mounted.as_ref().filter(|m|m.plan.starter() && !m.extra()) else {continue};
                m.plan.label.clone()
            };
            let Some(_edit)=self.edit.clone().try_lock_owned().ok() else {continue};
            let workers=self.access.lock().unwrap().workers.clone();
            if workers.len()<2 {continue}
            let status=|text|*s.spread.status.lock().unwrap()=text;
            let record=match s.spread.record() {
                Some(r) if r.done==2=>{
                    if let Ok(groups)=s.checked(&r) {
                        if aligned(&groups).await {status("三机副本已核对");return}
                    }
                    status("等待三机副本追平");
                    continue
                }
                Some(r)=>r,
                None=>{
                    let Ok(r)=self.choose_storage(&workers,&label).await else {
                        stable=0;
                        status("等待三个不同组网地址、健康线路和兼容节点");
                        continue
                    };
                    if last!=r.text(){last=r.text();stable=0}
                    stable+=1;
                    status("检查三机迁移条件");
                    if stable<3 {continue}
                    let Ok(groups)=s.checked(&r) else {continue};
                    if !aligned(&groups).await || s.spread.save(s,&r).is_err(){continue}
                    r
                }
            };
            let Ok(_changes)=s.changes.clone().try_lock_owned() else {continue};
            let _=self.advance(&workers,record).await;
        }
    }
}
