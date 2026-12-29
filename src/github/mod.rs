//! The GitHub client (D11, PLAN §7.1): auth, retries, rate limits, pagination.

mod auth;
mod dispatch;
#[cfg(test)]
pub mod fake;
mod releases;
mod runners;
#[cfg(test)]
mod tests;

use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue, LINK, RETRY_AFTER};
use reqwest::{Method, Response, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::config::GithubAuth;
use auth::Auth;
pub use releases::{Release, runner_asset};
pub use runners::Runner;

const API: &str = "https://api.github.com";
const API_VERSION: &str = "2022-11-28";
const USER_AGENT: &str = concat!("kvm-runners/", env!("CARGO_PKG_VERSION"));

const MAX_ATTEMPTS: u32 = 5;
/// The client sleeps through a rate limit up to this long. Past it, calls fail
/// at once until the limit ends, so the reconcile loop never hangs on one.
const MAX_RATE_LIMIT_WAIT: TimeDelta = TimeDelta::seconds(60);
/// GitHub's advice for a secondary rate limit that doesn't say how long it is.
const DEFAULT_RATE_LIMIT_WAIT: TimeDelta = TimeDelta::seconds(60);

/// A string that never shows up in `Debug` output, and so not in logs or errors.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{call}: GitHub answered {status}: {message}")]
    Api {
        call: String,
        status: StatusCode,
        message: String,
    },
    #[error("{call}: {source}")]
    Transport {
        call: String,
        source: reqwest::Error,
    },
    #[error("{call}: GitHub's rate limit is used up until {until}")]
    RateLimited { call: String, until: DateTime<Utc> },
    #[error("runner {0} is running a job, so GitHub won't delete it")]
    RunnerBusy(u64),
    #[error("GitHub auth: {0}")]
    Auth(String),
    #[error("{0}")]
    Unexpected(String),
    #[error("can't write {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
}

impl Error {
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Api { status, .. } => Some(*status),
            _ => None,
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

pub struct Client {
    http: reqwest::Client,
    base: String,
    auth: Auth,
    /// The delay before the first retry. It doubles with each one.
    backoff: Duration,
    rate_limited_until: Mutex<Option<DateTime<Utc>>>,
}

/// What to do about an answer that isn't a success.
enum Verdict {
    Retry,
    RateLimited(DateTime<Utc>),
    Fail,
}

impl Client {
    /// A client with the auth from the config. Reads the key or token file.
    pub fn new(auth: &GithubAuth) -> Result<Self> {
        Self::with_base(API, Auth::from_config(auth)?)
    }

    /// A client that isn't signed in. It can only read public repos, and only
    /// 60 times an hour.
    pub fn anonymous() -> Result<Self> {
        Self::with_base(API, Auth::Anonymous)
    }

    /// A client for a mock server.
    #[cfg(test)]
    pub fn for_tests(base: &str) -> Self {
        Self::with_base(base, Auth::Anonymous).unwrap()
    }

