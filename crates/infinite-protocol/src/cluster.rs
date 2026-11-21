//! `NC01` binary wire codecs for multi-server cluster telemetry, workload leases,
//! graceful node draining, and zero-downtime client gateway redirection.
//! Pure byte codecs — no sockets, clocks, or OS dependencies (WASM-clean).

pub const CLUSTER_MAGIC: [u8; 4] = *b"NC01";
pub const MAX_REDIRECT_ENDPOINT_BYTES: usize = 128;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClusterFrameKind {
    EdgeHeartbeat = 1,
    GatewayRedirect = 2,
    WorkloadLease = 3,
    DrainDirective = 4,
    MapCutoverRedirect = 5,
    ClientTicketHello = 6,
    ClientRedirectResume = 7,
    GuestRedirectResume = 8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClusterWireError {
    TooShort,
    InvalidMagic,
    UnknownKind(u8),
    EndpointTooLong,
    InvalidUtf8,
    TrailingBytes,
}

/// Real-time telemetry frame (`46` bytes) sent from an edge sub-server to `ClusterDirector`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeHeartbeatWire {
    pub node_id: u32,
    pub lifecycle_code: u8,
    pub measured_cpu_millicores: u32,
    pub measured_egress_kbps: u32,
    pub measured_ingress_kbps: u32,
    pub used_memory_mib: u32,
    pub active_match_rooms: u16,
    pub active_gateway_conns: u16,
    pub reserved_cpu_millicores: u32,
    pub reserved_egress_kbps: u32,
    pub timestamp_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NormalizedGuestStats {
    pub profession_code: u16,
    pub effective_max_hp: u32,
    pub effective_attack: u32,
    pub effective_defense: u32,
    pub effective_move_speed_bps: u16,
}

impl NormalizedGuestStats {
    pub const BYTES: usize = 16;

    pub fn encode(self) -> [u8; Self::BYTES] {
        let mut bytes = [0; Self::BYTES];
        bytes[..2].copy_from_slice(&self.profession_code.to_le_bytes());
        bytes[2..6].copy_from_slice(&self.effective_max_hp.to_le_bytes());
        bytes[6..10].copy_from_slice(&self.effective_attack.to_le_bytes());
        bytes[10..14].copy_from_slice(&self.effective_defense.to_le_bytes());
        bytes[14..].copy_from_slice(&self.effective_move_speed_bps.to_le_bytes());
        bytes
    }

    fn decode_optional(bytes: &[u8]) -> Result<Option<Self>, ClusterWireError> {
        if bytes.is_empty() { return Ok(None); }
        if bytes.len() < Self::BYTES { return Err(ClusterWireError::TooShort); }
        if bytes.len() > Self::BYTES { return Err(ClusterWireError::TrailingBytes); }
        Ok(Some(Self {
            profession_code: u16::from_le_bytes(bytes[..2].try_into().unwrap()),
            effective_max_hp: u32::from_le_bytes(bytes[2..6].try_into().unwrap()),
            effective_attack: u32::from_le_bytes(bytes[6..10].try_into().unwrap()),
            effective_defense: u32::from_le_bytes(bytes[10..14].try_into().unwrap()),
            effective_move_speed_bps: u16::from_le_bytes(bytes[14..].try_into().unwrap()),
        }))
    }
}

/// Gateway migration notice with a 54-byte header, endpoint and optional 16-byte guest profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GatewayRedirectWire {
    pub target_node_id: u32,
    pub lease_epoch: u64,
    pub grace_deadline_ms: u32,
    pub resume_ticket_mac: [u8; 32],
    pub guest_stats: Option<NormalizedGuestStats>,
    pub ws_endpoint: String,
}

/// Placement lease frame (`46` bytes) assigning a match room or gateway slice to a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkloadLeaseWire {
    pub lease_id: u64,
    pub target_node_id: u32,
    pub archetype_code: u16,
    pub expected_players: u16,
    pub cpu_millicores: u32,
    pub egress_kbps: u32,
    pub memory_mib: u32,
    pub migratable: bool,
    pub lease_epoch: u64,
}

