//! Google sign-in using the OAuth 2.0 device flow ("TVs and Limited Input
//! devices"). The user enters a short code at google.com/device in their own
//! browser and chooses the Google account or brand channel there; the app only
//! ever holds the resulting tokens.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEVICE_URL: &str = "https://oauth2.googleapis.com/device/code";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const SCOPE: &str = "https://www.googleapis.com/auth/youtube";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ClientCredentials {
    pub client_id: String,
    pub client_secret: String,
}

impl ClientCredentials {
    /// The client compiled into this build (see build.rs), if any.
    pub fn embedded() -> Self {
        Self {
            client_id: env!("YTM_EMBEDDED_CLIENT_ID").to_string(),
            client_secret: env!("YTM_EMBEDDED_CLIENT_SECRET").to_string(),
        }
    }

    /// The saved override if present, otherwise the embedded client.
    pub fn effective(saved: &Self) -> Self {
        if saved.is_set() { saved.clone() } else { Self::embedded() }
    }

    pub fn is_set(&self) -> bool {
        !self.client_id.trim().is_empty() && !self.client_secret.trim().is_empty()
    }
}

/// One signed-in Google account or brand channel.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Account {
    /// Display name, filled in after the first successful API call.
    pub name: String,
    /// Channel handle or email-like byline shown under the name.
    pub byline: String,
    pub photo_url: String,
    pub refresh_token: String,
    #[serde(default)]
    pub access_token: String,
    /// Unix seconds when `access_token` expires.
    #[serde(default)]
    pub expires_at: u64,
}

impl Account {
    fn token_valid(&self) -> bool {
        !self.access_token.is_empty() && now() + 60 < self.expires_at
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    #[serde(alias = "verification_uri")]
    pub verification_url: String,
    pub expires_in: u64,
    #[serde(default = "default_interval")]
    pub interval: u64,
}

fn default_interval() -> u64 {
    5
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    error: Option<String>,
    error_description: Option<String>,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn post_form(agent: &ureq::Agent, url: &str, form: &[(&str, &str)]) -> Result<TokenResponse> {
    // Google answers device-flow "pending" states with HTTP 428/400 and a JSON
    // body, so read the body regardless of status.
    let mut resp = agent
        .post(url)
        .config()
        .http_status_as_error(false)
        .build()
        .send_form(form.iter().copied())
        .with_context(|| format!("POST {url}"))?;
    resp.body_mut()
        .read_json::<TokenResponse>()
        .context("decoding token response")
}

/// Step 1: ask Google for a user code to show.
pub fn request_device_code(agent: &ureq::Agent, creds: &ClientCredentials) -> Result<DeviceCode> {
    let mut resp = agent
        .post(DEVICE_URL)
        .config()
        .http_status_as_error(false)
        .build()
        .send_form([("client_id", creds.client_id.trim()), ("scope", SCOPE)])?;
    let status = resp.status();
    let body = resp.body_mut().read_to_string()?;
    if !status.is_success() {
        bail!("Google rejected the client ID ({status}): {body}");
    }
    serde_json::from_str(&body).context("decoding device code")
}

pub enum PollResult {
    Pending,
    SlowDown,
    Done(Account),
}

/// Step 2: poll until the user has approved in their browser.
pub fn poll_device_token(
    agent: &ureq::Agent,
    creds: &ClientCredentials,
    code: &DeviceCode,
) -> Result<PollResult> {
    let r = post_form(
        agent,
        TOKEN_URL,
        &[
            ("client_id", creds.client_id.trim()),
            ("client_secret", creds.client_secret.trim()),
            ("device_code", &code.device_code),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ],
    )?;
    match r.error.as_deref() {
        Some("authorization_pending") => Ok(PollResult::Pending),
        Some("slow_down") => Ok(PollResult::SlowDown),
        Some("access_denied") => bail!("Sign-in was cancelled in the browser"),
        Some("expired_token") => bail!("The code expired; start sign-in again"),
        Some(e) => bail!("{e}: {}", r.error_description.unwrap_or_default()),
        None => {
            let access = r.access_token.ok_or_else(|| anyhow!("no access token"))?;
            Ok(PollResult::Done(Account {
                name: String::new(),
                byline: String::new(),
                photo_url: String::new(),
                refresh_token: r.refresh_token.ok_or_else(|| anyhow!("no refresh token"))?,
                access_token: access,
                expires_at: now() + r.expires_in.unwrap_or(3600),
            }))
        }
    }
}

/// Blocking helper that runs the whole poll loop.
pub fn wait_for_approval(
    agent: &ureq::Agent,
    creds: &ClientCredentials,
    code: &DeviceCode,
    cancelled: &dyn Fn() -> bool,
) -> Result<Account> {
    let deadline = now() + code.expires_in;
    let mut interval = code.interval.max(1);
    while now() < deadline {
        for _ in 0..interval * 4 {
            if cancelled() {
                bail!("cancelled");
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        match poll_device_token(agent, creds, code)? {
            PollResult::Pending => {}
            PollResult::SlowDown => interval += 5,
            PollResult::Done(acc) => return Ok(acc),
        }
    }
    bail!("The code expired; start sign-in again")
}

/// Returns a valid access token, refreshing it if needed. Returns `true` in
/// the second field when the account was updated and should be saved.
pub fn ensure_token(
    agent: &ureq::Agent,
    creds: &ClientCredentials,
    acc: &mut Account,
) -> Result<bool> {
    if acc.token_valid() {
        return Ok(false);
    }
    let r = post_form(
        agent,
        TOKEN_URL,
        &[
            ("client_id", creds.client_id.trim()),
            ("client_secret", creds.client_secret.trim()),
            ("refresh_token", &acc.refresh_token),
            ("grant_type", "refresh_token"),
        ],
    )?;
    if let Some(e) = r.error {
        bail!(
            "Google refused to refresh the sign-in ({e}); please sign in again. {}",
            r.error_description.unwrap_or_default()
        );
    }
    acc.access_token = r.access_token.ok_or_else(|| anyhow!("no access token"))?;
    acc.expires_at = now() + r.expires_in.unwrap_or(3600);
    if let Some(rt) = r.refresh_token {
        acc.refresh_token = rt;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_code_parses_both_spellings() {
        let a: DeviceCode = serde_json::from_str(
            r#"{"device_code":"d","user_code":"ABC-DEF","verification_url":"https://www.google.com/device","expires_in":1800,"interval":5}"#,
        )
        .unwrap();
        assert_eq!(a.user_code, "ABC-DEF");
        let b: DeviceCode = serde_json::from_str(
            r#"{"device_code":"d","user_code":"X","verification_uri":"u","expires_in":1}"#,
        )
        .unwrap();
        assert_eq!(b.interval, 5);
    }
}
