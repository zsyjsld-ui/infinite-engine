use super::*;
use crate::critical_store::{Operation,Transaction,Update,RecordKey,Confirmation};
use std::{fs,path::PathBuf,time::Instant};
use tokio::time::sleep;

const LIMIT: Duration=Duration::from_secs(20);
const KEY:RecordKey=RecordKey { table:2,id:41 };

pub(super) struct Lab {
    pub(super) dir:PathBuf,
    pub(super) group:Group,
    voters:Vec<Option<Replica>>,
}

impl Lab {
    pub(super) async fn new(layout:Layout) -> Self {
        let dir=std::env::temp_dir().join(format!("quorum-{:016x}",getrandom::u64().unwrap()));
        fs::create_dir(&dir).unwrap();
        let mut listeners=Vec::new();
        for _ in 0..3 { listeners.push(TcpListener::bind("127.0.0.1:0").await.unwrap()); }
        let members=std::array::from_fn(|i|Member { address:listeners[i].local_addr().unwrap(),key:[1+i as u8;32] });
        let group=Group::new([5;16],layout,members).unwrap();
        let voters=listeners.into_iter().enumerate().map(|(i,l)| {
            Some(group.create_replica(i,dir.join(i.to_string()),l).unwrap())
        }).collect();
        Self { dir,group,voters }
    }

    pub(super) async fn down(&mut self,i:usize) { self.voters[i].take().unwrap().shutdown().await; }
    pub(super) async fn up(&mut self,i:usize) {
        let listener=TcpListener::bind(self.group.members[i].address).await.unwrap();
        self.voters[i]=Some(self.group.open_replica(i,self.dir.join(i.to_string()),listener).await.unwrap());
    }
    pub(super) async fn stop(&mut self) {
        for i in 0..3 { if self.voters[i].is_some() { self.down(i).await; } }
    }
}
impl Drop for Lab { fn drop(&mut self) { let _=fs::remove_dir_all(&self.dir); } }

fn change(n:u64)->Transaction {
    Transaction::new(Operation { stream:44,sequence:n },vec![
        Update { key:KEY,expected_revision:n-1,value:Some(n.to_le_bytes().into()) }
    ],Arc::from([n as u8])).unwrap()
}

async fn inspect(group:&Group,index:usize)->State {
    let init=JournalMark::initial(group.history).unwrap();
    call(group,index,&Request::new(STATUS,0,init)).await.unwrap().state
}

