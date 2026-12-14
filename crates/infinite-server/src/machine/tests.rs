use super::*;

#[test]
fn foreground_shares_one_ceiling_and_reclaims_an_idle_hosts_share() {
    let machine = Arc::new(Machine::default());
    let a = machine.register(4400,1700,true);
    let b = machine.register(4400,1700,true);
    assert_eq!((a.foreground_limit(),b.foreground_limit()), (2200,2200));
    a.sample.lock().unwrap().load.foreground=3000;
    assert_eq!((a.foreground_limit(),b.foreground_limit()), (4125,275));
    b.sample.lock().unwrap().load.foreground=1000;
    let (x,y)=(a.foreground_limit(),b.foreground_limit());
    assert!(x>y && x+y<=4400);
    assert_eq!(machine.status().bulk_kbps,200);
    drop(a);
    assert_eq!(b.foreground_limit(),4400);
}

#[test]
fn sum_demand_limit_repair_and_release_retired_hosts() {
    let machine = Arc::new(Machine::default());
    let a = machine.register(4400, 1700, true);
    let b = machine.register(4400, 1700, true);
    let voter = machine.register(4400, 0, false);
    a.sample.lock().unwrap().load.foreground = 1200;
    b.sample.lock().unwrap().load.foreground = 800;
    assert_eq!(machine.status().bulk_kbps, 1200);
    let first = machine.repair().unwrap();
    assert!(voter.machine.repair().is_none());
    drop(first);
    a.sample.lock().unwrap().load.cpu = 1000;
    b.sample.lock().unwrap().load.cpu = 750;
    assert_eq!(machine.status().bulk_kbps, 300);
    assert!(machine.status().cpu_pressure);
    for pressure in [MEMORY, DISK] {
        a.sample.lock().unwrap().load.flags = pressure;
        assert!(machine.repair().is_none());
    }
    a.sample.lock().unwrap().load.flags = CONGESTED;
    assert_eq!(machine.status().bulk_kbps, 0);
    drop(a);
    assert_eq!(machine.status().bulk_kbps, 1800);
    b.sample.lock().unwrap().at = Instant::now() - Duration::from_secs(4);
    assert!(machine.status().congested);
    drop(b);
    assert_eq!(machine.status().bulk_kbps, 4400);
}

#[tokio::test]
async fn two_background_flows_draw_from_one_clock() {
    let machine = Arc::new(Machine::default());
    let a = machine.register(880, 1700, true);
    let b = machine.register(880, 1700, true);
    async fn download(m: &Machine) {
        let mut left = 32_768;
        while left > 0 {
            let (n, _) = m.clock.grant(left, 0, || m.status().bulk_kbps).await;
            assert!(n != 0);
            left -= n;
        }
    }
    let t = Instant::now();
    tokio::join!(download(&a.machine), download(&b.machine));
    assert!(t.elapsed() >= Duration::from_millis(1150));
}
