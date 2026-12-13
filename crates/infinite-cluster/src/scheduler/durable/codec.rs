//! Canonical, bounded journal rows. Lease keys and channel keys have independent
//! namespaces. Only changed rows participate in an assignment transaction.
use super::*;
use crate::world_topology::{
    ManagedMapRecord, MapChannelInstance, MapControlPolicy, VpcOverflowRelay,
};
use ControlError::{InvalidImage as BadImage, InvalidLayout as Bad};
use sha2::{Digest, Sha256};
use std::io::{Cursor, Read};

const META: RecordKey = RecordKey { table: 1, id: 0 };
const LEASE: u16 = 2;
const MAP: u16 = 3;
const CHANNEL: u16 = 4;
const RELAY: u16 = 5;
pub(super) const IMAGE: u16 = 6;
const BLOCK: usize = 65536;
pub(super) const MAX_IMAGE: usize = 32 * BLOCK;

pub(super) fn packed(k: ChannelKey) -> u64 {
    u64::from(k.map.0) << 16 | u64::from(k.channel.0)
}
pub(super) fn unpack(id: u64) -> Result<ChannelKey> {
    if id >> 48 != 0 || id as u16 == 0 {
        return Err(Bad);
    }
    Ok(ChannelKey {
        map: MapId((id >> 16) as u32),
        channel: ChannelId(id as u16),
    })
}

macro_rules! put {
    ($out:ident, $($field:expr),+ $(,)?) => {$( $out.extend(($field).to_le_bytes()); )+};
}

struct Reader<'a>(Cursor<&'a [u8]>);
impl Reader<'_> {
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut b = [0; N];
        self.0.read_exact(&mut b).map_err(|_| Bad)?;
        Ok(b)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes::<1>()?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.bytes()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.bytes()?))
    }
    fn flag(&mut self) -> Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Bad),
        }
    }
    fn node(&mut self) -> Result<Option<NodeId>> {
        Ok(if self.flag()? {
            Some(NodeId(self.u32()?))
        } else {
            None
        })
    }
    fn done(&self) -> Result<()> {
        if self.0.position() != self.0.get_ref().len() as u64 {
            return Err(Bad);
        }
        Ok(())
    }
}
fn node(b: &mut Vec<u8>, value: Option<NodeId>) {
    b.push(u8::from(value.is_some()));
    if let Some(n) = value {
        put!(b, n.0);
    }
}

fn metadata(layout: &Layout, next_id: u64, next_epoch: u64) -> Arc<[u8]> {
    let d = &layout.director;
    let t = &layout.topology;
    let h = &t.thresholds;
    let mut b = Vec::from(*b"ICD1");
    put!(
        b,
        next_id,
        next_epoch,
        t.next_map_epoch,
        d.heartbeat_timeout_ms,
        h.isolate_cpu_mcpu,
        h.isolate_egress_kbps,
        h.isolate_players,
        h.noisy_host_utilization_bps,
        h.noisy_neighbor_min_cpu_mcpu,
        h.remerge_cpu_mcpu,
        h.remerge_players,
        h.remerge_cooldown_ms
    );
    b.into()
}

fn lease_value(lease: &HostedLease, excluded: Option<NodeId>) -> Result<Arc<[u8]>> {
    let wire = lease.to_wire();
    if GameArchetype::from_code(wire.archetype_code) != lease.demand.archetype
        || excluded == Some(lease.node_id)
        || (excluded.is_some() && !wire.migratable)
    {
        return Err(Bad);
    }
    let mut b = wire.encode().to_vec();
    put!(b, lease.demand.ingress_kbps, lease.placed_at_ms);
    node(&mut b, excluded);
    Ok(b.into())
}

pub(super) fn lease_key(id: LeaseId) -> RecordKey {
    RecordKey {
        table: LEASE,
        id: id.0,
    }
}

pub(super) fn placement(layout: &Layout, lease: &HostedLease) -> Result<[Change; 2]> {
    Ok([
        Change {
            key: META,
            value: Some(metadata(
                layout,
                lease.lease_id.0 + 1,
                lease.lease_epoch + 1,
            )),
        },
        Change {
            key: lease_key(lease.lease_id),
            value: Some(lease_value(lease, None)?),
        },
    ])
}

