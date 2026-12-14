use super::{link::{Link, Samples, COUNT}, load::Trial};
use infinite_cluster::NodeCapacity;
use infinite_server::{CapacityPressure, DeploymentProfile};
use std::fmt::Write;

fn ms(value: u64) -> String {
    format!("{:.2}", value as f64 / 1000.0)
}

fn sample(label: &str, path: &Samples, attempted: usize) -> String {
    let value = |v: Option<u64>| v.map(ms).unwrap_or_else(|| "无样本".into());
    format!("# {label} 及时回复 {}/{attempted}，RTT 中位数 {} ms，P95 {} ms，相邻波动 P95 {} ms",
        path.received, value(path.median_us), value(path.p95_us), value(path.jitter_us))
}

fn unstable(t: &Trial) -> bool {
    t.tick.under_pressure || t.tick.missed_deadlines >= 2 || t.frame_p99_us >= 75_000
        || t.assessment.diagnostics.recurring_stalls()
        || matches!(t.assessment.estimate.pressure, Some(CapacityPressure::Scheduling | CapacityPressure::Cpu))
}

fn choose(trials: &[Trial]) -> &Trial {
    // Prefer parallel headroom on a near tie. Reject it for materially
    // worse pacing, command latency, or substantially higher coordinator cost.
    let one = &trials[0];
    let many = trials.last().unwrap();
    if unstable(one) != unstable(many) {
        return if unstable(one) { many } else { one };
    }
    if many.tick.missed_deadlines > one.tick.missed_deadlines.saturating_add(1)
        || many.frame_p99_us > one.frame_p99_us.saturating_add(10_000)
        || many.ack_p95_us > one.ack_p95_us.saturating_add(15_000)
        || many.assessment.estimate.compute_bps > one.assessment.estimate.compute_bps.saturating_add(1000)
    {
        one
    } else {
        many
    }
}