    fn with_base(base: &str, auth: Auth) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            "X-GitHub-Api-Version",
            HeaderValue::from_static(API_VERSION),
        );
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(10))
            // Per read, not in total, so long downloads aren't cut off.
            .read_timeout(Duration::from_secs(30))
            .build()
            .map_err(|source| Error::Transport {
                call: "setting up the HTTP client".into(),
                source,
            })?;
        Ok(Self {
            http,
            base: base.to_owned(),
            auth,
            backoff: Duration::from_secs(1),
            rate_limited_until: Mutex::new(None),
        })
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.json(Method::GET, path, None).await
    }

    /// Gets a public text file from another server, with the same retries and
    /// without the token.
    pub async fn public_text(&self, url: &str) -> Result<String> {
        let call = self.call(&Method::GET, url);
        let response = self.send(None, Method::GET, url, None).await?;
        response.text().await.map_err(|e| transport(&call, e))
    }

    async fn post<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T> {
        self.json(Method::POST, path, Some(body)).await
    }

    async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<T> {
        let call = format!("{method} {path}");
        let response = self
            .request(method, &format!("{}{path}", self.base), body)
            .await?;
        read_json(&call, response).await
    }

    /// Gets one page of a list, and the URL of the next page if there is one.
    async fn page<T: DeserializeOwned>(&self, url: &str) -> Result<(T, Option<String>)> {
        let response = self.request(Method::GET, url, None).await?;
        let next = next_page(response.headers());
        if let Some(next) = &next
            && !next.starts_with(&format!("{}/", self.base))
        {
            // Following it would send the token to another server.
            return Err(Error::Unexpected(format!(
                "GitHub's next page is at {next}, which is outside {}",
                self.base
            )));
        }
        Ok((
            read_json(&self.call(&Method::GET, url), response).await?,
            next,
        ))
    }

    /// Gets every page of a list. `items` takes the list out of a page.
    async fn all_pages<P: DeserializeOwned, T>(
        &self,
        path: &str,
        items: fn(P) -> Vec<T>,
    ) -> Result<Vec<T>> {
        let mut all = Vec::new();
        let mut url = Some(format!("{}{path}", self.base));
        while let Some(current) = url {
            let (page, next) = self.page::<P>(&current).await?;
            all.extend(items(page));
            url = next;
        }
        Ok(all)
    }

    /// Sends a signed-in request and returns the first success.
    async fn request(&self, method: Method, url: &str, body: Option<&Value>) -> Result<Response> {
        let token = self.auth.token(self).await?;
        let result = self.send(token.as_ref(), method, url, body).await;
        if let Err(e) = &result
            && e.status() == Some(StatusCode::UNAUTHORIZED)
        {
            // The token may have been revoked early. The next call gets a new one.
            self.auth.forget_token().await;
        }
        result
    }

    /// Sends a request until it succeeds, fails for good or runs out of
    /// attempts.
    async fn send(
        &self,
        token: Option<&Secret>,
        method: Method,
        url: &str,
        body: Option<&Value>,
    ) -> Result<Response> {
        let call = self.call(&method, url);
        let mut attempt = 1;
        loop {
            self.check_rate_limit(&call)?;
            let mut request = self.http.request(method.clone(), url);
            if let Some(token) = token {
                let mut value = HeaderValue::try_from(format!("Bearer {}", token.expose()))
                    .map_err(|_| {
                        Error::Auth("the token has characters that a header can't hold".into())
                    })?;
                value.set_sensitive(true);
                request = request.header(AUTHORIZATION, value);
            }
            if let Some(body) = body {
                request = request.json(body);
            }

            let error = match request.send().await {
                Ok(response) if response.status().is_success() => {
                    tracing::debug!(call, status = response.status().as_u16(), "github");
                    return Ok(response);
                }
                Ok(response) => {
                    let status = response.status();
                    let headers = response.headers().clone();
                    let message = error_message(response).await;
                    match judge(status, &headers, &message, Utc::now()) {
                        Verdict::Fail => {
                            return Err(Error::Api {
                                call,
                                status,
                                message,
                            });
                        }
                        Verdict::RateLimited(until) => {
                            self.wait_for_rate_limit(&call, until, attempt).await?;
                            attempt += 1;
                            continue;
                        }
                        Verdict::Retry => Error::Api {
                            call: call.clone(),
                            status,
                            message,
                        },
                    }
                }
                Err(source) => transport(&call, source),
            };
            if attempt == MAX_ATTEMPTS {
                return Err(error);
            }
            let delay = jitter(self.backoff * 2u32.pow(attempt - 1));
            tracing::warn!(attempt, ?delay, "{error}. Trying again");
            tokio::time::sleep(delay).await;
            attempt += 1;
        }
    }

    fn check_rate_limit(&self, call: &str) -> Result<()> {
        let mut limited = self.rate_limited_until.lock().expect("no panics hold it");
        match *limited {
            Some(until) if until > Utc::now() => Err(Error::RateLimited {
                call: call.to_owned(),
                until,
            }),
            _ => {
                *limited = None;
                Ok(())
            }
        }
    }

    async fn wait_for_rate_limit(
        &self,
        call: &str,
        until: DateTime<Utc>,
        attempt: u32,
    ) -> Result<()> {
        let wait = until - Utc::now();
        if wait > MAX_RATE_LIMIT_WAIT || attempt == MAX_ATTEMPTS {
            *self.rate_limited_until.lock().expect("no panics hold it") = Some(until);
            return Err(Error::RateLimited {
                call: call.to_owned(),
                until,
            });
        }
        tracing::warn!(call, %until, "GitHub's rate limit is used up. Waiting");
        tokio::time::sleep(wait.to_std().unwrap_or_default()).await;
        Ok(())
    }

    /// Names a call for logs and errors.
    fn call(&self, method: &Method, url: &str) -> String {
        format!("{method} {}", url.strip_prefix(&self.base).unwrap_or(url))
    }
}

