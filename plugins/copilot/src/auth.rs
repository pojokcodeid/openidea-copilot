//! GitHub Copilot sign-in, the one flow this plugin cannot avoid: a device
//! code, a few polls while the user approves it in a browser, and the exchange
//! of the GitHub token for a short-lived Copilot session.
//!
//! The two tokens live in the keychain as declared secrets. The plugin never
//! reads them: it hands the IDE `{{secret:name}}` placeholders and the IDE
//! fills them in on the way out, so a token only ever exists inside a request
//! this plugin was allowed to make.

use openidea_plugin::host::{self, storage};
use openidea_plugin::{Error, HttpRequest, LogLevel, NotificationLevel};

/// The OAuth client id the Copilot clients sign in with (device flow enabled).
const CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
const DEVICE_URL: &str = "https://github.com/login/device/code";
const OAUTH_URL: &str = "https://github.com/login/oauth/access_token";
const EXCHANGE_URL: &str = "https://api.github.com/copilot_internal/v2/token";

/// Where the user types the code.
pub const VERIFICATION_URI: &str = "https://github.com/login/device";
/// Sent as `Editor-Version`, which the inference API expects.
pub const EDITOR: &str = "openidea-copilot/0.1.0";

/// The polling timer; its events come back as [`openidea_plugin::Event::Timer`].
pub const TIMER_ID: &str = "copilot-auth";

/// Secrets (declared in `plugin.toml`).
pub const GITHUB_TOKEN: &str = "copilot-github-token";
pub const SESSION_TOKEN: &str = "copilot-session-token";

/// Storage keys: the in-flight device code and the session's shape.
pub const K_DEVICE: &str = "copilot.device-code";
pub const K_USER_CODE: &str = "copilot.user-code";
pub const K_INTERVAL: &str = "copilot.interval";
pub const K_ATTEMPTS: &str = "copilot.attempts";
/// Where the session says inference lives (`endpoints.api`).
pub const K_ENDPOINT: &str = "copilot.endpoint";
/// When the session token stops being accepted by the API.
pub const K_EXPIRES: &str = "copilot.session-expires";
/// The model picked from the signed-in account's inventory.
pub const K_MODEL: &str = "copilot.model";
/// Models this endpoint refused, so they are not asked for again.
pub const K_MODEL_SKIP: &str = "copilot.model-skip";
/// Which ranking of the inventory chose [`K_MODEL`]; see `MODEL_RANK`.
pub const K_RANK: &str = "copilot.rank";

/// [`Error::Denied`] with this text means "nobody has signed in yet".
pub const NOT_SIGNED_IN: &str = "not signed in";
/// Refresh a session this many seconds before it actually expires.
const REFRESH_MARGIN: u64 = 120;

/// A device code to show the user.
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub interval: u64,
}

