use super::*;
use CombatFeedbackKind::*;

struct Fixture {
    world: World,
    ids: Vec<EntityId>,
    frame: CombatFrame,
    view: ViewRect,
}

impl Fixture {
    fn new() -> Self {
        let mut world=World::default();
        let ids=(0..52).map(|x| {
            let id=world.spawn(GridPosition{x,y:0}).unwrap();
            world.configure_health(id,100,NonZeroU32::new(100).unwrap()).unwrap();
            id
        }).collect();
        Self{world,ids,frame:CombatFrame::new_milliseconds(NonZeroU32::new(16).unwrap()),
            view:ViewRect{min:GridPosition::default(),max:GridPosition{x:51,y:1}}}
    }
    fn capture(&mut self, hits:&[(usize,usize,u32)]) {
        self.world.advance_tick().unwrap();
        let tick=Tick(self.world.tick().0*u64::from(self.world.tick_ms().get()));
        let events=hits.iter().map(|&(a,b,left)|CombatFeedback{
            attacker:self.ids[a],target:self.ids[b],tick,kind:Hit{damage:1,remaining:left}
        }).collect::<Vec<_>>();
        self.frame.capture_milliseconds(&self.world,&[],&events).unwrap();
        for &(_,b,left) in hits {self.hp(b,left);}
    }
    fn hp(&mut self, i:usize, hp:u32) {
        self.frame.states.iter_mut().find(|r|r.state.entity==self.ids[i]).unwrap()
            .state.health.as_mut().unwrap().current=hp;
    }
    fn send(&self, s:&mut CombatSyncSender, pins:&[EntityId]) {
        s.observe_interested(&self.frame,self.view,0,Some(self.ids[0]),&[],Some(pins)).unwrap();
    }
}

fn sender()->CombatSyncSender {
    CombatSyncSender::new_treatments_milliseconds(4,CombatSyncConfig::default()).unwrap()
}

#[test]
fn ambient_hp_converges_from_the_acknowledged_snapshot_even_with_intervening_personal_hits() {
    let mut f=Fixture::new();
    let mut s=sender();
    let mut replica=crate::CombatReplica::new_treatments_milliseconds(4);
    f.capture(&[]);
    f.send(&mut s,&[]);
    let bytes=s.prepare().unwrap().unwrap().to_vec();
    let ack=replica.apply(&bytes).unwrap().acknowledgement();
    f.capture(&[(2,3,96),(1,0,90)]);
    f.send(&mut s,&[]);
    assert_eq!(s.pending_packet().unwrap(),bytes);
    s.acknowledge_packet(&ack).unwrap();
    let packet=s.prepare().unwrap().unwrap();
    assert_eq!(packet[40],0,"a pure delta does not repeat maximum health");
    let ack=replica.apply(packet).unwrap().acknowledgement();
    assert!(replica.apply(packet).unwrap().duplicate);
    assert_eq!(replica.drain_feedback().collect::<Vec<_>>(),[f.frame.events[1].feedback]);
    s.acknowledge_packet(&ack).unwrap();
    let hp=|r:&crate::CombatReplica,i:usize|r.states()[i].health.unwrap().current;
    assert_eq!((hp(&replica,0),hp(&replica,3)),(90,100));
    f.capture(&[(2,3,88),(4,5,19),(6,7,0)]);
    f.hp(0,90);
    f.send(&mut s,&[]);
    let ack=replica.apply(s.prepare().unwrap().unwrap()).unwrap().acknowledgement();
    s.acknowledge_packet(&ack).unwrap();
    assert_eq!(replica.drain_feedback().collect::<Vec<_>>(),[f.frame.events[2].feedback]);
    assert_eq!((hp(&replica,3),hp(&replica,5),hp(&replica,7)),(100,19,0));
    f.capture(&[]);
    f.hp(0,90);f.hp(3,88);f.hp(5,19);f.hp(7,0);
    f.send(&mut s,&[]);
    replica.apply(s.prepare().unwrap().unwrap()).unwrap();
    assert_eq!(hp(&replica,3),88);
    assert_eq!(replica.states(),s.latest);
}

