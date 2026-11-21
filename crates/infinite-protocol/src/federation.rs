//! `NF01` binary wire codecs for Cross-Operator Server Federation (`跨服主联邦互通`):
//! - Namespaced cross-server player identity (`RealmId` + `FederatedPlayerId`);
//! - Three economic/numerical isolation modes (`FairTemplate`, `NormalizedBracket`, `TrustedAllianceRaw`);
//! - `RealmPassportWire`: signed outbound session visa from Home Server -> Host Server;
//! - `FederatedAttestationWire`: signed objective match/event result receipt from Host Server -> Home Server.
//! Pure byte codecs — WASM-compatible, `#![forbid(unsafe_code)]`, zero sockets or clocks.

pub const FEDERATION_MAGIC: [u8; 4] = *b"NF01";
pub const MAX_DISPLAY_TAG_BYTES: usize = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RealmId(pub u32);

/// Globally unique player identity across independent server operators (`[HomeRealm] + LocalAccount`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FederatedPlayerId {
    pub home_realm: RealmId,
    pub local_account_id: u64,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrossRealmMode {
    /// Complete stat/gear isolation: everyone starts from map-defined base templates
    /// (ideal for War3 RPGs: *DotA*, *3C*, *Element TD*, *Defense of Athena*, *Troll & Elves*).
    FairTemplate = 1,
    /// Preserves home character class/build flavor while clamping stats into an agreed event bracket
    /// (ideal for Cross-Server Mega Events: World Boss, 100p Siege, Martial Arts Tournament).
    NormalizedBracket = 2,
    /// Raw home-server attributes allowed only between mutually whitelisted `FullAlliance` brother realms.
    TrustedAllianceRaw = 3,
}

impl CrossRealmMode {
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::FairTemplate),
            2 => Some(Self::NormalizedBracket),
            3 => Some(Self::TrustedAllianceRaw),
            _ => None,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FederationFrameKind {
    RealmPassport = 1,
    FederatedAttestation = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FederationWireError {
    TooShort,
    InvalidMagic,
    UnknownKind(u8),
    InvalidMode(u8),
    DisplayTagTooLong,
    InvalidUtf8,
    TrailingBytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CarriedCharacterSummary {
    pub profession_code: u16,
    pub level: u16,
    pub raw_max_hp: u32,
    pub raw_attack: u32,
    pub raw_defense: u32,
    /// Basis points (`10_000` = `100%` standard movement speed).
    pub move_speed_bps: u16,
}

impl CarriedCharacterSummary {
    pub const fn empty_template() -> Self {
        Self {
            profession_code: 0,
            level: 1,
            raw_max_hp: 0,
            raw_attack: 0,
            raw_defense: 0,
            move_speed_bps: 10_000,
        }
    }
}

/// Outbound cross-realm visa (`117 + display_tag.len()` bytes) issued by `player.home_realm`
/// authorizing participation in `target_lease_id` on `host_realm`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RealmPassportWire {
    pub outbound_grant_id: u64,
    pub player: FederatedPlayerId,
    pub host_realm: RealmId,
    pub target_lease_id: u64,
    pub archetype_code: u16,
    pub mode: CrossRealmMode,
    pub cosmetic_skin_id: u32,
    pub mmr_rating: u32,
    pub character: CarriedCharacterSummary,
    pub issued_ms: u64,
    pub expires_ms: u64,
    pub home_to_host_mac: [u8; 32],
    /// e.g. `"[剑阁服]清风"` (bounded `<= 48` UTF-8 bytes).
    pub display_tag: String,
}

/// Objective post-match / post-event attestation (`102` bytes fixed) signed by `host_realm`
/// and redeemed on `player.home_realm` according to the home operator's local reward policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FederatedAttestationWire {
    pub attestation_id: u64,
    pub outbound_grant_id: u64,
    pub host_realm: RealmId,
    pub player: FederatedPlayerId,
    pub target_lease_id: u64,
    pub archetype_code: u16,
    pub mode: CrossRealmMode,
    /// `1` = Victory / 1st place, `2` = Runner-up, `0` = Participation.
    pub placement_rank: u16,
    pub waves_or_objectives_cleared: u16,
    /// Uninflated cross-realm honor/activity score (converted locally by each home server owner).
    pub raw_honor_points: u32,
    pub mmr_delta: i16,
    pub duration_ms: u32,
    pub completed_ms: u64,
    pub host_to_home_mac: [u8; 32],
}

impl RealmPassportWire {
    pub const HEADER_BYTES: usize = 117;

