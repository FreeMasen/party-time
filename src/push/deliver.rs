//! Sending a notification: the site's VAPID key pair, the aes128gcm
//! encryption for the browser (RFC 8291), and the request to its push
//! service. Not in the browser-only demo (see no_deliver.rs).

use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use ring::{
    aead, agreement, hkdf,
    rand::{SecureRandom, SystemRandom},
    signature::{self, EcdsaKeyPair, KeyPair},
};

use super::{Message, Sent, Subscription, origin};
use crate::passkey::{b64url, from_b64url};

/// How long a push service keeps trying to deliver a notification to a
/// browser that's offline. After that it's stale.
const TTL_SECS: u64 = 2 * 24 * 60 * 60;

/// The site's VAPID key pair.
pub struct Vapid {
    pair: EcdsaKeyPair,
    /// "mailto:" or the site's address: who the push service can contact.
    subject: String,
}

impl Vapid {
    /// A new key pair, as PKCS#8 to keep.
    pub fn generate() -> anyhow::Result<Vec<u8>> {
        let doc = EcdsaKeyPair::generate_pkcs8(
            &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &SystemRandom::new(),
        )
        .map_err(|_| anyhow!("couldn't make a key pair"))?;
        Ok(doc.as_ref().to_vec())
    }

    pub fn from_pkcs8(pkcs8: &[u8], public_url: &str) -> anyhow::Result<Self> {
        let pair = EcdsaKeyPair::from_pkcs8(
            &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            pkcs8,
            &SystemRandom::new(),
        )
        .map_err(|_| anyhow!("the saved push key isn't a P-256 key pair"))?;
        Ok(Self {
            pair,
            subject: public_url.trim_end_matches('/').to_string(),
        })
    }

    /// The public key browsers subscribe with (`applicationServerKey`).
    pub fn public_key(&self) -> String {
        b64url(self.pair.public_key().as_ref())
    }

    /// The `Authorization` header for a push service at `endpoint`.
    fn authorization(&self, endpoint: &str, now: u64) -> anyhow::Result<String> {
        let audience = origin(endpoint).context("the push address isn't a URL")?;
        let header = b64url(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = b64url(
            serde_json::json!({
                "aud": audience,
                // Push services take up to a day.
                "exp": now + 12 * 60 * 60,
                "sub": self.subject,
            })
            .to_string()
            .as_bytes(),
        );
        let signed = format!("{header}.{claims}");
        let sig = self
            .pair
            .sign(&SystemRandom::new(), signed.as_bytes())
            .map_err(|_| anyhow!("couldn't sign"))?;
        Ok(format!(
            "vapid t={signed}.{},k={}",
            b64url(sig.as_ref()),
            self.public_key()
        ))
    }
}

/// Sends one notification. Blocking (it's an HTTP request): call it from
/// `spawn_blocking`.
pub fn send(vapid: &Vapid, sub: &Subscription, msg: &Message) -> anyhow::Result<Sent> {
    let ua_public = from_b64url(&sub.p256dh).context("bad browser key")?;
    let auth = from_b64url(&sub.auth).context("bad browser secret")?;
    let body = encrypt(&ua_public, &auth, serde_json::to_string(msg)?.as_bytes())?;
    let now = jiff::Timestamp::now().as_second().max(0) as u64;
    tracing::debug!("Sending notification to {}", sub.endpoint);
    let mut resp = agent()
        .post(&sub.endpoint)
        .header("TTL", TTL_SECS.to_string())
        .header("Content-Encoding", "aes128gcm")
        .header("Content-Type", "application/octet-stream")
        .header("Urgency", "normal")
        .header("Authorization", vapid.authorization(&sub.endpoint, now)?)
        .send(&body[..])?;
    match resp.status().as_u16() {
        200..=299 => {
            tracing::debug!("Successfully sent subscrption request: {}", resp.status());
            Ok(Sent::Delivered)
        }
        404 | 410 => {
            tracing::warn!(
                "Failed to send subscription request to {}: {}",
                sub.endpoint,
                resp.status()
            );
            Ok(Sent::Gone)
        }
        code => {
            let b = resp.body_mut();
            tracing::warn!(
                "Unknown response status from subscription request: {code}\n{}",
                b.read_to_string().unwrap_or_default()
            );
            bail!("the push service said {code}")
        }
    }
}

/// One HTTP client for every push, made the first time: TLS with ring and
/// the system's certificates.
fn agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        let loaded = rustls_native_certs::load_native_certs();
        for e in &loaded.errors {
            tracing::warn!("reading the system's certificates: {e}");
        }
        let roots: Vec<_> = loaded
            .certs
            .iter()
            .map(|c| ureq::tls::Certificate::from_der(c.as_ref()).to_owned())
            .collect();
        // The provider lettre uses too. rustls deprecates it only for
        // lacking post-quantum key exchange; the alternative is aws-lc.
        #[allow(deprecated)]
        let ring = rustls::crypto::ring::default_provider();
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .root_certs(ureq::tls::RootCerts::Specific(std::sync::Arc::new(roots)))
            .unversioned_rustls_crypto_provider(std::sync::Arc::new(ring))
            .build();
        ureq::Agent::config_builder()
            .tls_config(tls)
            .timeout_global(Some(Duration::from_secs(30)))
            .http_status_as_error(false)
            .build()
            .into()
    })
}

