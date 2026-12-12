//! Pure-Rust HTTP/3 `WebTransport` (RFC 9297 QUIC Reliable BiStream + Unreliable UDP Datagrams)
//! Experimental gateway. The transport is opt-in and uses the RustCrypto TLS provider.
//!
//! - Ephemeral self-signed ECDSA P-256 X.509v3 certificate (`10-day` validity, `<= 14 days` as
//!   for use with `WebTransportOptions.serverCertificateHashes`);
//! - Pure-Rust `quinn-proto` <-> `rustls` + `rustls-rustcrypto` TLS 1.3 QUIC crypto bridge
//!   (`AES-128-GCM`, `AES-256-GCM`, `HMAC-SHA256`, `HKDF-SHA256`, `P-256`);
//! - Direct RFC 9297 quarter-stream-id QUIC datagram framing on `quinn::Connection` for lock-free
//!   20Hz unreliable movement & visibility updates alongside length-prefixed reliable `BiStream`.

use std::{
    any::Any,
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use aes_gcm::{
    Aes128Gcm, Aes256Gcm, KeyInit as AeadKeyInit, Nonce,
    aead::{AeadInPlace, Payload},
    aes::{
        Aes128, Aes256,
        cipher::{BlockEncrypt, KeyInit as BlockKeyInit, generic_array::GenericArray},
    },
};
use bytes::{Bytes, BytesMut};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use p256::{
    ecdsa::{Signature, SigningKey, signature::Signer},
    pkcs8::{EncodePrivateKey, EncodePublicKey},
};
use quinn_proto::{
    ConnectError, ConnectionId, Side, TransportError, TransportErrorCode,
    crypto::{
        self, CryptoError, ExportKeyingMaterialError, HeaderKey, KeyPair, Keys, UnsupportedVersion,
    },
    transport_parameters::TransportParameters,
};
use rand_core_06::{OsRng, RngCore};
use rustls::{
    CipherSuite, DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    quic::{Connection as RustlsQuicConn, KeyChange, Secrets, Suite, Version},
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_WT_BISTREAM_FRAME_BYTES: usize = 262_144;
pub const SAFE_WT_DATAGRAM_PAYLOAD_BYTES: usize = 1_120;

const RETRY_INTEGRITY_KEY_DRAFT: [u8; 16] = [
    0xcc, 0xce, 0x18, 0x7e, 0xd0, 0x9a, 0x09, 0xd0, 0x57, 0x28, 0x15, 0x5a, 0x6c, 0xb9, 0x6b, 0xe1,
];
const RETRY_INTEGRITY_NONCE_DRAFT: [u8; 12] = [
    0xe5, 0x49, 0x30, 0xf9, 0x7f, 0x21, 0x36, 0xf0, 0x53, 0x0a, 0x8c, 0x1c,
];
const RETRY_INTEGRITY_KEY_V1: [u8; 16] = [
    0xbe, 0x0c, 0x69, 0x0b, 0x9f, 0x66, 0x57, 0x5a, 0x1d, 0x76, 0x6b, 0x54, 0xe3, 0x68, 0xc8, 0x4e,
];
const RETRY_INTEGRITY_NONCE_V1: [u8; 12] = [
    0x46, 0x15, 0x99, 0xd3, 0x5d, 0x63, 0x2b, 0xf2, 0x23, 0x98, 0x25, 0xbb,
];

// ============================================================================
// 1. Minimal Pure-Rust ASN.1 DER X.509v3 Self-Signed ECDSA P-256 Certificate
// ============================================================================

fn der_len(len: usize, out: &mut Vec<u8>) {
    if len < 128 {
        out.push(len as u8);
    } else if len <= 0xFF {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xFFFF {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push((len & 0xFF) as u8);
    } else {
        out.push(0x83);
        out.push((len >> 16) as u8);
        out.push((len >> 8) as u8);
        out.push((len & 0xFF) as u8);
    }
}

fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.push(tag);
    der_len(body.len(), &mut out);
    out.extend_from_slice(body);
    out
}

fn der_seq(parts: &[&[u8]]) -> Vec<u8> {
    let total: usize = parts.iter().map(|p| p.len()).sum();
    let mut body = Vec::with_capacity(total);
    for p in parts {
        body.extend_from_slice(p);
    }
    der_tlv(0x30, &body)
}

/// Convert Unix timestamp (seconds) into X.509 `UTCTime` (`YYMMDDHHMMSSZ`, valid 1950..2049)
/// or `GeneralizedTime` (`YYYYMMDDHHMMSSZ` for >= 2050) per RFC 5280 Section 4.1.2.5.
fn der_x509_time(unix_secs: u64) -> Vec<u8> {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil_from_days algorithm (exact proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }

    if (1950..=2049).contains(&year) {
        let s = format!(
            "{:02}{:02}{:02}{:02}{:02}{:02}Z",
            year % 100,
            month,
            day,
            hour,
            minute,
            second
        );
        der_tlv(0x17, s.as_bytes())
    } else {
        let s = format!(
            "{:04}{:02}{:02}{:02}{:02}{:02}Z",
            year, month, day, hour, minute, second
        );
        der_tlv(0x18, s.as_bytes())
    }
}

pub struct WebTransportIdentity {
    pub cert_der: CertificateDer<'static>,
    pub key_der: PrivateKeyDer<'static>,
    pub cert_hash_sha256: [u8; 32],
}

impl WebTransportIdentity {
    /// Generate a fresh self-signed ECDSA P-256 certificate valid for 10 days (`< 14 days` W3C
    /// `serverCertificateHashes` requirement).
    pub fn generate_self_signed(extra_ip: Option<IpAddr>) -> Result<Self, String> {
        let signing_key = SigningKey::random(&mut OsRng);
        let spki_doc = signing_key
            .verifying_key()
            .to_public_key_der()
            .map_err(|e| format!("p256 spki der: {e}"))?;
        let pkcs8_doc = signing_key
            .to_pkcs8_der()
            .map_err(|e| format!("p256 pkcs8 der: {e}"))?;

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "system clock before unix epoch")?
            .as_secs();
        let not_before = now_secs.saturating_sub(3_600);
        // 10 days validity (total span = 10 days + 1 hour < 14 days W3C WebTransport cap).
        let not_after = now_secs.saturating_add(10 * 86_400);

        // [0] EXPLICIT Version v3 (2)
        let v3_int = der_tlv(0x02, &[0x02]);
        let version = der_tlv(0xA0, &v3_int);

        // Positive 16-byte random serial number
        let mut serial_bytes = [0u8; 16];
        OsRng.fill_bytes(&mut serial_bytes);
        serial_bytes[0] = (serial_bytes[0] & 0x7F) | 0x01;
        let serial = der_tlv(0x02, &serial_bytes);

        // AlgorithmIdentifier: ecdsa-with-SHA256 (1.2.840.10045.4.3.2), parameters MUST be omitted
        let oid_ecdsa_sha256 = der_tlv(0x06, &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02]);
        let sig_alg = der_seq(&[&oid_ecdsa_sha256]);

        // Name: CN = "Infinite Engine WebTransport" (OID 2.5.4.3)
        let oid_cn = der_tlv(0x06, &[0x55, 0x04, 0x03]);
        let cn_val = der_tlv(0x0C, b"Infinite Engine WebTransport");
        let atv = der_seq(&[&oid_cn, &cn_val]);
        let rdn = der_tlv(0x31, &atv);
        let name = der_seq(&[&rdn]);

        // Validity
        let nb = der_x509_time(not_before);
        let na = der_x509_time(not_after);
        let validity = der_seq(&[&nb, &na]);

        // Extensions:
        // 1) BasicConstraints (2.5.29.19), critical = TRUE, cA = FALSE (empty SEQUENCE)
        let oid_bc = der_tlv(0x06, &[0x55, 0x1D, 0x13]);
        let bool_true = der_tlv(0x01, &[0xFF]);
        let empty_seq = der_tlv(0x30, &[]);
        let bc_val = der_tlv(0x04, &empty_seq);
        let ext_bc = der_seq(&[&oid_bc, &bool_true, &bc_val]);

        // 2) KeyUsage (2.5.29.15), critical = TRUE, digitalSignature (bit 0 -> 7 unused bits, 0x80)
        let oid_ku = der_tlv(0x06, &[0x55, 0x1D, 0x0F]);
        let ku_bits = der_tlv(0x03, &[0x07, 0x80]);
        let ku_val = der_tlv(0x04, &ku_bits);
        let ext_ku = der_seq(&[&oid_ku, &bool_true, &ku_val]);

        // 3) SubjectAltName (2.5.29.17), DNS:localhost + IP:127.0.0.1 (+ extra_ip if distinct)
        let oid_san = der_tlv(0x06, &[0x55, 0x1D, 0x11]);
        let mut san_items = Vec::new();
        san_items.extend_from_slice(&der_tlv(0x82, b"localhost"));
        san_items.extend_from_slice(&der_tlv(0x87, &[127, 0, 0, 1]));
        if let Some(ip) = extra_ip {
            match ip {
                IpAddr::V4(v4) if !v4.is_unspecified() && v4.octets() != [127, 0, 0, 1] => {
                    san_items.extend_from_slice(&der_tlv(0x87, &v4.octets()));
                }
                IpAddr::V6(v6) if !v6.is_unspecified() => {
                    san_items.extend_from_slice(&der_tlv(0x87, &v6.octets()));
                }
                _ => {}
            }
        }
        let san_seq = der_tlv(0x30, &san_items);
        let san_val = der_tlv(0x04, &san_seq);
        let ext_san = der_seq(&[&oid_san, &san_val]);

        let exts_seq = der_seq(&[&ext_bc, &ext_ku, &ext_san]);
        let exts_explicit = der_tlv(0xA3, &exts_seq);

        let tbs = der_seq(&[
            &version,
            &serial,
            &sig_alg,
            &name,
            &validity,
            &name,
            spki_doc.as_bytes(),
            &exts_explicit,
        ]);

        let signature: Signature = signing_key.sign(&tbs);
        let sig_der = signature.to_der();
        let mut bit_string_body = Vec::with_capacity(1 + sig_der.as_bytes().len());
        bit_string_body.push(0x00);
        bit_string_body.extend_from_slice(sig_der.as_bytes());
        let sig_bits = der_tlv(0x03, &bit_string_body);

        let cert_bytes = der_seq(&[&tbs, &sig_alg, &sig_bits]);
        let cert_hash_sha256: [u8; 32] = Sha256::digest(&cert_bytes).into();

        Ok(Self {
            cert_der: CertificateDer::from(cert_bytes),
            key_der: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                pkcs8_doc.as_bytes().to_vec(),
            )),
            cert_hash_sha256,
        })
    }
}