/// Smooth scale-in drain directive (`21` bytes) halting new placements on a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrainDirectiveWire {
    pub target_node_id: u32,
    pub drain_epoch: u64,
    pub hard_deadline_ms: u32,
}

/// Map cutover notice with a 68-byte header, endpoint and optional 16-byte guest profile.
/// - Direct dedicated map connection when `ingress_gateway_node_id == authority_node_id`;
/// - Borrowed 5M public bandwidth over free internal VPC when `ingress_gateway_node_id != authority_node_id`!
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MapCutoverRedirectWire {
    pub map_id: u32,
    pub channel_id: u16,
    pub new_map_epoch: u64,
    pub authority_node_id: u32,
    pub ingress_gateway_node_id: u32,
    pub transfer_lease_id: u64,
    pub resume_ticket_mac: [u8; 32],
    pub guest_stats: Option<NormalizedGuestStats>,
    pub ws_endpoint: String,
}

/// Client-to-Edge single-port WebSocket admission handshake (`83` bytes fixed) presenting a
/// `ClusterPlacementTicket` signed by `ClusterDirector`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientTicketHelloWire {
    pub lease_id: u64,
    pub node_id: u32,
    pub account_id: u64,
    pub archetype_code: u16,
    pub lease_epoch: u64,
    pub issued_ms: u64,
    pub expires_ms: u64,
    pub signature: [u8; 32],
}

/// Handover with the MAC received in a gateway or map redirect. Local resumes use 76 bytes.
/// A guest resume adds its 4-byte realm and 16-byte approved profile. The older 80-byte
/// guest frame can still be decoded so admission can reject the missing profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientRedirectResumeWire {
    pub is_map_cutover: bool,
    pub channel_id: u16,
    pub account_id: u64,
    pub lease_id: u64,
    pub epoch: u64,
    pub target_node_id: u32,
    pub authority_node_id: u32,
    pub aux_u32: u32,
    pub resume_ticket_mac: [u8; 32],
    pub guest_stats: Option<NormalizedGuestStats>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClusterWireFrame {
    EdgeHeartbeat(EdgeHeartbeatWire),
    GatewayRedirect(GatewayRedirectWire),
    WorkloadLease(WorkloadLeaseWire),
    DrainDirective(DrainDirectiveWire),
    MapCutoverRedirect(MapCutoverRedirectWire),
    ClientTicketHello(ClientTicketHelloWire),
    ClientRedirectResume(ClientRedirectResumeWire),
    GuestRedirectResume { resume: ClientRedirectResumeWire, home_realm: u32 },
}

impl EdgeHeartbeatWire {
    pub const ENCODED_BYTES: usize = 46;

    pub fn encode(&self) -> [u8; Self::ENCODED_BYTES] {
        let mut buf = [0u8; Self::ENCODED_BYTES];
        buf[0..4].copy_from_slice(&CLUSTER_MAGIC);
        buf[4] = ClusterFrameKind::EdgeHeartbeat as u8;
        buf[5..9].copy_from_slice(&self.node_id.to_le_bytes());
        buf[9] = self.lifecycle_code;
        buf[10..14].copy_from_slice(&self.measured_cpu_millicores.to_le_bytes());
        buf[14..18].copy_from_slice(&self.measured_egress_kbps.to_le_bytes());
        buf[18..22].copy_from_slice(&self.measured_ingress_kbps.to_le_bytes());
        buf[22..26].copy_from_slice(&self.used_memory_mib.to_le_bytes());
        buf[26..28].copy_from_slice(&self.active_match_rooms.to_le_bytes());
        buf[28..30].copy_from_slice(&self.active_gateway_conns.to_le_bytes());
        buf[30..34].copy_from_slice(&self.reserved_cpu_millicores.to_le_bytes());
        buf[34..38].copy_from_slice(&self.reserved_egress_kbps.to_le_bytes());
        buf[38..46].copy_from_slice(&self.timestamp_ms.to_le_bytes());
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ClusterWireError> {
        if bytes.len() < Self::ENCODED_BYTES {
            return Err(ClusterWireError::TooShort);
        }
        if bytes.len() > Self::ENCODED_BYTES {
            return Err(ClusterWireError::TrailingBytes);
        }
        if bytes[0..4] != CLUSTER_MAGIC {
            return Err(ClusterWireError::InvalidMagic);
        }
        if bytes[4] != ClusterFrameKind::EdgeHeartbeat as u8 {
            return Err(ClusterWireError::UnknownKind(bytes[4]));
        }
        Ok(Self {
            node_id: u32::from_le_bytes(bytes[5..9].try_into().unwrap()),
            lifecycle_code: bytes[9],
            measured_cpu_millicores: u32::from_le_bytes(bytes[10..14].try_into().unwrap()),
            measured_egress_kbps: u32::from_le_bytes(bytes[14..18].try_into().unwrap()),
            measured_ingress_kbps: u32::from_le_bytes(bytes[18..22].try_into().unwrap()),
            used_memory_mib: u32::from_le_bytes(bytes[22..26].try_into().unwrap()),
            active_match_rooms: u16::from_le_bytes(bytes[26..28].try_into().unwrap()),
            active_gateway_conns: u16::from_le_bytes(bytes[28..30].try_into().unwrap()),
            reserved_cpu_millicores: u32::from_le_bytes(bytes[30..34].try_into().unwrap()),
            reserved_egress_kbps: u32::from_le_bytes(bytes[34..38].try_into().unwrap()),
            timestamp_ms: u64::from_le_bytes(bytes[38..46].try_into().unwrap()),
        })
    }
}

impl GatewayRedirectWire {
    pub const HEADER_BYTES: usize = 54;

