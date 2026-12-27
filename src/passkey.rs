//! Passkeys (WebAuthn), checked here with `ring`.
//!
//! A passkey is a key pair the guest's device makes for this site and keeps
//! (in its keychain or password manager); the site stores the public half.
//! Signing in, the site sends a random challenge, the device signs it after
//! the guest unlocks it (Face ID, fingerprint, PIN), and the site checks the
//! signature. Passkeys sit beside personal links and email sign-in; they
//! don't replace them.
//!
//! This is the relying-party side of WebAuthn Level 2, for passkeys only:
//! discoverable credentials, user verification required, and no
//! attestation (the site doesn't care which company made the device, so it
//! asks for "none" and ignores any attestation statement it gets anyway).
//! The checks, in the spec's order:
//!
//! - clientDataJSON: the right `type`, our challenge, our origin, not
//!   cross-origin;
//! - authenticator data: the hash of our RP ID, user present and verified;
//! - registering: the credential ID and its public key (COSE: ES256, EdDSA
//!   or RS256);
//! - signing in: a signature by the stored key over the authenticator data
//!   and the hash of clientDataJSON, and a signature counter that moved
//!   forward (when the device keeps one).
//!
//! `webauthn-rs` would do this too, but needs OpenSSL; `ring` is already in
//! the build (for email's TLS), and passkeys need only a sliver of it.

use ring::{digest, signature};

/// Who the passkeys are for: the site, as browsers see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelyingParty {
    /// The RP ID: the site's host name.
    pub id: String,
    /// The origin pages are served from.
    pub origin: String,
    /// Shown by the device when saving a passkey.
    pub name: String,
}

impl RelyingParty {
    /// From the site's public URL (`https://host[:port][/...]`).
    pub fn from_public_url(url: &str, name: &str) -> Option<Self> {
        let (scheme, rest) = url.split_once("://")?;
        if scheme != "https" && scheme != "http" {
            return None;
        }
        let authority = rest.split('/').next()?;
        if authority.is_empty() || authority.contains('@') {
            return None;
        }
        let host = if let Some(v6) = authority.strip_prefix('[') {
            v6.split(']').next()?
        } else {
            match authority.rsplit_once(':') {
                Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
                _ => authority,
            }
        };
        Some(Self {
            id: host.to_ascii_lowercase(),
            origin: format!("{scheme}://{}", authority.to_ascii_lowercase()),
            name: name.to_string(),
        })
    }
}

/// Signature algorithms, by their COSE numbers.
pub const ES256: i64 = -7;
pub const EDDSA: i64 = -8;
pub const RS256: i64 = -257;
/// What the site asks devices for, in order of preference.
pub const ALGORITHMS: [i64; 3] = [ES256, EDDSA, RS256];

/// A passkey the device just made, once it checks out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPasskey {
    pub credential_id: Vec<u8>,
    /// The public key as the device sent it (a COSE key, in CBOR).
    pub public_key: Vec<u8>,
    pub sign_count: u32,
}

/// Why a passkey was refused. The messages are for logs; guests see a
/// plainer one.
pub type Refused = &'static str;

/// Checks a new passkey (`navigator.credentials.create`'s response).
pub fn verify_registration(
    rp: &RelyingParty,
    challenge: &[u8],
    client_data_json: &[u8],
    attestation_object: &[u8],
) -> Result<NewPasskey, Refused> {
    check_client_data(rp, "webauthn.create", challenge, client_data_json)?;
    let object = Cbor::decode(attestation_object)?;
    let auth_data = object
        .get_text("authData")
        .and_then(Cbor::bytes)
        .ok_or("no authenticator data")?;
    let parsed = AuthData::parse(auth_data)?;
    parsed.check(rp)?;
    let attested = parsed
        .attested
        .ok_or("no credential in the authenticator data")?;
    if attested.credential_id.is_empty() || attested.credential_id.len() > 1023 {
        return Err("credential ID has the wrong length");
    }
    CoseKey::parse(&attested.public_key)?;
    Ok(NewPasskey {
        credential_id: attested.credential_id,
        public_key: attested.public_key,
        sign_count: parsed.sign_count,
    })
}