// ============================================================================
// 2. Pure-Rust `quinn-proto` <-> `rustls-rustcrypto` QUIC Crypto Bridge
// ============================================================================

type HmacSha256 = Hmac<Sha256>;

pub struct PureRustHmacKey([u8; 32]);

impl PureRustHmacKey {
    pub fn random() -> Self {
        let mut k = [0u8; 32];
        OsRng.fill_bytes(&mut k);
        Self(k)
    }
}

impl crypto::HmacKey for PureRustHmacKey {
    fn sign(&self, data: &[u8], out: &mut [u8]) {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.0).expect("32-byte hmac key");
        mac.update(data);
        out.copy_from_slice(&mac.finalize().into_bytes());
    }

    fn signature_len(&self) -> usize {
        32
    }

    fn verify(&self, data: &[u8], signature: &[u8]) -> Result<(), CryptoError> {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.0).expect("32-byte hmac key");
        mac.update(data);
        mac.verify_slice(signature).map_err(|_| CryptoError)
    }
}

pub struct PureRustHandshakeTokenKey([u8; 32]);

impl PureRustHandshakeTokenKey {
    pub fn random() -> Self {
        let mut ikm = [0u8; 32];
        OsRng.fill_bytes(&mut ikm);
        Self(ikm)
    }
}

struct PureRustAes256GcmKey(Aes256Gcm);