    pub fn encode(&self) -> Result<Vec<u8>, ClusterWireError> {
        let ep = self.ws_endpoint.as_bytes();
        if ep.len() > MAX_REDIRECT_ENDPOINT_BYTES {
            return Err(ClusterWireError::EndpointTooLong);
        }
        let mut out = Vec::with_capacity(Self::HEADER_BYTES + ep.len());
        out.extend_from_slice(&CLUSTER_MAGIC);
        out.push(ClusterFrameKind::GatewayRedirect as u8);
        out.extend_from_slice(&self.target_node_id.to_le_bytes());
        out.extend_from_slice(&self.lease_epoch.to_le_bytes());
        out.extend_from_slice(&self.grace_deadline_ms.to_le_bytes());
        out.extend_from_slice(&self.resume_ticket_mac);
        out.push(ep.len() as u8);
        out.extend_from_slice(ep);
        if let Some(stats) = self.guest_stats { out.extend_from_slice(&stats.encode()); }
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ClusterWireError> {
        if bytes.len() < Self::HEADER_BYTES {
            return Err(ClusterWireError::TooShort);
        }
        if bytes[0..4] != CLUSTER_MAGIC {
            return Err(ClusterWireError::InvalidMagic);
        }
        if bytes[4] != ClusterFrameKind::GatewayRedirect as u8 {
            return Err(ClusterWireError::UnknownKind(bytes[4]));
        }
        let ep_len = bytes[53] as usize;
        if ep_len > MAX_REDIRECT_ENDPOINT_BYTES {
            return Err(ClusterWireError::EndpointTooLong);
        }
        if bytes.len() < Self::HEADER_BYTES + ep_len {
            return Err(ClusterWireError::TooShort);
        }
        let guest_stats = NormalizedGuestStats::decode_optional(&bytes[Self::HEADER_BYTES + ep_len..])?;
        let ws_endpoint = core::str::from_utf8(&bytes[54..54 + ep_len])
            .map_err(|_| ClusterWireError::InvalidUtf8)?
            .to_owned();
        let mut mac = [0u8; 32];
        mac.copy_from_slice(&bytes[21..53]);
        Ok(Self {
            target_node_id: u32::from_le_bytes(bytes[5..9].try_into().unwrap()),
            lease_epoch: u64::from_le_bytes(bytes[9..17].try_into().unwrap()),
            grace_deadline_ms: u32::from_le_bytes(bytes[17..21].try_into().unwrap()),
            resume_ticket_mac: mac,
            guest_stats,
            ws_endpoint,
        })
    }
}

impl WorkloadLeaseWire {
    pub const ENCODED_BYTES: usize = 46;

