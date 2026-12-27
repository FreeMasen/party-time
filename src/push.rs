//! Web Push: notifications a browser shows even with the site closed, for
//! guests who turn them on in that browser (on "Your link and settings").
//!
//! The browser hands us a subscription: an address at its push service
//! (Google's, Mozilla's, Apple's...) and two keys. To notify, we encrypt the
//! message for that browser (RFC 8291, "aes128gcm") and POST it to the
//! address, signed with the site's own key pair (VAPID, RFC 8292) so the
//! push service knows it's us. The key pair is made on first start and kept
//! in the database; browsers subscribe with its public half.
//!
//! All the cryptography is `ring`'s, already in the build for passkeys.

use anyhow::bail;
use serde::Serialize;

use crate::passkey::from_b64url;

// Sending (the cryptography and the HTTP request) needs ring's random numbers
// and sockets, which the browser-only demo doesn't have; it gets a stand-in
// in which a `Vapid` can't exist.
#[cfg_attr(browser, path = "push/no_deliver.rs")]
mod deliver;
pub use deliver::{Vapid, send};

/// Where the key pair is kept (base64url PKCS#8), in `settings`.
pub const VAPID_KEY: &str = "vapid_pkcs8";

/// The longest message text we send; push services take about 4 KB in all.
const MAX_TEXT: usize = 1000;

/// "https://push.example.com" from "https://push.example.com/send/abc".
fn origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let host = rest.split('/').next().filter(|h| !h.is_empty())?;
    Some(format!("{scheme}://{host}"))
}

/// A browser's subscription, as it gave it to us.
#[derive(Debug, Clone)]
pub struct Subscription {
    pub endpoint: String,
    /// The browser's public key (65 bytes, uncompressed P-256), base64url.
    pub p256dh: String,
    /// Its 16-byte secret, base64url.
    pub auth: String,
}

impl Subscription {
    /// Checks what a browser sent: an https address and keys of the right size.
    pub fn validate(&self) -> anyhow::Result<()> {
        if !self.endpoint.starts_with("https://") || origin(&self.endpoint).is_none() {
            bail!("the push address must be https");
        }
        if from_b64url(&self.p256dh).is_none_or(|k| k.len() != 65 || k[0] != 4) {
            bail!("the browser's key isn't a P-256 public key");
        }
        if from_b64url(&self.auth).is_none_or(|a| a.len() != 16) {
            bail!("the browser's secret isn't 16 bytes");
        }
        Ok(())
    }
}

/// What a notification says, and where tapping it goes.
#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub title: String,
    pub body: String,
    /// A path on the site, like "/events/3#comment-12".
    pub url: String,
    /// Notifications with the same tag replace each other (one per party).
    pub tag: String,
}

impl Message {
    pub fn new(title: String, body: &str, url: String, tag: String) -> Self {
        let body = match body.char_indices().nth(MAX_TEXT) {
            Some((cut, _)) => format!("{}…", &body[..cut]),
            None => body.to_string(),
        };
        Self {
            title,
            body,
            url,
            tag,
        }
    }
}

/// What happened to one push.
#[derive(Debug, PartialEq)]
pub enum Sent {
    Delivered,
    /// The browser unsubscribed, or the subscription expired: forget it.
    Gone,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscriptions_are_checked() {
        let good = Subscription {
            endpoint: "https://push.example.net/send/abc".into(),
            p256dh: "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4".into(),
            auth: "BTBZMqHH6r4Tts7J_aSIgg".into(),
        };
        assert!(good.validate().is_ok());
        let http = Subscription {
            endpoint: "http://push.example.net/x".into(),
            ..good.clone()
        };
        assert!(http.validate().is_err());
        let short = Subscription {
            auth: "BTBZ".into(),
            ..good.clone()
        };
        assert!(short.validate().is_err());
    }

    #[test]
    fn long_messages_are_cut() {
        let m = Message::new("t".into(), &"x".repeat(5000), "/".into(), "e1".into());
        assert_eq!(m.body.chars().count(), MAX_TEXT + 1);
        assert!(m.body.ends_with('…'));
    }
}