pub fn render(
    trials: &[Trial],
    capacity: NodeCapacity,
    mbps: Option<u32>,
    players: usize,
    seconds: u64,
    network: Result<&Link, &std::io::Error>,
) -> Result<String, String> {
    let mut out = String::new();
    writeln!(out, "# 无限引擎 {} 部署体检，{}，可用 CPU 预算 {} mCPU",
        env!("CARGO_PKG_VERSION"), std::env::consts::OS, capacity.total_cpu_millicores).unwrap();
    if cfg!(debug_assertions) {
        writeln!(out, "# 调试构建，仅供排查。正式评估请使用 --release。").unwrap();
    }
    writeln!(out, "# 合成负载为 4 张地图、{players} 人，每组 {seconds} 秒，模拟步长 50 ms。").unwrap();
    if let Some(rate) = mbps {
        writeln!(out, "# 标称 {rate} Mbps，按默认余量测试 {} kbps。", capacity.safe_egress_ceiling_kbps()).unwrap();
    } else {
        writeln!(out, "# 未指定购买带宽。按默认 5 Mbps 模拟，配置保留原值。可用 --mbps 填写实际值。").unwrap();
    }
    for t in trials {
        writeln!(out, "# {} 线程，地图步间隔 P99 {} ms，错过 {} 步，补回 {} 步，{} 次输入确认 P95 {} ms",
            t.workers, ms(t.frame_p99_us), t.tick.missed_deadlines,
            t.tick.recovered_steps, t.commands, ms(t.ack_p95_us)).unwrap();
        writeln!(out, "#   四图移动负载，{}", t.assessment).unwrap();
    }
    let best = choose(trials);
    let cpu_margin = if unstable(best) { 7000 } else { 8500 };
    writeln!(out, "# 建议使用 {} 个工作线程，CPU 安全水位 {}%。", best.workers, cpu_margin / 100).unwrap();
    if unstable(best) {
        writeln!(out, "# 调度或计算压力偏高，建议错峰复测并检查实例争用。").unwrap();
    }
    writeln!(out, "# 人数只反映当前合成场景，不能作为正式游戏硬上限。").unwrap();
    let Ok(link) = network else {
        writeln!(out, "# 网络测量失败，未生成可导入配置。").unwrap();
        return Ok(out);
    };
    if link.loopback {
        writeln!(out, "# 本机回环，仅验证本地协议栈，公网带宽和 UDP 质量未测。").unwrap();
    } else {
        writeln!(out, "# 配对路径，1 秒内收到回包视为及时。结果只适用于该路径。").unwrap();
    }
    writeln!(out, "{}", sample("TCP", &link.tcp, COUNT)).unwrap();
    writeln!(out, "{}", sample("UDP", &link.udp, link.udp_sent)).unwrap();
    if link.udp_sent > 0 {
        writeln!(out, "# UDP 未及时往返 {:.1}%（含丢失和超时）",
            100.0 * (link.udp_sent - link.udp.received) as f64 / link.udp_sent as f64).unwrap();
    }
    if link.udp_error {
        writeln!(out, "# UDP 套接字报错，样本不完整。请检查 UDP 通路。").unwrap();
    }
    if link.tcp.received < COUNT {
        writeln!(out, "# TCP 也有超时，请检查线路后复测。").unwrap();
    } else if link.prefer_tcp() {
        writeln!(out, "# UDP 回复不足或明显慢于 TCP，建议先使用 WebSocket。").unwrap();
    } else if !link.loopback && link.tcp.p95_us.is_some_and(|us| us >= 250_000) {
        writeln!(out, "# 往返时延偏高，建议检查跨区距离和高峰期延迟。").unwrap();
    } else if !link.loopback {
        writeln!(out, "# 可试用 WebTransport，保留 WebSocket 回退。").unwrap();
    }
    if !link.loopback {
        match link.upload_kbps {
            Some(rate) => {
                writeln!(out, "# 128 KiB 短时上传含确认约 {rate} kbps，不能代表持续带宽。").unwrap();
                if mbps.is_some() && rate < u64::from(capacity.safe_egress_ceiling_kbps()) {
                    writeln!(out, "# 短时上传低于模拟预算，请在高峰期复核带宽和延迟。").unwrap();
                }
            }
            None => writeln!(out, "# 上传未获确认，无法估计短时吞吐。").unwrap(),
        }
    }
    let profile = DeploymentProfile::new(
        best.workers,
        capacity.total_cpu_millicores.min(best.workers as u32 * 1000),
        mbps.map(|_| capacity.total_egress_kbps),
        cpu_margin,
    )?;
    writeln!(out, "# 建议配置，CPU 预算最多按本次选中的工作线程数计入。").unwrap();
    write!(out, "{profile}").unwrap();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinite_cluster::NodeId;
    use infinite_server::{CapacityAssessment, TickHealth, UnifiedEdgeConfig};

    fn trial(workers: usize, gap: u64) -> Trial {
        Trial {
            workers, frame_p99_us: gap, ack_p95_us: 60_000, commands: 750,
            tick: TickHealth::default(),
            assessment: infinite_server::CapacityReport {
                diagnostics: Default::default(),
                estimate: CapacityAssessment {
                    observed_ms: 8000, players: 64, recommended_players: Some(80), pressure: None,
                    compute_bps: 4000, motion_thinned: false, late_turns_bps: 0,
                    payload_kbps: 500, target_kbps: 4400, delayed_players_bps: 0, quic: None,
                },
            },
        }
    }

    fn healthy() -> Link {
        let path = Samples { received: COUNT, median_us: Some(5000),
            p95_us: Some(8000), jitter_us: Some(1000) };
        Link { tcp: path.clone(), udp: path, udp_sent: COUNT, udp_error: false,
            upload_kbps: Some(3000), loopback: false }
    }

    #[test]
    fn parallel_tie_but_not_a_stalled_parallel_trial_wins() {
        assert_eq!(choose(&[trial(1, 50_000), trial(2, 53_000)]).workers, 2);
        assert_eq!(choose(&[trial(1, 50_000), trial(2, 70_000)]).workers, 1);
        assert_eq!(choose(&[trial(1, 80_000), trial(2, 55_000)]).workers, 2);
        let mut recurring = trial(2, 51_000);
        recurring.assessment.diagnostics.stalled_windows = 2;
        assert_eq!(choose(&[trial(1, 50_000), recurring]).workers, 1);
    }

    #[test]
    fn generated_profile_is_importable_and_short_upload_never_changes_purchased_bandwidth() {
        let mut link = healthy();
        let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [8; 32]);
        let mut capacity = NodeCapacity::default();
        capacity.total_egress_kbps = 8000;
        let mut report = render(&[trial(2, 80_000)], capacity, Some(8), 64, 8, Ok(&link)).unwrap();
        crate::battle::append(&mut report, 16, capacity.safe_egress_ceiling_kbps(), capacity.total_egress_kbps);
        assert!(report.contains("短时上传低于模拟预算"));
        report.parse::<DeploymentProfile>().unwrap().apply(&mut cfg);
        assert_eq!(cfg.capacity.total_egress_kbps, 8000);
        assert_eq!(cfg.capacity.safe_cpu_watermark_bps, 7000);
        link.loopback = true;
        let local = render(&[trial(1, 51_000)], capacity, None, 64, 8, Ok(&link)).unwrap();
        assert!(local.contains("公网带宽和 UDP 质量未测"));
        assert!(!local.contains("短时上传"));
        assert!(!local.contains("total_egress_kbps"));
        local.parse::<DeploymentProfile>().unwrap().apply(&mut cfg);
        assert_eq!(cfg.capacity.total_egress_kbps, 8000);
        assert_eq!(cfg.worker_threads.get(), 1);
    }

    #[test]
    fn poor_udp_recommends_tcp_and_failed_pairing_is_not_importable() {
        let mut link = healthy();
        let render = |network| render(&[trial(2, 51_000)], NodeCapacity::default(), None, 64, 8, network).unwrap();
        link.udp.p95_us = Some(104_000);
        assert!(render(Ok(&link)).contains("建议先使用 WebSocket"));
        let failure = std::io::Error::other("unavailable");
        assert!(render(Err(&failure)).parse::<DeploymentProfile>().is_err());
    }
}