    pub fn encode(&self) -> [u8; Self::ENCODED_BYTES] {
        let mut buf = [0u8; Self::ENCODED_BYTES];
        buf[0..4].copy_from_slice(&CLUSTER_MAGIC);
        buf[4] = ClusterFrameKind::WorkloadLease as u8;
        buf[5..13].copy_from_slice(&self.lease_id.to_le_bytes());
        buf[13..17].copy_from_slice(&self.target_node_id.to_le_bytes());
        buf[17..19].copy_from_slice(&self.archetype_code.to_le_bytes());
        buf[19..21].copy_from_slice(&self.expected_players.to_le_bytes());
        buf[21..25].copy_from_slice(&self.cpu_millicores.to_le_bytes());
        buf[25..29].copy_from_slice(&self.egress_kbps.to_le_bytes());
        buf[29..33].copy_from_slice(&self.memory_mib.to_le_bytes());
        buf[33] = u8::from(self.migratable);
        buf[34..42].copy_from_slice(&self.lease_epoch.to_le_bytes());
        // Reserved 4-byte alignment tail (zeroed) for future QoS flags.
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ClusterWireError> {
        if bytes.len() < Self::ENCODED_BYTES {
            return Err(ClusterWireError::TooShort);
        }
        if bytes.len() > Self::ENCODED_BYTES {
            return Err(ClusterWireError::TrailingBytes);
        }
        if bytes[0..4] != CLUSTER_MAGIC {
            return Err(ClusterWireError::InvalidMagic);
        }
        if bytes[4] != ClusterFrameKind::WorkloadLease as u8 {
            return Err(ClusterWireError::UnknownKind(bytes[4]));
        }
        Ok(Self {
            lease_id: u64::from_le_bytes(bytes[5..13].try_into().unwrap()),
            target_node_id: u32::from_le_bytes(bytes[13..17].try_into().unwrap()),
            archetype_code: u16::from_le_bytes(bytes[17..19].try_into().unwrap()),
            expected_players: u16::from_le_bytes(bytes[19..21].try_into().unwrap()),
            cpu_millicores: u32::from_le_bytes(bytes[21..25].try_into().unwrap()),
            egress_kbps: u32::from_le_bytes(bytes[25..29].try_into().unwrap()),
            memory_mib: u32::from_le_bytes(bytes[29..33].try_into().unwrap()),
            migratable: bytes[33] != 0,
            lease_epoch: u64::from_le_bytes(bytes[34..42].try_into().unwrap()),
        })
    }
}

impl DrainDirectiveWire {
    pub const ENCODED_BYTES: usize = 21;

    pub fn encode(&self) -> [u8; Self::ENCODED_BYTES] {
        let mut buf = [0u8; Self::ENCODED_BYTES];
        buf[0..4].copy_from_slice(&CLUSTER_MAGIC);
        buf[4] = ClusterFrameKind::DrainDirective as u8;
        buf[5..9].copy_from_slice(&self.target_node_id.to_le_bytes());
        buf[9..17].copy_from_slice(&self.drain_epoch.to_le_bytes());
        buf[17..21].copy_from_slice(&self.hard_deadline_ms.to_le_bytes());
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ClusterWireError> {
        if bytes.len() < Self::ENCODED_BYTES {
            return Err(ClusterWireError::TooShort);
        }
        if bytes.len() > Self::ENCODED_BYTES {
            return Err(ClusterWireError::TrailingBytes);
        }
        if bytes[0..4] != CLUSTER_MAGIC {
            return Err(ClusterWireError::InvalidMagic);
        }
        if bytes[4] != ClusterFrameKind::DrainDirective as u8 {
            return Err(ClusterWireError::UnknownKind(bytes[4]));
        }
        Ok(Self {
            target_node_id: u32::from_le_bytes(bytes[5..9].try_into().unwrap()),
            drain_epoch: u64::from_le_bytes(bytes[9..17].try_into().unwrap()),
            hard_deadline_ms: u32::from_le_bytes(bytes[17..21].try_into().unwrap()),
        })
    }
}

impl MapCutoverRedirectWire {
    pub const HEADER_BYTES: usize = 68;

