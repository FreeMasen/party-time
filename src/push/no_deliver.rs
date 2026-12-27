//! The browser-only demo's stand-in for deliver.rs: it sends no
//! notifications, since there's no push service to reach and no key pair,
//! so a `Vapid` can't exist and `send` is never called.

use anyhow::bail;

use super::{Message, Sent, Subscription};

pub enum Vapid {}

impl Vapid {
    pub fn generate() -> anyhow::Result<Vec<u8>> {
        bail!("the browser demo has no notifications")
    }

    pub fn from_pkcs8(_pkcs8: &[u8], _public_url: &str) -> anyhow::Result<Self> {
        bail!("the browser demo has no notifications")
    }

    pub fn public_key(&self) -> String {
        match *self {}
    }
}

pub fn send(vapid: &Vapid, _sub: &Subscription, _msg: &Message) -> anyhow::Result<Sent> {
    match *vapid {}
}
