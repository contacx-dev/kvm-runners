//! Webhook notifications (PLAN §7.8).

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tracing::warn;

use crate::images::ImageId;

const TRIES: u32 = 4;

#[derive(Debug, Clone)]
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

    pub fn pool(mut self, name: &str) -> Self {
        self.pool = Some(name.to_owned());
        self
    }

    pub fn image(mut self, image: &ImageId) -> Self {
        self.image = Some(image.version.line.to_string());
        self.version = Some(image.folder());
        self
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

/// The addresses of webhooks from Teams' Workflows app. Its older webhooks were
/// retired in 2026.
fn is_teams(url: &str) -> bool {
    let host = reqwest::Url::parse(url).ok();
    let host = host.as_ref().and_then(|url| url.host_str());
    host.is_some_and(|host| {
        host.ends_with(".logic.azure.com") || host.ends_with(".api.powerplatform.com")
    })
}

/// Slack shows `text` and ignores the rest. Teams shows only cards. They go to
/// Teams alone, because Slack has another meaning for `attachments`.
fn body(url: &str, host_id: &str, event: &Event) -> serde_json::Value {
    let text = format!("kvm-runners on {host_id}: {}", event.message);
    let mut body = json!({
        "text": text,
        "host_id": host_id,
        "event": event.event,
        "pool": event.pool,
        "image": event.image,
        "version": event.version,
        "message": event.message,
    });
    if is_teams(url) {
        body["type"] = "message".into();
        body["attachments"] = json!([{
            "contentType": "application/vnd.microsoft.card.adaptive",
            "content": {
                "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
                "type": "AdaptiveCard",
                "version": "1.4",
                "body": [{ "type": "TextBlock", "text": text, "wrap": true }],
            },
        }]);
    }
    body
}

async fn post(http: &reqwest::Client, url: &str, host_id: &str, event: &Event) {
    let body = body(url, host_id, event);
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
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[tokio::test]
    async fn an_event_is_posted_as_json() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .and(body_json(json!({
                "text": "kvm-runners on bm01: It broke.",
                "host_id": "bm01",
                "event": "crash_loop",
                "pool": "a",
                "image": "ubuntu24",
                "version": "20261129.29",
                "message": "It broke.",
            })))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let image = "ubuntu24/20261129.29".parse().unwrap();
        let event = Event::new("crash_loop", "It broke.")
            .pool("a")
            .image(&image);
        let url = format!("{}/hook", server.uri());
        post(&reqwest::Client::new(), &url, "bm01", &event).await;
    }

    #[test]
    fn only_teams_gets_a_card() {
        let event = Event::new("crash_loop", "It broke.");
        for url in [
            "https://prod-01.westeurope.logic.azure.com:443/workflows/abc?sig=x",
            "https://default0a.1b.environment.api.powerplatform.com:443/powerautomate/x?sig=y",
        ] {
            let body = body(url, "bm01", &event);
            let card = &body["attachments"][0]["content"];
            assert_eq!(card["body"][0]["text"], "kvm-runners on bm01: It broke.");
            assert_eq!(body["event"], "crash_loop");
        }
        for url in [
            "https://hooks.slack.com/services/T/B/x",
            "https://logic.azure.com.example.org/x",
            "https://example.org/.logic.azure.com",
        ] {
            assert!(body(url, "bm01", &event).get("attachments").is_none());
        }
    }
}