impl crypto::AeadKey for PureRustAes256GcmKey {
    fn seal(&self, data: &mut Vec<u8>, additional_data: &[u8]) -> Result<(), CryptoError> {
        let nonce = Nonce::from_slice(&[0u8; 12]);
        self.0
            .encrypt_in_place(nonce, additional_data, data)
            .map_err(|_| CryptoError)
    }

    fn open<'a>(
        &self,
        data: &'a mut [u8],
        additional_data: &[u8],
    ) -> Result<&'a mut [u8], CryptoError> {
        if data.len() < 16 {
            return Err(CryptoError);
        }
        let nonce = Nonce::from_slice(&[0u8; 12]);
        let (cipher_text, tag_bytes) = data.split_at_mut(data.len() - 16);
        let tag = aes_gcm::Tag::from_slice(tag_bytes);
        self.0
            .decrypt_in_place_detached(nonce, additional_data, cipher_text, tag)
            .map_err(|_| CryptoError)?;
        let plain_len = data.len() - 16;
        Ok(&mut data[..plain_len])
    }
}

impl crypto::HandshakeTokenKey for PureRustHandshakeTokenKey {
    fn aead_from_hkdf(&self, random_bytes: &[u8]) -> Box<dyn crypto::AeadKey> {
        let hk = Hkdf::<Sha256>::new(None, &self.0);
        let mut okm = [0u8; 32];
        hk.expand(random_bytes, &mut okm)
            .expect("32-byte hkdf expand");
        let cipher = <Aes256Gcm as AeadKeyInit>::new_from_slice(&okm).expect("32-byte aes256 key");
        Box::new(PureRustAes256GcmKey(cipher))
    }
}

struct PureRustHeaderKey(Box<dyn rustls::quic::HeaderProtectionKey>);

impl HeaderKey for PureRustHeaderKey {
    fn decrypt(&self, pn_offset: usize, packet: &mut [u8]) {
        let (header, sample) = packet.split_at_mut(pn_offset + 4);
        let (first, rest) = header.split_at_mut(1);
        let pn_end = Ord::min(pn_offset + 3, rest.len());
        self.0
            .decrypt_in_place(
                &sample[..self.sample_size()],
                &mut first[0],
                &mut rest[pn_offset - 1..pn_end],
            )
            .unwrap();
    }

    fn encrypt(&self, pn_offset: usize, packet: &mut [u8]) {
        let (header, sample) = packet.split_at_mut(pn_offset + 4);
        let (first, rest) = header.split_at_mut(1);
        let pn_end = Ord::min(pn_offset + 3, rest.len());
        self.0
            .encrypt_in_place(
                &sample[..self.sample_size()],
                &mut first[0],
                &mut rest[pn_offset - 1..pn_end],
            )
            .unwrap();
    }

    fn sample_size(&self) -> usize {
        self.0.sample_len()
    }
}

struct PureRustPacketKey(Box<dyn rustls::quic::PacketKey>);

impl crypto::PacketKey for PureRustPacketKey {
    fn encrypt(&self, packet: u64, buf: &mut [u8], header_len: usize) {
        let (header, payload_tag) = buf.split_at_mut(header_len);
        let (payload, tag_storage) = payload_tag.split_at_mut(payload_tag.len() - self.tag_len());
        let tag = self.0.encrypt_in_place(packet, &*header, payload).unwrap();
        tag_storage.copy_from_slice(tag.as_ref());
    }

    fn decrypt(
        &self,
        packet: u64,
        header: &[u8],
        payload: &mut BytesMut,
    ) -> Result<(), CryptoError> {
        let plain = self
            .0
            .decrypt_in_place(packet, header, payload.as_mut())
            .map_err(|_| CryptoError)?;
        let plain_len = plain.len();
        payload.truncate(plain_len);
        Ok(())
    }

    fn tag_len(&self) -> usize {
        self.0.tag_len()
    }

    fn confidentiality_limit(&self) -> u64 {
        self.0.confidentiality_limit()
    }

    fn integrity_limit(&self) -> u64 {
        self.0.integrity_limit()
    }
}

fn wrap_keys(keys: rustls::quic::DirectionalKeys, remote: rustls::quic::DirectionalKeys) -> Keys {
    Keys {
        header: KeyPair {
            local: Box::new(PureRustHeaderKey(keys.header)),
            remote: Box::new(PureRustHeaderKey(remote.header)),
        },
        packet: KeyPair {
            local: Box::new(PureRustPacketKey(keys.packet)),
            remote: Box::new(PureRustPacketKey(remote.packet)),
        },
    }
}

fn initial_keys(version: Version, dst_cid: ConnectionId, side: Side, suite: &Suite) -> Keys {
    let rustls_side = match side {
        Side::Client => rustls::Side::Client,
        Side::Server => rustls::Side::Server,
    };
    let keys = suite.keys(&dst_cid, rustls_side, version);
    wrap_keys(keys.local, keys.remote)
}

fn interpret_version(version: u32) -> Result<Version, UnsupportedVersion> {
    match version {
        0xff00_001d..=0xff00_0020 => Ok(Version::V1Draft),
        0x0000_0001 | 0xff00_0021..=0xff00_0022 => Ok(Version::V1),
        _ => Err(UnsupportedVersion),
    }
}

fn params_to_vec(params: &TransportParameters) -> Vec<u8> {
    let mut bytes = Vec::new();
    params.write(&mut bytes);
    bytes
}

enum AesQuicHpCipher {
    Aes128(Aes128),
    Aes256(Aes256),
}

struct AesQuicHeaderProtectionKey(AesQuicHpCipher);

impl AesQuicHeaderProtectionKey {
    fn new_mask(&self, sample: &[u8]) -> Result<[u8; 5], rustls::Error> {
        if sample.len() != 16 {
            return Err(rustls::Error::General("QUIC sample of invalid length".into()));
        }
        let mut block = GenericArray::clone_from_slice(sample);
        match &self.0 {
            AesQuicHpCipher::Aes128(c) => c.encrypt_block(&mut block),
            AesQuicHpCipher::Aes256(c) => c.encrypt_block(&mut block),
        }
        let mut mask = [0u8; 5];
        mask.copy_from_slice(&block[..5]);
        Ok(mask)
    }

