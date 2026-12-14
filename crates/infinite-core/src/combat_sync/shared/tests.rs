use super::*;
use CombatFeedbackKind::{Hit, Treatment};

fn scene(n: usize) -> (World, Vec<EntityId>, CombatFrame) {
    let mut world = World::default();
    let ids = (0..n).map(|i| {
        let id = world.spawn(GridPosition { x: i as i32 * 4, y: 0 }).unwrap();
        world.configure_health(id, 100, NonZeroU32::new(100).unwrap()).unwrap();
        id
    }).collect();
    let mut frame = CombatFrame::new_milliseconds(NonZeroU32::new(32).unwrap());
    frame.set_shared_views(true);
    (world, ids, frame)
}

fn view(left: i32, right: i32) -> ViewRect {
    ViewRect { min: GridPosition { x: left, y: -8 }, max: GridPosition { x: right, y: 8 } }
}

fn capture(world: &mut World, ids: &[EntityId], frame: &mut CombatFrame, count: usize) {
    world.advance_tick().unwrap();
    let tick = Tick(world.tick().0 * u64::from(world.tick_ms().get()));
    let events = (0..count).map(|i| {
        let (a,b,kind) = if i % 5 == 0 {
            (0, 2, Treatment { skill: 1, amount: 1, remaining: 90 })
        } else {
            (1 + i % (ids.len()-2), 2 + i % (ids.len()-2), Hit { damage: 1, remaining: 90 })
        };
        CombatFeedback { tick, attacker: ids[a], target: ids[b], kind }
    }).collect::<Vec<_>>();
    frame.capture_milliseconds(world, &[], &events).unwrap();
}

fn sender(stream: u64) -> CombatSyncSender {
    CombatSyncSender::new_treatments_milliseconds(stream, CombatSyncConfig::default()).unwrap()
}

#[test]
fn sharing_proves_membership_and_never_bypasses_view_validation_or_source_redaction() {
    let (mut w,ids,mut f) = scene(80);
    capture(&mut w,&ids,&mut f,32);
    let mut a = sender(11);
    let mut b = sender(12);
    let mut c = sender(13);
    assert_eq!(a.observe_report(&f,view(1,250)).unwrap().checked_events,32);
    assert_eq!(b.observe_report(&f,view(4,248)).unwrap().checked_events,0);
    assert!(Arc::ptr_eq(a.encoded.as_ref().unwrap(), b.encoded.as_ref().unwrap()));
    assert_eq!(a.feedback[0].attacker,ids[2]);
    assert_eq!(c.observe_report(&f,view(0,248)).unwrap().checked_events,32);
    assert_eq!(c.feedback[0].attacker,ids[0]);
    let x = a.prepare().unwrap().unwrap();
    let y = b.prepare().unwrap().unwrap();
    assert_ne!(&x[4..12],&y[4..12]);
    assert_eq!(&x[40..],&y[40..]);
    let mut invalid = sender(14);
    invalid.observe_report(&f,view(-4,340)).unwrap();
    let mut other = sender(15);
    assert_eq!(other.observe_report(&f,view(i32::MIN,i32::MAX)),
        Err(CombatSyncError::State(SyncError::LimitExceeded)));
    assert_eq!(other.observed,0);
    // The number of projections and retained bytes is bounded per capture.
    for left in [8,12,16,20,24] { sender(16).observe(&f,view(left,250)).unwrap(); }
    assert_eq!(f.shared.slots.iter().filter(|p|p.get().is_some()).count(),GROUPS);
    capture(&mut w,&ids,&mut f,20);
    assert_eq!(f.shared.retained(),0);
    assert_eq!(other.observe_report(&f,view(4,248)).unwrap().checked_events,20);
}

