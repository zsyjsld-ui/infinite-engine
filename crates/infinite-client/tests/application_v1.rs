use infinite_client::replica::{Client, Receipt};
use infinite_core::GridPosition as P;
use infinite_protocol::{
    asset::MapAsset,
    wire::{self},
};
use infinite_runtime::{Config, ControlToken, Input, MovementRuntime};
fn asset() -> Vec<u8> {
    let mut b = vec![0; 32 + 64 * 64 / 8];
    b[..8].copy_from_slice(b"IMAP\x01\x00\x03\x00");
    for (o, n) in [(8, 64u32), (12, 64), (16, 768), (20, 192)] {
        b[o..o + 4].copy_from_slice(&n.to_le_bytes());
    }
    for y in 8..22 {
        let i = y * 64 + 8;
        b[32 + i / 8] |= 1 << (i % 8);
    }
    b
}
fn token() -> ControlToken {
    ControlToken { id: 1, epoch: 19 }
}
fn setup(speed: u16) -> (MovementRuntime, Client) {
    let bytes = asset();
    let map = MapAsset::decode(&bytes).unwrap();
    let hash = map.hash;
    let mut r = MovementRuntime::new(
        map.map,
        Config {
            lease_ticks: 10000,
            navigation_work: 65536,
            ..Config::default()
        },
    )
    .unwrap();
    r.attach(token(), P { x: 2000, y: 2000 }, speed).unwrap();
    let mut c = Client::new(MapAsset::decode(&bytes).unwrap());
    c.receive(&wire::welcome(19, 1, 17, &hash), 0).unwrap();
    receive(&r, &mut c, 0);
    (r, c)
}
fn packet(r: &MovementRuntime) -> Vec<u8> {
    wire::state(
        r.view(1).unwrap(),
        r.checkpoint(1).unwrap().as_ref(),
        r.tick().0 * 50_000,
    )
}
fn receive(r: &MovementRuntime, c: &mut Client, t: u64) -> Receipt {
    c.receive(&packet(r), t).unwrap()
}

#[test]
fn a_display_window_can_be_disabled_without_changing_replay() {
    use infinite_client::replica::DisplayPredictionV1;
    for input in [
        Input::Direction { x: 32767, y: 0 },
        Input::RouteGoal(P { x: 3800, y: 2000 }),
    ] {
        let (_, mut a) = setup(1600);
        let (_, mut b) = setup(1600);
        a.set_display_prediction(DisplayPredictionV1 {
            direction_us: u64::MAX,
            route_us: u64::MAX,
        });
        assert_eq!(a.display_prediction(), DisplayPredictionV1::default());
        b.set_display_prediction(DisplayPredictionV1 {
            direction_us: 0,
            route_us: 0,
        });
        a.commit_sent(1, input, 0).unwrap();
        b.commit_sent(1, input, 0).unwrap();
        for i in 0..=40 {
            let x = a.sample(i * 10_000).unwrap();
            let y = b.sample(i * 10_000).unwrap();
            assert_eq!((x.logical, x.authoritative), (y.logical, y.authoritative));
            if i == 40 {
                assert!(x.presentation.x > y.presentation.x);
            }
        }
        assert_eq!(a.prediction_horizon_us(), b.prediction_horizon_us());
    }
}
