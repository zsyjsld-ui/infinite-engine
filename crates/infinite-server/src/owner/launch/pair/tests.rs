use super::*;
use crate::owner::launch::tests::Lab;

struct Agent {
    pair:Arc<Pairing>,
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
