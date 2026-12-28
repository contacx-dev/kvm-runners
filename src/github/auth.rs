//! GitHub App and PAT auth (D10).

use std::path::Path;

use chrono::{DateTime, TimeDelta, Utc};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::{Client, Error, Result, Secret, read_json};
use crate::config::GithubAuth;

/// An installation token is replaced this long before it expires.
const RENEW_BEFORE: TimeDelta = TimeDelta::minutes(5);

pub(super) enum Auth {
    Anonymous,
    Token(Secret),
    App(App),
}

pub(super) struct App {
    app_id: u64,
    installation_id: u64,
    key: EncodingKey,
    cached: Mutex<Option<InstallationToken>>,
}

#[derive(Deserialize)]
struct InstallationToken {
    token: Secret,
    expires_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct Claims {
    iat: i64,
    exp: i64,
    iss: String,
}

impl Auth {
    pub(super) fn from_config(auth: &GithubAuth) -> Result<Self> {
        match auth {
            GithubAuth::Token { path } => {
                let token = read_secret_file(path)?;
                let token = token.trim();
                if token.is_empty() {
                    return Err(Error::Auth(format!("{} is empty", path.display())));
                }
                if token.contains(char::is_whitespace) {
                    return Err(Error::Auth(format!(
                        "{} must hold only the token",
                        path.display()
                    )));
                }
                Ok(Self::Token(Secret::new(token)))
            }
            GithubAuth::App {
                app_id,
                installation_id,
                private_key_path,
            } => {
                let pem = read_secret_file(private_key_path)?;
                let key = EncodingKey::from_rsa_pem(pem.as_bytes()).map_err(|e| {
                    Error::Auth(format!(
                        "{} is not an RSA private key in PEM format: {e}",
                        private_key_path.display()
                    ))
                })?;
                Ok(Self::app(*app_id, *installation_id, key))
            }
        }
    }

    pub(super) fn app(app_id: u64, installation_id: u64, key: EncodingKey) -> Self {
        Self::App(App {
            app_id,
            installation_id,
            key,
            cached: Mutex::new(None),
        })
    }

    /// The token for the next request. For an App, it asks GitHub for a new one
    /// when the last is about to expire.
    pub(super) async fn token(&self, client: &Client) -> Result<Option<Secret>> {
        let app = match self {
            Self::Anonymous => return Ok(None),
            Self::Token(token) => return Ok(Some(token.clone())),
            Self::App(app) => app,
        };
        // Held during the request, so parallel calls don't each ask for a token.
        let mut cached = app.cached.lock().await;
        if let Some(current) = &*cached
            && current.expires_at - RENEW_BEFORE > Utc::now()
        {
            return Ok(Some(current.token.clone()));
        }
        let path = format!("/app/installations/{}/access_tokens", app.installation_id);
        let response = client
            .send(
                Some(&app.jwt(Utc::now())?),
                Method::POST,
                &format!("{}{path}", client.base),
                None,
            )
            .await?;
        let new: InstallationToken = read_json(&format!("POST {path}"), response).await?;
        let token = new.token.clone();
        *cached = Some(new);
        Ok(Some(token))
    }

    pub(super) async fn forget_token(&self) {
        if let Self::App(app) = self {
            *app.cached.lock().await = None;
        }
    }
}

impl App {
    /// The App's own short-lived credential. It starts a minute in the past, in
    /// case this host's clock is ahead of GitHub's.
    fn jwt(&self, now: DateTime<Utc>) -> Result<Secret> {
        let claims = Claims {
            iat: (now - TimeDelta::seconds(60)).timestamp(),
            exp: (now + TimeDelta::minutes(9)).timestamp(),
            iss: self.app_id.to_string(),
        };
        jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &self.key)
            .map(Secret::new)
            .map_err(|e| Error::Auth(format!("can't sign with the App's private key: {e}")))
    }
}

fn read_secret_file(path: &Path) -> Result<String> {
    std::fs::read_to_string(path)
        .map_err(|e| Error::Auth(format!("can't read {}: {e}", path.display())))
}