    pub fn encode(&self) -> Result<Vec<u8>, ClusterWireError> {
        let ep = self.ws_endpoint.as_bytes();
        if ep.len() > MAX_REDIRECT_ENDPOINT_BYTES {
            return Err(ClusterWireError::EndpointTooLong);
        }
        let mut out = Vec::with_capacity(Self::HEADER_BYTES + ep.len());
        out.extend_from_slice(&CLUSTER_MAGIC); // 0..4
        out.push(ClusterFrameKind::MapCutoverRedirect as u8); // 4
        out.extend_from_slice(&self.map_id.to_le_bytes()); // 5..9
        out.extend_from_slice(&self.channel_id.to_le_bytes()); // 9..11
        out.extend_from_slice(&self.new_map_epoch.to_le_bytes()); // 11..19
        out.extend_from_slice(&self.authority_node_id.to_le_bytes()); // 19..23
        out.extend_from_slice(&self.ingress_gateway_node_id.to_le_bytes()); // 23..27
        out.extend_from_slice(&self.transfer_lease_id.to_le_bytes()); // 27..35
        out.extend_from_slice(&self.resume_ticket_mac); // 35..67
        out.push(ep.len() as u8); // 67
        out.extend_from_slice(ep);
        if let Some(stats) = self.guest_stats { out.extend_from_slice(&stats.encode()); } // 68..
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ClusterWireError> {
        if bytes.len() < Self::HEADER_BYTES {
            return Err(ClusterWireError::TooShort);
        }
        if bytes[0..4] != CLUSTER_MAGIC {
            return Err(ClusterWireError::InvalidMagic);
        }
        if bytes[4] != ClusterFrameKind::MapCutoverRedirect as u8 {
            return Err(ClusterWireError::UnknownKind(bytes[4]));
        }
        let ep_len = bytes[67] as usize;
        if ep_len > MAX_REDIRECT_ENDPOINT_BYTES {
            return Err(ClusterWireError::EndpointTooLong);
        }
        if bytes.len() < Self::HEADER_BYTES + ep_len {
            return Err(ClusterWireError::TooShort);
        }
        let guest_stats = NormalizedGuestStats::decode_optional(&bytes[Self::HEADER_BYTES + ep_len..])?;
        let ws_endpoint = core::str::from_utf8(&bytes[68..68 + ep_len])
            .map_err(|_| ClusterWireError::InvalidUtf8)?
            .to_owned();
        let mut mac = [0u8; 32];
        mac.copy_from_slice(&bytes[35..67]);
        Ok(Self {
            map_id: u32::from_le_bytes(bytes[5..9].try_into().unwrap()),
            channel_id: u16::from_le_bytes(bytes[9..11].try_into().unwrap()),
            new_map_epoch: u64::from_le_bytes(bytes[11..19].try_into().unwrap()),
            authority_node_id: u32::from_le_bytes(bytes[19..23].try_into().unwrap()),
            ingress_gateway_node_id: u32::from_le_bytes(bytes[23..27].try_into().unwrap()),
            transfer_lease_id: u64::from_le_bytes(bytes[27..35].try_into().unwrap()),
            resume_ticket_mac: mac,
            guest_stats,
            ws_endpoint,
        })
    }
}

impl ClientTicketHelloWire {
    pub const ENCODED_BYTES: usize = 83;