    fn xor_in_place(
        &self,
        sample: &[u8],
        first: &mut u8,
        packet_number: &mut [u8],
        masked: bool,
    ) -> Result<(), rustls::Error> {
        let mask = self.new_mask(sample)?;
        let (first_mask, pn_mask) = (&mask[0], &mask[1..]);
        if packet_number.len() > pn_mask.len() {
            return Err(rustls::Error::General("QUIC packet number too long".into()));
        }
        const LONG_HEADER_FORM: u8 = 0x80;
        let bits = if *first & LONG_HEADER_FORM == LONG_HEADER_FORM {
            0x0f
        } else {
            0x1f
        };
        let first_plain = if masked {
            *first ^ (*first_mask & bits)
        } else {
            *first
        };
        let pn_len = (first_plain & 0x03) as usize + 1;
        *first ^= *first_mask & bits;
        for (dst, m) in packet_number.iter_mut().zip(pn_mask).take(pn_len) {
            *dst ^= m;
        }
        Ok(())
    }
}

impl rustls::quic::HeaderProtectionKey for AesQuicHeaderProtectionKey {
    fn encrypt_in_place(
        &self,
        sample: &[u8],
        first: &mut u8,
        packet_number: &mut [u8],
    ) -> Result<(), rustls::Error> {
        self.xor_in_place(sample, first, packet_number, false)
    }

    fn decrypt_in_place(
        &self,
        sample: &[u8],
        first: &mut u8,
        packet_number: &mut [u8],
    ) -> Result<(), rustls::Error> {
        self.xor_in_place(sample, first, packet_number, true)
    }

    fn sample_len(&self) -> usize {
        16
    }
}

enum AesQuicAeadCipher {
    Aes128(Aes128Gcm),
    Aes256(Aes256Gcm),
}

struct AesQuicPacketKey {
    cipher: AesQuicAeadCipher,
    iv: rustls::crypto::cipher::Iv,
}

impl rustls::quic::PacketKey for AesQuicPacketKey {
    fn encrypt_in_place(
        &self,
        packet_number: u64,
        header: &[u8],
        payload: &mut [u8],
    ) -> Result<rustls::quic::Tag, rustls::Error> {
        let nonce_bytes = rustls::crypto::cipher::Nonce::new(&self.iv, packet_number).0;
        let nonce = Nonce::from_slice(&nonce_bytes);
        let tag = match &self.cipher {
            AesQuicAeadCipher::Aes128(c) => c.encrypt_in_place_detached(nonce, header, payload),
            AesQuicAeadCipher::Aes256(c) => c.encrypt_in_place_detached(nonce, header, payload),
        }
        .map_err(|_| rustls::Error::EncryptError)?;
        Ok(rustls::quic::Tag::from(tag.as_slice()))
    }

    fn decrypt_in_place<'a>(
        &self,
        packet_number: u64,
        header: &[u8],
        payload: &'a mut [u8],
    ) -> Result<&'a [u8], rustls::Error> {
        let Some(plain_len) = payload.len().checked_sub(16) else {
            return Err(rustls::Error::DecryptError);
        };
        let nonce_bytes = rustls::crypto::cipher::Nonce::new(&self.iv, packet_number).0;
        let nonce = Nonce::from_slice(&nonce_bytes);
        let (ct, tag_bytes) = payload.split_at_mut(plain_len);
        let tag = aes_gcm::Tag::clone_from_slice(tag_bytes);
        match &self.cipher {
            AesQuicAeadCipher::Aes128(c) => {
                c.decrypt_in_place_detached(nonce, header, ct, &tag)
            }
            AesQuicAeadCipher::Aes256(c) => {
                c.decrypt_in_place_detached(nonce, header, ct, &tag)
            }
        }
        .map_err(|_| rustls::Error::DecryptError)?;
        Ok(&payload[..plain_len])
    }

    fn tag_len(&self) -> usize {
        16
    }

    fn confidentiality_limit(&self) -> u64 {
        1 << 23
    }

    fn integrity_limit(&self) -> u64 {
        1 << 52
    }
}

struct Aes128GcmQuicAlgorithm;
struct Aes256GcmQuicAlgorithm;

static AES_128_GCM_QUIC_ALG: Aes128GcmQuicAlgorithm = Aes128GcmQuicAlgorithm;
static AES_256_GCM_QUIC_ALG: Aes256GcmQuicAlgorithm = Aes256GcmQuicAlgorithm;

impl rustls::quic::Algorithm for Aes128GcmQuicAlgorithm {
    fn packet_key(
        &self,
        key: rustls::crypto::cipher::AeadKey,
        iv: rustls::crypto::cipher::Iv,
    ) -> Box<dyn rustls::quic::PacketKey> {
        let cipher = <Aes128Gcm as AeadKeyInit>::new_from_slice(key.as_ref())
            .expect("16-byte AES-128-GCM QUIC key");
        Box::new(AesQuicPacketKey {
            cipher: AesQuicAeadCipher::Aes128(cipher),
            iv,
        })
    }

    fn header_protection_key(
        &self,
        key: rustls::crypto::cipher::AeadKey,
    ) -> Box<dyn rustls::quic::HeaderProtectionKey> {
        let cipher = <Aes128 as BlockKeyInit>::new_from_slice(key.as_ref())
            .expect("16-byte AES-128 QUIC header protection key");
        Box::new(AesQuicHeaderProtectionKey(AesQuicHpCipher::Aes128(cipher)))
    }

    fn aead_key_len(&self) -> usize {
        16
    }
}

impl rustls::quic::Algorithm for Aes256GcmQuicAlgorithm {
    fn packet_key(
        &self,
        key: rustls::crypto::cipher::AeadKey,
        iv: rustls::crypto::cipher::Iv,
    ) -> Box<dyn rustls::quic::PacketKey> {
        let cipher = <Aes256Gcm as AeadKeyInit>::new_from_slice(key.as_ref())
            .expect("32-byte AES-256-GCM QUIC key");
        Box::new(AesQuicPacketKey {
            cipher: AesQuicAeadCipher::Aes256(cipher),
            iv,
        })
    }

