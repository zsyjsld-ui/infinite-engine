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
