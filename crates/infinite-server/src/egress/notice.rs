//! Debounced operator events. Nothing here blocks simulation on a log sink.
use super::EgressHealth;
use infinite_cluster::{EgressShare, NodeId};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BandwidthState {
    Healthy,
    LocalLimit,
    SharedLimit,
    DelayedAcks,
}

/// A transition, not a per-tick log. Acknowledgement delay alone cannot
/// distinguish bandwidth loss from a long return path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BandwidthNotice {
    pub node_id: NodeId,
    pub state: BandwidthState,
    pub health: EgressHealth,
    pub shared: Option<EgressShare>,
}

impl fmt::Display for BandwidthNotice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self.state {
            BandwidthState::Healthy => "带宽压力已解除",
            BandwidthState::LocalLimit => "带宽不足，请检查本机出口或分配额度",
            BandwidthState::SharedLimit => "共享出口带宽不足，请检查同组流量或增加独立出口",
            BandwidthState::DelayedAcks => "多人确认持续延迟，请检查带宽、丢包与往返时延",
        };
        write!(f, "[infinite] 节点 {} {}，发送 {} kbps，目标 {} kbps，坐标间隔 {} 步",
            self.node_id.0, label, self.health.payload_kbps, self.health.target_kbps,
            self.health.coordinate_stride)?;
        if let Some(link) = self.shared {
            write!(f, "，出口组 {} 合计 {} kbps，安全预算 {} kbps",
                link.group_id, link.group_measured_kbps, link.group_safe_kbps)?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Alerts {
    active: Option<BandwidthState>,
    last_group: Option<(u32, u64)>,
    hot: u8,
    cool: u8,
}

impl Alerts {
    pub fn observe(
        &mut self,
        h: EgressHealth,
        link: Option<EgressShare>,
        delayed: bool,
        backlog: bool,
    ) -> Option<BandwidthState> {
        let group_full = link.is_some_and(|l| l.group_measured_kbps >= u64::from(l.group_safe_kbps));
        let group = link.map(|l| (l.group_id, l.report_ms));
        let fresh = self.last_group != group;
        self.last_group = group;
        let local = h.target_kbps > 0 && (h.payload_kbps > h.target_kbps || backlog);
        // A single group report can span several local sampling windows.
        if group_full && !fresh && !local && !delayed {
            return None;
        }
        let reason = if group_full {
            Some(BandwidthState::SharedLimit)
        } else if local {
            Some(BandwidthState::LocalLimit)
        } else if h.target_kbps > 0 && delayed {
            Some(BandwidthState::DelayedAcks)
        } else {
            None
        };
        if let Some(reason) = reason {
            self.cool = 0;
            self.hot = self.hot.saturating_add(1);
            if self.active.is_none() && (self.hot >= 2 || delayed) {
                self.active = Some(reason);
                return Some(reason);
            }
        } else {
            self.hot = 0;
            let group_cool = link.is_none_or(|l| {
                l.group_measured_kbps.saturating_mul(10) <= u64::from(l.group_safe_kbps) * 9
            });
            if group_cool && !h.saturated
                && u64::from(h.payload_kbps) * 10 <= u64::from(h.target_kbps) * 9
            {
                self.cool = self.cool.saturating_add(1);
                if self.cool >= 10 && self.active.take().is_some() {
                    return Some(BandwidthState::Healthy);
                }
            } else {
                self.cool = 0;
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::egress::{EgressController, SHARE_TTL_MS};

    fn share(ms: u64) -> EgressShare {
        EgressShare {
            node_id: NodeId(1),
            group_id: 3,
            group_safe_kbps: 4400,
            group_measured_kbps: 4600,
            target_kbps: 3300,
            fair_kbps: 2200,
            report_ms: ms,
        }
    }

    #[test]
    fn pressure_needs_confirmation_and_only_recovers_after_sustained_headroom() {
        let mut alerts = Alerts::default();
        let mut health = EgressController::new(3300).health;
        health.payload_kbps = 4000;
        assert_eq!(alerts.observe(health, None, false, false), None);
        health.payload_kbps = 100;
        assert_eq!(alerts.observe(health, None, false, false), None);
        for _ in 0..3 {
            assert_eq!(alerts.observe(health, Some(share(10)), false, false), None);
        }
        assert_eq!(
            alerts.observe(health, Some(share(11)), false, false),
            Some(BandwidthState::SharedLimit)
        );
        assert_eq!(alerts.observe(health, Some(share(12)), false, false), None);
        let mut link = share(13);
        link.group_measured_kbps = 4399;
        for _ in 0..12 {
            assert_eq!(alerts.observe(health, Some(link), false, false), None);
        }
        for _ in 0..9 {
            assert_eq!(alerts.observe(health, None, false, false), None);
        }
        assert_eq!(alerts.observe(health, None, false, false), Some(BandwidthState::Healthy));
        assert_eq!(alerts.observe(health, None, false, false), None);
        assert_eq!(alerts.observe(health, None, true, false), Some(BandwidthState::DelayedAcks));
    }

    #[test]
    fn borrowed_capacity_expires_without_disabling_the_local_ceiling() {
        let mut edge = EgressController::new(3000);
        edge.set_share(Some(share(10)), 10);
        assert_eq!(edge.health.target_kbps, 3000);
        edge.set_share(Some(share(10)), 11 + SHARE_TTL_MS);
        assert_eq!(edge.health.target_kbps, 2200);
        assert!(edge.current_share().is_none());
        edge.set_share(None, 12 + SHARE_TTL_MS);
        assert_eq!(edge.health.target_kbps, 3000);
    }
}