#[test]
fn contacts_are_bidirectional_batch_order_independent_and_admission_is_transactional() {
    let mut f=Fixture::new();
    let mut s=sender();
    f.capture(&[(1,2,70),(3,4,88),(1,0,94),(0,5,90),(6,5,80),(7,8,95)]);
    let pins=[f.ids[4]];
    assert_eq!(s.observe_interested(&f.frame,f.view,4096,Some(f.ids[0]),&[],Some(&pins)),
        Err(CombatSyncError::EventBackpressure));
    assert_eq!((s.contacts.len,s.queued.len(),s.observed),(0,0,0));
    f.send(&mut s,&pins);
    assert_eq!(s.feedback,f.frame.events[..5].iter().map(|e|e.feedback).collect::<Vec<_>>());
    f.capture(&[(1,2,65),(3,4,87)]);
    f.send(&mut s,&[]);
    assert_eq!(s.feedback,[f.frame.events[0].feedback]);
    assert!(!s.contacts.recent(EntityId{generation:1,..f.ids[1]}));
    for _ in 0..HOLD_STEPS {f.capture(&[]);f.send(&mut s,&[]);}
    f.capture(&[(1,2,60)]);
    f.send(&mut s,&[]);
    assert!(s.feedback.is_empty());
    let mut many=(1..=HISTORY+1).map(|i|(i,0,99)).collect::<Vec<_>>();
    many.push((30,31,92));
    f.capture(&many);
    f.send(&mut s,&[]);
    assert_eq!(s.feedback.len(),many.len());
}

#[test]
fn only_exact_unrelated_basic_starts_are_replaced_and_pins_cannot_expand_visibility() {
    let mut f=Fixture::new();
    let mut s=sender();
    f.capture(&[]);
    f.send(&mut s,&[]);
    f.world.advance_tick().unwrap();
    let tick=Tick(f.world.tick().0*u64::from(f.world.tick_ms().get()));
    let hit_at=Tick(tick.0+100);
    let mut starts=Vec::new();
    let mut events=Vec::new();
    for (a,b) in [(1,2),(3,4),(5,0),(6,7),(8,51)] {
        let (attacker,target)=(f.ids[a],f.ids[b]);
        starts.push((attacker,WindupView{target,started_at:tick,hit_at}));
        events.push(CombatFeedback{tick,attacker,target,kind:WindupStarted{started_at:tick,hit_at}});
    }
    f.view.max.x=50;
    f.frame.capture_milliseconds(&f.world,&starts,&events).unwrap();
    f.frame.classify_basic_windups(|id|id!=f.ids[3]);
    f.send(&mut s,&[f.ids[7],f.ids[51]]);
    assert_eq!(s.feedback,events[1..4]);
    assert!(s.latest[1].windup.is_none() && s.latest[8].windup.is_none());
    assert!(!s.in_view(f.ids[51]));
    for i in [3,5,6] {assert!(s.latest[i].windup.is_some());}
    assert!(s.crowd_priority(f.ids[0],&[]).0);
}

#[test]
fn scarce_observer_slots_preserve_personal_hits_pins_and_low_health() {
    let mut f = Fixture::new();
    let mut s = sender();
    s.conserve_observers = true;
    f.capture(&[]);
    f.send(&mut s, &[]);
    for step in 2..=8 {
        f.capture(&[(2,3,88), (4,5,19), (6,7,90), (1,0,92)]);
        f.send(&mut s, &[f.ids[6]]);
        let hp = |i:usize| s.latest[i].health.unwrap().current;
        assert_eq!((hp(0), hp(5), hp(7)), (92, 19, 90));
        assert_eq!(hp(3), if step == 8 { 88 } else { 100 });
        assert!(s.feedback.iter().any(|e| e.target == f.ids[0]));
        assert!(s.feedback.iter().any(|e| e.attacker == f.ids[6]));
    }
    s.conserve_observers = false;
    for step in 9..=12 {
        f.capture(&[(2,3,80)]);
        f.send(&mut s, &[]);
        assert_eq!(s.latest[3].health.unwrap().current, if step == 12 { 80 } else { 88 });
    }
}

#[test]
fn isolated_queue_spreads_ambient_damage_and_preserves_personal_and_critical_updates() {
    let mut f = Fixture::new();
    let mut s = sender();
    s.spread_observers = true;
    f.capture(&[]);
    f.send(&mut s, &[]);
    let mut done = [false; 4];
    for _ in 0..20 {
        f.capture(&[(1,0,91),(2,3,93),(4,5,19),(6,7,0)]);
        for i in 8..12 { f.hp(i, 89); }
        f.send(&mut s, &[f.ids[2]]);
        let hp = |i:usize| s.latest[i].health.unwrap().current;
        assert_eq!([hp(0),hp(3),hp(5),hp(7)],[91,93,19,0]);
        let mut new = 0;
        for (k,seen) in done.iter_mut().enumerate() {
            if hp(8+k)==89 && !*seen { *seen=true; new+=1; }
            if *seen { assert_eq!(hp(8+k),89); }
        }
        assert!(new<=1);
    }
    assert!(done.into_iter().all(|seen|seen));
}
