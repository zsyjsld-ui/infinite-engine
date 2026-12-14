//! Optional private admission between a trusted login service and one game
//! node. The public caller never receives this key or the internal assertion.
use super::{Admission, EdgeHttpRequest};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct LoginKey([u8; 32]);

impl LoginKey {
    pub fn from_hex(text: &str) -> Option<Self> {
        let bytes = hex(text)?;
        (bytes != [0; 32]).then_some(Self(bytes))
    }

    // A one-use pairing proof. Separate domain from all admission tokens.
    pub(crate) fn worker_proof(&self, invitation:&[u8;32])->[u8;32] {
        use sha2::Digest;
        let mut mac=Hmac::<Sha256>::new_from_slice(&self.0).unwrap();
        mac.update(b"IE-ENROLL-1");
        mac.update(&Sha256::digest(invitation));
        mac.finalize().into_bytes().into()
    }

    pub fn authorize(&self, request: &EdgeHttpRequest, node: u32) -> Option<Admission> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        self.check(request.bearer_token()?, &request.path, node, now)
    }

    fn check(&self, token: &str, path: &str, node: u32, now: u64) -> Option<Admission> {
        let (body, tag) = token.rsplit_once('.')?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).ok()?;
        mac.update(body.as_bytes());
        mac.verify_slice(&hex(tag)?).ok()?;
        let mut fields = body.split('.');
        if fields.next()? != "IEHOP1" || fields.next()? != node.to_string() ||
            fields.next()? != path { return None }
        let expires = fields.next()?.parse::<u64>().ok()?;
        let account = fields.next()?.parse::<u64>().ok()?;
        let slot = fields.next()?.parse::<u16>().ok()?;
        if fields.next().is_some() || expires <= now || expires-now > 15 || slot == 0 ||
            account == 0 && path != "/session/maintenance" { return None }
        Some(Admission { account, slot })
    }
}

fn hex(text: &str) -> Option<[u8;32]> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) { return None }
    let mut out = [0;32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i*2..i*2+2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_assertions_bind_node_method_account_and_expiry() {
        let key = LoginKey([1;32]);
        let sign = |body:&str| {
            let mut mac = Hmac::<Sha256>::new_from_slice(&key.0).unwrap();
            mac.update(body.as_bytes());
            let sig = mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect::<String>();
            format!("{body}.{sig}")
        };
        let token = sign("IEHOP1.2./session.109.35.4");
        let a = key.check(&token,"/session",2,100).unwrap();
        assert_eq!((a.account,a.slot),(35,4));
        assert!(key.check(&token,"/session",1,100).is_none());
        assert!(key.check(&token,"/session/maintenance",2,100).is_none());
        assert!(key.check(&token,"/session",2,109).is_none());
        assert!(key.check(&token,"/session",2,90).is_none());
        assert!(key.check(&token.replace(".35.",".36."),"/session",2,100).is_none());
        assert!(key.check(&sign("IEHOP1.2./session.109.0.4"),"/session",2,100).is_none());
        assert!(LoginKey::from_hex(&"0".repeat(64)).is_none());
    }
}