pub(super) fn encode(layout: &Layout) -> Result<Records> {
    let d = &layout.director;
    let t = &layout.topology;
    let mut rows = Records::from([(META, metadata(layout, d.next_lease_id, d.next_epoch))]);
    // Nonzero metadata IDs hold optional, independently replaceable links.
    // The hot two-row placement transaction never rewrites the membership.
    for (&id, group) in &d.links.groups {
        let mut bytes = Vec::from(*b"IEG1");
        put!(bytes, group.safe_kbps);
        for node in group.members.keys() {
            put!(bytes, node.0);
        }
        rows.insert(RecordKey { table: META.table, id: u64::from(id) }, bytes.into());
    }
    let mut epochs = BTreeSet::new();
    for (&id, &owner) in &d.lease_index {
        let lease = d.current_lease(id).ok_or(Bad)?;
        if id.0 == 0
            || id.0 >= d.next_lease_id
            || lease.lease_id != id
            || lease.node_id != owner
            || lease.lease_epoch == 0
            || lease.lease_epoch >= d.next_epoch
            || !epochs.insert(lease.lease_epoch)
        {
            return Err(Bad);
        }
        rows.insert(
            lease_key(id),
            lease_value(lease, d.gateway_exclusions.get(&id).copied())?,
        );
    }
    epochs.clear();
    let mut associated = BTreeSet::new();
    for (&map, m) in &t.maps {
        if m.name.len() > u16::MAX as usize - 64 || !m.channels.contains_key(&ChannelId::PRIMARY) {
            return Err(Bad);
        }
        let mut b = Vec::new();
        put!(b, m.colocated_home_node.0, m.next_channel_num);
        match m.scaling_mode {
            MapScalingMode::SingleWorldFanout {
                max_direct_public_players,
                overflow_relay_slice_players,
                max_total_world_players,
            } => {
                b.push(0);
                put!(
                    b,
                    max_direct_public_players,
                    overflow_relay_slice_players,
                    max_total_world_players
                );
            }
            MapScalingMode::DynamicChannelSplit {
                soft_players_per_channel,
                hard_players_per_channel,
                max_channels,
                empty_retire_ms,
            } => {
                b.push(1);
                put!(
                    b,
                    soft_players_per_channel,
                    hard_players_per_channel,
                    max_channels,
                    empty_retire_ms
                );
            }
        }
        match m.control_policy {
            MapControlPolicy::Auto => b.push(0),
            MapControlPolicy::ManualPinnedColocated => b.push(1),
            MapControlPolicy::ManualPinnedDedicated { preferred_node } => {
                b.push(2);
                node(&mut b, preferred_node);
            }
        }
        b.extend(m.name.as_bytes());
        rows.insert(
            RecordKey {
                table: MAP,
                id: u64::from(map.0),
            },
            b.into(),
        );
        for (&channel, ch) in &m.channels {
            if channel.0 == 0
                || channel.0 >= m.next_channel_num
                || ch.channel_id != channel
                || ch.map_epoch == 0
                || ch.map_epoch >= t.next_map_epoch
                || !epochs.insert(ch.map_epoch)
                || ch.is_dedicated != ch.dedicated_lease.is_some()
            {
                return Err(Bad);
            }
            let id = packed(ChannelKey { map, channel });
            if let Some(lease) = ch.dedicated_lease {
                let assignment = d.current_lease(lease).ok_or(Bad)?;
                if assignment.node_id != ch.authority_node
                    || assignment.demand.archetype != GameArchetype::OpenWorldDedicatedMap
                    || assignment.demand.migratable
                    || !associated.insert(lease)
                {
                    return Err(Bad);
                }
            } else if ch.authority_node != m.colocated_home_node || channel != ChannelId::PRIMARY {
                return Err(Bad);
            }
            let mut b = Vec::new();
            put!(
                b,
                ch.map_epoch,
                ch.authority_node.0,
                ch.dedicated_lease.map_or(0, |id| id.0),
                ch.active_players,
                ch.active_monsters,
                ch.measured_cpu_mcpu,
                u8::from(ch.draining)
            );
            // Ordinary channels keep their exact original representation.
            // Legacy readers reject the extra byte instead of routing a failed map.
            if let Some(phase) = layout.recovery.get(&ChannelKey { map, channel }) {
                b.push(match phase {
                    RecoveryPhase::Isolated => 1,
                    RecoveryPhase::Restoring => 2,
                    RecoveryPhase::Activating => 3,
                });
            }
            rows.insert(RecordKey { table: CHANNEL, id }, b.into());
            for relay in &ch.vpc_relays {
                let lease = d.current_lease(relay.lease_id).ok_or(Bad)?;
                if lease.node_id == ch.authority_node
                    || !lease.demand.migratable
                    || lease.demand.archetype != GameArchetype::OpenWorldGatewayShard
                    || !associated.insert(relay.lease_id)
                    || relay.assigned_players > relay.slice_capacity_players
                    || d.gateway_exclusions.get(&relay.lease_id) != Some(&ch.authority_node)
                {
                    return Err(Bad);
                }
                let mut b = Vec::new();
                put!(b, id, relay.slice_capacity_players, relay.assigned_players);
                rows.insert(
                    RecordKey {
                        table: RELAY,
                        id: relay.lease_id.0,
                    },
                    b.into(),
                );
            }
        }
    }
    Ok(rows)
}