/// Checks a sign-in (`navigator.credentials.get`'s response) against the
/// stored passkey, returning its new signature count.
pub fn verify_assertion(
    rp: &RelyingParty,
    challenge: &[u8],
    client_data_json: &[u8],
    authenticator_data: &[u8],
    signature_bytes: &[u8],
    public_key: &[u8],
    stored_count: u32,
) -> Result<u32, Refused> {
    check_client_data(rp, "webauthn.get", challenge, client_data_json)?;
    let parsed = AuthData::parse(authenticator_data)?;
    parsed.check(rp)?;
    let mut signed = authenticator_data.to_vec();
    signed.extend_from_slice(digest::digest(&digest::SHA256, client_data_json).as_ref());
    CoseKey::parse(public_key)?.verify(&signed, signature_bytes)?;
    // Devices that count sign-ins must count up; a count that goes back
    // means the key was copied. Synced passkeys always send 0.
    if (parsed.sign_count != 0 || stored_count != 0) && parsed.sign_count <= stored_count {
        return Err("signature counter went backwards");
    }
    Ok(parsed.sign_count)
}

fn check_client_data(
    rp: &RelyingParty,
    kind: &str,
    challenge: &[u8],
    json: &[u8],
) -> Result<(), Refused> {
    #[derive(serde::Deserialize)]
    struct ClientData {
        #[serde(rename = "type")]
        kind: String,
        challenge: String,
        origin: String,
        #[serde(default, rename = "crossOrigin")]
        cross_origin: bool,
    }
    let data: ClientData = serde_json::from_slice(json).map_err(|_| "clientDataJSON isn't JSON")?;
    if data.kind != kind {
        return Err("clientDataJSON is for the wrong ceremony");
    }
    if from_b64url(&data.challenge).as_deref() != Some(challenge) {
        return Err("wrong challenge");
    }
    if data.origin != rp.origin {
        return Err("wrong origin");
    }
    if data.cross_origin {
        return Err("cross-origin");
    }
    Ok(())
}

const USER_PRESENT: u8 = 0x01;
const USER_VERIFIED: u8 = 0x04;
const ATTESTED: u8 = 0x40;
const EXTENSIONS: u8 = 0x80;

struct AuthData {
    rp_id_hash: [u8; 32],
    flags: u8,
    sign_count: u32,
    attested: Option<Attested>,
}

struct Attested {
    credential_id: Vec<u8>,
    public_key: Vec<u8>,
}

impl AuthData {
    fn parse(b: &[u8]) -> Result<Self, Refused> {
        if b.len() < 37 {
            return Err("authenticator data is too short");
        }
        let rp_id_hash: [u8; 32] = b[..32]
            .try_into()
            .map_err(|_| "authenticator data is too short")?;
        let flags = b[32];
        let sign_count = u32::from_be_bytes([b[33], b[34], b[35], b[36]]);
        let mut rest = &b[37..];
        let attested = if flags & ATTESTED != 0 {
            // AAGUID (16), credential ID length (2), credential ID, COSE key.
            if rest.len() < 18 {
                return Err("attested credential data is too short");
            }
            let len = u16::from_be_bytes([rest[16], rest[17]]) as usize;
            rest = &rest[18..];
            if rest.len() < len {
                return Err("credential ID runs past the end");
            }
            let (id, after) = rest.split_at(len);
            let mut pos = 0;
            Cbor::parse(after, &mut pos, 0)?;
            let (key, after) = after.split_at(pos);
            rest = after;
            Some(Attested {
                credential_id: id.to_vec(),
                public_key: key.to_vec(),
            })
        } else {
            None
        };
        if flags & EXTENSIONS != 0 {
            let mut pos = 0;
            Cbor::parse(rest, &mut pos, 0)?;
            rest = &rest[pos..];
        }
        if !rest.is_empty() {
            return Err("extra bytes after the authenticator data");
        }
        Ok(Self {
            rp_id_hash,
            flags,
            sign_count,
            attested,
        })
    }

    fn check(&self, rp: &RelyingParty) -> Result<(), Refused> {
        if self.rp_id_hash[..] != *digest::digest(&digest::SHA256, rp.id.as_bytes()).as_ref() {
            return Err("for a different site (RP ID hash)");
        }
        if self.flags & USER_PRESENT == 0 {
            return Err("user not present");
        }
        if self.flags & USER_VERIFIED == 0 {
            return Err("user not verified");
        }
        Ok(())
    }
}

/// A public key in COSE form (RFC 9053), for the algorithms we accept.
enum CoseKey {
    Es256 { point: Vec<u8> },
    EdDsa { x: Vec<u8> },
    Rs256 { n: Vec<u8>, e: Vec<u8> },
}