#[tokio::test]
async fn losing_majority_stops_reads_and_writes_even_on_existing_handles() {
    let mut lab=Lab::new(Layout::Critical).await;
    let mut host=lab.group.critical().unwrap();
    let active=host.wait_active(LIMIT).await.unwrap();
    active.client.commit(change(1)).await.unwrap();
    lab.down(1).await;
    lab.down(2).await;
    assert!(active.client.read(KEY).await.is_err());
    assert!(active.client.commit(change(2)).await.is_err());
    assert!(host.active().is_none());
    assert_eq!(inspect(&lab.group,0).await.mark.sequence,1);
    host.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
async fn stale_replica_catches_up_and_wrong_key_or_swapped_disk_is_rejected() {
    let mut lab=Lab::new(Layout::Critical).await;
    let mut host=lab.group.critical().unwrap();
    let active=host.wait_active(LIMIT).await.unwrap();
    timeout(LIMIT,async {
        while inspect(&lab.group,2).await.accepted!=active.term { sleep(Duration::from_millis(100)).await; }
    }).await.unwrap();
    lab.down(2).await;
    for n in 1..=8 { active.client.commit(change(n)).await.unwrap(); }
    let wrong=lab.group.identity(1).unwrap();
    assert!(Voter::open(lab.dir.join("2"),wrong).is_err());
    let mut bad=lab.group.clone();
    bad.members[0].key=[99;32];
    assert!(call(&bad,0,&Request::new(STATUS,0,JournalMark::initial(bad.history).unwrap())).await.is_err());
    lab.up(2).await;
    timeout(LIMIT,async {
        while inspect(&lab.group,2).await.mark.sequence!=8 { sleep(Duration::from_millis(100)).await; }
    }).await.unwrap();
    assert_eq!(inspect(&lab.group,0).await,inspect(&lab.group,2).await);
    lab.down(2).await;
    // The old disk was only eight frames behind. Verify it replayed
    // deltas instead of replacing its entire checkpoint.
    let disk=infinite_store::recover(lab.dir.join("2"),Default::default()).unwrap();
    assert!(disk.replayed>=8);
    lab.up(2).await;
    lab.down(0).await;
    assert_eq!(active.client.read(KEY).await.unwrap().revision,8);
    active.client.commit(change(9)).await.unwrap();
    host.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
async fn takeover_preserves_confirmed_prefix_and_fences_a_resumed_writer() {
    let mut lab=Lab::new(Layout::Critical).await;
    let mirror=lab.group.acquire().await.unwrap();
    let old=mirror.term;
    let base=mirror.mark;
    let mut host=lab.group.critical().unwrap();
    // Simulate a paused leader by keeping it alive without its periodic worker.
    let mut log=CriticalJournal::from_backend(mirror,b"").unwrap();
    tokio::task::spawn_blocking(move || { log.commit(&change(1)).unwrap(); }).await.unwrap();
    let head=inspect(&lab.group,1).await.mark;
    assert_eq!(head.sequence,1);
    assert_eq!(base.sequence,0);
    lab.down(0).await;
    let start=Instant::now();
    let active=host.wait_active(LIMIT).await.unwrap();
    assert!(active.term>old);
    assert!(matches!(active.client.commit(change(1)).await,Ok(Confirmation::Replayed(_))));
    active.client.commit(change(2)).await.unwrap();
    for kind in [PULSE,APPEND,INSTALL,HOLD] {
        let stale=Request::new(kind,old,head);
        for i in [1,2] { assert_eq!(call(&lab.group,i,&stale).await.unwrap().code,0); }
    }
    eprintln!("takeover in {:?}, preserved version 1, replay deduplicated, new version 2",start.elapsed());
    host.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
async fn players_rebuild_in_a_fresh_directory_without_source_cache() {
    use crate::{OfflineArchive,WorldShardSpec,battle_application::NoApplication,world_worker_pool::BattleWorldShard};
    use infinite_core::{CollisionMap,GridPosition};
    use infinite_cluster::{ChannelId,MapId};
    use infinite_runtime::ControlToken;
    use infinite_protocol::asset::MapAsset;
    let mut lab=Lab::new(Layout::Players).await;
    let spec=ArchiveSpec { slot:3,map:MapId(7),channel:ChannelId::PRIMARY,hash:[44;32] };
    let make=|archive| {
        let n=|i|std::num::NonZeroU32::new(i).unwrap();
        let map=MapAsset { map:CollisionMap::new(GridPosition::default(),n(16),n(16),n(256)).unwrap(),hash:spec.hash };
        let mut shard=BattleWorldShard::from_spec(1,"rebuild",WorldShardSpec::new(map),Box::new(NoApplication)).unwrap();
        shard.enable_offline_archive(archive).unwrap();
        shard
    };
    let mut primary=lab.group.archives(lab.dir.clone(),vec![spec]).unwrap();
    let session=primary.wait_active(LIMIT).await.unwrap();
    let mut shard=make(session.client.take(3).unwrap());
    assert!(session.client.take(3).is_none());
    let pos=GridPosition { x:1536,y:2048 };
    let token=ControlToken { id:42,epoch:77 };
    shard.attach_default_player(42,token,None,tokio::sync::mpsc::channel(2).0).unwrap();
    shard.runtime_mut().relocate(token,pos).unwrap();
    shard.runtime_mut().apply_trusted_damage(token,7).unwrap();
    shard.detach_player_with_grace(42,Some(Duration::ZERO)).unwrap();
    tokio::task::spawn_blocking(move || shard.flush_offline_archive().unwrap()).await.unwrap();
    primary.shutdown().await;
    let cache=lab.dir.join(format!("{:032x}-3",session.term));
    assert!(OfflineArchive::open(cache,[5;16],spec.map,spec.channel,spec.hash).is_err());
    lab.down(0).await;
    let root=lab.dir.join("standby");
    fs::create_dir(&root).unwrap();
    let mut backup=lab.group.archives(root,vec![spec]).unwrap();
    let restored=backup.wait_active(LIMIT).await.unwrap();
    let stats=restored.client.recovery_stats();
    assert_eq!((stats.shared_roles,stats.disk_roles,stats.pinned_roles),(1,0,1));
    assert!(stats.charged_bytes>0 && stats.charged_bytes<=stats.budget_bytes);
    let archive=restored.client.take(3).unwrap();
    assert_eq!(archive.next_epoch().unwrap(),78);
    let mut shard=make(archive);
    let token=ControlToken { id:42,epoch:78 };
    shard.attach_default_player(42,token,None,tokio::sync::mpsc::channel(2).0).unwrap();
    let player=shard.runtime().snapshot_player(token).unwrap();
    assert_eq!((player.position,player.health.current),(pos,93));
    eprintln!("player restored on clean cache: epoch 78, HP 93, position {pos:?}");
    assert_eq!(restored.client.recovery_stats().charged_bytes,0);
    // Publish a different state after consuming the bootstrap pin. A later
    // generation must get the new version from quorum, not the first cache.
    shard.runtime_mut().apply_trusted_damage(token,6).unwrap();
    shard.detach_player_with_grace(42,Some(Duration::ZERO)).unwrap();
    let mut shard=tokio::task::spawn_blocking(move || {
        shard.flush_offline_archive().unwrap();
        shard
    }).await.unwrap();
    // Leave an unsubmitted retirement at the old owner. The replacement
    // can legitimately reuse the same controller epoch from the durable floor.
    let dirty = ControlToken { id: 42, epoch: 79 };
    shard.attach_default_player(42, dirty, None, tokio::sync::mpsc::channel(2).0).unwrap();
    shard.runtime_mut().apply_trusted_damage(dirty, 40).unwrap();
    shard.detach_player_with_grace(42, Some(Duration::ZERO)).unwrap();
    assert_eq!(shard.offline_archive_stats().unwrap().pending, 1);
    let cache = lab.dir.join("standby").join(format!("{:032x}-3", restored.term)).join("players");
    let files = || fs::read_dir(&cache).unwrap().map(|e| e.unwrap().file_name()).collect::<std::collections::BTreeSet<_>>();
    let before = files();
    backup.shutdown().await;
    assert!(shard.attach_default_player(43,ControlToken{id:43,epoch:79},None,
        tokio::sync::mpsc::channel(2).0).is_err());
    let mut stale = shard;
    // Restore the original stale disk with just one current survivor.
    lab.up(0).await;
    lab.down(1).await;
    let mut third=lab.group.archives(lab.dir.clone(),vec![spec]).unwrap();
    let session=third.wait_active(LIMIT).await.unwrap();
    let archive=session.client.take(3).unwrap();
    assert_eq!(archive.next_epoch().unwrap(),79);
    tokio::task::spawn_blocking(move || {
        assert!(stale.flush_offline_archive().is_err());
        let stats = stale.offline_archive_stats().unwrap();
        assert_eq!((stats.pending, stats.resident), (1, 1));
        assert!(stale.poll_offline_archive().is_err());
        drop(stale);
    }).await.unwrap();
    assert_eq!(files(), before, "revoked retry or drop created a cache batch");
    let mut shard=make(archive);
    let token=ControlToken { id:42,epoch:79 };
    shard.attach_default_player(42,token,None,tokio::sync::mpsc::channel(2).0).unwrap();
    assert_eq!(shard.runtime().snapshot_player(token).unwrap().health.current,87);
    third.shutdown().await;
    drop(shard);
    lab.stop().await;
}

#[tokio::test]
async fn takeover_restores_a_transfer_receipt_without_reapplying() {
    use crate::transfer::{Link,Delivery,Reader,Status,TransferStore};
    let mut lab=Lab::new(Layout::Transfer).await;
    let target=TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr=target.local_addr().unwrap();
    let link=Link { id:9,remote:[6;16],address:addr,key:[9;32] };
    let incoming=Link { remote:[5;16],..link.clone() };
    let refuse=|_:Reader,_:Delivery|async{Err(crate::transfer::Error::Rejected)};
    let bind="127.0.0.1:0".parse().unwrap();
    let mut primary=lab.group.transfers(bind,vec![link.clone()],refuse).unwrap();
    let active=primary.wait_active(LIMIT).await.unwrap();
    let op=Operation { stream:9,sequence:1 };
    let outgoing=||vec![Update {key:KEY,expected_revision:0,value:Some(Arc::from([65]))}];
    active.client.stage(op,outgoing(),Arc::from([35])).await.unwrap();
    assert!(matches!(active.client.status(9).await.unwrap(),Status::Pending {..}));
    primary.shutdown().await;
    lab.down(0).await;
    let mut peer=TransferStore::create(lab.dir.join("peer"),[6;16],vec![incoming]).unwrap();
    peer.serve(target,|_,delivery|async move {
        Ok(vec![Update { key:KEY,expected_revision:0,value:Some(delivery.body) }])
    }).unwrap();
    let mut standby=lab.group.transfers(bind,vec![link],refuse).unwrap();
    let new=standby.wait_active(LIMIT).await.unwrap();
    timeout(LIMIT,async {
        while !matches!(new.client.status(9).await.unwrap(),Status::Delivered { sequence:1,.. }) {
            sleep(Duration::from_millis(50)).await;
        }
    }).await.unwrap();
    assert!(new.client.stage(op,outgoing(),Arc::from([35])).await.unwrap().replayed);
    assert_eq!(peer.client().reader().read(KEY).await.unwrap().revision,1);
    standby.shutdown().await;
    peer.shutdown().await.unwrap();
    lab.stop().await;
}

#[tokio::test]
async fn permanently_lost_member_rejoins_only_from_two_intact_peers() {
    let mut lab=Lab::new(Layout::Critical).await;
    lab.down(2).await;
    let mut host=lab.group.critical().unwrap();
    let client=host.wait_active(LIMIT).await.unwrap().client;
    client.commit(change(1)).await.unwrap();
    let path=lab.dir.join("replacement");
    let addr=lab.group.members[2].address;
    let listener=TcpListener::bind(addr).await.unwrap();
    let mut bad=lab.group.clone();
    bad.members[0].key=[89;32];
    assert!(bad.rebuild_replica(2,&path,listener).await.is_err());
    assert!(!path.exists());
    let listener=TcpListener::bind(addr).await.unwrap();
    lab.voters[2]=Some(lab.group.rebuild_replica(2,&path,listener).await.unwrap());
    assert_eq!(inspect(&lab.group,2).await,inspect(&lab.group,1).await);
    lab.down(1).await;
    client.commit(change(2)).await.unwrap();
    assert_eq!(client.read(KEY).await.unwrap().revision,2);
    host.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
async fn an_unconfirmed_tail_on_one_disk_is_reconciled_and_never_double_applied() {
    let mut lab=Lab::new(Layout::Critical).await;
    let log=lab.group.acquire().await.unwrap();
    let term=log.term;
    let (bytes,next)=infinite_store::encode_transaction(log.mark,&[
        Change {key:RecordKey{table:0,id:44},value:Some({
            let mut b=1u64.to_le_bytes().to_vec();
            b.extend(1u64.to_le_bytes());
            b.extend([0;32]);
            b.into()
        })},
        Change {key:KEY,value:Some([1u64.to_le_bytes().as_slice(),&[1,7]].concat().into())},
    ],Limits::default()).unwrap();
    let req=Request::new(APPEND,term,log.mark).data(bytes);
    assert_eq!(call(&lab.group,0,&req).await.unwrap().state.mark,next);
    drop(log);
    lab.down(0).await;
    let mut standby=lab.group.critical().unwrap();
    let active=standby.wait_active(LIMIT).await.unwrap();
    assert_eq!(active.client.read(KEY).await.unwrap().revision,0);
    active.client.commit(change(1)).await.unwrap();
    lab.up(0).await;
    timeout(LIMIT,async {
        while inspect(&lab.group,0).await!=inspect(&lab.group,1).await { sleep(Duration::from_millis(100)).await; }
    }).await.unwrap();
    assert_ne!(inspect(&lab.group,0).await.mark,next);
    assert!(matches!(active.client.commit(change(1)).await,Ok(Confirmation::Replayed(_))));
    standby.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
#[ignore="a child process exits with both the original writer and one voter"]
async fn quorum_survives_complete_host_exit() {
    const ROOT:&str="INFINITE_QUORUM_CHILD_NEW_DIR";
    if let Some(dir)=std::env::var_os(ROOT) {
        let paths=PathBuf::from(dir);
        let members=std::array::from_fn(|i|Member {
            address:std::env::var(format!("INFINITE_QUORUM_ADDR_{i}")).unwrap().parse().unwrap(),
            key:[1+i as u8;32],
        });
        let group=Group::new([5;16],Layout::Critical,members).unwrap();
        let socket=TcpListener::bind(group.members[0].address).await.unwrap();
        let _local=group.create_replica(0,paths.join("host0"),socket).unwrap();
        let mut primary=group.critical().unwrap();
        let active=primary.wait_active(LIMIT).await.unwrap();
        for n in 1..=16 { active.client.commit(change(n)).await.unwrap(); }
        fs::write(paths.join("ready"),b"ok").unwrap();
        timeout(LIMIT,async {
            while !paths.join("watching").exists() { sleep(Duration::from_millis(20)).await; }
        }).await.unwrap();
        eprintln!("primary and local voter exiting at revision 16 without shutdown");
        std::process::exit(87);
    }

    let mut lab=Lab::new(Layout::Critical).await;
    lab.down(0).await;
    let mut command=std::process::Command::new(std::env::current_exe().unwrap());
    command.args(["--ignored","--nocapture","quorum_survives_complete_host_exit"]).env(ROOT,&lab.dir);
    for (i,m) in lab.group.members.iter().enumerate() {
        command.env(format!("INFINITE_QUORUM_ADDR_{i}"),m.address.to_string());
    }
    let mut child=command.spawn().unwrap();
    timeout(LIMIT,async {
        while !lab.dir.join("ready").exists() {
            assert!(child.try_wait().unwrap().is_none());
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    let mut standby=lab.group.critical().unwrap();
    sleep(Duration::from_millis(800)).await;
    assert!(standby.active().is_none());
    fs::write(lab.dir.join("watching"),b"ok").unwrap();
    let status=tokio::task::spawn_blocking(move ||child.wait().unwrap()).await.unwrap();
    assert_eq!(status.code(),Some(87));
    assert!(lab.dir.join("host0/writer.lock").exists());
    let start=Instant::now();
    let active=standby.wait_active(LIMIT).await.unwrap();
    let row=active.client.read(KEY).await.unwrap();
    assert_eq!(row.revision,16);
    assert_eq!(row.value.as_deref(),Some(16u64.to_le_bytes().as_slice()));
    assert!(matches!(active.client.commit(change(16)).await,Ok(Confirmation::Replayed(_))));
    active.client.commit(change(17)).await.unwrap();
    assert_eq!(active.client.read(KEY).await.unwrap().revision,17);
    eprintln!("automatic takeover in {:?}, original disk unused, replayed 16 and committed 17",start.elapsed());
    standby.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
async fn newest_confirmed_prefix_wins_with_only_one_current_survivor() {
    let mut lab=Lab::new(Layout::Critical).await;
    lab.down(2).await;
    let mut first=lab.group.critical().unwrap();
    let active=first.wait_active(LIMIT).await.unwrap();
    active.client.commit(change(1)).await.unwrap();
    first.shutdown().await;
    lab.down(0).await;
    lab.up(2).await;
    let mut second=lab.group.critical().unwrap();
    let current=second.wait_active(LIMIT).await.unwrap();
    assert!(current.term>active.term);
    assert_eq!(current.client.read(KEY).await.unwrap().revision,1);
    assert!(matches!(current.client.commit(change(1)).await,Ok(Confirmation::Replayed(_))));
    let states=lab.group.inspect().await;
    assert_eq!(states[0],None);
    assert_eq!(states[1],states[2]);
    assert_eq!(states[2].unwrap().mark.sequence,1);
    current.client.commit(change(2)).await.unwrap();
    second.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
async fn simultaneous_candidates_cannot_both_confirm_writes() {
    let mut lab=Lab::new(Layout::Critical).await;
    // Independent proposer instances with no shared admission or retry state.
    let other=Group::new(lab.group.history,lab.group.layout,lab.group.members.clone()).unwrap();
    let mut a=lab.group.critical().unwrap();
    let mut b=other.critical().unwrap();
    let (first,mut standby)=tokio::select! {
        result=a.wait_active(LIMIT)=>{ result.unwrap(); (a,b) }
        result=b.wait_active(LIMIT)=>{ result.unwrap(); (b,a) }
    };
    let old=first.active().unwrap();
    old.client.commit(change(1)).await.unwrap();
    // A live majority keeps granting barriers to the current generation
    // for longer than the initial election quiet period.
    sleep(replica::QUIET+BEAT).await;
    assert!(standby.active().is_none());
    old.client.commit(change(2)).await.unwrap();
    first.shutdown().await;
    let new=standby.wait_active(LIMIT).await.unwrap();
    assert!(new.term>old.term);
    assert!(old.client.commit(change(3)).await.is_err());
    assert_eq!(new.client.read(KEY).await.unwrap().revision,2);
    new.client.commit(change(3)).await.unwrap();
    standby.shutdown().await;
    lab.stop().await;
}


// The learner has no listener. A failed coordinator may retry both sides,
// but the original member must never be able to vote again after a reboot.
#[tokio::test]
async fn sealed_vote_survives_restart_and_only_its_target_can_finish() {
    let mut lab=Lab::new(Layout::World).await;
    let g=lab.group.clone();
    let next=Group::new(g.history,g.layout,g.members.clone()).unwrap();
    let learner=lab.dir.join("learner");
    let tag=[74;32];
    assert!(g.seal(0,tag).is_err());
    assert!(g.seal(1,tag).is_err());
    let old=g.acquire().await.unwrap();
    next.learn_vote(1,learner.clone(),None).await.unwrap();
    assert!(next.learn_vote(1,learner.clone(),Some(tag)).await.is_err());
    g.seal(1,tag).unwrap();
    assert!(g.seal(1,[75;32]).is_err());
    lab.down(1).await;
    lab.up(1).await;
    assert_eq!(g.seal_state(1),Some(tag));
    g.seal(1,tag).unwrap();
    assert!(next.learn_vote(1,learner.clone(),Some([75;32])).await.is_err());
    assert!(g.inspect().await[1].is_none());
    for op in [PULSE,APPEND,PREPARE,HOLD,INSTALL] {
        let request=Request::new(op,old.term,old.mark);
        assert!(!matches!(call(&g,1,&request).await,Ok(r) if r.code==YES));
    }
    next.learn_vote(1,learner.clone(),Some(tag)).await.unwrap();
    let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address=listener.local_addr().unwrap();
    let replacement=next.open_replica(1,learner,listener).await.unwrap();
    next.route_vote(1,address).unwrap();
    assert!(next.route_vote(1,g.members[1].address).is_err());
    assert_eq!(next.inspect().await[1].unwrap().mark,old.mark);
    lab.down(2).await;
    let heartbeat=Request::new(PULSE,old.term,old.mark);
    assert!(g.round(heartbeat).await.is_err());
    next.round(Request::new(PULSE,old.term,old.mark)).await.unwrap();
    replacement.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
async fn crowded_archive_restores_all_roles_after_quorum_turnover() {
    use crate::{WorldShardSpec, battle_application::NoApplication, world_worker_pool::BattleWorldShard};
    use infinite_core::{CollisionMap, GridPosition};
    use infinite_cluster::{ChannelId, MapId};
    use infinite_runtime::ControlToken;
    use infinite_protocol::asset::MapAsset;
    let mut lab = Lab::new(Layout::Players).await;
    let spec = ArchiveSpec { slot: 3, map: MapId(7), channel: ChannelId::PRIMARY, hash: [44;32] };
    let make = |archive| {
        let n = |i| std::num::NonZeroU32::new(i).unwrap();
        let map = MapAsset {
            map: CollisionMap::new(GridPosition::default(), n(16), n(16), n(256)).unwrap(),
            hash: spec.hash,
        };
        let mut shard = BattleWorldShard::from_spec(
            1, "burst", WorldShardSpec::new(map), Box::new(NoApplication),
        ).unwrap();
        shard.enable_offline_archive(archive).unwrap();
        shard
    };
    let mut primary = lab.group.archives(lab.dir.clone(), vec![spec]).unwrap();
    let active = primary.wait_active(LIMIT).await.unwrap();
    let mut shard = make(active.client.take(3).unwrap());
    for id in 1..=100 {
        let token = ControlToken { id, epoch: 7 };
        shard.attach_default_player(id, token, None, tokio::sync::mpsc::channel(2).0).unwrap();
        shard.runtime_mut().apply_trusted_damage(token, (id % 80 + 1) as u32).unwrap();
        shard.detach_player_with_grace(id, Some(Duration::ZERO)).unwrap();
    }
    tokio::task::spawn_blocking(move || {
        shard.flush_offline_archive().unwrap();
        assert_eq!(shard.offline_archive_stats().unwrap().confirmed, 100);
    }).await.unwrap();
    primary.shutdown().await;
    lab.down(0).await;
    let root = lab.dir.join("clean");
    fs::create_dir(&root).unwrap();
    let mut standby = lab.group.archives(root, vec![spec]).unwrap();
    let ready = standby.wait_active(LIMIT).await.unwrap();
    let mut shard = make(ready.client.take(3).unwrap());
    for id in 1..=100 {
        let token = ControlToken { id, epoch: 8 };
        shard.attach_default_player(id, token, None, tokio::sync::mpsc::channel(2).0).unwrap();
        let hp = shard.runtime().snapshot_player(token).unwrap().health.current;
        assert_eq!(hp, 99 - (id % 80) as u32);
    }
    drop(shard);
    standby.shutdown().await;
    lab.stop().await;
}
