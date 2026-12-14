use super::*;
use infinite_cluster::{MapId,ChannelId};

fn setup(count:u16)->Config {
    Config::new(UnifiedEdgeConfig::loopback_2c_5m(NodeId(1),[7;32]),PathBuf::new(),
        (1..=count).map(|slot| Map { archive:ArchiveSpec {slot,map:MapId(u32::from(slot)),
            channel:ChannelId::PRIMARY,hash:[1;32]},demand:WorkloadDemand::dedicated_open_world_map(8,0,8),
            initial:Arc::from([1]) }).collect())
}

fn free()->EgressHealth {
    EgressHealth {target_kbps:4400,payload_kbps:0,coordinate_stride:1,saturated:false}
}

fn sample(s:&mut State,now:u64) {
    s.sample(now,free(),TickHealth::default(),StorageHealth::default(),false,0);
}

fn account(id:u64,slot:u16)->Admission {Admission {account:id,slot}}

#[test]
fn staged_entry_reacts_to_pressure_and_never_credits_a_stall() {
    let mut s=State::new(&setup(8));
    assert_eq!(s.stats.open_maps,2);
    assert!(matches!(s.enqueue(2,account(1,3),oneshot::channel().0),Err(Error::Reconnecting(_))));
    for t in 0..=6 { sample(&mut s,t*250); }
    assert_eq!(s.stats.open_maps,8);
    assert!(s.stats.grants_per_second>8);
    s.sample(1750,free(),TickHealth{under_pressure:true,..Default::default()},Default::default(),false,0);
    assert_eq!(s.stats.pressure,Pressure::Cpu);
    let rate=s.stats.grants_per_second;
    sample(&mut s,2000);
    assert_eq!(s.stats.grants_per_second,rate);
    sample(&mut s,2250);
    assert!(s.stats.grants_per_second>rate);
    s.sample(2500,free(),Default::default(),StorageHealth{phase:StoragePhase::Paused,..Default::default()},false,0);
    assert_eq!((s.stats.pressure,s.stats.grants_per_second),(Pressure::Storage,1));
    s.enqueue(0,account(1,1),oneshot::channel().0).unwrap();
    assert!(s.enqueue(0,account(2,1),oneshot::channel().0).is_err());
    s.enqueue(1,account(2,2),oneshot::channel().0).unwrap();
    assert_eq!(s.dispatch(5000).unwrap().account,1);
    assert_eq!(s.dispatch(60000).unwrap().account,2);
    s.enqueue(0,account(3,1),oneshot::channel().0).unwrap();
    assert_eq!(s.dispatch(60000).err(),Some(1000));
}

#[test]
fn fair_per_map_fifo_deduplicates_and_bounds_waiters() {
    let mut s=State::new(&setup(2));
    s.stats.queue_limit=4;
    for t in 0..=3 {sample(&mut s,250*t);}
    for (id,slot) in [(1,1),(2,1),(3,2),(4,2)] {
        s.enqueue(slot as usize-1,account(id,slot),oneshot::channel().0).unwrap();
        if id==1 { assert!(s.enqueue(1,account(1,2),oneshot::channel().0).is_err()); }
        if id==2 { assert!(s.enqueue(0,account(5,1),oneshot::channel().0).is_err()); }
    }
    assert!(s.enqueue(1,account(5,2),oneshot::channel().0).is_err());
    assert_eq!(s.stats.peak_waiting,4);
    for (i,(id,slot)) in [(1,1),(3,2),(2,1),(4,2)].into_iter().enumerate() {
        assert_eq!(s.dispatch(1000+i as u64*200).unwrap().account,id);
        s.release(account(id,slot));
    }
    assert!(s.accounts.is_empty() && s.turn.is_empty() && s.lanes.is_empty());
    assert_eq!((s.stats.waiting,s.stats.signing),(0,0));
}