impl CoseKey {
    fn parse(bytes: &[u8]) -> Result<Self, Refused> {
        let key = Cbor::decode(bytes)?;
        let int = |k: i64| key.get_int(k).and_then(Cbor::int);
        let bytes_of = |k: i64| key.get_int(k).and_then(Cbor::bytes).map(<[u8]>::to_vec);
        // kty is 1; alg is 3; for EC2 crv -1, x -2, y -3; for OKP crv -1,
        // x -2; for RSA n -1, e -2.
        match (int(1), int(3)) {
            (Some(2), Some(ES256)) => {
                let (Some(1), Some(x), Some(y)) = (int(-1), bytes_of(-2), bytes_of(-3)) else {
                    return Err("ES256 key isn't P-256");
                };
                if x.len() != 32 || y.len() != 32 {
                    return Err("ES256 key has the wrong size");
                }
                let mut point = vec![4];
                point.extend(x);
                point.extend(y);
                Ok(CoseKey::Es256 { point })
            }
            (Some(1), Some(EDDSA)) => match (int(-1), bytes_of(-2)) {
                (Some(6), Some(x)) if x.len() == 32 => Ok(CoseKey::EdDsa { x }),
                _ => Err("EdDSA key isn't Ed25519"),
            },
            (Some(3), Some(RS256)) => match (bytes_of(-1), bytes_of(-2)) {
                (Some(n), Some(e)) if n.len() >= 256 => Ok(CoseKey::Rs256 { n, e }),
                _ => Err("RS256 key is missing or too small"),
            },
            _ => Err("unsupported key type or algorithm"),
        }
    }

    fn verify(&self, message: &[u8], sig: &[u8]) -> Result<(), Refused> {
        let ok = match self {
            CoseKey::Es256 { point } => {
                signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_ASN1, point)
                    .verify(message, sig)
            }
            CoseKey::EdDsa { x } => {
                signature::UnparsedPublicKey::new(&signature::ED25519, x).verify(message, sig)
            }
            CoseKey::Rs256 { n, e } => signature::RsaPublicKeyComponents { n, e }.verify(
                &signature::RSA_PKCS1_2048_8192_SHA256,
                message,
                sig,
            ),
        };
        ok.map_err(|_| "bad signature")
    }
}

/// The parts of CBOR (RFC 8949) WebAuthn uses: definite-length integers,
/// byte and text strings, arrays and maps, and simple values.
#[derive(Debug, Clone, PartialEq)]
enum Cbor {
    Int(i128),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Cbor>),
    Map(Vec<(Cbor, Cbor)>),
    Simple(u8),
}

impl Cbor {
    /// One whole item, with nothing after it.
    fn decode(b: &[u8]) -> Result<Self, Refused> {
        let mut pos = 0;
        let v = Self::parse(b, &mut pos, 0)?;
        if pos != b.len() {
            return Err("extra bytes after CBOR");
        }
        Ok(v)
    }

    fn parse(b: &[u8], pos: &mut usize, depth: u8) -> Result<Self, Refused> {
        if depth > 16 {
            return Err("CBOR nests too deep");
        }
        let take = |pos: &mut usize, n: usize| -> Result<&[u8], Refused> {
            let s = b.get(*pos..*pos + n).ok_or("CBOR runs past the end")?;
            *pos += n;
            Ok(s)
        };
        let first = take(pos, 1)?[0];
        let (major, info) = (first >> 5, first & 0x1f);
        let arg: u64 = match info {
            0..=23 => info as u64,
            24 => take(pos, 1)?[0] as u64,
            25 => u16::from_be_bytes(take(pos, 2)?.try_into().unwrap()) as u64,
            26 => u32::from_be_bytes(take(pos, 4)?.try_into().unwrap()) as u64,
            27 => u64::from_be_bytes(take(pos, 8)?.try_into().unwrap()),
            _ => return Err("indefinite or reserved CBOR length"),
        };
        let len = |arg: u64| -> Result<usize, Refused> {
            usize::try_from(arg)
                .ok()
                .filter(|&n| n <= b.len())
                .ok_or("CBOR length is too long")
        };
        Ok(match major {
            0 => Cbor::Int(arg as i128),
            1 => Cbor::Int(-1 - arg as i128),
            2 => Cbor::Bytes(take(pos, len(arg)?)?.to_vec()),
            3 => Cbor::Text(
                String::from_utf8(take(pos, len(arg)?)?.to_vec())
                    .map_err(|_| "CBOR text isn't UTF-8")?,
            ),
            4 => {
                let n = len(arg)?;
                let mut items = Vec::with_capacity(n.min(64));
                for _ in 0..n {
                    items.push(Self::parse(b, pos, depth + 1)?);
                }
                Cbor::Array(items)
            }
            5 => {
                let n = len(arg)?;
                let mut items = Vec::with_capacity(n.min(64));
                for _ in 0..n {
                    let k = Self::parse(b, pos, depth + 1)?;
                    items.push((k, Self::parse(b, pos, depth + 1)?));
                }
                Cbor::Map(items)
            }
            6 => Self::parse(b, pos, depth + 1)?, // a tag: keep what it tags
            _ if info < 24 => Cbor::Simple(info),
            _ => return Err("CBOR floats aren't expected here"),
        })
    }