#[test]
fn full_and_incremental_peers_use_separate_event_time_units() {
    let (mut w,ids,mut f) = scene(60);
    let area = view(-1,240);
    let windup = [(ids[0], WindupView { target:ids[1], started_at:Tick(1), hit_at:Tick(555) })];
    w.advance_tick().unwrap();
    f.capture_milliseconds(&w, &windup, &[]).unwrap();
    let mut peers = (1..=4).map(|i| [sender(i),sender(i)]).collect::<Vec<_>>();
    for peer in peers.iter_mut().flatten() {
        peer.observe(&f,area).unwrap();
        peer.prepare().unwrap().unwrap();
        peer.stage_inflight();
    }
    w.advance_tick().unwrap();
    let event = CombatFeedback { tick:Tick(50), attacker:ids[1], target:ids[0],
        kind:Hit { damage:1, remaining:90 } };
    f.capture_milliseconds(&w, &windup, &[event;4]).unwrap();
    let private = f.frozen_copy();
    for (i,[shared,plain]) in peers.iter_mut().enumerate() {
        shared.observe(&f,area).unwrap();
        plain.observe(&private,area).unwrap();
        // Only reset packets need to transmit the unaligned windup.
        if i%2==0 { shared.request_full().unwrap(); plain.request_full().unwrap(); }
        let packet=shared.prepare().unwrap().unwrap();
        assert_eq!(packet[3]&2, if i%2==0 {0} else {2});
        assert_eq!(packet,plain.prepare().unwrap().unwrap());
    }
    let bytes = f.shared.find(area).unwrap().encoded.get().unwrap();
    assert_ne!(bytes.steps.get().unwrap(),bytes.millis.get().unwrap());
}

#[test]
fn personal_filters_chunks_and_ack_backlogs_match_private_encoding() {
    let (mut w,ids,mut f) = scene(80);
    let setup = || (1..=10).map(|stream|
        CombatSyncSender::new_treatments_milliseconds(stream,CombatSyncConfig {
            events_per_packet: if stream==3 { 7 } else { 128 }, ..Default::default()
        }).unwrap()).collect::<Vec<_>>();
    let (mut a,mut b)=(setup(),setup());
    for t in 0..12 {
        capture(&mut w,&ids,&mut f,46);
        let private = f.frozen_copy();
        let mut events=0;
        for (i,(x,y)) in a.iter_mut().zip(&mut b).enumerate() {
            let pins=[ids[(i+t)%ids.len()]];
            let area=view(1+(i%4) as i32,300+(i%4) as i32);
            let samples=[(ids[5],t%3==0)];
            for (peer,frame) in [(&mut *x,&f),(&mut *y,&private)] {
                peer.observe_interested(frame,area,0,Some(ids[i+1]),
                    if i%3==0 { &samples } else { &[] },
                    (i%2==0).then_some(pins.as_slice())).unwrap();
            }
            if i==2 || i==3 && t%3!=0 { assert!(x.encoded.is_none()); }
            if i==3 && t%3!=2 {continue;}
            assert_eq!(x.feedback,y.feedback);
            assert_eq!(x.latest,y.latest);
            while x.queued_events()>0 {
                assert_eq!(x.prepare(),y.prepare());
                assert_eq!(x.pending_packet(),y.pending_packet());
                events+=x.pending_event_count();
                x.stage_inflight();
                y.stage_inflight();
            }
        }
        assert!(events>0);
    }
}

#[test]
#[ignore = "timing diagnostic for public combat projection and IC v9 encoding"]
fn shared_fanout() {
    for n in [32,50,100,200] {
        let (mut w,ids,mut f)=scene(n);
        let mut times=[vec![],vec![]];
        let mut checked=[0;2];
        let mut counts=[0;2];
        let mut pairs:Vec<_>=(1..=n as u64).map(|s|[sender(s),sender(s)]).collect();
        let mut bytes=0;
        for t in 0..101 {
            capture(&mut w,&ids,&mut f,n);
            for j in [t%2,1-t%2] {
                f.set_shared_views(j==1);
                let start=std::time::Instant::now();
                let mut checks=0;
                for (i,pair) in pairs.iter_mut().enumerate() {
                    let peer=&mut pair[j];
                    let area=view(-(i as i32),n as i32 * 4 + i as i32);
                    checks+=peer.observe_report(&f,area).unwrap().checked_events;
                    peer.prepare().unwrap().unwrap();
                }
                if t>0 {
                    times[j].push(start.elapsed().as_nanos());
                    checked[j]+=checks;
                }
                counts[j]+=pairs.iter().filter(|p|p[j].pending_packet().is_some()).count();
            }
            for [a,b] in &mut pairs {
                assert_eq!(a.pending_packet(),b.pending_packet());
                bytes+=a.pending_packet().unwrap().len();
                a.stage_inflight();
                b.stage_inflight();
            }
        }
        assert_eq!(counts,[101*n;2]);
        if n>=48 {assert_eq!(checked[1]*n,checked[0]);} else {assert_eq!(checked[0],checked[1]);}
        for samples in &mut times {samples.sort_unstable();}
        eprintln!("players={n} before_ns={} after_ns={} checks={checked:?} bytes={bytes}",times[0][49],times[1][49]);
    }
}
