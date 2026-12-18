//! Controlled pair: change only the number of mutually visible groups.
use std::fmt::Write;
use infinite_protocol::bundle::RecordPacking::{Off, V1, V2};

#[path = "../common/crowd.rs"]
mod crowd;

#[derive(Debug, Clone, Copy)]
struct Demand {
    plain: u64,
    legacy: u64,
    packed: u64,
}

fn demand(players: usize, groups: usize) -> Demand {
    let (original, plain) = crowd::run(players, groups, true, false, Off, None);
    let (old, legacy) = crowd::run(players, groups, true, false, V1, None);
    assert_eq!(original, old, "v1 decoded battle subframes changed");
    let (decoded, packed) = crowd::run(players, groups, true, false, V2, None);
    assert_eq!(original, decoded, "decoded battle subframes changed");
    Demand { plain, legacy, packed }
}

pub fn append(out: &mut String, players: usize, budget: u32, uplink: u32) {
    // Four equal groups of pairs need a multiple of eight. Keep the requested
    // population for the separate live WebSocket tests.
    let n = players.next_multiple_of(8);
    let budget = u64::from(budget);
    let grouped = demand(n, 4);
    let dense = demand(n, 1);
    writeln!(out, "# 错时战斗对照，{n} 人（向上取 8 的倍数），应用层预算 {budget} kbps。").unwrap();
    writeln!(out, "# 四组分散，合包 {} kbps，压缩 v1 为 {} kbps，v2 为 {} kbps。", grouped.plain, grouped.legacy, grouped.packed).unwrap();
    writeln!(out, "# 集中同屏固定频率，合包 {} kbps，压缩 v1 为 {} kbps，v2 为 {} kbps。", dense.plain, dense.legacy, dense.packed).unwrap();
    if grouped.packed > budget {
        writeln!(out, "# 分散战斗压缩后仍超预算，请减少同一出口的总人数或增加带宽。").unwrap();
    }
    if dense.packed > budget {
        writeln!(out, "# 固定频率同屏战斗带宽不足，v2 压缩后仍超出 {} kbps。四图移动人数建议不适用于此负载。", dense.packed - budget).unwrap();
        // Use quadratic scaling only to choose a smaller test. Do not print
        // a population estimate unless it was actually measured.
        let candidate = (n as u64 * n as u64 * budget * 8 / 10 / dense.packed).isqrt() as usize;
        let smaller = (candidate / 8 * 8).max(8);
        let (_, measured) = crowd::run(smaller, 1, true, false, V2, None);
        if measured <= budget {
            writeln!(out, "# 较小规模实测，{smaller} 人同屏压缩后 {measured} kbps，可从该规模开始联测。").unwrap();
        } else {
            writeln!(out, "# 降至 {smaller} 人同屏压缩后仍需 {measured} kbps，建议分流或增加带宽。").unwrap();
        }
    } else if dense.legacy > budget {
        writeln!(out, "# 同屏战斗使用 v1 时带宽不足，超出 {} kbps。请核实客户端版本和压缩启用率，混合接入时预留更多带宽。", dense.legacy - budget).unwrap();
    } else if dense.plain > budget {
        writeln!(out, "# 同屏战斗未压缩时超预算，请确认全链路压缩支持并复测。").unwrap();
    }
    if dense.packed <= budget && dense.packed * 10 > budget * 9 {
        writeln!(out, "# 同屏战斗 v2 余量不足一成，请降低同屏人数或增加出口余量，实测封装与重传开销。").unwrap();
    }
    writeln!(out, "# 上述固定频率对照仅计应用数据。以下为每步 50 ms、全员 v2、自动调节后的合成回放。").unwrap();
    for (name,boss) in [("玩家对战",false),("移动打首领（公开血量每秒两次）",true)] {
        let (payload,wire,delay)=crowd::budgeted(n,budget as u32,uplink,boss);
        writeln!(out, "# {name}，应用层 {payload} kbps，含 WSS 估算 {wire} kbps，排队 P95 {delay} ms。").unwrap();
        if wire>budget || delay>=100 {
            writeln!(out, "# {name} 带宽余量不足或排队过长，请降低同屏人数并复测。").unwrap();
        } else if wire * 10 > budget * 9 {
            writeln!(out, "# {name} 估算余量仅 {} kbps，不足一成。请先联测登录与备份，核对网卡出口。", budget - wire).unwrap();
        }
    }
    writeln!(out, "# 估算不含重传、组网和存档流量，不能作为人数上限。").unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "ordered feedback with and without transport overhead, run in release mode"]
    fn pressure_transitions_do_not_delay_personal_feedback() {
        for (players, mbps) in [(96,3.1), (100,3.3), (100,3.4), (104,3.6),
                                (108,3.7), (108,3.8), (112,3.9), (112,4.0)] {
            crowd::uplink(players, mbps);
        }
    }

    #[test]
    #[ignore = "six dense end-to-end replays, run in release mode"]
    fn five_mbit_dense_budget_preserves_room_for_transport() {
        for n in [96,100,104] {
            for boss in [false,true] {
                let (payload,wire,p95)=crowd::budgeted(n,4400,5000,boss);
                println!("players={n} boss={boss} payload={payload} wire={wire} queue_p95_ms={p95}");
                assert!(payload>0 && payload<wire && wire<=4400 && p95<100);
            }
        }
    }

    #[test]
    fn a_narrow_v2_fit_does_not_hide_a_legacy_shortfall() {
        let mut text = String::new();
        append(&mut text, 80, 4400, 5000);
        assert!(text.contains("使用 v1 时带宽不足"));
        assert!(text.contains("v2 余量不足一成"));
        assert!(text.contains("玩家对战 估算余量仅"));
        assert!(!text.contains("v2 压缩后仍超出"));
    }

    #[test]
    fn density_changes_budget_decisions_and_records_the_rounded_workload() {
        let mut text = String::new();
        append(&mut text, 17, 1, 2);
        assert!(text.contains("24 人") && text.contains("同屏战斗带宽不足"));
        assert!(text.contains("8 人同屏压缩后仍需"));
        assert!(text.lines().all(|s| s.starts_with("# ")));
        let mut good = String::new();
        append(&mut good, 16, 4400, 5000);
        assert_eq!(good.matches("含 WSS 估算").count(),2);
        assert!(!good.contains("不足") && !good.contains("超预算"));
    }
}
