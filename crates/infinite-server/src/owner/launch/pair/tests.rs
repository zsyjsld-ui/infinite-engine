use super::*;
use crate::owner::launch::tests::Lab;

pub(super) struct Agent {
    pub(super) pair:Arc<Pairing>,
    task:tokio::task::JoinHandle<()>,
}
impl Agent {
    async fn new(lab:&Lab,id:u32)->Self {
        let (_,node)=lab.enroll(id,(id+1) as u8).await.unwrap();
        let (pair,listener)=Pairing::open(Arc::new(node),0).await.unwrap();
        let task=tokio::spawn(pair.clone().run(listener));
        Self {pair,task}
    }
    async fn code(&self)->String {
        self.pair.change("issue","").await.unwrap().split_once('\n').unwrap().1.into()
    }
}
impl Drop for Agent {fn drop(&mut self) {self.task.abort();}}

#[test]
fn cross_cloud_seed_has_no_authority_and_overlay_is_not_a_public_listener() {
    let release=format!("https://assets.example.org/launch\n{}\n5","a".repeat(64));
    let input=format!("2\n1\n{release}");
    let template=seed(&input).unwrap();
    assert!(template.contains("\nMESH_KEY = \"\"\n"));
    let parcel=template.lines().find(|l|l.starts_with("PARCEL = ")).unwrap().split('"').nth(1).unwrap();
    let spec=String::from_utf8(Base64UrlUnpadded::decode_vec(parcel).unwrap()).unwrap();
    assert!(spec.ends_with("\n2\nseed\n1\n5\n-"));
    assert!(!spec.contains("IEA1-"));
    for bad in [format!("4\n0\n{release}"),format!("{input}\nextra"),input.replace("https://","http://")] {
        assert_eq!(seed(&bad),Err(400));
    }
    let (_,addr)=endpoint("3@[fd7a:115c:a1e0::3]:8911").unwrap();
    assert!(bootstrap::overlay(addr));
    assert!(!bootstrap::overlay("[fd00::1]:8911".parse().unwrap()));
    for invalid in ["3@100.64.0.1:8911","3@203.0.113.1:8911","3@[2001:db8::3]:8911","3@[::]:8911"] {
        assert!(endpoint(invalid).is_err());
    }
}

#[tokio::test]
async fn expiring_cancelled_replaced_and_replayed_codes_do_not_authorize() {
    let lab=Lab::new();
    let host=Agent::new(&lab,1).await;
    let target=Agent::new(&lab,2).await;
    let old=target.code().await;
    let new=target.code().await;
    let control=&host.pair;
    assert_eq!(control.change("add",&old).await,Err(410));
    let generation=target.pair.access.lock().unwrap().code.as_ref().unwrap().generation;
    assert_eq!(target.pair.change("cancel","stale").await,Err(CONFLICT));
    target.pair.change("cancel",&generation.to_string()).await.unwrap();
    assert_eq!(control.change("add",&new).await,Err(410));
    let old=target.code().await;
    target.pair.access.lock().unwrap().code.as_mut().unwrap().expires=Instant::now();
    assert_eq!(control.change("add",&old).await,Err(410));
    assert!(!control.site.dir.join("pair-group").exists());
    let code=target.code().await;
    assert_eq!(control.change("add",&code.replace("IE1-2","IE1-4")).await,Err(422));
    assert!(!target.pair.info().contains(&code));
    control.change("add",&code).await.unwrap();
    assert!(control.site.config.edge.cluster_secret!=target.pair.site.config.edge.cluster_secret);
    assert!(control.site.authority()==target.pair.site.authority());
    assert_eq!(control.change("add",&code).await,Err(CONFLICT));
    control.change("forget","2").await.unwrap();
    assert_eq!(control.change("add",&code).await,Err(410));
}

