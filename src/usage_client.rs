use crate::auth;
use anyhow::{Context, Result, bail};
use reqwest::{
    blocking::{Client, RequestBuilder},
    header::HeaderMap,
    redirect::Policy,
};
use serde_json::Value;
use std::{io::Read, path::Path, time::Duration};

const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;

#[derive(Debug)]
pub(crate) enum ReadError {
    Rejected,
    Limited(String),
    Invalid(String),
}
impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Rejected => "Codex access token expired or was rejected; run Codex for this account to refresh its login, or use xswap login <account>",
            Self::Limited(message) | Self::Invalid(message) => message,
        })
    }
}
impl std::error::Error for ReadError {}

pub struct Response {
    pub body: Value,
    pub headers: HeaderMap,
}

pub fn client() -> Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .user_agent(concat!("codex-swap/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("create usage HTTP client")
}

// Keep the token and account header from the same verified read, even when a
// running Codex refreshes its credentials between the quota and detail calls.
pub(crate) struct Access {
    pub(crate) identity: auth::Identity,
    token: String,
}

impl Access {
    pub(crate) fn from_home(home: &Path, expected: &Option<auth::Identity>) -> Result<Self> {
        let (auth, identity) = auth::verified_credentials(home, expected)?;
        Self::from_verified(&auth, identity)
    }

    pub(crate) fn for_owner(
        home: &Path,
        saved: &auth::Identity,
        key: &str,
    ) -> Result<Self, &'static str> {
        let bytes = crate::fsutil::optional_bytes(&home.join("auth.json"))
            .map_err(|_| "unavailable")?
            .ok_or("login")?;
        let document = auth::decode_document(&bytes).map_err(|_| "login")?;
        let identity = auth::identity_value(&document).map_err(|_| "login")?;
        if !saved.same_owner(&identity) || auth::owner_key(&identity).as_deref().ok() != Some(key) {
            return Err("identity");
        }
        Access::from_verified(&document, identity).map_err(|_| "login")
    }

    fn from_verified(auth: &Value, identity: auth::Identity) -> Result<Self> {
        let token = auth["tokens"]["access_token"]
            .as_str()
            .filter(|value| !value.is_empty())
            .context("Codex login has no access token; sign in with xswap login")?;
        Ok(Self {
            identity,
            token: token.to_owned(),
        })
    }

    pub(crate) fn same_credentials(&self, other: &Self) -> bool {
        self.identity.same_owner(&other.identity) && self.token == other.token
    }

    pub(crate) fn usage(&self, client: &Client) -> Result<Response> {
        self.send(client.get(USAGE_URL), "usage")
    }

    fn authenticated(&self, request: RequestBuilder) -> RequestBuilder {
        request
            .bearer_auth(&self.token)
            .header("ChatGPT-Account-Id", &self.identity.account_id)
            .header("Accept", "application/json")
    }

    pub(crate) fn send(&self, request: RequestBuilder, operation: &str) -> Result<Response> {
        self.send_after(request, operation, || Ok(()))
    }

    /// A redemption journals the fully prepared request immediately before dispatch.
    pub(crate) fn send_after(
        &self,
        request: RequestBuilder,
        operation: &str,
        before_send: impl FnOnce() -> Result<()>,
    ) -> Result<Response> {
        let (client, request) = self.authenticated(request).build_split();
        let request =
            request.map_err(|_| anyhow::anyhow!("could not build Codex {operation} request"))?;
        before_send()?;
        let response = client.execute(request).map_err(|error| {
            if error.is_timeout() {
                anyhow::anyhow!("Codex {operation} request timed out after 10 seconds")
            } else {
                anyhow::anyhow!("could not connect to Codex {operation} API")
            }
        })?;
        let status = response.status();
        if status.as_u16() == 401 {
            bail!(ReadError::Rejected);
        }
        if status.as_u16() == 429 {
            bail!(ReadError::Limited(format!(
                "Codex {operation} API is rate limited (HTTP 429); retry later"
            )));
        }
        if !status.is_success() {
            bail!(
                "Codex {operation} request failed (HTTP {})",
                status.as_u16()
            );
        }
        let headers = response.headers().clone();
        let mut bytes = Vec::new();
        response
            .take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("read Codex {operation} response"))?;
        if bytes.len() as u64 > MAX_RESPONSE_BYTES {
            bail!("Codex {operation} response is too large");
        }
        let body: Value = serde_json::from_slice(&bytes).map_err(|_| {
            ReadError::Invalid(format!(
                "Codex {operation} API returned invalid JSON (contents omitted)"
            ))
        })?;
        if !body.is_object() {
            bail!("Codex {operation} API returned an invalid response");
        }
        Ok(Response { body, headers })
    }
}

/// CDXC:AgentProviders 2026-09-06 WHY:
/// Codex owns refresh-token rotation in each account home; usage reads its current access token because competing refreshes can invalidate a running Codex login.
/// The endpoint and account header follow OpenUsage's CodexUsageClient; see THIRD_PARTY_NOTICES.md.
#[cfg(test)]
pub fn fetch(
    client: &Client,
    home: &Path,
    expected: &Option<auth::Identity>,
) -> Result<(auth::Identity, Response)> {
    let access = Access::from_home(home, expected)?;
    fetch_access(client, access)
}

pub(crate) fn fetch_access(client: &Client, access: Access) -> Result<(auth::Identity, Response)> {
    let response = access.usage(client)?;
    Ok((access.identity, response))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_and_redemption_use_the_same_captured_bearer_and_workspace() {
        let access = Access {
            identity: auth::Identity {
                account_id: "workspace-a".into(),
                user_id: Some("member-a".into()),
                email: None,
                plan: None,
                legacy_hint_unusable: false,
            },
            token: "synthetic-only".into(),
        };
        let client = client().unwrap();
        for builder in [
            client.get(USAGE_URL),
            client.post("https://example.invalid"),
        ] {
            let request = access.authenticated(builder).build().unwrap();
            assert_eq!(request.headers()["Authorization"], "Bearer synthetic-only");
            assert_eq!(request.headers()["ChatGPT-Account-Id"], "workspace-a");
        }
    }

    #[test]
    fn before_send_only_runs_for_a_ready_request_and_can_cancel_dispatch() {
        let mut access = Access {
            identity: auth::Identity {
                account_id: "workspace-a".into(),
                user_id: Some("member-a".into()),
                email: None,
                plan: None,
                legacy_hint_unusable: false,
            },
            token: "invalid\nheader".into(),
        };
        let client = client().unwrap();
        let request = || client.post("https://example.invalid");
        let invalid = access.send_after(request(), "redemption", || {
            panic!("journaled before preflight")
        });
        assert!(
            invalid
                .err()
                .unwrap()
                .to_string()
                .contains("could not build")
        );
        access.token = "synthetic-only".into();
        let stopped = access.send_after(request(), "redemption", || bail!("journal unavailable"));
        assert_eq!(stopped.err().unwrap().to_string(), "journal unavailable");
    }
}