    /// Serialize all authenticated fields (excluding the 32-byte MAC itself) for pairwise HMAC signing.
    pub fn signing_transcript(&self) -> Result<Vec<u8>, FederationWireError> {
        let tag = self.display_tag.as_bytes();
        if tag.len() > MAX_DISPLAY_TAG_BYTES {
            return Err(FederationWireError::DisplayTagTooLong);
        }
        let mut out = Vec::with_capacity(96 + tag.len());
        out.extend_from_slice(b"NF01-PASSPORT-V1");
        out.extend_from_slice(&self.outbound_grant_id.to_le_bytes());
        out.extend_from_slice(&self.player.home_realm.0.to_le_bytes());
        out.extend_from_slice(&self.player.local_account_id.to_le_bytes());
        out.extend_from_slice(&self.host_realm.0.to_le_bytes());
        out.extend_from_slice(&self.target_lease_id.to_le_bytes());
        out.extend_from_slice(&self.archetype_code.to_le_bytes());
        out.push(self.mode as u8);
        out.extend_from_slice(&self.cosmetic_skin_id.to_le_bytes());
        out.extend_from_slice(&self.mmr_rating.to_le_bytes());
        out.extend_from_slice(&self.character.profession_code.to_le_bytes());
        out.extend_from_slice(&self.character.level.to_le_bytes());
        out.extend_from_slice(&self.character.raw_max_hp.to_le_bytes());
        out.extend_from_slice(&self.character.raw_attack.to_le_bytes());
        out.extend_from_slice(&self.character.raw_defense.to_le_bytes());
        out.extend_from_slice(&self.character.move_speed_bps.to_le_bytes());
        out.extend_from_slice(&self.issued_ms.to_le_bytes());
        out.extend_from_slice(&self.expires_ms.to_le_bytes());
        out.push(tag.len() as u8);
        out.extend_from_slice(tag);
        Ok(out)
    }

    pub fn encode(&self) -> Result<Vec<u8>, FederationWireError> {
        let tag = self.display_tag.as_bytes();
        if tag.len() > MAX_DISPLAY_TAG_BYTES {
            return Err(FederationWireError::DisplayTagTooLong);
        }
        let mut out = Vec::with_capacity(Self::HEADER_BYTES + tag.len());
        out.extend_from_slice(&FEDERATION_MAGIC); // 0..4
        out.push(FederationFrameKind::RealmPassport as u8); // 4
        out.extend_from_slice(&self.outbound_grant_id.to_le_bytes()); // 5..13
        out.extend_from_slice(&self.player.home_realm.0.to_le_bytes()); // 13..17
        out.extend_from_slice(&self.player.local_account_id.to_le_bytes()); // 17..25
        out.extend_from_slice(&self.host_realm.0.to_le_bytes()); // 25..29
        out.extend_from_slice(&self.target_lease_id.to_le_bytes()); // 29..37
        out.extend_from_slice(&self.archetype_code.to_le_bytes()); // 37..39
        out.push(self.mode as u8); // 39
        out.extend_from_slice(&self.cosmetic_skin_id.to_le_bytes()); // 40..44
        out.extend_from_slice(&self.mmr_rating.to_le_bytes()); // 44..48
        out.extend_from_slice(&self.character.profession_code.to_le_bytes()); // 48..50
        out.extend_from_slice(&self.character.level.to_le_bytes()); // 50..52
        out.extend_from_slice(&self.character.raw_max_hp.to_le_bytes()); // 52..56
        out.extend_from_slice(&self.character.raw_attack.to_le_bytes()); // 56..60
        out.extend_from_slice(&self.character.raw_defense.to_le_bytes()); // 60..64
        out.extend_from_slice(&self.character.move_speed_bps.to_le_bytes()); // 64..66
        out.extend_from_slice(&self.issued_ms.to_le_bytes()); // 66..74
        out.extend_from_slice(&self.expires_ms.to_le_bytes()); // 74..82
        out.extend_from_slice(&self.home_to_host_mac); // 82..114
        out.extend_from_slice(&[0u8; 2]); // 114..116 reserved flags
        out.push(tag.len() as u8); // 116
        out.extend_from_slice(tag); // 117..
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, FederationWireError> {
        if bytes.len() < Self::HEADER_BYTES {
            return Err(FederationWireError::TooShort);
        }
        if bytes[0..4] != FEDERATION_MAGIC {
            return Err(FederationWireError::InvalidMagic);
        }
        if bytes[4] != FederationFrameKind::RealmPassport as u8 {
            return Err(FederationWireError::UnknownKind(bytes[4]));
        }
        let mode = CrossRealmMode::from_code(bytes[39])
            .ok_or(FederationWireError::InvalidMode(bytes[39]))?;
        let tag_len = bytes[116] as usize;
        if tag_len > MAX_DISPLAY_TAG_BYTES {
            return Err(FederationWireError::DisplayTagTooLong);
        }
        if bytes.len() < Self::HEADER_BYTES + tag_len {
            return Err(FederationWireError::TooShort);
        }
        if bytes.len() > Self::HEADER_BYTES + tag_len {
            return Err(FederationWireError::TrailingBytes);
        }
        let display_tag = core::str::from_utf8(&bytes[117..117 + tag_len])
            .map_err(|_| FederationWireError::InvalidUtf8)?
            .to_owned();
        let mut mac = [0u8; 32];
        mac.copy_from_slice(&bytes[82..114]);

        Ok(Self {
            outbound_grant_id: u64::from_le_bytes(bytes[5..13].try_into().unwrap()),
            player: FederatedPlayerId {
                home_realm: RealmId(u32::from_le_bytes(bytes[13..17].try_into().unwrap())),
                local_account_id: u64::from_le_bytes(bytes[17..25].try_into().unwrap()),
            },
            host_realm: RealmId(u32::from_le_bytes(bytes[25..29].try_into().unwrap())),
            target_lease_id: u64::from_le_bytes(bytes[29..37].try_into().unwrap()),
            archetype_code: u16::from_le_bytes(bytes[37..39].try_into().unwrap()),
            mode,
            cosmetic_skin_id: u32::from_le_bytes(bytes[40..44].try_into().unwrap()),
            mmr_rating: u32::from_le_bytes(bytes[44..48].try_into().unwrap()),
            character: CarriedCharacterSummary {
                profession_code: u16::from_le_bytes(bytes[48..50].try_into().unwrap()),
                level: u16::from_le_bytes(bytes[50..52].try_into().unwrap()),
                raw_max_hp: u32::from_le_bytes(bytes[52..56].try_into().unwrap()),
                raw_attack: u32::from_le_bytes(bytes[56..60].try_into().unwrap()),
                raw_defense: u32::from_le_bytes(bytes[60..64].try_into().unwrap()),
                move_speed_bps: u16::from_le_bytes(bytes[64..66].try_into().unwrap()),
            },
            issued_ms: u64::from_le_bytes(bytes[66..74].try_into().unwrap()),
            expires_ms: u64::from_le_bytes(bytes[74..82].try_into().unwrap()),
            home_to_host_mac: mac,
            display_tag,
        })
    }
}

impl FederatedAttestationWire {
    pub const ENCODED_BYTES: usize = 102;

