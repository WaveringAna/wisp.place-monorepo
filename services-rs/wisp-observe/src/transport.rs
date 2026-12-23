//! One authenticated gzip POST to a telemetry backend.

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::time::Duration;

use reqwest::header::{CONTENT_ENCODING, CONTENT_TYPE, RETRY_AFTER};
use reqwest::{Client, Response, StatusCode};

use crate::redact::sanitize_text;

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ERROR_BODY: usize = 1024;

enum Auth {
    None,
    Bearer(String),
    Basic(String, String),
}

pub struct Endpoint {
    client: Client,
    url: String,
    auth: Auth,
}

pub struct SendError {
    pub message: String,
    /// The backend is overloaded or unreachable, so the same request may succeed later.
    pub retryable: bool,
    pub retry_after: Option<Duration>,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// A configured value; empty counts as unset, as it did in TypeScript.
pub fn setting<'a>(env: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    env.get(name)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

impl Endpoint {
    /// Reads `{prefix}_URL`, `_PATH`, `_TOKEN`, `_USERNAME` and `_PASSWORD`; `None` without a URL.
    pub fn from_env(
        env: &HashMap<String, String>,
        prefix: &str,
        default_path: &str,
        client: &Client,
    ) -> Option<Self> {
        let get = |name: &str| setting(env, &format!("{prefix}_{name}"));
        let auth = match (get("TOKEN"), get("USERNAME"), get("PASSWORD")) {
            (Some(token), _, _) => Auth::Bearer(token.to_owned()),
            (None, Some(username), Some(password)) => {
                Auth::Basic(username.to_owned(), password.to_owned())
            }
            _ => Auth::None,
        };
        Some(Self {
            client: client.clone(),
            url: format!("{}{}", get("URL")?, get("PATH").unwrap_or(default_path)),
            auth,
        })
    }

    pub async fn send(&self, content_type: &'static str, gzip: Vec<u8>) -> Result<(), SendError> {
        let request = self
            .client
            .post(&self.url)
            .timeout(REQUEST_TIMEOUT)
            .header(CONTENT_TYPE, content_type)
            .header(CONTENT_ENCODING, "gzip")
            .body(gzip);
        let request = match &self.auth {
            Auth::None => request,
            Auth::Bearer(token) => request.bearer_auth(token),
            Auth::Basic(username, password) => request.basic_auth(username, Some(password)),
        };
        let response = request.send().await.map_err(|error| SendError {
            retryable: !error.is_builder(),
            retry_after: None,
            message: describe(error),
        })?;
        if response.status().is_success() {
            return Ok(());
        }
        Err(rejection(response).await)
    }
}

/// The error and its causes, without the URL: it may hold credentials.
fn describe(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    sanitize_text(&message).into_owned()
}

async fn rejection(mut response: Response) -> SendError {
    let status = response.status();
    let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok()?.trim().parse().ok())
        .map(Duration::from_secs);
    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BODY
        && let Ok(Some(chunk)) = response.chunk().await
    {
        body.extend_from_slice(&chunk);
    }
    body.truncate(MAX_ERROR_BODY);
    SendError {
        message: format!(
            "{} - {}",
            status.as_u16(),
            sanitize_text(&String::from_utf8_lossy(&body))
        ),
        retryable: matches!(
            status,
            StatusCode::TOO_MANY_REQUESTS
                | StatusCode::BAD_GATEWAY
                | StatusCode::SERVICE_UNAVAILABLE
                | StatusCode::GATEWAY_TIMEOUT
        ),
        retry_after,
    }
}