    fn header_protection_key(
        &self,
        key: rustls::crypto::cipher::AeadKey,
    ) -> Box<dyn rustls::quic::HeaderProtectionKey> {
        let cipher = <Aes256 as BlockKeyInit>::new_from_slice(key.as_ref())
            .expect("32-byte AES-256 QUIC header protection key");
        Box::new(AesQuicHeaderProtectionKey(AesQuicHpCipher::Aes256(cipher)))
    }

    fn aead_key_len(&self) -> usize {
        32
    }
}

/// Pure-Rust `rustls::crypto::CryptoProvider` augmenting `rustls-rustcrypto` TLS 1.3 cipher suites
/// (`TLS13_AES_128_GCM_SHA256` and `TLS13_AES_256_GCM_SHA384`) with RFC 9001 QUIC packet & header protection.
pub fn quic_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: OnceLock<Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| {
        let mut base = rustls_rustcrypto::provider();
        let mut upgraded = Vec::with_capacity(base.cipher_suites.len());
        for cs in &base.cipher_suites {
            match (cs.suite(), cs.tls13()) {
                (CipherSuite::TLS13_AES_128_GCM_SHA256, Some(s)) => {
                    let leaked: &'static rustls::Tls13CipherSuite =
                        Box::leak(Box::new(rustls::Tls13CipherSuite {
                            common: rustls::crypto::CipherSuiteCommon {
                                suite: s.common.suite,
                                hash_provider: s.common.hash_provider,
                                confidentiality_limit: 1 << 23,
                            },
                            hkdf_provider: s.hkdf_provider,
                            aead_alg: s.aead_alg,
                            quic: Some(&AES_128_GCM_QUIC_ALG),
                        }));
                    upgraded.push(rustls::SupportedCipherSuite::Tls13(leaked));
                }
                (CipherSuite::TLS13_AES_256_GCM_SHA384, Some(s)) => {
                    let leaked: &'static rustls::Tls13CipherSuite =
                        Box::leak(Box::new(rustls::Tls13CipherSuite {
                            common: rustls::crypto::CipherSuiteCommon {
                                suite: s.common.suite,
                                hash_provider: s.common.hash_provider,
                                confidentiality_limit: 1 << 23,
                            },
                            hkdf_provider: s.hkdf_provider,
                            aead_alg: s.aead_alg,
                            quic: Some(&AES_256_GCM_QUIC_ALG),
                        }));
                    upgraded.push(rustls::SupportedCipherSuite::Tls13(leaked));
                }
                _ => {}
            }
        }
        base.cipher_suites = upgraded;
        Arc::new(base)
    }))
}

fn initial_suite_from_provider(provider: &Arc<rustls::crypto::CryptoProvider>) -> Option<Suite> {
    provider
        .cipher_suites
        .iter()
        .find_map(|cs| match (cs.suite(), cs.tls13()) {
            (CipherSuite::TLS13_AES_128_GCM_SHA256, Some(suite)) => Some(suite.quic_suite()),
            _ => None,
        })
        .flatten()
}

pub struct HandshakeData {
    pub protocol: Option<Vec<u8>>,
    pub server_name: Option<String>,
}

struct PureRustTlsSession {
    version: Version,
    got_handshake_data: bool,
    next_secrets: Option<Secrets>,
    inner: RustlsQuicConn,
    suite: Suite,
}

impl PureRustTlsSession {
    fn side(&self) -> Side {
        match self.inner {
            RustlsQuicConn::Client(_) => Side::Client,
            RustlsQuicConn::Server(_) => Side::Server,
        }
    }
}

impl crypto::Session for PureRustTlsSession {
    fn initial_keys(&self, dst_cid: &ConnectionId, side: Side) -> Keys {
        initial_keys(self.version, *dst_cid, side, &self.suite)
    }

    fn handshake_data(&self) -> Option<Box<dyn Any>> {
        if !self.got_handshake_data {
            return None;
        }
        Some(Box::new(HandshakeData {
            protocol: self.inner.alpn_protocol().map(|x| x.into()),
            server_name: match self.inner {
                RustlsQuicConn::Client(_) => None,
                RustlsQuicConn::Server(ref session) => session.server_name().map(|x| x.into()),
            },
        }))
    }

    fn peer_identity(&self) -> Option<Box<dyn Any>> {
        self.inner.peer_certificates().map(|v| -> Box<dyn Any> {
            Box::new(
                v.iter()
                    .map(|c| c.clone().into_owned())
                    .collect::<Vec<CertificateDer<'static>>>(),
            )
        })
    }

    fn early_crypto(&self) -> Option<(Box<dyn HeaderKey>, Box<dyn crypto::PacketKey>)> {
        let keys = self.inner.zero_rtt_keys()?;
        Some((
            Box::new(PureRustHeaderKey(keys.header)),
            Box::new(PureRustPacketKey(keys.packet)),
        ))
    }

    fn early_data_accepted(&self) -> Option<bool> {
        match self.inner {
            RustlsQuicConn::Client(ref session) => Some(session.is_early_data_accepted()),
            _ => None,
        }
    }

    fn is_handshaking(&self) -> bool {
        self.inner.is_handshaking()
    }