/// The record size we declare: anything over our one record's length.
const RECORD_SIZE: u32 = 4096;

/// Encrypts `plaintext` for a browser (RFC 8291 over RFC 8188), with a new
/// key pair and salt each time.
fn encrypt(ua_public: &[u8], auth: &[u8], plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
    let rng = SystemRandom::new();
    let ours = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)
        .map_err(|_| anyhow!("couldn't make a key"))?;
    let as_public = ours
        .compute_public_key()
        .map_err(|_| anyhow!("couldn't make a key"))?;
    let ecdh_secret = agreement::agree_ephemeral(
        ours,
        &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, ua_public),
        |secret| secret.to_vec(),
    )
    .map_err(|_| anyhow!("the browser's key isn't usable"))?;
    let mut salt = [0u8; 16];
    rng.fill(&mut salt)
        .map_err(|_| anyhow!("no random numbers"))?;
    seal(
        &ecdh_secret,
        auth,
        ua_public,
        as_public.as_ref(),
        &salt,
        plaintext,
    )
}

/// The deterministic part of `encrypt`, given the shared secret and salt:
/// derives the key and nonce and writes the aes128gcm body.
fn seal(
    ecdh_secret: &[u8],
    auth: &[u8],
    ua_public: &[u8],
    as_public: &[u8],
    salt: &[u8; 16],
    plaintext: &[u8],
) -> anyhow::Result<Vec<u8>> {
    // IKM = HKDF(auth, ecdh_secret, "WebPush: info" || 0 || ua_public || as_public)
    let key_info = [b"WebPush: info\0".as_slice(), ua_public, as_public].concat();
    let ikm: [u8; 32] = expand(
        &hkdf::Salt::new(hkdf::HKDF_SHA256, auth).extract(ecdh_secret),
        &key_info,
    )?;
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
    let cek: [u8; 16] = expand(&prk, b"Content-Encoding: aes128gcm\0")?;
    let nonce: [u8; 12] = expand(&prk, b"Content-Encoding: nonce\0")?;

    // One record: the message, then 2 (the last record's delimiter).
    let mut record = Vec::with_capacity(plaintext.len() + 17);
    record.extend_from_slice(plaintext);
    record.push(2);
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::AES_128_GCM, &cek).map_err(|_| anyhow!("bad key"))?,
    );
    key.seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key(nonce),
        aead::Aad::empty(),
        &mut record,
    )
    .map_err(|_| anyhow!("couldn't encrypt"))?;

    // Header: salt, record size, key id length, key id (our public key).
    let mut body = Vec::with_capacity(16 + 4 + 1 + as_public.len() + record.len());
    body.extend_from_slice(salt);
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(as_public.len() as u8);
    body.extend_from_slice(as_public);
    body.extend_from_slice(&record);
    Ok(body)
}

