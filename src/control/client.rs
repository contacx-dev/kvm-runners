//! The client that the CLI uses.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{Activate, Build, Image, Problem, Status};

pub struct Client {
    http: reqwest::Client,
}

impl Client {
    pub fn new(socket: &Path) -> Result<Self> {
        // reqwest's own errors don't say what to do about these.
        if let Err(e) = UnixStream::connect(socket) {
            let hint = match e.kind() {
                std::io::ErrorKind::PermissionDenied => {
                    "Add your user to the group kvm-runners, and sign in again"
                }
                _ => "Is the service running? See `systemctl status kvm-runners`",
            };
            return Err(e).with_context(|| format!("can't reach {}. {hint}", socket.display()));
        }
        Ok(Self {
            http: reqwest::Client::builder()
                .unix_socket(PathBuf::from(socket))
                .timeout(Duration::from_secs(30))
                .build()?,
        })
    }

    pub async fn status(&self) -> Result<Status> {
        self.call(Method::GET, "/v1/status", Value::Null).await
    }

    pub async fn images(&self) -> Result<Vec<Image>> {
        self.call(Method::GET, "/v1/images", Value::Null).await
    }

    /// Looks for new images now. Returns what the service does about each line.
    pub async fn update(&self) -> Result<Vec<String>> {
        self.call(Method::POST, "/v1/update-check", Value::Null)
            .await
    }

    pub async fn build(&self, build: &Build) -> Result<Vec<String>> {
        let body = serde_json::to_value(build)?;
        self.call(Method::POST, "/v1/builds", body).await
    }

    pub async fn drain(&self, pool: &str) -> Result<()> {
        self.on_pool(pool, "drain", Value::Null).await
    }

    pub async fn resume(&self, pool: &str) -> Result<()> {
        self.on_pool(pool, "resume", Value::Null).await
    }

    pub async fn activate(&self, pool: &str, version: &str) -> Result<()> {
        let version = version.to_owned();
        let body = serde_json::to_value(Activate { version })?;
        self.on_pool(pool, "activate", body).await
    }

    async fn on_pool(&self, pool: &str, action: &str, body: Value) -> Result<()> {
        // The server knows which names exist, but this one goes into a path.
        if pool.is_empty() || !pool.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            bail!("{pool:?} can't be the name of a pool");
        }
        self.call(Method::POST, &format!("/v1/pools/{pool}/{action}"), body)
            .await
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Value,
    ) -> Result<T> {
        let response = self
            .http
            .request(method, format!("http://localhost{path}"))
            .json(&body)
            .send()
            .await
            .context("the service doesn't answer")?;
        let status = response.status();
        let text = response.text().await?;
        if !status.is_success() {
            match serde_json::from_str::<Problem>(&text) {
                Ok(problem) => bail!("{}", problem.error),
                Err(_) => bail!("the service answered {status}: {text}"),
            }
        }
        serde_json::from_str(&text).context("can't read the service's answer")
    }
}
