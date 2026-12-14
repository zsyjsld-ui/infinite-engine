//! Run with cargo run --locked --release -p infinite-server --example deploy_check
#![forbid(unsafe_code)]
#[path = "deploy_check/battle.rs"]
mod battle;
#[path = "deploy_check/link.rs"]
mod link;
#[path = "deploy_check/load.rs"]
mod load;
#[path = "deploy_check/report.rs"]
mod report;

use infinite_cluster::NodeCapacity;
use std::{
    collections::BTreeMap,
    io::Write,
    net::{IpAddr, SocketAddr},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const USAGE: &str = "无限引擎部署体检
  deploy_check [--mbps 5] [--players 64] [--seconds 8] [--peer IP:端口] [--out 文件]
  deploy_check --listen 本机IP:端口 --allow 对端IP
默认仅使用回环，比较四张合成地图的工作线程配置。每组 7–60 秒，16–128 人。
另测分散和同屏战斗的应用层带宽，战斗人数向上取 8 的倍数。
--mbps 填购买的整 Mbps，不填则保留应用带宽设置。--out - 仅输出，不写文件。
跨机体检仅连接自有配对端，使用同端口 TCP 和 UDP。配对端 90 秒内等待一次连接。";

#[derive(Debug)]
enum Mode {
    Help,
    Listen(SocketAddr, IpAddr),
    Run {
        mbps: Option<u32>,
        players: usize,
        seconds: u64,
        peer: Option<SocketAddr>,
        out: Option<String>,
    },
}

fn address(text: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = text.parse().map_err(|_| "请填写具体 IP 和端口")?;
    if addr.port() == 0 || !unicast(addr.ip()) {
        return Err("需要单播 IP 和非零端口".into());
    }
    Ok(addr)
}

fn unicast(ip: IpAddr) -> bool {
    !ip.is_unspecified() && !ip.is_multicast()
        && !matches!(ip, IpAddr::V4(v) if v.is_broadcast())
        && !matches!(ip, IpAddr::V6(v) if v.to_ipv4_mapped().is_some())
}

fn parse(args: Vec<String>) -> Result<Mode, String> {
    if args.len() == 1 && matches!(args[0].as_str(), "-h" | "--help") {
        return Ok(Mode::Help);
    }
    let mut opts = BTreeMap::new();
    for pair in args.chunks(2) {
        if pair.len() != 2 || pair[1].is_empty() || pair[1].starts_with("--") {
            return Err(format!("参数缺少值，{}", pair[0]));
        }
        if opts.insert(pair[0].as_str(), pair[1].as_str()).is_some() {
            return Err(format!("重复参数 {}", pair[0]));
        }
    }
    let mode = if let Some(bind) = opts.remove("--listen") {
        let allow = opts.remove("--allow").ok_or("配对端需要 --allow 指定来源 IP")?
            .parse().map_err(|_| "来源 IP 无效")?;
        let bind = address(bind)?;
        if !unicast(allow) || bind.is_ipv4() != allow.is_ipv4() {
            return Err("请指定同一地址族的单播来源 IP".into());
        }
        Mode::Listen(bind, allow)
    } else {
        let players = opts.remove("--players").unwrap_or("64").parse().map_err(|_| "人数无效")?;
        let seconds = opts.remove("--seconds").unwrap_or("8").parse().map_err(|_| "时间无效")?;
        let mbps = opts.remove("--mbps").map(str::parse::<u32>).transpose().map_err(|_| "带宽无效")?;
        if !(16..=128).contains(&players) || !(7..=60).contains(&seconds)
            || mbps.is_some_and(|v| NodeCapacity::default().with_egress_mbps(v).is_none())
        {
            return Err("请检查人数、时间及带宽范围".into());
        }
        Mode::Run {
            mbps,
            players,
            seconds,
            peer: opts.remove("--peer").map(address).transpose()?,
            out: opts.remove("--out").map(str::to_owned),
        }
    };
    if !opts.is_empty() { return Err("未知或不兼容的命令参数".into()); }
    Ok(mode)
}

fn percentile(data: &mut [u64], p: usize) -> Option<u64> {
    if data.is_empty() { return None; }
    data.sort_unstable();
    Some(data[(p * data.len()).div_ceil(100) - 1])
}

fn cpu_budget(threads: usize, quota: &str) -> u32 {
    let visible = (threads.clamp(1, 4096) * 1000) as u32;
    let mut parts = quota.split_whitespace();
    let mut number = || parts.next()?.parse::<u64>().ok();
    match (number(), number()) {
        (Some(q), Some(period)) if q > 0 && period > 0 =>
            (q.saturating_mul(1000) / period).clamp(1, visible.into()) as u32,
        _ => visible,
    }
}

fn save(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = std::fs::File::create_new(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

async fn execute(mode: Mode) -> Result<(), String> {
    let (mbps, players, seconds, peer, out) = match mode {
        Mode::Help => { println!("{USAGE}"); return Ok(()); }
        Mode::Listen(addr, allow) => {
            let pair = link::Pair::bind(addr).await.map_err(|e| format!("无法绑定配对端，{e}"))?;
            eprintln!("等待配对，TCP 和 UDP 共用 {addr}，仅接受 {allow}");
            return pair.serve(allow).await.map_err(|e| format!("配对失败，{e}"));
        }
        Mode::Run { mbps, players, seconds, peer, out } => (mbps, players, seconds, peer, out),
    };
    let out = out.unwrap_or_else(|| {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        format!("infinite-deploy-{stamp}.toml")
    });
    if out != "-" && Path::new(&out).exists() {
        return Err("报告文件已存在，请另选 --out 路径".into());
    }
    let available = std::thread::available_parallelism().map(usize::from)
        .map_err(|e| format!("无法获取可用并行度，{e}"))?;
    #[cfg(target_os = "linux")]
    let quota = std::fs::read_to_string("/sys/fs/cgroup/cpu.max").unwrap_or_default();
    #[cfg(not(target_os = "linux"))]
    let quota = String::new();
    let cpu = cpu_budget(available, &quota);
    let mut capacity = NodeCapacity::default();
    if let Some(rate) = mbps {
        capacity = capacity.with_egress_mbps(rate).ok_or("带宽无效")?;
    }
    capacity.total_cpu_millicores = cpu;
    // Pair immediately so the operator can run long load trials without
    // expiring the other host's one-shot listener.
    eprintln!("正在检测 TCP 和 UDP 路径");
    let network = link::check(peer).await;
    if let Err(e) = &network {
        eprintln!("配对失败，{e}。继续本机检测");
    }
    let mut trials = Vec::new();
    let parallel = cpu.div_ceil(1000).min(4) as usize;
    for workers in 1..=parallel {
        if workers != 1 && workers != parallel { continue; }
        eprintln!("本机负载测试，{workers} 个工作线程，{players} 人，每组 {seconds} 秒");
        let mut trial = capacity;
        trial.total_cpu_millicores = cpu.min(workers as u32 * 1000);
        trials.push(load::run(trial, workers, players, seconds).await?);
    }
    let mut text = report::render(&trials, capacity, mbps, players, seconds, network.as_ref())?;
    if network.is_ok() {
        eprintln!("正在比较分散和集中同屏的战斗带宽");
        battle::append(&mut text, players, capacity.safe_egress_ceiling_kbps(), capacity.total_egress_kbps);
    }
    print!("{text}");
    if let Err(error) = network {
        return Err(format!("网络体检未完成，{error}。已显示本机数据，不写入配置"));
    }
    if out != "-" {
        save(Path::new(&out), &text).map_err(|e| format!("写入失败，{e}"))?;
        eprintln!("已保存 {out}，未修改运行中的服务");
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let result = match parse(std::env::args().skip(1).collect()) {
        Ok(mode) => execute(mode).await,
        Err(error) => Err(format!("{error}\n{USAGE}")),
    };
    if let Err(error) = result {
        eprintln!("体检未完成，{error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_limits_pairing_and_ambiguous_options_before_starting() {
        let args = |s: &str| parse(s.split_whitespace().map(str::to_owned).collect());
        assert!(matches!(args("").unwrap(), Mode::Run { mbps: None, peer: None, .. }));
        assert!(args("--mbps 5 --players 64 --out -").is_ok());
        assert!(args("--listen [::1]:3040 --allow ::1").is_ok());
        for bad in [
            "--players 129", "--players 15", "--seconds 6", "--seconds 61", "--mbps 0",
            "--mbps 4294967295", "--mbps 3 --mbps 5", "--peer 127.0.0.1:0",
            "--peer 255.255.255.255:50", "--peer 224.0.0.1:1", "--listen 127.0.0.1:5000",
            "--listen 0.0.0.0:50 --allow 127.0.0.1", "--allow ::1", "--out", "--unknown v",
            "--listen 127.0.0.1:5000 --allow 127.0.0.1 --players 32",
        ] {
            assert!(args(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn respects_fractional_cpu_quota_and_available_parallelism() {
        assert_eq!(cpu_budget(8, "150000 100000"), 1500);
        assert_eq!(cpu_budget(1, "150000 100000"), 1000);
        assert_eq!(cpu_budget(8, "max 100000"), 8000);
        assert_eq!(cpu_budget(2, ""), 2000);
        assert_eq!(cpu_budget(2, "1 0"), 2000);
        assert_eq!(cpu_budget(2, "50000 100000"), 500);
    }

    #[test]
    fn never_overwrites_existing_configuration() {
        let path = std::env::temp_dir().join(format!("deployment-{}-{}.toml", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        save(&path, "original").unwrap();
        assert_eq!(save(&path, "new").unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
        std::fs::remove_file(path).unwrap();
    }
}