#[test]
fn respects_measured_shared_headroom_and_first_state_size() {
    let gate=Gate::new(&setup(1));
    let mut bytes=StartBytes::default();
    bytes.record(Some(&gate),1024);
    bytes.record(Some(&gate),30*1024);
    let mut s=gate.state.lock().unwrap();
    for t in 0..12 { sample(&mut s,t*250); }
    assert_eq!(s.stats.grants_per_second,33);
    s.sample(3000,free(),Default::default(),Default::default(),false,gate.peak.load(Ordering::Relaxed));
    assert_eq!((s.stats.estimated_start_bytes,s.stats.grants_per_second),(32768,8));
    s.sample(3250,EgressHealth{payload_kbps:3300,..free()},Default::default(),Default::default(),false,0);
    assert_eq!(s.stats.grants_per_second,2);
    s.sample(3500,EgressHealth{saturated:true,..free()},Default::default(),Default::default(),false,0);
    assert_eq!((s.stats.pressure,s.stats.grants_per_second),(Pressure::Bandwidth,1));
    s.sample(3750,free(),Default::default(),Default::default(),true,0);
    assert!(s.enqueue(0,account(1,1),oneshot::channel().0).is_err());
}

#[tokio::test]
async fn cancellation_and_duplicate_requests_never_leak_keys_or_signing_capacity() {
    let gate=Gate::new(&setup(1));
    let player=account(9,1);
    let task=tokio::spawn({let gate=gate.clone(); async move {gate.enter(0,player).await}});
    tokio::task::yield_now().await;
    assert_eq!(gate.stats().waiting,1);
    assert!(matches!(gate.enter(0,player).await,Err(Error::Reconnecting(_))));
    task.abort();
    let _=task.await;
    assert_eq!(gate.stats().waiting,0);
    let task=tokio::spawn({let gate=gate.clone(); async move {gate.enter(0,player).await}});
    tokio::task::yield_now().await;
    let next=gate.state.lock().unwrap().dispatch(50).unwrap();
    next.ready.send(()).unwrap();
    let pass=task.await.unwrap().unwrap();
    assert_eq!(gate.stats().signing,1);
    assert!(gate.enter(0,player).await.is_err());
    drop(pass);
    assert_eq!(gate.stats().signing,0);
    assert!(gate.state.lock().unwrap().accounts.is_empty());
}

#[test]
fn burst_backoff_and_slow_waves_advance_even_under_pressure() {
    let mut s=State::new(&setup(4));
    for n in 1..=100 {
        let Error::Reconnecting(r)=s.defer() else {panic!()};
        assert_eq!(r.retry_ms,(n*1000/8u64).clamp(1000,8000));
    }
    for t in 1..=48 {
        s.sample(t*250,EgressHealth{saturated:true,..free()},Default::default(),Default::default(),false,0);
        assert_eq!(s.stats.open_maps,1+t as usize/16);
        assert_eq!(s.stats.grants_per_second,1);
    }
    assert_eq!(s.retry_ms,1000);
}

#[tokio::test]
async fn delayed_tickets_are_paced_and_timeout_releases_a_queued_account() {
    let gate=Gate::new(&setup(1));
    gate.state.lock().unwrap().stats.grants_per_second=20;
    let start=Instant::now();
    let replies=tokio::join!(gate.hello(),gate.hello(),gate.hello(),gate.hello());
    assert_eq!(replies,(true,true,true,true));
    assert!(start.elapsed()>=Duration::from_millis(150));
    // A blocked handshake must not occupy the next turn after timing out.
    let blocked=gate.last_hello.lock().await;
    let (late,queued)=tokio::join!(gate.hello(),gate.enter(0,account(1,1)));
    assert!(!late && matches!(queued,Err(Error::Reconnecting(_))));
    assert_eq!((gate.stats().hello_timeouts,gate.stats().waiting),(1,0));
    assert!(gate.state.lock().unwrap().accounts.is_empty());
    drop(blocked);
    assert!(gate.hello().await);
}

#[test]
fn retry_hints_follow_headroom_without_loosening_actual_dispatch() {
    let mut s=State::new(&setup(1));
    sample(&mut s,0);
    assert_eq!((s.stats.grants_per_second,s.retry_rate),(8,16));
    for id in 1..=9 { s.enqueue(0,account(id,1),oneshot::channel().0).unwrap(); }
    for _ in 0..31 { let _=s.defer(); }
    let Err(Error::Reconnecting(r))=s.enqueue(0,account(10,1),oneshot::channel().0) else { panic!() };
    assert_eq!((r.waiting,r.retry_ms),(9,2000));
    s.sample(250,free(),TickHealth {under_pressure:true,..Default::default()},Default::default(),false,0);
    assert_eq!((s.stats.grants_per_second,s.retry_rate,s.retry_ms),(4,4,8000));
}

