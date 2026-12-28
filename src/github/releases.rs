//! Releases, tag commits, source tarballs and the runner agent.

use std::path::Path;
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use regex::Regex;
use reqwest::Method;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use super::{Client, Error, MAX_ATTEMPTS, Result, jitter, transport};
use crate::arch::HostArch;

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub assets: Vec<Asset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub digest: Option<String>,
}

/// The runner agent for one architecture, with the checksum to expect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerAsset {
    pub name: String,
    pub url: String,
    pub sha256: String,
}

impl Client {
    /// One page of a repo's releases, newest first but not strictly so, and the
    /// URL of the next page. Pass that URL to get it.
    pub async fn releases_page(
        &self,
        repo: &str,
        next: Option<String>,
    ) -> Result<(Vec<Release>, Option<String>)> {
        let url =
            next.unwrap_or_else(|| format!("{}/repos/{repo}/releases?per_page=100", self.base));
        self.page(&url).await
    }

    /// The commit that a tag points to.
    pub async fn tag_commit(&self, repo: &str, tag: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
        }
        let commit: Commit = self
            .get(&format!("/repos/{repo}/commits/{}", encode_segment(tag)))
            .await?;
        Ok(commit.sha)
    }

    /// Downloads the source at a tag.
    pub async fn download_tarball(&self, repo: &str, tag: &str, dest: &Path) -> Result<()> {
        let url = format!("{}/repos/{repo}/tarball/{}", self.base, encode_segment(tag));
        self.download(&url, true, dest).await.map(drop)
    }

    /// The release of the runner agent for `build.runner_version`: "latest", or
    /// a version.
    pub async fn runner_release(&self, version: &str) -> Result<Release> {
        let release = match version {
            "latest" => "latest".to_owned(),
            version => format!("tags/v{version}"),
        };
        self.get(&format!("/repos/actions/runner/releases/{release}"))
            .await
    }

    /// Downloads the runner agent and checks it. A file with the wrong checksum
    /// is deleted.
    pub async fn download_runner(&self, asset: &RunnerAsset, dest: &Path) -> Result<()> {
        // Release assets are public, and the URL isn't the API's, so the token
        // stays out of it.
        let sha256 = self.download(&asset.url, false, dest).await?;
        if sha256 != asset.sha256 {
            let _ = tokio::fs::remove_file(dest).await;
            return Err(Error::Unexpected(format!(
                "{} has the SHA-256 {sha256}, but its release says {}",
                asset.name, asset.sha256
            )));
        }
        Ok(())
    }

    /// Streams a file to disk and returns its SHA-256.
    async fn download(&self, url: &str, signed_in: bool, dest: &Path) -> Result<String> {
        let call = self.call(&Method::GET, url);
        let mut attempt = 1;
        loop {
            let response = if signed_in {
                self.request(Method::GET, url, None).await?
            } else {
                self.send(None, Method::GET, url, None).await?
            };
            match save(&call, response, dest).await {
                // The connection broke partway. Start over.
                Err(e @ Error::Transport { .. }) if attempt < MAX_ATTEMPTS => {
                    let delay = jitter(self.backoff * 2u32.pow(attempt - 1));
                    tracing::warn!(attempt, ?delay, "{e}. Trying again");
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }
}

async fn save(call: &str, mut response: reqwest::Response, dest: &Path) -> Result<String> {
    let io = |source| Error::Io {
        path: dest.to_owned(),
        source,
    };
    let mut file = tokio::fs::File::create(dest).await.map_err(io)?;
    let mut hash = Sha256::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| transport(call, e))? {
        hash.update(&chunk);
        file.write_all(&chunk).await.map_err(io)?;
    }
    file.flush().await.map_err(io)?;
    Ok(hex::encode(hash.finalize()))
}

static SHA256: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("^[0-9a-f]{64}$").expect("the pattern is a constant"));

/// Finds the runner agent for `arch` in one of its releases. The checksum comes
/// from the asset's digest, or else from the list in the release text.
pub fn runner_asset(release: &Release, arch: HostArch) -> Result<RunnerAsset> {
    let tag = &release.tag_name;
    let version = tag.strip_prefix('v').unwrap_or(tag);
    let platform = arch.runner_platform();
    let name = format!("actions-runner-{platform}-{version}.tar.gz");
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == name)
        .ok_or_else(|| Error::Unexpected(format!("the runner release {tag} has no {name}")))?;
    let from_text = || {
        let (_, rest) = release
            .body
            .as_deref()?
            .split_once(&format!("<!-- BEGIN SHA {platform} -->"))?;
        let (sha256, _) = rest.split_once("<!-- END SHA")?;
        Some(sha256.trim())
    };
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .or_else(from_text)
        .map(str::to_lowercase)
        .filter(|sha256| SHA256.is_match(sha256))
        .ok_or_else(|| {
            Error::Unexpected(format!(
                "the runner release {tag} has no SHA-256 for {name}"
            ))
        })?;
    Ok(RunnerAsset {
        name,
        url: asset.browser_download_url.clone(),
        sha256,
    })
}

/// Encodes a tag such as `ubuntu24/20261129.29` as one part of a URL path.
fn encode_segment(segment: &str) -> String {
    segment
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}