    pub fn encode(&self) -> [u8; Self::ENCODED_BYTES] {
        let mut buf = [0u8; Self::ENCODED_BYTES];
        buf[0..4].copy_from_slice(&CLUSTER_MAGIC);
        buf[4] = ClusterFrameKind::ClientTicketHello as u8;
        buf[5..13].copy_from_slice(&self.lease_id.to_le_bytes());
        buf[13..17].copy_from_slice(&self.node_id.to_le_bytes());
        buf[17..25].copy_from_slice(&self.account_id.to_le_bytes());
        buf[25..27].copy_from_slice(&self.archetype_code.to_le_bytes());
        buf[27..35].copy_from_slice(&self.lease_epoch.to_le_bytes());
        buf[35..43].copy_from_slice(&self.issued_ms.to_le_bytes());
        buf[43..51].copy_from_slice(&self.expires_ms.to_le_bytes());
        buf[51..83].copy_from_slice(&self.signature);
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ClusterWireError> {
        if bytes.len() < Self::ENCODED_BYTES {
            return Err(ClusterWireError::TooShort);
        }
        if bytes.len() > Self::ENCODED_BYTES {
            return Err(ClusterWireError::TrailingBytes);
        }
        if bytes[0..4] != CLUSTER_MAGIC {
            return Err(ClusterWireError::InvalidMagic);
        }
        if bytes[4] != ClusterFrameKind::ClientTicketHello as u8 {
            return Err(ClusterWireError::UnknownKind(bytes[4]));
        }
        let mut signature = [0u8; 32];
        signature.copy_from_slice(&bytes[51..83]);
        Ok(Self {
            lease_id: u64::from_le_bytes(bytes[5..13].try_into().unwrap()),
            node_id: u32::from_le_bytes(bytes[13..17].try_into().unwrap()),
            account_id: u64::from_le_bytes(bytes[17..25].try_into().unwrap()),
            archetype_code: u16::from_le_bytes(bytes[25..27].try_into().unwrap()),
            lease_epoch: u64::from_le_bytes(bytes[27..35].try_into().unwrap()),
            issued_ms: u64::from_le_bytes(bytes[35..43].try_into().unwrap()),
            expires_ms: u64::from_le_bytes(bytes[43..51].try_into().unwrap()),
            signature,
        })
    }
}

impl ClientRedirectResumeWire {
    pub const ENCODED_BYTES: usize = 76;

    /// Use this encoder for guest clients so their realm and signed attributes reach the destination.
    pub fn encode_for_realm(&self, home_realm: Option<u32>) -> Vec<u8> {
        let mut bytes = self.encode().to_vec();
        if let Some(realm) = home_realm {
            bytes[4] = ClusterFrameKind::GuestRedirectResume as u8;
            bytes.extend_from_slice(&realm.to_le_bytes());
            if let Some(stats) = self.guest_stats { bytes.extend_from_slice(&stats.encode()); }
        }
        bytes
    }

