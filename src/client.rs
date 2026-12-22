//! The CLI side of the admin API.

use std::path::Path;

use anyhow::{Context, bail};
use serde::{Serialize, de::DeserializeOwned};

use crate::admin::ApiErrorBody;

pub struct AdminClient {
    agent: ureq::Agent,
    base_url: String,
    auth: String,
}

impl AdminClient {
    pub fn new(base_url: &str, token_file: &Path) -> anyhow::Result<Self> {
        let token = std::fs::read_to_string(token_file).with_context(|| {
            format!(
                "couldn't read admin token from {} (is `party-time serve` running from this directory?)",
                token_file.display()
            )
        })?;
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        Ok(Self {
            agent,
            base_url: base_url.trim_end_matches('/').to_string(),
            auth: format!("Bearer {}", token.trim()),
        })
    }

    pub fn get<T: DeserializeOwned>(&self, path: &str) -> anyhow::Result<T> {
        let resp = self
            .agent
            .get(format!("{}{path}", self.base_url))
            .header("Authorization", &self.auth)
            .call();
        self.finish(resp)
    }

    pub fn post<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> anyhow::Result<T> {
        let resp = self
            .agent
            .post(format!("{}{path}", self.base_url))
            .header("Authorization", &self.auth)
            .send_json(body);
        self.finish(resp)
    }

    pub fn post_empty<T: DeserializeOwned>(&self, path: &str) -> anyhow::Result<T> {
        let resp = self
            .agent
            .post(format!("{}{path}", self.base_url))
            .header("Authorization", &self.auth)
            .send_empty();
        self.finish(resp)
    }

    /// POSTs to `path` and returns the raw response body, plus the file name
    /// from its `Content-Disposition` header if it has one.
    pub fn post_download(&self, path: &str) -> anyhow::Result<(Option<String>, Vec<u8>)> {
        let resp = self
            .agent
            .post(format!("{}{path}", self.base_url))
            .header("Authorization", &self.auth)
            .send_empty();
        self.download(resp)
    }

    /// `post_download` for a GET.
    pub fn get_download(&self, path: &str) -> anyhow::Result<(Option<String>, Vec<u8>)> {
        let resp = self
            .agent
            .get(format!("{}{path}", self.base_url))
            .header("Authorization", &self.auth)
            .call();
        self.download(resp)
    }

    fn download(
        &self,
        resp: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> anyhow::Result<(Option<String>, Vec<u8>)> {
        let mut resp = self.check(resp)?;
        let file_name = resp
            .headers()
            .get("content-disposition")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split("filename=\"").nth(1))
            .and_then(|v| v.split('"').next())
            .map(str::to_string);
        // ureq caps bodies read into memory at 10 MB by default.
        let body = resp
            .body_mut()
            .with_config()
            .limit(u64::MAX)
            .read_to_vec()?;
        Ok((file_name, body))
    }

    /// Turns a transport error or an error status into an `Err` carrying the
    /// server's message.
    fn check(
        &self,
        resp: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> anyhow::Result<ureq::http::Response<ureq::Body>> {
        let mut resp = resp.with_context(|| {
            format!(
                "couldn't reach the server's admin API at {} (is it running?)",
                self.base_url
            )
        })?;
        let status = resp.status();
        if !status.is_success() {
            let msg = resp
                .body_mut()
                .read_json::<ApiErrorBody>()
                .map(|b| b.error)
                .unwrap_or_else(|_| status.to_string());
            bail!("{msg}");
        }
        Ok(resp)
    }

    fn finish<T: DeserializeOwned>(
        &self,
        resp: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> anyhow::Result<T> {
        Ok(self.check(resp)?.body_mut().read_json()?)
    }
}