/// The answer to one poll of the token endpoint.
pub enum Poll {
    /// The user approved: the GitHub token to store.
    Authorized(String),
    /// Still waiting for the browser.
    Pending,
    /// GitHub asks us to wait longer between polls.
    SlowDown,
    /// The code expired or the user refused.
    Gone(&'static str),
    /// The endpoint itself failed; worth another try.
    Failed(String),
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Form-encode `s` (`application/x-www-form-urlencoded`).
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", encode(k), encode(v))).collect::<Vec<_>>().join("&")
}

fn post(url: &str, body: String) -> HttpRequest {
    let mut req = HttpRequest::post(url, body);
    req.headers.push(("Content-Type".into(), "application/x-www-form-urlencoded".into()));
    req.headers.push(("Accept".into(), "application/json".into()));
    req.timeout_ms = Some(15_000);
    req
}

fn json(response: &openidea_plugin::HttpResponse) -> Result<serde_json::Value, Error> {
    if response.status != 200 {
        return Err(Error::Failed(format!("GitHub answered HTTP {}", response.status)));
    }
    serde_json::from_str(&response.text())
        .map_err(|_| Error::Failed("GitHub sent a response this plugin cannot read".into()))
}

/// Asks GitHub for a device code. Opens the browser and returns what to show.
pub fn begin() -> Result<DeviceCode, Error> {
    let body = form(&[("client_id", CLIENT_ID), ("scope", "read:user")]);
    let v = json(&host::fetch(&post(DEVICE_URL, body))?)?;
    let device_code = v["device_code"].as_str().unwrap_or_default().to_owned();
    let user_code = v["user_code"].as_str().unwrap_or_default().to_owned();
    let interval = v["interval"].as_u64().unwrap_or(5).max(5);
    if device_code.is_empty() || user_code.is_empty() {
        return Err(Error::Failed("GitHub sent no device code".into()));
    }
    Ok(DeviceCode { device_code, user_code, interval })
}

/// One poll of the token endpoint with the stored device code.
pub fn poll(device_code: &str) -> Poll {
    let body = form(&[
        ("client_id", CLIENT_ID),
        ("device_code", device_code),
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
    ]);
    let response = match host::fetch(&post(OAUTH_URL, body)) {
        Ok(r) => r,
        Err(Error::Cancelled) => return Poll::Pending,
        Err(e) => return Poll::Failed(e.to_string()),
    };
    if response.status != 200 {
        return Poll::Failed(format!("GitHub answered HTTP {}", response.status));
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&response.text()) else {
        return Poll::Failed("GitHub sent a response this plugin cannot read".into());
    };
    if let (Some(token), Some(kind)) = (v["access_token"].as_str(), v["token_type"].as_str()) {
        if kind.eq_ignore_ascii_case("bearer") && !token.is_empty() {
            return Poll::Authorized(token.to_owned());
        }
        return Poll::Failed("GitHub sent an unexpected token".into());
    }
    match v["error"].as_str() {
        Some("authorization_pending") => Poll::Pending,
        Some("slow_down") => Poll::SlowDown,
        Some("expired_token") => Poll::Gone("the code expired before it was approved"),
        Some("access_denied") => Poll::Gone("the sign-in was refused"),
        Some(other) => Poll::Failed(format!("GitHub said {other}")),
        None => Poll::Failed("GitHub sent no answer this plugin can read".into()),
    }
}

/// Swaps the stored GitHub token for a Copilot session: stores the inference
/// token as a secret and remembers where inference lives and until when.
pub fn exchange() -> Result<String, Error> {
    let mut req = HttpRequest::get(EXCHANGE_URL);
    req.headers.push(("Authorization".into(), format!("Bearer {{{{secret:{GITHUB_TOKEN}}}}}")));
    req.headers.push(("Accept".into(), "application/json".into()));
    req.headers.push(("Editor-Version".into(), EDITOR.into()));
    req.headers.push(("Editor-Plugin-Version".into(), EDITOR.into()));
    req.timeout_ms = Some(15_000);
    let response = host::fetch(&req)?;
    if response.status != 200 {
        let head: String = response.text().chars().take(200).collect();
        return Err(Error::Failed(format!("the Copilot session exchange answered HTTP {}: {head}", response.status)));
    }
    let v: serde_json::Value = serde_json::from_str(&response.text())
        .map_err(|_| Error::Failed("the session exchange sent a response this plugin cannot read".into()))?;
    let token = v["token"].as_str().unwrap_or_default();
    let expires_at = v["expires_at"].as_u64().unwrap_or(0);
    let endpoint = v["endpoints"]["api"].as_str().unwrap_or_default().trim_end_matches('/').to_owned();
    if token.is_empty() || endpoint.is_empty() || expires_at <= now() {
        return Err(Error::Failed("GitHub sent no usable Copilot session".into()));
    }
    host::secret_set(SESSION_TOKEN, token)?;
    storage::set(K_ENDPOINT, &endpoint)?;
    storage::set(K_EXPIRES, &expires_at.to_string())?;
    host::log(LogLevel::Info, &format!("copilot: session for {endpoint} until {expires_at}"));
    Ok(endpoint)
}

/// Whether the stored session is still good for a while.
pub fn session_fresh() -> bool {
    if !host::secret_is_set(SESSION_TOKEN) {
        return false;
    }
    let expires: u64 = storage::get(K_EXPIRES).ok().flatten().and_then(|v| v.parse().ok()).unwrap_or(0);
    now() + REFRESH_MARGIN < expires
}

/// A session to send a suggestion with: fresh, or renewed on the spot.
pub fn ensure_session() -> Result<(), Error> {
    if session_fresh() {
        return Ok(());
    }
    if !host::secret_is_set(GITHUB_TOKEN) {
        return Err(Error::Denied(NOT_SIGNED_IN.into()));
    }
    exchange().map(|_| ())
}

/// Forgets everything about a sign-in.
pub fn sign_out() {
    let _ = host::secret_delete(SESSION_TOKEN);
    let _ = host::secret_delete(GITHUB_TOKEN);
    for key in [K_DEVICE, K_USER_CODE, K_INTERVAL, K_ATTEMPTS, K_ENDPOINT, K_EXPIRES, K_MODEL, K_MODEL_SKIP, K_RANK] {
        let _ = storage::delete(key);
    }
    host::cancel_schedule(TIMER_ID);
}

/// A one-line summary for the status command.
pub fn status() -> String {
    if !host::secret_is_set(GITHUB_TOKEN) {
        return "GitHub: not signed in — run Copilot: Sign In to GitHub".into();
    }
    if !session_fresh() {
        return "GitHub: signed in, session expired — run Copilot: Sign In to GitHub".into();
    }
    let endpoint = storage::get(K_ENDPOINT).ok().flatten().unwrap_or_default();
    format!("GitHub: signed in, session valid ({endpoint})")
}

/// Shows the code and starts polling. The caller stores [`K_DEVICE`] first.
pub fn start_polling(interval: u64) -> Result<(), Error> {
    storage::delete(K_ATTEMPTS)?;
    host::schedule(TIMER_ID, (interval as u32).max(5) * 1000)
}

/// The next delay after `interval` seconds, with GitHub's `slow_down` rule.
pub fn next_interval(interval: u64, slow_down: bool) -> u64 {
    if slow_down { interval + 5 } else { interval }
}

/// One step of the waiting loop, run from `Event::Timer`. Returns a notice for
/// the user when the flow ends, or `None` while it continues.
pub fn advance() -> Option<(NotificationLevel, String)> {
    let device_code = storage::get(K_DEVICE).ok().flatten()?;
    let interval: u64 = storage::get(K_INTERVAL).ok().flatten().and_then(|v| v.parse().ok()).unwrap_or(5).max(5);
    let attempts: u64 = storage::get(K_ATTEMPTS).ok().flatten().and_then(|v| v.parse().ok()).unwrap_or(0);
    match poll(&device_code) {
        Poll::Authorized(token) => {
            let _ = storage::delete(K_DEVICE);
            let _ = storage::delete(K_ATTEMPTS);
            if host::secret_set(GITHUB_TOKEN, &token).is_err() {
                forget_attempt();
                return Some((
                    NotificationLevel::Error,
                    "GitHub approved the sign-in, but the token could not be stored: the secrets permission is missing.".into(),
                ));
            }
            match exchange() {
                Ok(endpoint) => Some((
                    NotificationLevel::Info,
                    format!("Signed in to GitHub Copilot. Suggestions now come from {endpoint}."),
                )),
                Err(e) => Some((
                    NotificationLevel::Warning,
                    format!("GitHub approved the sign-in, but the Copilot session could not be opened: {e}"),
                )),
            }
        }
        Poll::Pending => {
            let _ = host::schedule(TIMER_ID, (interval as u32) * 1000);
            None
        }
        Poll::SlowDown => {
            let next = next_interval(interval, true);
            storage::set(K_INTERVAL, &next.to_string()).ok()?;
            let _ = host::schedule(TIMER_ID, (next as u32) * 1000);
            None
        }
        Poll::Gone(why) => {
            forget_attempt();
            Some((
                NotificationLevel::Warning,
                format!("GitHub sign-in ended: {why}. Run Copilot: Sign In to GitHub to try again."),
            ))
        }
        Poll::Failed(e) => {
            // Transient: keep polling, but not forever.
            if attempts >= 60 {
                forget_attempt();
                return Some((
                    NotificationLevel::Warning,
                    format!("Could not reach GitHub to finish the sign-in: {e}"),
                ));
            }
            storage::set(K_ATTEMPTS, &(attempts + 1).to_string()).ok()?;
            let _ = host::schedule(TIMER_ID, (interval as u32) * 1000);
            host::log(LogLevel::Warn, &format!("copilot: sign-in poll failed: {e}"));
            None
        }
    }
}

fn forget_attempt() {
    let _ = storage::delete(K_DEVICE);
    let _ = storage::delete(K_ATTEMPTS);
    let _ = storage::delete(K_INTERVAL);
    host::cancel_schedule(TIMER_ID);
}