    #[allow(deprecated)]
    fn read_handshake(&mut self, buf: &[u8]) -> Result<bool, TransportError> {
        self.inner.read_hs(buf).map_err(|e| {
            if let Some(alert) = self.inner.alert() {
                TransportError {
                    code: TransportErrorCode::crypto(alert.into()),
                    frame: None,
                    reason: e.to_string(),
                }
            } else {
                TransportError {
                    code: TransportErrorCode::PROTOCOL_VIOLATION,
                    frame: None,
                    reason: format!("TLS error: {e}"),
                }
            }
        })?;
        if !self.got_handshake_data {
            let have_server_name = match self.inner {
                RustlsQuicConn::Client(_) => false,
                RustlsQuicConn::Server(ref session) => session.server_name().is_some(),
            };
            if self.inner.alpn_protocol().is_some() || have_server_name || !self.is_handshaking() {
                self.got_handshake_data = true;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        match self.inner.quic_transport_parameters() {
            None => Ok(None),
            Some(buf) => match TransportParameters::read(self.side(), &mut io::Cursor::new(buf)) {
                Ok(params) => Ok(Some(params)),
                Err(e) => Err(e.into()),
            },
        }
    }

    fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
        let keys = match self.inner.write_hs(buf)? {
            KeyChange::Handshake { keys } => keys,
            KeyChange::OneRtt { keys, next } => {
                self.next_secrets = Some(next);
                keys
            }
        };
        Some(wrap_keys(keys.local, keys.remote))
    }

    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn crypto::PacketKey>>> {
        let secrets = self.next_secrets.as_mut()?;
        let keys = secrets.next_packet_keys();
        Some(KeyPair {
            local: Box::new(PureRustPacketKey(keys.local)),
            remote: Box::new(PureRustPacketKey(keys.remote)),
        })
    }

    fn is_valid_retry(&self, orig_dst_cid: &ConnectionId, header: &[u8], payload: &[u8]) -> bool {
        let Some(tag_start) = payload.len().checked_sub(16) else {
            return false;
        };
        let mut aad = Vec::with_capacity(1 + orig_dst_cid.len() + header.len() + tag_start);
        aad.push(orig_dst_cid.len() as u8);
        aad.extend_from_slice(orig_dst_cid);
        aad.extend_from_slice(header);
        aad.extend_from_slice(&payload[..tag_start]);

        let (nonce, key) = match self.version {
            Version::V1 => (RETRY_INTEGRITY_NONCE_V1, RETRY_INTEGRITY_KEY_V1),
            Version::V1Draft => (RETRY_INTEGRITY_NONCE_DRAFT, RETRY_INTEGRITY_KEY_DRAFT),
            _ => return false,
        };
        let cipher = <Aes128Gcm as AeadKeyInit>::new_from_slice(&key).expect("16-byte aes128 key");
        use aes_gcm::aead::Aead;
        cipher
            .decrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &payload[tag_start..],
                    aad: &aad,
                },
            )
            .is_ok()
    }

    fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &[u8],
        context: &[u8],
    ) -> Result<(), ExportKeyingMaterialError> {
        self.inner
            .export_keying_material(output, label, Some(context))
            .map(|_| ())
            .map_err(|_| ExportKeyingMaterialError)
    }
}

pub struct PureRustQuicServerConfig {
    inner: Arc<rustls::ServerConfig>,
    initial: Suite,
}

impl PureRustQuicServerConfig {
    pub fn from_identity(id: &WebTransportIdentity) -> Result<Self, String> {
        let provider = quic_crypto_provider();
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| format!("tls13 server builder: {e}"))?
            .with_no_client_auth()
            .with_single_cert(vec![id.cert_der.clone()], id.key_der.clone_key())
            .map_err(|e| format!("tls13 single cert: {e}"))?;
        tls.alpn_protocols = vec![b"h3".to_vec()];
        tls.max_early_data_size = u32::MAX;
        let initial = initial_suite_from_provider(&provider)
            .ok_or_else(|| "missing TLS13_AES_128_GCM_SHA256 initial QUIC suite".to_string())?;
        Ok(Self {
            inner: Arc::new(tls),
            initial,
        })
    }
}

impl crypto::ServerConfig for PureRustQuicServerConfig {
    fn initial_keys(
        &self,
        version: u32,
        dst_cid: &ConnectionId,
    ) -> Result<Keys, UnsupportedVersion> {
        let version = interpret_version(version)?;
        Ok(initial_keys(version, *dst_cid, Side::Server, &self.initial))
    }

    fn retry_tag(&self, version: u32, orig_dst_cid: &ConnectionId, packet: &[u8]) -> [u8; 16] {
        let version = interpret_version(version).unwrap();
        let (nonce, key) = match version {
            Version::V1 => (RETRY_INTEGRITY_NONCE_V1, RETRY_INTEGRITY_KEY_V1),
            Version::V1Draft => (RETRY_INTEGRITY_NONCE_DRAFT, RETRY_INTEGRITY_KEY_DRAFT),
            _ => unreachable!(),
        };
        let mut aad = Vec::with_capacity(1 + orig_dst_cid.len() + packet.len());
        aad.push(orig_dst_cid.len() as u8);
        aad.extend_from_slice(orig_dst_cid);
        aad.extend_from_slice(packet);

        let cipher = <Aes128Gcm as AeadKeyInit>::new_from_slice(&key).expect("16-byte aes128 key");
        let mut empty = Vec::new();
        cipher
            .encrypt_in_place(Nonce::from_slice(&nonce), &aad, &mut empty)
            .expect("retry tag seal");
        let mut out = [0u8; 16];
        out.copy_from_slice(&empty);
        out
    }

    fn start_session(
        self: Arc<Self>,
        version: u32,
        params: &TransportParameters,
    ) -> Box<dyn crypto::Session> {
        let version = interpret_version(version).unwrap();
        Box::new(PureRustTlsSession {
            version,
            got_handshake_data: false,
            next_secrets: None,
            inner: RustlsQuicConn::Server(
                rustls::quic::ServerConnection::new(
                    Arc::clone(&self.inner),
                    version,
                    params_to_vec(params),
                )
                .unwrap(),
            ),
            suite: self.initial,
        })
    }
}