    pub fn signing_transcript(&self) -> [u8; 81] {
        let mut buf = [0u8; 81];
        buf[0..16].copy_from_slice(b"NF01-ATTEST-V001");
        buf[16..24].copy_from_slice(&self.attestation_id.to_le_bytes());
        buf[24..32].copy_from_slice(&self.outbound_grant_id.to_le_bytes());
        buf[32..36].copy_from_slice(&self.host_realm.0.to_le_bytes());
        buf[36..40].copy_from_slice(&self.player.home_realm.0.to_le_bytes());
        buf[40..48].copy_from_slice(&self.player.local_account_id.to_le_bytes());
        buf[48..56].copy_from_slice(&self.target_lease_id.to_le_bytes());
        buf[56..58].copy_from_slice(&self.archetype_code.to_le_bytes());
        buf[58] = self.mode as u8;
        buf[59..61].copy_from_slice(&self.placement_rank.to_le_bytes());
        buf[61..63].copy_from_slice(&self.waves_or_objectives_cleared.to_le_bytes());
        buf[63..67].copy_from_slice(&self.raw_honor_points.to_le_bytes());
        buf[67..69].copy_from_slice(&self.mmr_delta.to_le_bytes());
        buf[69..73].copy_from_slice(&self.duration_ms.to_le_bytes());
        buf[73..81].copy_from_slice(&self.completed_ms.to_le_bytes());
        buf
    }