    fn get(&self, key: &Cbor) -> Option<&Cbor> {
        match self {
            Cbor::Map(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn get_text(&self, key: &str) -> Option<&Cbor> {
        self.get(&Cbor::Text(key.to_string()))
    }

    fn get_int(&self, key: i64) -> Option<&Cbor> {
        self.get(&Cbor::Int(key as i128))
    }

    fn bytes(&self) -> Option<&[u8]> {
        match self {
            Cbor::Bytes(b) => Some(b),
            _ => None,
        }
    }

    fn int(&self) -> Option<i64> {
        match self {
            Cbor::Int(i) => i64::try_from(*i).ok(),
            _ => None,
        }
    }
}

/// Base64url without padding, as WebAuthn's JSON uses.
pub fn b64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | (b as u32) << (16 - 8 * i));
        for i in 0..chunk.len() + 1 {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// Reads base64url, with or without padding. `None` if it isn't.
pub fn from_b64url(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'-' | b'+' => Some(62),
        b'_' | b'/' => Some(63),
        _ => None,
    };
    if s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.as_bytes().chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= (value(c)? as u32) << (18 - 6 * i);
        }
        for i in 0..chunk.len() - 1 {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    Some(out)
}

// Tests what the browser demo leaves out (it has no RNG for ring).
#[cfg(all(test, not(browser)))]
pub(crate) mod tests {
    //! A software authenticator, like the study harness's, to test against.
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};

    fn head(major: u8, n: usize, out: &mut Vec<u8>) {
        match n {
            0..=23 => out.push(major << 5 | n as u8),
            24..=255 => out.extend([major << 5 | 24, n as u8]),
            _ => {
                out.push(major << 5 | 25);
                out.extend((n as u16).to_be_bytes());
            }
        }
    }

    fn int(i: i64, out: &mut Vec<u8>) {
        if i >= 0 {
            head(0, i as usize, out)
        } else {
            head(1, (-1 - i) as usize, out)
        }
    }

    fn bytes(b: &[u8], out: &mut Vec<u8>) {
        head(2, b.len(), out);
        out.extend(b);
    }

    fn text(s: &str, out: &mut Vec<u8>) {
        head(3, s.len(), out);
        out.extend(s.as_bytes());
    }

    pub struct Device {
        key: EcdsaKeyPair,
        pub credential_id: Vec<u8>,
        pub count: u32,
    }

    impl Device {
        pub fn new() -> Self {
            let rng = SystemRandom::new();
            let pkcs8 =
                EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
            let key =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
                    .unwrap();
            Self {
                key,
                credential_id: b"credential-1234".to_vec(),
                count: 0,
            }
        }

        fn cose_key(&self) -> Vec<u8> {
            let point = self.key.public_key().as_ref();
            let mut k = Vec::new();
            head(5, 5, &mut k);
            for (label, v) in [(1, 2), (3, ES256), (-1, 1)] {
                int(label, &mut k);
                int(v, &mut k);
            }
            int(-2, &mut k);
            bytes(&point[1..33], &mut k);
            int(-3, &mut k);
            bytes(&point[33..], &mut k);
            k
        }

        fn auth_data(&self, rp: &RelyingParty, flags: u8, attested: bool) -> Vec<u8> {
            let mut a = digest::digest(&digest::SHA256, rp.id.as_bytes())
                .as_ref()
                .to_vec();
            a.push(flags | if attested { ATTESTED } else { 0 });
            a.extend(self.count.to_be_bytes());
            if attested {
                a.extend([0; 16]);
                a.extend((self.credential_id.len() as u16).to_be_bytes());
                a.extend(&self.credential_id);
                a.extend(self.cose_key());
            }
            a
        }

        pub fn client_data(kind: &str, challenge: &[u8], origin: &str) -> Vec<u8> {
            format!(
                r#"{{"type":"{kind}","challenge":"{}","origin":"{origin}","crossOrigin":false}}"#,
                b64url(challenge)
            )
            .into_bytes()
        }

        /// (clientDataJSON, attestationObject)
        pub fn register(&self, rp: &RelyingParty, challenge: &[u8]) -> (Vec<u8>, Vec<u8>) {
            let mut obj = Vec::new();
            head(5, 3, &mut obj);
            text("fmt", &mut obj);
            text("none", &mut obj);
            text("attStmt", &mut obj);
            head(5, 0, &mut obj);
            text("authData", &mut obj);
            bytes(
                &self.auth_data(rp, USER_PRESENT | USER_VERIFIED, true),
                &mut obj,
            );
            (
                Self::client_data("webauthn.create", challenge, &rp.origin),
                obj,
            )
        }

        /// (clientDataJSON, authenticatorData, signature)
        pub fn sign_in(
            &mut self,
            rp: &RelyingParty,
            challenge: &[u8],
        ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
            self.count += 1;
            let client = Self::client_data("webauthn.get", challenge, &rp.origin);
            let auth = self.auth_data(rp, USER_PRESENT | USER_VERIFIED, false);
            let mut msg = auth.clone();
            msg.extend(digest::digest(&digest::SHA256, &client).as_ref());
            let sig = self
                .key
                .sign(&SystemRandom::new(), &msg)
                .unwrap()
                .as_ref()
                .to_vec();
            (client, auth, sig)
        }
    }

    fn rp() -> RelyingParty {
        RelyingParty::from_public_url("https://party.example/", "Parties").unwrap()
    }

    #[test]
    fn relying_party_from_url() {
        let r = RelyingParty::from_public_url("http://127.0.0.1:6565/x", "P").unwrap();
        assert_eq!(
            (r.id.as_str(), r.origin.as_str()),
            ("127.0.0.1", "http://127.0.0.1:6565")
        );
        assert_eq!(rp().origin, "https://party.example");
        assert!(RelyingParty::from_public_url("ftp://x", "P").is_none());
    }

    #[test]
    fn base64url_round_trips() {
        for n in 0..40 {
            let data: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(from_b64url(&b64url(&data)).unwrap(), data);
        }
        assert_eq!(b64url(b"\xfb\xff"), "-_8");
        assert!(from_b64url("a").is_none());
    }

    #[test]
    fn registers_and_signs_in() {
        let rp = rp();
        let mut d = Device::new();
        let (client, obj) = d.register(&rp, b"challenge-one");
        let pk = verify_registration(&rp, b"challenge-one", &client, &obj).unwrap();
        assert_eq!(pk.credential_id, d.credential_id);
        let (client, auth, sig) = d.sign_in(&rp, b"challenge-two");
        assert_eq!(
            verify_assertion(
                &rp,
                b"challenge-two",
                &client,
                &auth,
                &sig,
                &pk.public_key,
                0
            ),
            Ok(1)
        );
        // The same response again: the counter didn't move.
        assert!(
            verify_assertion(
                &rp,
                b"challenge-two",
                &client,
                &auth,
                &sig,
                &pk.public_key,
                1
            )
            .is_err()
        );
    }

    #[test]
    fn refuses_what_it_should() {
        let rp = rp();
        let mut d = Device::new();
        let (client, obj) = d.register(&rp, b"c1");
        assert_eq!(
            verify_registration(&rp, b"c2", &client, &obj),
            Err("wrong challenge")
        );
        let other = RelyingParty::from_public_url("https://evil.example", "P").unwrap();
        assert_eq!(
            verify_registration(&other, b"c1", &client, &obj),
            Err("wrong origin")
        );
        let pk = verify_registration(&rp, b"c1", &client, &obj).unwrap();
        // A sign-in response can't register, and vice versa.
        let (client, auth, sig) = d.sign_in(&rp, b"c3");
        assert!(verify_registration(&rp, b"c3", &client, &obj).is_err());
        let mut bad = sig.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(verify_assertion(&rp, b"c3", &client, &auth, &bad, &pk.public_key, 0).is_err());
        let mut tampered = auth.clone();
        tampered[36] ^= 0x10; // the counter
        assert_eq!(
            verify_assertion(&rp, b"c3", &client, &tampered, &sig, &pk.public_key, 0),
            Err("bad signature")
        );
        // Not verified (no Face ID / PIN).
        let mut unverified = auth.clone();
        unverified[32] &= !USER_VERIFIED;
        assert_eq!(
            verify_assertion(&rp, b"c3", &client, &unverified, &sig, &pk.public_key, 0),
            Err("user not verified")
        );
        assert!(Cbor::decode(&[0x5f]).is_err(), "indefinite lengths");
        assert!(
            Cbor::decode(&[0x5a, 0xff, 0xff, 0xff, 0xff]).is_err(),
            "lengths past the end"
        );
    }
}
