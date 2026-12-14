//! Replay real visibility packets under a deterministic delivery schedule.
//! Missing snapshots are skipped before encoding so no impossible delta is ACKed.
use infinite_client::visibility::RemoteSet;
use infinite_core::{
    CollisionMap, EntityId, GridPosition as P, MovementStatus, SpatialFrame, SyncSender, ViewRect,
    World,
};
use std::num::NonZeroU32;

fn n(x: u32) -> NonZeroU32 {
    NonZeroU32::new(x).unwrap()
}

struct Scene {
    world: World,
    actor: EntityId,
    map: CollisionMap,
    frame: SpatialFrame,
    sender: SyncSender,
    remote: RemoteSet,
}

impl Scene {
    fn new() -> Self {
        let mut world = World::default();
        let owner = world.spawn(P { x: 100, y: 100 }).unwrap();
        let actor = world.spawn(P { x: 512, y: 512 }).unwrap();
        Self {
            world, actor,
            map: CollisionMap::new(P { x: 0, y: 0 }, n(512), n(16), n(256)).unwrap(),
            frame: SpatialFrame::new(n(1024)),
            sender: SyncSender::new_compact_v3(42, None),
            remote: RemoteSet::new(42, owner),
        }
    }

    fn deliver(&mut self, tick: u64, pos: P, status: MovementStatus, at: u64) {
        while self.world.tick().0 < tick {
            self.world.advance_tick().unwrap();
        }
        self.world.set_directional_position(self.actor, pos, status).unwrap();
        self.frame.capture(&self.world).unwrap();
        let view = ViewRect { min: P { x: 0, y: 0 }, max: P { x: 130_000, y: 4000 } };
        let packet = self.sender.prepare(&self.frame, view).unwrap().unwrap();
        let ack = self.remote.apply(packet, &self.map, at).unwrap();
        self.sender.acknowledge_packet(&ack).unwrap();
    }

    fn sample(&mut self, now: u64) -> P {
        let (out, work) = self.remote.sample(&self.map, now, 256).unwrap();
        assert_eq!(out.len(), 1);
        assert!(work <= 256);
        assert!(self.map.is_walkable(out[0].position));
        out[0].position
    }
}

fn straight(tick: u64) -> P {
    P { x: 512 + tick as i32 * 160, y: 512 }
}

fn p95(mut values: Vec<i32>) -> i32 {
    values.sort_unstable();
    values[(values.len() * 95).div_ceil(100) - 1]
}

fn replay(stride: u64, delays_ms: &[u64], skip: u64) -> (usize, i32, i32) {
    let mut scene = Scene::new();
    let mut points = (0..=480).step_by(stride as usize).enumerate()
        .filter(|&(i, _)| skip == 0 || (i as u64 + 1) % skip != 0)
        .map(|(i, tick)| (tick, tick * 50_000 + delays_ms[i % delays_ms.len()] * 1000))
        .peekable();
    let mut prev = straight(0);
    let mut stalls = 0;
    let mut lag = Vec::new();
    let mut variation = Vec::new();
    for f in 0..=1440u64 {
        let now = f * 1_000_000 / 60;
        while let Some(&(tick, at)) = points.peek().filter(|&&(_, at)| at <= now) {
            scene.deliver(tick, straight(tick), MovementStatus::Moving, at);
            points.next();
        }
        let pos = scene.sample(now);
        if f > 180 {
            let dx = pos.x - prev.x;
            assert!((0..=73).contains(&dx), "unexpected move {dx} at {now}");
            stalls += usize::from(dx == 0);
            // Motion at 3200 units/s. Compare to live simulation including delivery lag.
            lag.push(((now * 3200 / 1_000_000) as i32 + 512 - pos.x) * 1000 / 3200);
            variation.push((dx - 53).abs());
        }
        prev = pos;
    }
    let (lag, variation) = (p95(lag), p95(variation));
    println!("stride={stride} skip={skip} stalls={stalls}/1260 lag_ms_p95={lag} step_error_p95={variation}");
    (stalls, lag, variation)
}