/// HKDF-Expand to exactly `N` bytes.
fn expand<const N: usize>(prk: &hkdf::Prk, info: &[u8]) -> anyhow::Result<[u8; N]> {
    struct Len(usize);
    impl hkdf::KeyType for Len {
        fn len(&self) -> usize {
            self.0
        }
    }
    let mut out = [0u8; N];
    prk.expand(&[info], Len(N))
        .and_then(|okm| okm.fill(&mut out))
        .map_err(|_| anyhow!("HKDF failed"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(s: &str) -> Vec<u8> {
        from_b64url(s).unwrap()
    }

    /// RFC 8291, Appendix A: the message encrypted with its fixed keys and
    /// salt comes out byte for byte the same.
    #[test]
    fn encrypts_the_rfc_8291_example() {
        let body = seal(
            &b("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs"),
            &b("BTBZMqHH6r4Tts7J_aSIgg"),
            &b("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4"),
            &b("BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8"),
            &b("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap(),
            b"When I grow up, I want to be a watermelon",
        )
        .unwrap();
        assert_eq!(
            b64url(&body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn encrypting_for_a_real_key_gives_the_expected_shape() {
        // A browser's key: any P-256 public key.
        let rng = SystemRandom::new();
        let browser = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)
            .unwrap()
            .compute_public_key()
            .unwrap();
        let body = encrypt(browser.as_ref(), &[7; 16], b"hello").unwrap();
        // salt + record size + key id length + key id + message + delimiter + tag
        assert_eq!(body.len(), 16 + 4 + 1 + 65 + 5 + 1 + 16);
        assert_eq!(&body[16..20], &RECORD_SIZE.to_be_bytes());
        assert_eq!(body[20], 65);
    }

    #[test]
    fn the_vapid_header_is_a_jwt_signed_by_the_site_key() {
        let vapid =
            Vapid::from_pkcs8(&Vapid::generate().unwrap(), "https://party.example/").unwrap();
        let header = vapid
            .authorization("https://push.example.net/send/abc", 1_800_000_000)
            .unwrap();
        let (t, k) = header
            .strip_prefix("vapid t=")
            .unwrap()
            .split_once(",k=")
            .unwrap();
        assert_eq!(k, vapid.public_key());
        let (signed, sig) = t.rsplit_once('.').unwrap();
        signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, b(k))
            .verify(signed.as_bytes(), &b(sig))
            .unwrap();
        let claims: serde_json::Value =
            serde_json::from_slice(&b(signed.split('.').nth(1).unwrap())).unwrap();
        assert_eq!(claims["aud"], "https://push.example.net");
        assert_eq!(claims["sub"], "https://party.example");
        assert_eq!(claims["exp"], 1_800_000_000u64 + 12 * 60 * 60);
    }

    #[test]
    fn sends_an_encrypted_signed_push_and_hears_when_its_gone() {
        let vapid =
            Vapid::from_pkcs8(&Vapid::generate().unwrap(), "https://party.example").unwrap();
        let msg = Message::new(
            "Soup Night: news".into(),
            "Doors at 6",
            "/events/1".into(),
            "event-1".into(),
        );

        let (url, service) = fake_push_service(201);
        assert_eq!(
            send(&vapid, &browser_subscription(url), &msg).unwrap(),
            Sent::Delivered
        );
        let request = service.join().unwrap().to_ascii_lowercase();
        assert!(request.starts_with("post /send/abc "), "{request}");
        for header in [
            "content-encoding: aes128gcm",
            "ttl: 172800",
            "authorization: vapid t=",
        ] {
            assert!(request.contains(header), "no {header:?} in {request}");
        }
        assert!(
            !request.contains("doors at 6"),
            "the message must be encrypted"
        );

        let (url, service) = fake_push_service(410);
        assert_eq!(
            send(&vapid, &browser_subscription(url), &msg).unwrap(),
            Sent::Gone
        );
        service.join().unwrap();

        let (url, service) = fake_push_service(500);
        assert!(send(&vapid, &browser_subscription(url), &msg).is_err());
        service.join().unwrap();
    }

    /// TLS to a real push service: an address it never gave out is gone,
    /// not a TLS failure. Needs the internet, so only on request.
    #[test]
    #[ignore]
    fn reaches_a_real_push_service_over_tls() {
        let vapid =
            Vapid::from_pkcs8(&Vapid::generate().unwrap(), "https://party.example").unwrap();
        let msg = Message::new("t".into(), "b", "/".into(), "x".into());
        let sub = browser_subscription(
            "https://updates.push.services.mozilla.com/wpush/v2/not-a-real-subscription".into(),
        );
        match send(&vapid, &sub, &msg) {
            Ok(sent) => assert_eq!(sent, Sent::Gone),
            Err(e) => assert!(e.to_string().contains("push service said"), "{e:#}"),
        }
    }

    /// A push service on this machine that answers `status` and hands back
    /// the request it got.
    fn fake_push_service(status: u16) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/send/abc", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            // Headers, then a body of Content-Length bytes.
            loop {
                let n = conn.read(&mut buf).unwrap();
                got.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&got).to_string();
                if let Some(end) = text.find("\r\n\r\n") {
                    let len: usize = text
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap_or(0);
                    if got.len() >= end + 4 + len {
                        break;
                    }
                }
            }
            write!(
                conn,
                "HTTP/1.1 {status} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            )
            .unwrap();
            String::from_utf8_lossy(&got).to_string()
        });
        (url, handle)
    }

    fn browser_subscription(endpoint: String) -> Subscription {
        let rng = SystemRandom::new();
        let key = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)
            .unwrap()
            .compute_public_key()
            .unwrap();
        Subscription {
            endpoint,
            p256dh: b64url(key.as_ref()),
            auth: b64url(&[9; 16]),
        }
    }
}