/// W3C `serverCertificateHashes`-equivalent certificate pinning verifier for Rust QUIC clients/tests.
#[derive(Debug)]
pub struct CertSha256Verifier {
    expected_sha256: [u8; 32],
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl CertSha256Verifier {
    pub fn new(expected_sha256: [u8; 32]) -> Self {
        Self {
            expected_sha256,
            provider: quic_crypto_provider(),
        }
    }
}

impl ServerCertVerifier for CertSha256Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let actual: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        let mut diff = 0u8;
        for i in 0..32 {
            diff |= actual[i] ^ self.expected_sha256[i];
        }
        if diff != 0 {
            return Err(rustls::Error::General("serverCertificateHashes mismatch".into()));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub struct PureRustQuicClientConfig {
    inner: Arc<rustls::ClientConfig>,
    initial: Suite,
}

impl PureRustQuicClientConfig {
    pub fn with_cert_hash(expected_sha256: [u8; 32]) -> Result<Self, String> {
        let provider = quic_crypto_provider();
        let verifier = Arc::new(CertSha256Verifier::new(expected_sha256));
        let mut tls = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| format!("tls13 client builder: {e}"))?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        tls.enable_early_data = true;
        let initial = initial_suite_from_provider(&provider)
            .ok_or_else(|| "missing TLS13_AES_128_GCM_SHA256 initial QUIC suite".to_string())?;
        Ok(Self {
            inner: Arc::new(tls),
            initial,
        })
    }
}

impl crypto::ClientConfig for PureRustQuicClientConfig {
    fn start_session(
        self: Arc<Self>,
        version: u32,
        server_name: &str,
        params: &TransportParameters,
    ) -> Result<Box<dyn crypto::Session>, ConnectError> {
        let version = interpret_version(version)?;
        let sni = ServerName::try_from(server_name)
            .map_err(|_| ConnectError::InvalidServerName(server_name.into()))?
            .to_owned();
        Ok(Box::new(PureRustTlsSession {
            version,
            got_handshake_data: false,
            next_secrets: None,
            inner: RustlsQuicConn::Client(
                rustls::quic::ClientConnection::new(
                    Arc::clone(&self.inner),
                    version,
                    sni,
                    params_to_vec(params),
                )
                .unwrap(),
            ),
            suite: self.initial,
        }))
    }
}

// ============================================================================
// 3. QUIC Endpoint Builder, RFC 9297 Datagram Framing & BiStream Framing
// ============================================================================

pub fn default_wt_transport_config() -> quinn::TransportConfig {
    let mut tc = quinn::TransportConfig::default();
    tc.max_concurrent_bidi_streams(16u32.into());
    tc.max_concurrent_uni_streams(16u32.into());
    tc.datagram_receive_buffer_size(Some(262_144));
    tc.datagram_send_buffer_size(262_144);
    tc.keep_alive_interval(Some(Duration::from_secs(10)));
    if let Ok(idle) = Duration::from_secs(30).try_into() {
        tc.max_idle_timeout(Some(idle));
    }
    tc
}

pub fn bind_webtransport_endpoint(
    bind_addr: SocketAddr,
) -> Result<(quinn::Endpoint, SocketAddr, [u8; 32]), String> {
    let identity = WebTransportIdentity::generate_self_signed(Some(bind_addr.ip()))?;
    let cert_hash = identity.cert_hash_sha256;
    let quic_crypto = Arc::new(PureRustQuicServerConfig::from_identity(&identity)?);
    let token_key = Arc::new(PureRustHandshakeTokenKey::random());
    let mut server_cfg = quinn::ServerConfig::new(quic_crypto, token_key);
    server_cfg.transport_config(Arc::new(default_wt_transport_config()));

    let mut endpoint_cfg = quinn::EndpointConfig::new(Arc::new(PureRustHmacKey::random()));
    let _ = endpoint_cfg.max_udp_payload_size(1_452);

    let std_sock = std::net::UdpSocket::bind(bind_addr)
        .map_err(|e| format!("bind webtransport udp {bind_addr}: {e}"))?;
    std_sock
        .set_nonblocking(true)
        .map_err(|e| format!("udp set_nonblocking: {e}"))?;
    let actual_addr = std_sock
        .local_addr()
        .map_err(|e| format!("udp local_addr: {e}"))?;

    let runtime = quinn::default_runtime().ok_or_else(|| "missing tokio quinn runtime".to_string())?;
    let endpoint = quinn::Endpoint::new(endpoint_cfg, Some(server_cfg), std_sock, runtime)
        .map_err(|e| format!("quinn endpoint init: {e}"))?;

    Ok((endpoint, actual_addr, cert_hash))
}

/// Encode an RFC 9297 Section 2.1 HTTP/3 WebTransport datagram (`[QUIC_VarInt(quarter_stream_id)][payload]`).
pub fn encode_h3_datagram(quarter_stream_id: u64, payload: &[u8]) -> Bytes {
    let mut out = BytesMut::with_capacity(8 + payload.len());
    if quarter_stream_id < 64 {
        out.extend_from_slice(&[quarter_stream_id as u8]);
    } else if quarter_stream_id < 16_384 {
        let v = (0x4000u16) | (quarter_stream_id as u16);
        out.extend_from_slice(&v.to_be_bytes());
    } else if quarter_stream_id < (1 << 30) {
        let v = (0x8000_0000u32) | (quarter_stream_id as u32);
        out.extend_from_slice(&v.to_be_bytes());
    } else {
        let v = (0xC000_0000_0000_0000u64) | quarter_stream_id;
        out.extend_from_slice(&v.to_be_bytes());
    }
    out.extend_from_slice(payload);
    out.freeze()
}

/// Decode an RFC 9297 Section 2.1 HTTP/3 WebTransport datagram into `(quarter_stream_id, payload)`.
pub fn decode_h3_datagram(raw: &[u8]) -> Option<(u64, &[u8])> {
    let first = *raw.first()?;
    let tag = first >> 6;
    let len = 1usize << tag;
    if raw.len() <= len {
        return None;
    }
    let qid = match len {
        1 => u64::from(first & 0x3F),
        2 => u64::from(u16::from_be_bytes([first & 0x3F, raw[1]])),
        4 => u64::from(u32::from_be_bytes([first & 0x3F, raw[1], raw[2], raw[3]])),
        8 => u64::from_be_bytes([
            first & 0x3F,
            raw[1],
            raw[2],
            raw[3],
            raw[4],
            raw[5],
            raw[6],
            raw[7],
        ]),
        _ => return None,
    };
    Some((qid, &raw[len..]))
}

pub async fn write_wt_bistream_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &[u8],
) -> Result<(), &'static str> {
    if frame.is_empty() || frame.len() > MAX_WT_BISTREAM_FRAME_BYTES {
        return Err("invalid bistream frame length");
    }
    let len_prefix = (frame.len() as u32).to_le_bytes();
    writer
        .write_all(&len_prefix)
        .await
        .map_err(|_| "bistream write len")?;
    writer
        .write_all(frame)
        .await
        .map_err(|_| "bistream write body")?;
    writer.flush().await.map_err(|_| "bistream flush")?;
    Ok(())
}

