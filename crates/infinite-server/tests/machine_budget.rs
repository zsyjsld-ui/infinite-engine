//! Two independent game processes on a single 3 Mbps host.
use infinite_cluster::NodeId;
use infinite_server::{machine, UnifiedEdgeConfig, UnifiedEdgeHost};
use std::{env, fs, process::Command, time::Duration};
use tokio::time::{sleep,timeout};

#[tokio::test]
async fn processes_share_the_physical_uplink_and_reclaim_a_lost_peer() {
    let var = "INFINITE_TEST_MACHINE_ROOT";
    let child = env::var_os(var);
    let root = child.as_ref().map(std::path::PathBuf::from).unwrap_or_else(||
        env::temp_dir().join(format!("machine-{:016x}", getrandom::u64().unwrap())));
    if child.is_none() { fs::create_dir(&root).unwrap(); }
    let coordination = machine::coordinate(&root).unwrap();
    let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [5;32]);
    cfg.capacity = cfg.capacity.with_egress_mbps(3).unwrap();
    let host = UnifiedEdgeHost::start(cfg).await.unwrap();
    let peer = child.is_none().then(|| {
        Command::new(env::current_exe().unwrap()).env(var,&root)
            .args(["--exact","processes_share_the_physical_uplink_and_reclaim_a_lost_peer","--nocapture"])
            .spawn().unwrap()
    });
    timeout(Duration::from_secs(10), async {
        loop {
            let s = machine::status();
            if s.processes == 2 && s.hosts == 2 && s.bulk_kbps == 660 && host.egress_health().target_kbps==1320 {
                eprintln!("two processes {s:?}");
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    }).await.unwrap();
    if let Some(mut other) = peer {
        fs::write(root.join("observed"),[]).unwrap();
        timeout(Duration::from_secs(12), async {
            loop {
                if let Some(status) = other.try_wait().unwrap() {
                    assert!(status.success());
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
            loop {
                let s = machine::status();
                if s.processes == 1 && s.hosts == 1 && s.bulk_kbps == 1320 && host.egress_health().target_kbps==2640 {
                    eprintln!("after peer exit {s:?}");
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
        }).await.unwrap();
        fs::remove_file(root.join("observed")).unwrap();
        drop(coordination);
        fs::remove_file(root.join("infinite-machine-v1.bin")).unwrap();
        fs::remove_dir(&root).unwrap();
    } else {
        timeout(Duration::from_secs(10), async {
            while !root.join("observed").exists() { sleep(Duration::from_millis(25)).await; }
        }).await.unwrap();
    }
    host.shutdown().await;
}