/// Drops the URL from the error, because a download's redirect holds a signed
/// one.
fn transport(call: &str, source: reqwest::Error) -> Error {
    Error::Transport {
        call: call.to_owned(),
        source: source.without_url(),
    }
}

async fn read_json<T: DeserializeOwned>(call: &str, response: Response) -> Result<T> {
    let body = response.bytes().await.map_err(|e| transport(call, e))?;
    // The error leaves the body out, because it can hold a token.
    serde_json::from_slice(&body)
        .map_err(|e| Error::Unexpected(format!("{call}: can't read GitHub's answer: {e}")))
}

async fn error_message(response: Response) -> String {
    #[derive(Deserialize)]
    struct Body {
        message: String,
    }
    match response.json::<Body>().await {
        Ok(body) => body.message,
        Err(_) => "no message".into(),
    }
}

fn judge(status: StatusCode, headers: &HeaderMap, message: &str, now: DateTime<Utc>) -> Verdict {
    if status.is_server_error() {
        return Verdict::Retry;
    }
    if status != StatusCode::FORBIDDEN && status != StatusCode::TOO_MANY_REQUESTS {
        return Verdict::Fail;
    }
    let number = |name: &str| -> Option<i64> { headers.get(name)?.to_str().ok()?.parse().ok() };
    if let Some(seconds) = number(RETRY_AFTER.as_str()) {
        return Verdict::RateLimited(now + TimeDelta::seconds(seconds.clamp(0, 86_400)));
    }
    if number("x-ratelimit-remaining") == Some(0)
        && let Some(reset) = number("x-ratelimit-reset")
        && let Some(until) = DateTime::from_timestamp(reset, 0)
    {
        return Verdict::RateLimited(until);
    }
    if status == StatusCode::TOO_MANY_REQUESTS || message.to_lowercase().contains("rate limit") {
        return Verdict::RateLimited(now + DEFAULT_RATE_LIMIT_WAIT);
    }
    // Any other 403 is a missing permission.
    Verdict::Fail
}

/// Between half of `delay` and all of it, so that clients don't retry in step.
fn jitter(delay: Duration) -> Duration {
    delay.mul_f64(rand::random_range(0.5..=1.0))
}

/// The URL marked `rel="next"` in the `Link` header.
fn next_page(headers: &HeaderMap) -> Option<String> {
    headers
        .get(LINK)?
        .to_str()
        .ok()?
        .split(',')
        .find_map(|link| {
            let (url, params) = link.split_once(';')?;
            params
                .split(';')
                .any(|p| p.trim() == r#"rel="next""#)
                .then(|| {
                    url.trim()
                        .trim_start_matches('<')
                        .trim_end_matches('>')
                        .to_owned()
                })
        })
}