fn observation(cpu:u32,tx:u32)->Signal {
    Signal::measure(system::Reading{cpu:Some(cpu),tx:Some(tx)},
        crate::machine::Status{ceiling_kbps:4400,..Default::default()},None,Pressure::Healthy)
}

#[test]
fn limits_protect_multiple_lanes_and_reopen_in_stages() {
    let mut s=State::new(&setup(1));
    let (normal,warn,hard)=(observation(65,3200),observation(75,4100),observation(70,4410));
    assert_eq!(observation(96,100).mode,Mode::Returning);
    s.regulate(0,hard);
    s.regulate(3000,hard);
    assert_eq!(s.policy.current.mode,Mode::Open);
    for i in 0..=4 {s.regulate(3250+i*250,warn);}
    assert_eq!(s.policy.current.mode,Mode::Slow);
    assert_eq!(s.stats.grants_per_second,2);
    for i in 0..=8 {s.regulate(4500+i*250,hard);}
    assert_eq!(s.policy.current.mode,Mode::Returning);
    assert_eq!(s.stats.grants_per_second,1);
    assert!(matches!(s.enqueue(0,account(88,1),oneshot::channel().0),Err(Error::Reconnecting(_))));
    s.history.finish(Instant::now(),Some(89),End::Read);
    s.enqueue(0,account(89,1),oneshot::channel().0).unwrap();
    for i in 0..=16 {s.regulate(6750+i*250,normal);}
    assert_eq!(s.policy.current.mode,Mode::Slow);
    for i in 0..=22 {s.regulate(11000+i*250,observation(72,3700));}
    assert_eq!(s.policy.current.mode,Mode::Slow);
    for i in 0..=16 {s.regulate(17000+i*250,normal);}
    assert_eq!(s.policy.current.mode,Mode::Open);
}

#[test]
fn disconnect_summary_is_bounded_and_does_not_grant_policy_or_guest_reentry() {
    let mut h=History::default();
    let now=Instant::now();
    h.finish(now,Some(4),End::Policy);
    h.finish(now,None,End::Read);
    assert!(!h.permits(now,4));
    for i in 1..=4097 { h.finish(now,Some(i),End::Timeout); }
    assert!(!h.permits(now,1));
    assert!(h.permits(now,4097));
    assert!(!h.permits(now+Duration::from_secs(90),4097));
    let counts=h.counts(now);
    assert_eq!(counts[End::Timeout as usize],4097);
    assert_eq!(counts[End::Policy as usize],1);
    assert_eq!(h.counts(now+Duration::from_secs(120)),[0;10]);
}

#[tokio::test]
async fn queued_newcomer_is_checked_again_when_a_machine_fills() {
    let gate=Gate::new(&setup(1));
    let task=tokio::spawn({let g=gate.clone();async move{g.enter(0,account(88,1)).await}});
    gate.wake.notified().await;
    gate.protect_for_test();
    let w=gate.state.lock().unwrap().dispatch(4000).unwrap();
    w.ready.send(()).unwrap();
    assert!(matches!(task.await.unwrap(),Err(Error::Reconnecting(_))));
    assert_eq!((gate.stats().waiting,gate.stats().signing),(0,0));
}

#[test]
fn intermittent_hard_samples_still_slow_admission_and_disk_cannot_mask_a_full_link() {
    let mut policy=Policy::default();
    for i in 0..=16 {
        policy.observe(i*250,observation(70,if i%2==0 {4410} else {4140}));
    }
    assert_eq!(policy.current.mode,Mode::Slow);
    let crowded=Signal::measure(system::Reading{cpu:None,tx:Some(4550)},
        crate::machine::Status{ceiling_kbps:4400,disk_pressure:true,..Default::default()},None,Pressure::Storage);
    assert_eq!(crowded.mode,Mode::Returning);
    assert_eq!(crowded.cause,limits::Cause::Egress);
}