pub async fn read_wt_bistream_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_len: usize,
) -> Result<Vec<u8>, &'static str> {
    let mut hdr = [0u8; 4];
    reader
        .read_exact(&mut hdr)
        .await
        .map_err(|_| "bistream read len")?;
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > max_len.min(MAX_WT_BISTREAM_FRAME_BYTES) {
        return Err("bistream frame out of bounds");
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .map_err(|_| "bistream read body")?;
    Ok(buf)
}

/// Keep the in-progress read in the stream, outside each short-lived `next()` future.
pub(crate) fn bistream_frames<R: AsyncRead + Unpin>(
    reader: R,
    max_len: usize,
) -> impl futures_util::Stream<Item = Result<Vec<u8>, &'static str>> {
    futures_util::stream::unfold(Some(reader), move |state| async move {
        let mut reader = state?;
        let frame = read_wt_bistream_frame(&mut reader, max_len).await;
        let next = frame.is_ok().then_some(reader);
        Some((frame, next))
    })
}

#[inline]
pub fn is_unreliable_motion_subframe(sub: &[u8]) -> bool {
    // 1) Compact or full `NB01` Owner authority state (`kind == 129 | 131`)
    if sub.starts_with(b"NB01") && matches!(sub.get(4), Some(&129 | &131)) {
        return true;
    }
    // 2) Non-reset `IS\x03` remote visibility delta (`flags == 0`); `reset` (`flags == 1`) stays on BiStream!
    if sub.starts_with(b"IS\x03") && sub.get(3) == Some(&0) {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn interrupted_stream_reads_preserve_partial_header_and_body() {
        use futures_util::StreamExt;
        let (mut writer, reader) = tokio::io::duplex(64);
        let frames = bistream_frames(reader, 8);
        tokio::pin!(frames);
        for fragment in [b"\x05\x00".as_slice(), b"\x00\x00he"] {
            writer.write_all(fragment).await.unwrap();
            tokio::select! {
                biased;
                _ = frames.next() => panic!("incomplete frame"),
                _ = std::future::ready(()) => {}
            }
        }
        writer.write_all(b"llo\x01\x00\x00\x00!").await.unwrap();
        drop(writer);
        assert_eq!(frames.next().await.unwrap().unwrap(), b"hello");
        assert_eq!(frames.next().await.unwrap().unwrap(), b"!");
        assert!(frames.next().await.unwrap().is_err());
        assert!(frames.next().await.is_none());
    }

    #[tokio::test]
    async fn pure_rust_p256_cert_quic_bistream_and_rfc9297_datagrams_roundtrip() {
        let (server_ep, server_addr, cert_hash) =
            bind_webtransport_endpoint(SocketAddr::from(([127, 0, 0, 1], 0)))
                .expect("bind webtransport server");

        let server_task = tokio::spawn(async move {
            let incoming = server_ep.accept().await.expect("incoming quic");
            let conn = incoming.await.expect("server quic handshake");
            let (mut tx, mut rx) = conn.accept_bi().await.expect("accept bi");
            let hello = read_wt_bistream_frame(&mut rx, 1024).await.unwrap();
            assert_eq!(hello, b"WT-HELLO-BISTREAM");
            write_wt_bistream_frame(&mut tx, b"WT-WELCOME-BISTREAM")
                .await
                .unwrap();

            let dgram = conn.read_datagram().await.expect("recv client datagram");
            let (qid, payload) = decode_h3_datagram(&dgram).expect("rfc9297 decode");
            assert_eq!(qid, 0);
            assert_eq!(payload, b"ISD1-MOVE-DGRAM");
            conn.send_datagram(encode_h3_datagram(0, b"ISD1-OWNER-DGRAM"))
                .expect("send server datagram");
            let _ = tokio::time::sleep(Duration::from_millis(40)).await;
            server_ep.close(0u32.into(), b"done");
        });

        let client_crypto =
            Arc::new(PureRustQuicClientConfig::with_cert_hash(cert_hash).unwrap());
        let mut client_cfg = quinn::ClientConfig::new(client_crypto);
        client_cfg.transport_config(Arc::new(default_wt_transport_config()));

        let client_sock = std::net::UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        client_sock.set_nonblocking(true).unwrap();
        let client_ep = quinn::Endpoint::new(
            quinn::EndpointConfig::new(Arc::new(PureRustHmacKey::random())),
            None,
            client_sock,
            quinn::default_runtime().unwrap(),
        )
        .unwrap();

        let conn = client_ep
            .connect_with(client_cfg, server_addr, "localhost")
            .unwrap()
            .await
            .expect("TLS 1.3 P-256 cert hash pinned QUIC handshake must succeed");

        let (mut tx, mut rx) = conn.open_bi().await.expect("open bi");
        write_wt_bistream_frame(&mut tx, b"WT-HELLO-BISTREAM")
            .await
            .unwrap();
        let welcome = read_wt_bistream_frame(&mut rx, 1024).await.unwrap();
        assert_eq!(welcome, b"WT-WELCOME-BISTREAM");

        conn.send_datagram(encode_h3_datagram(0, b"ISD1-MOVE-DGRAM"))
            .expect("client send datagram");
        let reply_dgram = conn.read_datagram().await.expect("client recv datagram");
        let (qid, reply_payload) = decode_h3_datagram(&reply_dgram).unwrap();
        assert_eq!(qid, 0);
        assert_eq!(reply_payload, b"ISD1-OWNER-DGRAM");

        client_ep.close(0u32.into(), b"done");
        server_task.await.unwrap();
    }
}
