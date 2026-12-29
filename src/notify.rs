//! Webhook notifications (PLAN §7.8).

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tracing::warn;

const TRIES: u32 = 4;

/// Slack and Teams show `text` and ignore the rest.
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub event: &'static str,
    pub pool: Option<String>,
    /// The image line, such as `ubuntu24`.
    pub image: Option<String>,
    pub version: Option<String>,
    pub message: String,
}

impl Event {
    pub fn new(event: &'static str, message: impl Into<String>) -> Self {
        Self {
            event,
            pool: None,
            image: None,
            version: None,
            message: message.into(),
        }
    }
}

/// Cheap to clone.
#[derive(Clone)]
pub struct Notifier(Target);

#[derive(Clone)]
enum Target {
    Off,
    Webhook {
        http: reqwest::Client,
        url: Arc<str>,
        host_id: Arc<str>,
    },
    #[cfg(test)]
    Channel(tokio::sync::mpsc::UnboundedSender<Event>),
}

impl Notifier {
    pub fn new(webhook_url: &str, host_id: &str) -> Self {
        if webhook_url.is_empty() {
            return Self(Target::Off);
        }
        Self(Target::Webhook {
            http: reqwest::Client::new(),
            url: webhook_url.into(),
            host_id: host_id.into(),
        })
    }

    #[cfg(test)]
    pub fn for_tests() -> (Self, tokio::sync::mpsc::UnboundedReceiver<Event>) {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        (Self(Target::Channel(sender)), receiver)
    }

    /// Sends it in the background.
    pub fn send(&self, event: Event) {
        match &self.0 {
            Target::Off => {}
            Target::Webhook { http, url, host_id } => {
                let (http, url, host_id) = (http.clone(), url.clone(), host_id.clone());
                tokio::spawn(async move { post(&http, &url, &host_id, &event).await });
            }
            #[cfg(test)]
            Target::Channel(sender) => sender.send(event).unwrap(),
        }
    }
}

async fn post(http: &reqwest::Client, url: &str, host_id: &str, event: &Event) {
    #[derive(Serialize)]
    struct Body<'a> {
        text: String,
        host_id: &'a str,
        #[serde(flatten)]
        event: &'a Event,
    }
    let body = Body {
        text: format!("kvm-runners on {host_id}: {}", event.message),
        host_id,
        event,
    };
    let mut delay = Duration::from_secs(2);
    for attempt in 1..=TRIES {
        let answer = http
            .post(url)
            .timeout(Duration::from_secs(20))
            .json(&body)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status);
        match answer {
            Ok(_) => return,
            // The URL is a secret, so it stays out of the log.
            Err(e) => warn!(
                event = event.event,
                "can't send the notification (try {attempt} of {TRIES}): {}",
                e.without_url()
            ),
        }
        if attempt < TRIES {
            tokio::time::sleep(delay).await;
            delay *= 4;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[tokio::test]
    async fn the_payload_fits_slack_and_teams() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .and(body_json(json!({
                "text": "kvm-runners on bm01: It broke.",
                "host_id": "bm01",
                "event": "crash_loop",
                "pool": "a",
                "image": null,
                "version": null,
                "message": "It broke.",
            })))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let event = Event {
            pool: Some("a".into()),
            ..Event::new("crash_loop", "It broke.")
        };
        let url = format!("{}/hook", server.uri());
        post(&reqwest::Client::new(), &url, "bm01", &event).await;
    }
}