pub(super) fn offline(d: &mut ClusterDirector, node: NodeId) {
    if !d.nodes.contains_key(&node) {
        d.register_node(node, "", NodeCapacity::default(), 0);
        d.nodes.get_mut(&node).unwrap().lifecycle = NodeLifecycle::Offline;
    }
}

pub(super) fn decode(records: &Records) -> Result<Layout> {
    let mut r = Reader(Cursor::new(records.get(&META).ok_or(Bad)?));
    if r.bytes::<4>()? != *b"ICD1" {
        return Err(Bad);
    }
    let (lease, epoch, map_epoch, timeout) = (r.u64()?, r.u64()?, r.u64()?, r.u64()?);
    if lease == 0 || epoch == 0 || map_epoch == 0 || timeout < 1000 || lease > epoch {
        return Err(Bad);
    }
    let mut d = ClusterDirector::new(timeout);
    d.next_lease_id = lease;
    d.next_epoch = epoch;
    let mut t = WorldMapTopologyController::new(AutoMapThresholds {
        isolate_cpu_mcpu: r.u32()?,
        isolate_egress_kbps: r.u32()?,
        isolate_players: r.u16()?,
        noisy_host_utilization_bps: r.u16()?,
        noisy_neighbor_min_cpu_mcpu: r.u32()?,
        remerge_cpu_mcpu: r.u32()?,
        remerge_players: r.u16()?,
        remerge_cooldown_ms: r.u64()?,
    });
    t.next_map_epoch = map_epoch;
    r.done()?;
    let mut recovery = BTreeMap::new();
    for (&key, value) in records {
        if key == META || key.table >= IMAGE {
            continue;
        }
        let mut r = Reader(Cursor::new(value));
        match key.table {
            table if table == META.table => {
                if r.bytes::<4>()? != *b"IEG1" {
                    return Err(Bad);
                }
                let group = u32::try_from(key.id).map_err(|_| Bad)?;
                let safe = r.u32()?;
                let mut members = Vec::new();
                while r.0.position() < value.len() as u64 {
                    members.push(NodeId(r.u32()?));
                }
                if !d.set_shared_egress(group, safe, &members) {
                    return Err(Bad);
                }
            }
            LEASE => {
                let wire =
                    WorkloadLeaseWire::decode(&r.bytes::<{ WorkloadLeaseWire::ENCODED_BYTES }>()?)
                        .map_err(|_| Bad)?;
                let id = LeaseId(key.id);
                let owner = NodeId(wire.target_node_id);
                let demand = WorkloadDemand {
                    archetype: GameArchetype::from_code(wire.archetype_code),
                    expected_players: wire.expected_players,
                    cpu_millicores: wire.cpu_millicores,
                    egress_kbps: wire.egress_kbps,
                    memory_mib: wire.memory_mib,
                    migratable: wire.migratable,
                    ingress_kbps: r.u32()?,
                };
                offline(&mut d, owner);
                d.nodes.get_mut(&owner).unwrap().leases.insert(
                    id,
                    HostedLease {
                        lease_id: id,
                        lease_epoch: wire.lease_epoch,
                        node_id: owner,
                        demand,
                        placed_at_ms: r.u64()?,
                    },
                );
                d.lease_index.insert(id, owner);
                if let Some(excluded) = r.node()? {
                    d.gateway_exclusions.insert(id, excluded);
                }
            }
            MAP => {
                let map = MapId(key.id.try_into().map_err(|_| Bad)?);
                let home = NodeId(r.u32()?);
                let next_channel_num = r.u16()?;
                let scaling_mode = match r.u8()? {
                    0 => MapScalingMode::SingleWorldFanout {
                        max_direct_public_players: r.u16()?,
                        overflow_relay_slice_players: r.u16()?,
                        max_total_world_players: r.u16()?,
                    },
                    1 => MapScalingMode::DynamicChannelSplit {
                        soft_players_per_channel: r.u16()?,
                        hard_players_per_channel: r.u16()?,
                        max_channels: r.u16()?,
                        empty_retire_ms: r.u64()?,
                    },
                    _ => return Err(Bad),
                };
                let control_policy = match r.u8()? {
                    0 => MapControlPolicy::Auto,
                    1 => MapControlPolicy::ManualPinnedColocated,
                    2 => MapControlPolicy::ManualPinnedDedicated {
                        preferred_node: r.node()?,
                    },
                    _ => return Err(Bad),
                };
                let mut name = String::new();
                r.0.read_to_string(&mut name).map_err(|_| Bad)?;
                t.maps.insert(
                    map,
                    ManagedMapRecord {
                        name,
                        scaling_mode,
                        control_policy,
                        colocated_home_node: home,
                        next_channel_num,
                        channels: BTreeMap::new(),
                        growth: BTreeMap::new(),
                    },
                );
            }
            CHANNEL => {
                let k = unpack(key.id)?;
                let map_epoch = r.u64()?;
                let owner = NodeId(r.u32()?);
                offline(&mut d, owner);
                let lease = r.u64()?;
                t.maps.get_mut(&k.map).ok_or(Bad)?.channels.insert(
                    k.channel,
                    MapChannelInstance {
                        channel_id: k.channel,
                        map_epoch,
                        authority_node: owner,
                        is_dedicated: lease != 0,
                        dedicated_lease: (lease != 0).then_some(LeaseId(lease)),
                        active_players: r.u16()?,
                        active_monsters: r.u16()?,
                        measured_cpu_mcpu: r.u32()?,
                        draining: r.flag()?,
                        empty_since_ms: None,
                        quiet_since_ms: None,
                        vpc_relays: Vec::new(),
                    },
                );
                if r.0.position() < value.len() as u64 {
                    let phase = match r.u8()? {
                        1 => RecoveryPhase::Isolated,
                        2 if lease != 0 => RecoveryPhase::Restoring,
                        3 if lease != 0 => RecoveryPhase::Activating,
                        _ => return Err(Bad),
                    };
                    recovery.insert(k, phase);
                }
            }
            RELAY => {
                let k = unpack(r.u64()?)?;
                let id = LeaseId(key.id);
                let relay_node = d.current_lease(id).ok_or(Bad)?.node_id;
                t.maps
                    .get_mut(&k.map)
                    .and_then(|m| m.channels.get_mut(&k.channel))
                    .ok_or(Bad)?
                    .vpc_relays
                    .push(VpcOverflowRelay {
                        lease_id: id,
                        relay_node,
                        slice_capacity_players: r.u16()?,
                        assigned_players: r.u16()?,
                    });
            }
            _ => return Err(Bad),
        }
        r.done()?;
    }
    let layout = Layout {
        recovery,
        director: d,
        topology: t,
    };
    // Re-encode to validate owner links, high-water marks and canonical wire bytes.
    if !encode(&layout)?
        .iter()
        .eq(records.iter().take_while(|(k, _)| k.table < IMAGE))
    {
        return Err(Bad);
    }
    Ok(layout)
}