#[test]
fn motion_playout() {
    for (stride, max_lag) in [(1, 60), (2, 90), (4, 160), (6, 220), (12, 520)] {
        let (stalls, lag, variation) = replay(stride, &[0], 0);
        assert_eq!(stalls, 0);
        assert!(lag <= max_lag && variation <= 2);
    }
    for (stride, max_stalls, max_lag) in [(2, 0, 160), (6, 100, 480), (12, 110, 1060)] {
        let (stalls, lag, variation) = replay(stride, &[0, 45, 10, 80, 5, 0, 30, 15], 11);
        assert!(stalls <= max_stalls && lag <= max_lag);
        if stride == 2 {
            assert!(variation <= 5);
        }
    }
}

#[test]
fn short_final_stride_must_not_strand_buffered_motion() {
    let mut scene = Scene::new();
    let mut end = straight(48);
    end.x += 16;
    let mut last = straight(0);
    for frame in 0..=228 {
        let now = frame * 1_000_000 / 60;
        if frame <= 144 && frame % 36 == 0 {
            scene.deliver(frame / 3, straight(frame / 3), MovementStatus::Moving, now);
        } else if frame == 180 {
            scene.deliver(60, end, MovementStatus::Stopped, now);
        }
        let point = scene.sample(now);
        assert!(scene.map.segment_is_clear(last, point));
        last = point;
    }
    println!("stop_residual={}", last.x.abs_diff(end.x));
    assert_eq!(last, end);
}

#[test]
fn cadence_changes_resume_without_rewind_or_unbounded_prediction() {
    for fps in [30_u64, 60, 120] {
        let mut scene = Scene::new();
        let mut last = straight(0);
        let mut next = 0;
        for frame in 0..=13 * fps {
            let now = frame * 1_000_000 / fps;
            while next <= 200 && next * 50_000 <= now {
                scene.deliver(next, straight(next), MovementStatus::Moving, next * 50_000);
                next += if (24..144).contains(&next) { 12 } else { 1 };
            }
            let pos = scene.sample(now);
            assert_eq!(scene.sample(now), pos);
            assert!((0..=4320 / fps as i32 + 1).contains(&(pos.x - last.x)));
            if frame == 10 * fps {
                assert!(straight(200).x.abs_diff(pos.x) < 320, "late at {fps} FPS");
            }
            if frame >= 11 * fps {
                // An outage does not unlock more than 120 ms of speculation.
                assert_eq!(pos.x, straight(200).x + 384);
            }
            last = pos;
        }
        scene.deliver(260, straight(260), MovementStatus::Moving, 13_000_000);
        let resumed = scene.sample(13_000_000 + 1_000_000 / fps);
        assert!((1..=4320 / fps as i32 + 1).contains(&(resumed.x - last.x)));
    }
}

#[test]
fn merged_start_then_corner_and_stop_stay_on_the_clear_side_of_a_wall() {
    let mut scene = Scene::new();
    for y in 0..16 {
        scene.map.set_blocked(10, y, true).unwrap();
    }
    let origin = straight(0);
    let corner = straight(12);
    let end = P { x: corner.x, y: 1472 };
    scene.deliver(0, origin, MovementStatus::Stopped, 0);
    let mut last = scene.sample(0);
    for frame in 1..=156 {
        let now = frame * 1_000_000 / 60;
        match frame {
            36 => scene.deliver(12, corner, MovementStatus::Moving, now),
            72 => scene.deliver(18, end, MovementStatus::Moving, now),
            82 => scene.deliver(19, end, MovementStatus::Stopped, now),
            _ => {}
        }
        let point = scene.sample(now);
        assert!(scene.map.segment_is_clear(last, point));
        assert!(point.x < 2560);
        assert!(last.x.abs_diff(point.x) <= 73);
        assert!(last.y.abs_diff(point.y) <= 73);
        last = point;
    }
    assert_eq!(last, end);
}