    pub fn encode(&self) -> [u8; Self::ENCODED_BYTES] {
        let mut buf = [0u8; Self::ENCODED_BYTES];
        buf[0..4].copy_from_slice(&FEDERATION_MAGIC); // 0..4
        buf[4] = FederationFrameKind::FederatedAttestation as u8; // 4
        buf[5..13].copy_from_slice(&self.attestation_id.to_le_bytes()); // 5..13
        buf[13..21].copy_from_slice(&self.outbound_grant_id.to_le_bytes()); // 13..21
        buf[21..25].copy_from_slice(&self.host_realm.0.to_le_bytes()); // 21..25
        buf[25..29].copy_from_slice(&self.player.home_realm.0.to_le_bytes()); // 25..29
        buf[29..37].copy_from_slice(&self.player.local_account_id.to_le_bytes()); // 29..37
        buf[37..45].copy_from_slice(&self.target_lease_id.to_le_bytes()); // 37..45
        buf[45..47].copy_from_slice(&self.archetype_code.to_le_bytes()); // 45..47
        buf[47] = self.mode as u8; // 47
        buf[48..50].copy_from_slice(&self.placement_rank.to_le_bytes()); // 48..50
        buf[50..52].copy_from_slice(&self.waves_or_objectives_cleared.to_le_bytes()); // 50..52
        buf[52..56].copy_from_slice(&self.raw_honor_points.to_le_bytes()); // 52..56
        buf[56..58].copy_from_slice(&self.mmr_delta.to_le_bytes()); // 56..58
        buf[58..62].copy_from_slice(&self.duration_ms.to_le_bytes()); // 58..62
        buf[62..70].copy_from_slice(&self.completed_ms.to_le_bytes()); // 62..70
        buf[70..102].copy_from_slice(&self.host_to_home_mac); // 70..102
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, FederationWireError> {
        if bytes.len() < Self::ENCODED_BYTES {
            return Err(FederationWireError::TooShort);
        }
        if bytes.len() > Self::ENCODED_BYTES {
            return Err(FederationWireError::TrailingBytes);
        }
        if bytes[0..4] != FEDERATION_MAGIC {
            return Err(FederationWireError::InvalidMagic);
        }
        if bytes[4] != FederationFrameKind::FederatedAttestation as u8 {
            return Err(FederationWireError::UnknownKind(bytes[4]));
        }
        let mode = CrossRealmMode::from_code(bytes[47])
            .ok_or(FederationWireError::InvalidMode(bytes[47]))?;
        let mut mac = [0u8; 32];
        mac.copy_from_slice(&bytes[70..102]);
        Ok(Self {
            attestation_id: u64::from_le_bytes(bytes[5..13].try_into().unwrap()),
            outbound_grant_id: u64::from_le_bytes(bytes[13..21].try_into().unwrap()),
            host_realm: RealmId(u32::from_le_bytes(bytes[21..25].try_into().unwrap())),
            player: FederatedPlayerId {
                home_realm: RealmId(u32::from_le_bytes(bytes[25..29].try_into().unwrap())),
                local_account_id: u64::from_le_bytes(bytes[29..37].try_into().unwrap()),
            },
            target_lease_id: u64::from_le_bytes(bytes[37..45].try_into().unwrap()),
            archetype_code: u16::from_le_bytes(bytes[45..47].try_into().unwrap()),
            mode,
            placement_rank: u16::from_le_bytes(bytes[48..50].try_into().unwrap()),
            waves_or_objectives_cleared: u16::from_le_bytes(bytes[50..52].try_into().unwrap()),
            raw_honor_points: u32::from_le_bytes(bytes[52..56].try_into().unwrap()),
            mmr_delta: i16::from_le_bytes(bytes[56..58].try_into().unwrap()),
            duration_ms: u32::from_le_bytes(bytes[58..62].try_into().unwrap()),
            completed_ms: u64::from_le_bytes(bytes[62..70].try_into().unwrap()),
            host_to_home_mac: mac,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nf01_passport_and_attestation_roundtrip_exact() {
        let passport = RealmPassportWire {
            outbound_grant_id: 991,
            player: FederatedPlayerId {
                home_realm: RealmId(101),
                local_account_id: 88001,
            },
            host_realm: RealmId(202),
            target_lease_id: 5001,
            archetype_code: 2,
            mode: CrossRealmMode::FairTemplate,
            cosmetic_skin_id: 17,
            mmr_rating: 1620,
            character: CarriedCharacterSummary::empty_template(),
            issued_ms: 10_000,
            expires_ms: 70_000,
            home_to_host_mac: [0x33; 32],
            display_tag: "[剑阁服]李逍遥".to_owned(),
        };
        let bytes = passport.encode().unwrap();
        assert_eq!(RealmPassportWire::decode(&bytes).unwrap(), passport);

        let att = FederatedAttestationWire {
            attestation_id: 77,
            outbound_grant_id: 991,
            host_realm: RealmId(202),
            player: passport.player,
            target_lease_id: 5001,
            archetype_code: 2,
            mode: CrossRealmMode::FairTemplate,
            placement_rank: 1,
            waves_or_objectives_cleared: 30,
            raw_honor_points: 150,
            mmr_delta: 24,
            duration_ms: 1_200_000,
            completed_ms: 1_210_000,
            host_to_home_mac: [0x77; 32],
        };
        let att_bytes = att.encode();
        assert_eq!(FederatedAttestationWire::decode(&att_bytes).unwrap(), att);
    }
}