fn image_key(k: ChannelKey, part: u16) -> RecordKey {
    RecordKey {
        table: IMAGE + part,
        id: packed(k),
    }
}

fn header(records: &Records, authority: Authority) -> Result<Option<(ImageStamp, usize)>> {
    let Some(bytes) = records.get(&image_key(authority.key, 0)) else {
        return Ok(None);
    };
    let mut r = Reader(Cursor::new(bytes));
    let revision = r.u64()?;
    let size = r.u32()? as usize;
    let digest = r.bytes::<32>()?;
    r.done()?;
    if revision == 0 || !(1..=MAX_IMAGE).contains(&size) {
        return Err(BadImage);
    }
    Ok(Some((
        ImageStamp {
            authority,
            revision,
            digest,
        },
        size,
    )))
}

pub(super) fn stamp(records: &Records, authority: Authority) -> Result<Option<ImageStamp>> {
    Ok(header(records, authority)?.map(|(stamp, _)| stamp))
}

pub(super) fn read_image(records: &Records, authority: Authority) -> Result<MapImage> {
    let (stamp, len) = header(records, authority)?.ok_or(ControlError::MissingImage)?;
    let mut bytes = Vec::with_capacity(len);
    for part in 1..=len.div_ceil(BLOCK) {
        let block = records
            .get(&image_key(authority.key, part as u16))
            .ok_or(BadImage)?;
        if block.len() != (len - bytes.len()).min(BLOCK) {
            return Err(BadImage);
        }
        bytes.extend(block.as_ref());
    }
    if <[u8; 32]>::from(Sha256::digest(&bytes)) != stamp.digest {
        return Err(BadImage);
    }
    Ok(MapImage { stamp, bytes })
}