    pub fn encode(&self) -> [u8; Self::ENCODED_BYTES] {
        let mut buf = [0u8; Self::ENCODED_BYTES];
        buf[0..4].copy_from_slice(&CLUSTER_MAGIC);
        buf[4] = ClusterFrameKind::ClientRedirectResume as u8;
        buf[5] = u8::from(self.is_map_cutover);
        buf[6..8].copy_from_slice(&self.channel_id.to_le_bytes());
        buf[8..16].copy_from_slice(&self.account_id.to_le_bytes());
        buf[16..24].copy_from_slice(&self.lease_id.to_le_bytes());
        buf[24..32].copy_from_slice(&self.epoch.to_le_bytes());
        buf[32..36].copy_from_slice(&self.target_node_id.to_le_bytes());
        buf[36..40].copy_from_slice(&self.authority_node_id.to_le_bytes());
        buf[40..44].copy_from_slice(&self.aux_u32.to_le_bytes());
        buf[44..76].copy_from_slice(&self.resume_ticket_mac);
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ClusterWireError> {
        if bytes.len() < Self::ENCODED_BYTES {
            return Err(ClusterWireError::TooShort);
        }
        if bytes.len() > Self::ENCODED_BYTES {
            return Err(ClusterWireError::TrailingBytes);
        }
        if bytes[0..4] != CLUSTER_MAGIC {
            return Err(ClusterWireError::InvalidMagic);
        }
        if bytes[4] != ClusterFrameKind::ClientRedirectResume as u8 {
            return Err(ClusterWireError::UnknownKind(bytes[4]));
        }
        let mut mac = [0u8; 32];
        mac.copy_from_slice(&bytes[44..76]);
        Ok(Self {
            is_map_cutover: bytes[5] != 0,
            channel_id: u16::from_le_bytes(bytes[6..8].try_into().unwrap()),
            account_id: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            lease_id: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            epoch: u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
            target_node_id: u32::from_le_bytes(bytes[32..36].try_into().unwrap()),
            authority_node_id: u32::from_le_bytes(bytes[36..40].try_into().unwrap()),
            aux_u32: u32::from_le_bytes(bytes[40..44].try_into().unwrap()),
            resume_ticket_mac: mac,
            guest_stats: None,
        })
    }
}

pub fn decode_cluster_frame(bytes: &[u8]) -> Result<ClusterWireFrame, ClusterWireError> {
    if bytes.len() < 5 {
        return Err(ClusterWireError::TooShort);
    }
    if bytes[0..4] != CLUSTER_MAGIC {
        return Err(ClusterWireError::InvalidMagic);
    }
    match bytes[4] {
        1 => Ok(ClusterWireFrame::EdgeHeartbeat(EdgeHeartbeatWire::decode(bytes)?)),
        2 => Ok(ClusterWireFrame::GatewayRedirect(GatewayRedirectWire::decode(bytes)?)),
        3 => Ok(ClusterWireFrame::WorkloadLease(WorkloadLeaseWire::decode(bytes)?)),
        4 => Ok(ClusterWireFrame::DrainDirective(DrainDirectiveWire::decode(bytes)?)),
        5 => Ok(ClusterWireFrame::MapCutoverRedirect(MapCutoverRedirectWire::decode(bytes)?)),
        6 => Ok(ClusterWireFrame::ClientTicketHello(ClientTicketHelloWire::decode(bytes)?)),
        7 => Ok(ClusterWireFrame::ClientRedirectResume(ClientRedirectResumeWire::decode(bytes)?)),
        8 => {
            const BASE: usize = ClientRedirectResumeWire::ENCODED_BYTES;
            if bytes.len() < BASE + 4 { return Err(ClusterWireError::TooShort); }
            let guest_stats = NormalizedGuestStats::decode_optional(&bytes[BASE + 4..])?;
            let mut base: [u8; BASE] = bytes[..BASE].try_into().unwrap();
            base[4] = ClusterFrameKind::ClientRedirectResume as u8;
            let mut resume = ClientRedirectResumeWire::decode(&base)?;
            resume.guest_stats = guest_stats;
            Ok(ClusterWireFrame::GuestRedirectResume { resume,
                home_realm: u32::from_le_bytes(bytes[BASE..BASE + 4].try_into().unwrap()) })
        }
        other => Err(ClusterWireError::UnknownKind(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nc01_frames_roundtrip_without_loss() {
        let hb = EdgeHeartbeatWire {
            node_id: 7,
            lifecycle_code: 0,
            measured_cpu_millicores: 1420,
            measured_egress_kbps: 980,
            measured_ingress_kbps: 190,
            used_memory_mib: 612,
            active_match_rooms: 3,
            active_gateway_conns: 25,
            reserved_cpu_millicores: 1468,
            reserved_egress_kbps: 1585,
            timestamp_ms: 123_456_789,
        };
        assert_eq!(
            decode_cluster_frame(&hb.encode()).unwrap(),
            ClusterWireFrame::EdgeHeartbeat(hb)
        );

        let redirect = GatewayRedirectWire {
            target_node_id: 3,
            lease_epoch: 42,
            grace_deadline_ms: 5000,
            resume_ticket_mac: [0xAB; 32],
            guest_stats: None,
            ws_endpoint: "ws://10.0.1.13:8002/edge".to_owned(),
        };
        let encoded = redirect.encode().unwrap();
        assert_eq!(
            decode_cluster_frame(&encoded).unwrap(),
            ClusterWireFrame::GatewayRedirect(redirect)
        );

        let cutover = MapCutoverRedirectWire {
            map_id: 108,
            channel_id: 2,
            new_map_epoch: 19,
            authority_node_id: 4,
            ingress_gateway_node_id: 6,
            transfer_lease_id: 8801,
            resume_ticket_mac: [0xCD; 32],
            guest_stats: None,
            ws_endpoint: "ws://10.0.1.16:8002/map-relay".to_owned(),
        };
        let cut_bytes = cutover.encode().unwrap();
        assert_eq!(
            decode_cluster_frame(&cut_bytes).unwrap(),
            ClusterWireFrame::MapCutoverRedirect(cutover)
        );
    }
}