#[tokio::test]
async fn concurrent_redemption_has_one_winner_and_revoke_survives_restart() {
    let lab=Lab::new();
    let a=Agent::new(&lab,1).await;
    let b=Agent::new(&lab,2).await;
    let target=Agent::new(&lab,3).await;
    let code=target.code().await;
    let (x,y)=tokio::join!(a.pair.change("add",&code),b.pair.change("add",&code));
    assert_ne!(x.is_ok(),y.is_ok());
    let (hub,other)=if x.is_ok(){(&a.pair,&b.pair)}else{(&b.pair,&a.pair)};
    let peer=hub.access.lock().unwrap().links[0].clone();
    assert!(peer.call("state","").await.unwrap().contains(r#""id":3"#));
    assert!(peer.call("log","").await.unwrap().contains(r#""event":"start""#));
    assert!(peer.call("incidents","").await.unwrap().contains("infinite-incident"));
    assert!(peer.call("issue","").await.is_err());
    assert!(!fs::read_to_string(hub.site.dir.join("pair-links")).unwrap().contains(&encode(&peer.key)));
    target.pair.change("revoke","").await.unwrap();
    assert!(peer.call("state","").await.is_err());
    drop(target);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let restored=Agent::new(&lab,3).await;
    assert!(peer.call("state","").await.is_err());
    let next=restored.code().await;
    assert_eq!(other.change("add",&next).await,Err(CONFLICT));
    hub.change("forget","3").await.unwrap();
    hub.change("add",&next).await.unwrap();
    assert!(peer.call("state","").await.is_err());
    let replacement=hub.access.lock().unwrap().links[0].clone();
    assert!(replacement.call("state","").await.is_ok());
}

#[tokio::test]
async fn independent_sites_pair_deploy_and_cannot_be_replaced_by_a_new_site() {
    let lab=Lab::new();
    let a=Agent::new(&lab,1).await;
    let b=Agent::new(&lab,2).await;
    let c=Agent::new(&lab,3).await;
    for agent in [&b,&c] {a.pair.change("add",&agent.code().await).await.unwrap();}
    let mut nodes=vec![a.pair.node.clone()];
    nodes.extend(a.pair.nodes().into_iter().map(Arc::new));
    let mut parts=Vec::new();
    for (index,item) in [&a,&b,&c].into_iter().enumerate() {
        let saved=item.pair.local().saved.lock().await;
        parts.push(format!("{index}/{}",saved.revision));
    }
    let selection=parts.join(",");
    deploy(&nodes,&selection,true).await.unwrap();
    assert!(!a.pair.site.dir.join("plan").exists());
    deploy(&nodes,&selection,false).await.unwrap();
    a.pair.change("forget","3").await.unwrap();
    let other=Lab::new();
    let fourth=Agent::new(&other,3).await;
    assert_eq!(a.pair.change("add",&fourth.code().await).await,Err(CONFLICT));
    assert!(fourth.pair.site.binding.get().is_none());
    a.pair.change("add",&c.code().await).await.unwrap();
}

#[test]
fn invitations_reject_public_or_ambiguous_addresses() {
    for input in ["0@127.0.0.1:1","3@127.0.0.1:0","2@0.0.0.0:127","1@host:8080",
        "1@192.0.2.1:81","1@[::]:11","3@169.254.1.1:9"] {
        assert!(endpoint(input).is_err())
    }
    assert!(endpoint("2@10.0.0.2:8911").is_ok());
    assert!(endpoint("2@[fd00::2]:8911").is_ok());
}

pub(super) async fn deployed(lab:&Lab)->[Agent;3] {
    let a=Agent::new(lab,3).await;
    let b=Agent::new(lab,1).await;
    let c=Agent::new(lab,2).await;
    let hub=&a.pair;
    assert_eq!(hub.change("enable","").await,Err(CONFLICT));
    for agent in [&b,&c] {hub.change("add",&agent.code().await).await.unwrap();}
    let mut nodes=vec![hub.node.clone()];
    nodes.extend(hub.nodes().into_iter().map(Arc::new));
    let mut selection=Vec::new();
    for (i,p) in [hub,&b.pair,&c.pair].into_iter().enumerate() {
        selection.push(format!("{i}/{}",p.local().saved.lock().await.revision));
    }
    deploy(&nodes,&selection.join(","),false).await.unwrap();
    [a,b,c]
}

pub(super) async fn await_primary(members:&[&Agent],ids:&[u32])->u32 {
    tokio::time::timeout(Duration::from_secs(16),async {
        loop {
            for id in ids {
                if members.iter().all(|p|p.pair.info().contains(&format!(r#""primary":{id}}}"#))) {
                    return *id
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }).await.unwrap()
}

#[tokio::test]
async fn management_listener_loss_elects_a_survivor_and_one_site_cannot_write() {
    let lab=Lab::new();
    let [a,b,c]=deployed(&lab).await;
    for site in [&b,&c] {site.pair.change("permit","").await.unwrap();}
    a.pair.change("enable","").await.unwrap();
    await_primary(&[&a,&b,&c],&[3]).await;
    // Leave the game supervisors and the entire replica group running.
    a.task.abort();
    let next=await_primary(&[&b,&c],&[1,2]).await;
    let (leader,member)=if next==1 {(&b,&c)} else {(&c,&b)};
    let command=|v|format!("{v}\n{}",crate::DeploymentProfile::new(1,2000,None,7200).unwrap());
    let v=leader.pair.local().saved.lock().await.revision;
    assert!(member.pair.manage(next,"save",&command(v)).await.is_ok());
    member.task.abort();
    assert_eq!(leader.pair.manage(next,"save",&command(v.wrapping_add(1))).await,Err(503));
    assert_eq!(leader.pair.local().saved.lock().await.revision,v.wrapping_add(1));
    assert!(leader.pair.local().snapshot().is_ok());
}

#[tokio::test]
async fn managed_group_requires_consent_routes_changes_and_fences_old_links() {
    let lab=Lab::new();
    let [a,b,c]=deployed(&lab).await;
    let hub=&a.pair;
    b.pair.change("permit","").await.unwrap();
    assert_eq!(hub.change("enable","").await,Err(423));
    assert!(!hub.installed() && !b.pair.installed());
    c.pair.change("permit","").await.unwrap();
    let old=hub.access.lock().unwrap().links[0].clone();
    hub.change("enable","").await.unwrap();
    hub.change("enable","").await.unwrap();
    assert_eq!(hub.change("forget","1").await,Err(400));
    assert_eq!(b.pair.nodes().len(),2);
    let data=|v|format!("{v}\n{}",crate::DeploymentProfile::new(1,2000,None,7200).unwrap());
    let v=b.pair.local().saved.lock().await.revision;
    let body=data(v);
    assert_eq!(old.call("save",&body).await,Err(503));
    assert!(b.pair.control_request(3,"issue","").await.is_err());
    assert!(b.pair.control_request(1,"state","").await.is_err());
    assert_eq!(b.pair.control_request(2,"vote","3/12").await.unwrap(),"no");
    await_primary(&[&a,&b,&c],&[3]).await;
    assert!(c.pair.manage(1,"save",&body).await.is_ok());
    assert_eq!(hub.manage(1,"save",&body).await,Err(CONFLICT));
    assert_eq!(b.pair.local().saved.lock().await.revision,v.wrapping_add(1));
    c.pair.change("withdraw","").await.unwrap();
    assert!(c.pair.manage(3,"state","").await.is_err());
    assert!(hub.manage(2,"state","").await.is_err());
    b.pair.change("revoke","").await.unwrap();
    assert!(b.pair.change("permit","").await.is_err());
    let command=data(hub.local().saved.lock().await.revision);
    assert_eq!(hub.manage(3,"save",&command).await,Err(503));
    hub.change("add",&b.code().await).await.unwrap();
    assert!(b.pair.nodes().is_empty());
    b.pair.change("permit","").await.unwrap();
    assert_eq!(b.pair.nodes().len(),2);
}

pub(super) async fn portal_code(site:&Agent)->String {
    site.pair.change("portal-issue","").await.unwrap().split_once('\n').unwrap().1.into()
}

#[tokio::test]
async fn portal_code_rotation_storage_revocation_and_fixed_targets() {
    let lab=Lab::new();
    let [a,b,c]=deployed(&lab).await;
    assert!(a.pair.change("portal-issue","").await.is_err());
    for site in [&b,&c] {site.pair.change("permit","").await.unwrap();}
    a.pair.change("enable","").await.unwrap();
    await_primary(&[&a,&b,&c],&[3]).await;
    assert!(b.pair.change("portal-issue","").await.is_err());
    let dir=a.pair.site.dir.join("operator");
    let key=Key::generate().unwrap();
    let portal=Portal::open(dir.clone(),&key).unwrap();
    assert_eq!(portal.names(),"[]");
    let cancelled=a.pair.change("portal-issue","").await.unwrap();
    let (generation,old)=cancelled.split_once('\n').unwrap();
    a.pair.change("portal-cancel",generation).await.unwrap();
    assert!(portal.join(old).await.is_err());
    let replaced=portal_code(&a).await;
    let code=portal_code(&a).await;
    assert!(portal.join(&replaced).await.is_err());
    assert!(portal.join(&code.replace("IEP1-3@","IEP1-2@")).await.is_err());
    assert!(portal.join(&code).await.is_ok());
    assert!(portal.join(&code).await.is_err());
    assert!(!portal.info().await.contains(&code));
    assert!(Portal::open(dir.clone(),&Key::generate().unwrap()).is_err());
    let reopened=Portal::open(dir,&key).unwrap();
    for (index,agent) in [&b,&c,&a].into_iter().enumerate() {
        let snapshot=reopened.request(index,"state","").await.unwrap();
        assert!(snapshot.contains(&format!(r#""id":{},"world""#,agent.pair.site.id())));
        let secret=agent.pair.grant_key(4).unwrap();
        assert!(!snapshot.contains(&encode(&secret)));
        assert!(!fs::read_to_string(agent.pair.site.dir.join("pair-portal")).unwrap().contains(&encode(&secret)));
        for action in ["portal-issue","portal-install","deploy","vote","apply","portal-relay"] {
            assert_eq!(agent.pair.portal_request(secret,action,"").await,Err(403));
        }
    }
    let cmd=format!("{}\n{}",b.pair.local().saved.lock().await.revision,crate::DeploymentProfile::new(1,2000,None,7200).unwrap());
    assert!(reopened.request(0,"save",&cmd).await.is_ok());
    assert_eq!(reopened.request(0,"save",&cmd).await,Err(409));
    let old_key=a.pair.grant_key(4).unwrap();
    portal.join(&portal_code(&a).await).await.unwrap();
    assert!(a.pair.portal_request(old_key,"status","").await.is_err());
    assert!(reopened.request(0,"state","").await.is_err());
    assert!(portal.request(0,"state","").await.is_ok());
    a.pair.change("portal-revoke","").await.unwrap();
    assert!(portal.request(0,"state","").await.is_err());
    for site in [&a,&b,&c] {assert!(site.pair.grant_key(4).is_err())}
}

fn operation(agent:&Agent,verb:&str)->String {
    let site=&agent.pair.site;
    let state=site.state.lock().unwrap();
    let m=state.mounted.as_ref().unwrap();
    format!("host/{}/{}/{}/{verb}",site.id(),state.revision,m.epoch())
}

async fn wait_for(check:impl Fn()->bool) {
    tokio::time::timeout(Duration::from_secs(30),async {
        while !check() {tokio::time::sleep(Duration::from_millis(40)).await;}
    }).await.unwrap()
}

async fn participate(agent:&Agent,verb:&str) {
    let name=operation(agent,verb);
    agent.pair.local().handle("live",&name).await.unwrap();
    assert_eq!(agent.pair.local().handle("live",&name).await,Err(409));
    if matches!(verb,"leave"|"join") {
        let phase=if verb=="leave" {"parked"} else {"running"};
        wait_for(||agent.pair.site.status().contains(&format!(r#""phase":"{phase}""#))).await;
    }
}

#[tokio::test]
async fn add_fourth_game_host_drain_elect_return_and_remove_without_changing_voters() {
    let lab=Lab::new();
    let agents=deployed(&lab).await;
    let a=&agents[0].pair;
    let fourth=Agent::new(&lab,4).await;
    let active=|p:&Agent|Launch(p.pair.site.clone()).active();
    wait_for(||agents.iter().any(|p|active(p).is_some())).await;
    let primary=agents.iter().find(|p|active(p).is_some()).unwrap();
    let initial=active(primary).unwrap();
    let code=fourth.pair.change("issue-host","").await.unwrap();
    let code=code.split_once('\n').unwrap().1;
    assert_eq!(a.change("add",code).await,Err(400));
    a.change("extend",code).await.unwrap();
    assert!(a.change("extend",code).await.is_err());
    wait_for(||fourth.pair.site.status().contains(r#""phase":"running""#)).await;
    assert_eq!(a.nodes().len(),3);
    let peer=a.access.lock().unwrap().workers[0].clone();
    assert!(peer.call("state","").await.unwrap().contains(r#""extra":true"#));
    assert!(fourth.pair.site.binding.get().is_none());
    assert!(!fourth.pair.site.dir.join("voter-0").exists());
    assert!(fourth.pair.change("permit","").await.is_err());
    assert_eq!(active(primary).unwrap().epoch(),initial.epoch());
    let remove=||format!("4/{}",fourth.pair.site.state.lock().unwrap().revision);
    assert!(a.change("unlink",&remove()).await.is_err());
    let local=primary.pair.local();
    assert_eq!(local.handle("live",&operation(primary,"leave")).await,Err(409));
    assert_eq!(local.checked("live",&operation(primary,"maintain"),||false).await,Err(503));
    participate(primary,"maintain").await;
    assert!(initial.maintenance());
    assert!(initial.grant(Admission {account:8,slot:1}).await.is_err());
    participate(primary,"cancel").await;
    assert!(!initial.maintenance());
    for p in &agents {
        if p.pair.site.id()!=primary.pair.site.id() {participate(p,"leave").await;}
    }
    participate(primary,"maintain").await;
    participate(primary,"leave").await;
    wait_for(||active(&fourth).is_some()).await;
    let next=active(&fourth).unwrap();
    assert!(next.epoch()>initial.epoch());
    next.checkpoint().await.unwrap();
    assert_eq!(a.site.group().unwrap().inspect().await.iter().flatten().count(),3);
    participate(primary,"join").await;
    for verb in ["maintain","leave"] {
        peer.call("live",&operation(&fourth,verb)).await.unwrap();
    }
    wait_for(||active(primary).is_some()).await;
    assert!(active(primary).unwrap().epoch()>next.epoch());
    wait_for(||fourth.pair.site.status().contains(r#""phase":"parked""#)).await;
    drop(fourth);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let fourth=Agent::new(&lab,4).await;
    assert!(fourth.pair.site.status().contains(r#""phase":"parked""#));
    assert!(active(&fourth).is_none());
    let rev=fourth.pair.site.state.lock().unwrap().revision;
    a.change("unlink",&format!("4/{rev}")).await.unwrap();
    assert!(peer.call("state","").await.is_err());
    assert_eq!(a.nodes().len(),2);
    assert_eq!(a.site.group().unwrap().inspect().await.iter().flatten().count(),3);
}

#[tokio::test]
async fn host_invitations_are_isolated_and_require_a_running_three_replica_group() {
    let lab=Lab::new();
    let a=Agent::new(&lab,1).await;
    let b=Agent::new(&lab,2).await;
    let code=b.pair.change("issue-host","").await.unwrap();
    let code=code.split_once('\n').unwrap().1;
    assert_eq!(a.pair.change("extend",code).await,Err(409));
    assert!(a.pair.change("add",&code.replace("IEH1-","IE1-")).await.is_err());
    assert!(b.pair.site.binding.get().is_none());
}

#[tokio::test]
async fn managed_group_can_park_restart_and_verify_removal_without_giving_a_worker_a_vote() {
    let lab=Lab::new();
    let [hub,b,c]=deployed(&lab).await;
    for p in [&b,&c] {p.pair.change("permit","").await.unwrap();}
    hub.pair.change("enable","").await.unwrap();
    await_primary(&[&hub,&b,&c],&[3]).await;
    wait_for(||[&hub,&b,&c].iter().any(|p|Launch(p.pair.site.clone()).active().is_some())).await;
    let worker=Agent::new(&lab,7).await;
    let issued=worker.pair.change("issue-host","").await.unwrap();
    hub.pair.change("extend",issued.split_once('\n').unwrap().1).await.unwrap();
    wait_for(||worker.pair.site.status().contains(r#""phase":"running""#)).await;
    assert!(hub.pair.change("unlink","7/receipt").await.is_err());
    let revision=worker.pair.site.state.lock().unwrap().revision;
    assert_eq!(worker.pair.change("detach",&revision.to_string()).await,Err(409));
    assert_eq!(b.pair.nodes().len(),2);
    assert_eq!(hub.pair.nodes().len(),3);
    assert!(!worker.pair.installed());
    participate(&worker,"leave").await;
    let backup=[&b,&c].into_iter().find(|p|Launch(p.pair.site.clone()).active().is_none()).unwrap();
    let id=backup.pair.site.id();
    hub.pair.manage(id,"live",&operation(backup,"leave")).await.unwrap();
    wait_for(||backup.pair.site.status().contains(r#""phase":"parked""#)).await;
    hub.pair.manage(id,"live",&operation(backup,"join")).await.unwrap();
    wait_for(||backup.pair.site.status().contains(r#""phase":"running""#)).await;
    let revision=worker.pair.site.state.lock().unwrap().revision;
    worker.pair.change("detach",&revision.to_string()).await.unwrap();
    assert!(worker.pair.site.status().contains(r#""phase":"detached""#));
    drop(worker);
    tokio::time::sleep(Duration::from_millis(350)).await;
    let worker=Agent::new(&lab,7).await;
    assert!(worker.pair.site.fresh());
    assert!(worker.pair.credential(0).is_err());
    hub.pair.change("unlink","7/receipt").await.unwrap();
    assert_eq!(hub.pair.nodes().len(),2);
    assert_eq!(hub.pair.site.group().unwrap().inspect().await.iter().flatten().count(),3);
}

async fn partitioned(lab:&Lab,id:u32)->Agent {
    let (_,node)=lab.with_partitions(id,(id+1) as u8,true).await.unwrap();
    let (pair,listener)=Pairing::open(Arc::new(node),0).await.unwrap();
    let task=tokio::spawn(pair.clone().run(listener));
    Agent{pair,task}
}

#[tokio::test]
async fn bootstrap_and_spread_one_partition_with_fresh_quorum_and_preserve_other_writers() {
    let lab=Lab::new();
    let agents=[partitioned(&lab,1).await,partitioned(&lab,2).await,partitioned(&lab,3).await];
    let hub=&agents[0].pair;
    for a in &agents[1..] {hub.change("add",&a.code().await).await.unwrap();}
    let mut nodes=vec![hub.node.clone()];
    nodes.extend(hub.nodes().into_iter().map(Arc::new));
    let mut selection=Vec::new();
    for (i,p) in agents.iter().enumerate() {
        selection.push(format!("{i}/{}",p.pair.local().saved.lock().await.revision));
    }
    deploy(&nodes,&selection.join(","),false).await.unwrap();
    let inspect=|a:&Agent|Launch(a.pair.site.clone()).active_worlds();
    wait_for(||agents.iter().map(|p|inspect(p).len()).sum::<usize>()==4).await;
    let original=agents.iter().flat_map(inspect).collect::<Vec<_>>();
    let input=format!("https://assets.example.org/assets/launch\n{}\n5","a".repeat(64));
    assert!(hub.change("provision",&input.replace("https","http")).await.is_err());
    let script=hub.change("provision",&input).await.unwrap();
    assert!(script.starts_with("#!/usr/bin/python3"));
    let parcel=script.lines().find(|l|l.starts_with("PARCEL = ")).unwrap().split('"').nth(1).unwrap();
    let spec=String::from_utf8(Base64UrlUnpadded::decode_vec(parcel).unwrap()).unwrap();
    let ticket=spec.lines().last().unwrap();
    assert!(!hub.info().contains(ticket));
    let worker=partitioned(&lab,4).await;
    worker.pair.enroll_from(ticket).await.unwrap();
    assert!(hub.provision_key().is_err());
    let next=partitioned(&lab,5).await;
    assert!(next.pair.enroll_from(ticket).await.is_err());
    wait_for(||inspect(&worker).len()==1).await;
    let moved=inspect(&worker).pop().unwrap();
    let slot=moved.archives()[0].slot;
    assert!(moved.grant(Admission {account:42,slot}).await.is_ok());
    for w in original {
        if w.archives()[0].slot==slot {
            assert!(moved.epoch()>w.epoch());
            assert!(w.checkpoint().await.is_err());
        } else {w.checkpoint().await.unwrap();}
    }
    assert_eq!(agents.iter().map(|p|inspect(p).len()).sum::<usize>(),3);
    participate(&worker,"maintain").await;
    participate(&worker,"leave").await;
    wait_for(||agents.iter().map(|p|inspect(p).len()).sum::<usize>()==4).await;
    assert!(agents.iter().flat_map(inspect).any(|w|w.archives()[0].slot==slot && w.epoch()>moved.epoch()));
}

#[tokio::test]
async fn starter_expands_without_new_history_and_retains_the_old_voters() {
    let lab=Lab::new();
    let first=partitioned(&lab,1).await;
    let hub=&first.pair;
    let v=hub.local().saved.lock().await.revision;
    deploy(&[hub.node.clone()],&format!("0/{v}"),false).await.unwrap();
    let worlds=|a:&Agent|Launch(a.pair.site.clone()).active_worlds();
    wait_for(||worlds(&first).len()==4).await;
    assert!(hub.expandable() && !hub.installed());
    let original=worlds(&first);
    for w in &original {w.checkpoint().await.unwrap();}
    let worker=partitioned(&lab,2).await;
    let pass=worker.pair.change("issue-host","").await.unwrap();
    let code=pass.split_once('\n').unwrap().1;
    hub.change("extend",code).await.unwrap();
    assert!(hub.change("extend",code).await.is_err());
    wait_for(||!worlds(&worker).is_empty()).await;
    let after=worlds(&worker).pop().unwrap();
    let slot=after.archives()[0].slot;
    let old=original.iter().find(|w|w.archives()[0].slot==slot).unwrap();
    assert!(after.epoch()>old.epoch() && old.checkpoint().await.is_err());
    assert!(after.grant(Admission{account:52,slot}).await.is_ok());
    assert_eq!(worlds(&first).len()+worlds(&worker).len(),4);
    assert_eq!(worker.pair.site.state.lock().unwrap().mounted.as_ref().unwrap()._voters.len(),0);
    let state=hub.site.state.lock().unwrap();
    let m=state.mounted.as_ref().unwrap();
    assert_eq!(m._voters.len(),12);
    assert_eq!(m.plan.ids,[1]);
    assert_eq!(m.groups.len(),4);
}

// Linux routes the entire 127/8 range locally. Distinct loopback addresses
// exercise the same admission checks and signed transfers as the overlay.
#[cfg(target_os="linux")]
#[tokio::test]
async fn starter_moves_one_vote_per_host_and_keeps_all_four_histories() {
    let lab=Lab::new();
    let first=partitioned(&lab,1).await;
    let hub=&first.pair;
    let rev=hub.local().saved.lock().await.revision;
    deploy(&[hub.node.clone()],&format!("0/{rev}"),false).await.unwrap();
    wait_for(||Launch(hub.site.clone()).active_worlds().len()==4).await;
    let lanes=|a:&Agent|a.pair.site.state.lock().unwrap().mounted.as_ref().unwrap().groups.clone();
    let initial=lanes(&first);
    let mut agents=Vec::new();
    for id in 2..=3 {
        let addr=format!("127.0.0.{id}:0").parse().unwrap();
        let (_,node)=lab.with_voter(id,id as u8+1,true,addr).await.unwrap();
        let (pair,listener)=Pairing::open(Arc::new(node),0).await.unwrap();
        let task=tokio::spawn(pair.clone().run(listener));
        let pass=pair.change("issue-host","").await.unwrap();
        hub.change("extend",pass.split_once('\n').unwrap().1).await.unwrap();
        agents.push(Agent{pair,task});
    }
    tokio::time::timeout(Duration::from_secs(120),async {
        while !hub.site.spread.moved(2) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    assert_eq!(hub.change("unlink","2/receipt").await,Err(CONFLICT));
    for (index,a) in std::iter::once(&first).chain(&agents).enumerate(){
        let s=&a.pair.site;
        assert!(s.spread.moved(2) && !s.spread.pending());
        {
            let state=s.state.lock().unwrap();
            let voters=&state.mounted.as_ref().unwrap()._voters;
            assert_eq!(voters.len(),4);
            assert!(voters.iter().all(|v|v.index==index));
        }
        for (g,original) in lanes(a).iter().zip(&initial){
            assert_eq!(g.history_id(),original.history_id());
            assert!(g.relocated(1) && g.relocated(2));
            assert!(g.inspect().await.iter().all(Option::is_some));
        }
    }
}
