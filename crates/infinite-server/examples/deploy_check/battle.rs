//! Controlled pair: change only the number of mutually visible groups.
use std::fmt::Write;

#[path = "../common/crowd.rs"]
mod crowd;

#[derive(Debug, Clone, Copy)]
struct Demand {
    plain: u64,
    packed: u64,
}

fn demand(players: usize, groups: usize) -> Demand {
    let (original, plain) = crowd::run(players, groups, true, false, false, None);
    let (decoded, packed) = crowd::run(players, groups, true, false, true, None);
    assert_eq!(original, decoded, "decoded battle subframes changed");
    Demand { plain, packed }
}

pub fn append(out: &mut String, players: usize, budget: u32) {
    // Four equal groups of pairs need a multiple of eight. Keep the requested
    // population for the separate live WebSocket tests.
    let n = players.next_multiple_of(8);
    let budget = u64::from(budget);
    let grouped = demand(n, 4);
    let dense = demand(n, 1);
    writeln!(out, "# 错时战斗对照，{n} 人（向上取 8 的倍数），应用层预算 {budget} kbps。").unwrap();
    writeln!(out, "# 四组分散，合包 {} kbps，合包并压缩 {} kbps。", grouped.plain, grouped.packed).unwrap();
    writeln!(out, "# 集中同屏，合包 {} kbps，合包并压缩 {} kbps。", dense.plain, dense.packed).unwrap();
    if grouped.packed > budget {
        writeln!(out, "# 分散战斗压缩后仍超预算，请减少同一出口的总人数或增加带宽。").unwrap();
    }
    if dense.packed > budget {
        writeln!(out, "# 同屏战斗带宽不足，压缩后仍超出 {} kbps。四图移动人数建议不适用于此负载。", dense.packed - budget).unwrap();
        // Use quadratic scaling only to choose a smaller test. Do not print
        // a population estimate unless it was actually measured.
        let candidate = (n as u64 * n as u64 * budget * 8 / 10 / dense.packed).isqrt() as usize;
        let smaller = (candidate / 8 * 8).max(8);
        let (_, measured) = crowd::run(smaller, 1, true, false, true, None);
        if measured <= budget {
            writeln!(out, "# 较小规模实测，{smaller} 人同屏压缩后 {measured} kbps，可从该规模开始联测。").unwrap();
        } else {
            writeln!(out, "# 降至 {smaller} 人同屏压缩后仍需 {measured} kbps，建议分流或增加带宽。").unwrap();
        }
    } else if dense.plain > budget {
        writeln!(out, "# 同屏战斗未压缩时超预算，请确认全链路压缩支持并复测。").unwrap();
    }
    writeln!(out, "# 按每步 50 ms 统计合成战斗，压缩列假定全部会话启用。未计公网封装与重传，未修改人数限制。").unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn density_changes_budget_decisions_and_records_the_rounded_workload() {
        let mut text = String::new();
        append(&mut text, 17, 1);
        assert!(text.contains("24 人") && text.contains("同屏战斗带宽不足"));
        assert!(text.contains("8 人同屏压缩后仍需"));
        assert!(text.lines().all(|s| s.starts_with("# ")));
        let mut good = String::new();
        append(&mut good, 16, 4400);
        assert!(!good.contains("不足") && !good.contains("超预算"));
    }
}