pub(super) fn validate_images(layout: &Layout, records: &Records) -> Result<()> {
    let mut expected = 0;
    let mut actual = 0;
    for key in records
        .keys()
        .filter(|k| (IMAGE..super::events::HEAD).contains(&k.table))
    {
        actual += 1;
        if key.table == IMAGE {
            let owner = layout.authority(unpack(key.id)?).ok_or(BadImage)?;
            // Verify the base and replay any tail once, even on cold start.
            expected += 1 + super::events::read(records, owner)?
                .bytes
                .len()
                .div_ceil(BLOCK);
        }
    }
    if expected != actual {
        return Err(BadImage);
    }
    Ok(())
}

pub(super) fn save_image(
    records: &Records,
    authority: Authority,
    revision: u64,
    bytes: &[u8],
) -> Result<(ImageStamp, Vec<Change>)> {
    if revision == 0 || !(1..=MAX_IMAGE).contains(&bytes.len()) {
        return Err(BadImage);
    }
    let digest = Sha256::digest(bytes).into();
    let new = ImageStamp {
        authority,
        revision,
        digest,
    };
    let mut previous = 0;
    if let Some((old, len)) = header(records, authority)? {
        if new == old {
            return Ok((new, vec![]));
        }
        if revision <= old.revision {
            return Err(BadImage);
        }
        previous = len.div_ceil(BLOCK);
    }
    let mut b = Vec::new();
    put!(b, revision, bytes.len() as u32);
    b.extend(digest);
    let mut changes = vec![Change {
        key: image_key(authority.key, 0),
        value: Some(Arc::from(b)),
    }];
    for (i, part) in bytes.chunks(BLOCK).enumerate() {
        let key = image_key(authority.key, (i + 1) as u16);
        if records.get(&key).map(AsRef::as_ref) != Some(part) {
            changes.push(Change {
                key,
                value: Some(Arc::from(part)),
            });
        }
    }
    for part in bytes.len().div_ceil(BLOCK) + 1..=previous {
        changes.push(Change {
            key: image_key(authority.key, part as u16),
            value: None,
        });
    }
    Ok((new, changes))
}
