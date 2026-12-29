//! The public repo guard (D18, PLAN §7.10). A public repo can let outsiders run
//! code on the runners, so none may reach them unless the config lists it.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use globset::GlobMatcher;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::config::{Config, RunnerScope, repo_pattern};
use crate::github::{self, Client};
use crate::notify::{Event, Notifier};

const INTERVAL: Duration = Duration::from_secs(10 * 60);
const FIRST_RETRY: Duration = Duration::from_secs(5);

/// The result of the last check that reached GitHub.
#[derive(Debug, Clone)]
pub struct Checked {
    pub at: DateTime<Utc>,
    /// The public repos that can reach the runners, but aren't allowed to.
    pub blocked_by: Vec<String>,
}

pub struct Guard {
    client: Arc<Client>,
    scope: RunnerScope,
    /// The runner groups of all pools. Unused for repo runners.
    groups: BTreeSet<u64>,
    allowed: Vec<GlobMatcher>,
}

impl Guard {
    pub fn new(config: &Config, client: Arc<Client>, scope: RunnerScope) -> Result<Self> {
        let allowed = config.github.allow_public_repos.iter();
        Ok(Self {
            client,
            scope,
            groups: config
                .pools
                .iter()
                .map(|pool| pool.runner_group_id.unwrap_or(1))
                .collect(),
            allowed: allowed
                .map(|pattern| repo_pattern(pattern).map_err(anyhow::Error::msg))
                .collect::<Result<_>>()?,
        })
    }

    async fn check(&self) -> github::Result<Checked> {
        let mut repos = self.public_repos().await?;
        repos.retain(|repo| !self.allowed.iter().any(|pattern| pattern.is_match(repo)));
        Ok(Checked {
            at: Utc::now(),
            blocked_by: repos.into_iter().collect(),
        })
    }

    /// Every public repo that can send jobs to the runners.
    async fn public_repos(&self) -> github::Result<BTreeSet<String>> {
        let org = match &self.scope {
            RunnerScope::Repo { owner, name } => {
                let repo = self.client.repo(owner, name).await?;
                return Ok((!repo.private)
                    .then_some(repo.full_name)
                    .into_iter()
                    .collect());
            }
            RunnerScope::Org(org) => org,
        };
        let mut public = BTreeSet::new();
        for id in &self.groups {
            let group = self.client.runner_group(org, *id).await?;
            if !group.allows_public_repositories {
                continue;
            }
            let repos = match group.visibility.as_str() {
                "private" => continue,
                "selected" => self.client.runner_group_repos(org, *id).await?,
                // "all". An unknown value counts as that too, to be safe.
                _ => self.client.public_org_repos(org).await?,
            };
            public.extend(
                repos
                    .into_iter()
                    .filter(|repo| !repo.private)
                    .map(|repo| repo.full_name),
            );
        }
        Ok(public)
    }

    /// The check that has to pass before the service starts anything. Waits for
    /// GitHub if it can't be reached.
    pub async fn first_check(&self) -> Result<Checked> {
        let mut delay = FIRST_RETRY;
        loop {
            match self.check().await {
                Ok(checked) if checked.blocked_by.is_empty() => return Ok(checked),
                Ok(checked) => bail!("{}", explain(&checked.blocked_by)),
                // GitHub refuses the credentials, or doesn't know the org.
                Err(e) if e.status().is_some_and(|status| status.is_client_error()) => {
                    return Err(anyhow::Error::from(e)
                        .context("can't find out which public repos can use the runners"));
                }
                Err(e) => warn!(
                    "waiting for GitHub to find out which public repos can use the runners: {e}"
                ),
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(INTERVAL);
        }
    }

    /// Checks again and again, and reports each change.
    pub async fn watch(
        &self,
        result: watch::Sender<Checked>,
        notifier: Notifier,
        cancel: CancellationToken,
    ) {
        while cancel
            .run_until_cancelled(tokio::time::sleep(INTERVAL))
            .await
            .is_some()
        {
            self.check_again(&result, &notifier).await;
        }
    }

    async fn check_again(&self, result: &watch::Sender<Checked>, notifier: &Notifier) {
        let checked = match self.check().await {
            Ok(checked) => checked,
            Err(e) => {
                warn!("can't check which public repos can use the runners: {e}");
                return;
            }
        };
        let was_blocked = !result.borrow().blocked_by.is_empty();
        match (was_blocked, checked.blocked_by.is_empty()) {
            (false, false) => {
                let message = explain(&checked.blocked_by);
                warn!("{message}");
                notifier.send(Event::new("public_repo_block", message));
            }
            (true, true) => {
                let message = "No public repo can use the runners without being allowed any more. \
                               The pools start VMs again.";
                info!("{message}");
                notifier.send(Event::new("public_repo_block_ended", message));
            }
            _ => {}
        }
        result.send_replace(checked);
    }
}

fn explain(repos: &[String]) -> String {
    format!(
        "These public repos can send jobs to the runners, but github.allow_public_repos doesn't \
         list them: {}. No VMs start until that changes. Turn off \"Allow public repositories\" on \
         the runner group, make the repos private, or list them if outsiders can't run code \
         through them.",
        repos.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    async fn mock(server: &MockServer, at: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    fn group(visibility: &str, allows_public: bool) -> Value {
        json!({
            "name": "Default",
            "visibility": visibility,
            "allows_public_repositories": allows_public,
        })
    }

    fn repo(name: &str, private: bool) -> Value {
        json!({ "full_name": name, "private": private })
    }

    fn guard(server: &MockServer, scope: RunnerScope, allowed: &[&str]) -> Guard {
        let mut config = Config::parse(include_str!("../packaging/config.example.toml")).unwrap();
        config.github.allow_public_repos = allowed.iter().map(|s| s.to_string()).collect();
        Guard::new(&config, Arc::new(Client::for_tests(&server.uri())), scope).unwrap()
    }

    fn org() -> RunnerScope {
        RunnerScope::Org("my-org".into())
    }

    const GROUP: &str = "/orgs/my-org/actions/runner-groups/1";

    #[tokio::test]
    async fn a_group_without_public_repos_is_safe() {
        for (visibility, allows_public) in [("all", false), ("selected", false), ("private", true)]
        {
            let server = MockServer::start().await;
            mock(&server, GROUP, group(visibility, allows_public)).await;
            // Any other request would fail, because nothing else is mocked.
            let checked = guard(&server, org(), &[]).check().await.unwrap();
            assert!(checked.blocked_by.is_empty(), "{visibility}");
        }
    }

    #[tokio::test]
    async fn a_selected_group_is_checked_by_its_public_repos() {
        let server = MockServer::start().await;
        mock(&server, GROUP, group("selected", true)).await;
        let repos = json!({ "repositories": [
            repo("my-org/docs-api", false),
            repo("my-org/website", false),
            repo("my-org/internal", true),
        ]});
        mock(&server, &format!("{GROUP}/repositories"), repos).await;
        let blocked = async |allowed: &[&str]| {
            let checked = guard(&server, org(), allowed).check().await.unwrap();
            checked.blocked_by
        };
        assert_eq!(blocked(&["my-org/docs-*"]).await, ["my-org/website"]);
        assert_eq!(blocked(&[]).await, ["my-org/docs-api", "my-org/website"]);
        assert!(
            blocked(&["My-Org/*"]).await.is_empty(),
            "case doesn't matter"
        );
        // `*` stays within the owner or the name.
        assert_eq!(blocked(&["my*/docs-api"]).await, ["my-org/website"]);
        assert_eq!(blocked(&["*/*"]).await, [""; 0]);
        assert_eq!(blocked(&["other/*"]).await.len(), 2);
    }

    #[tokio::test]
    async fn a_group_for_all_repos_is_checked_by_every_page_of_the_orgs_public_repos() {
        for visibility in ["all", "something-new"] {
            let server = MockServer::start().await;
            mock(&server, GROUP, group(visibility, true)).await;
            let page = |number: &str, name: &str, next: Option<String>| {
                let mut response =
                    ResponseTemplate::new(200).set_body_json(json!([repo(name, false)]));
                if let Some(next) = next {
                    response = response.insert_header("link", format!("<{next}>; rel=\"next\""));
                }
                Mock::given(method("GET"))
                    .and(path("/orgs/my-org/repos"))
                    .and(query_param("page", number))
                    .respond_with(response)
            };
            let second = format!("{}/orgs/my-org/repos?type=public&page=2", server.uri());
            page("2", "my-org/b", None).mount(&server).await;
            Mock::given(method("GET"))
                .and(path("/orgs/my-org/repos"))
                .and(query_param("type", "public"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!([repo("my-org/a", false)]))
                        .insert_header("link", format!("<{second}>; rel=\"next\"")),
                )
                .with_priority(10)
                .mount(&server)
                .await;
            let checked = guard(&server, org(), &["my-org/a"]).check().await.unwrap();
            assert_eq!(checked.blocked_by, ["my-org/b"], "{visibility}");
        }
    }

    #[tokio::test]
    async fn repo_runners_are_checked_by_their_repo() {
        let scope = || RunnerScope::Repo {
            owner: "me".into(),
            name: "app".into(),
        };
        for (private, expected) in [(true, vec![]), (false, vec!["me/app"])] {
            let server = MockServer::start().await;
            mock(&server, "/repos/me/app", repo("me/app", private)).await;
            let checked = guard(&server, scope(), &[]).check().await.unwrap();
            assert_eq!(checked.blocked_by, expected);
            guard(&server, scope(), &["me/app"])
                .first_check()
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn the_first_check_explains_what_to_do() {
        let server = MockServer::start().await;
        mock(&server, GROUP, group("selected", true)).await;
        let repos = json!({ "repositories": [repo("my-org/website", false)] });
        mock(&server, &format!("{GROUP}/repositories"), repos).await;
        let err = guard(&server, org(), &[]).first_check().await.unwrap_err();
        let message = err.to_string();
        for part in ["my-org/website", "github.allow_public_repos"] {
            assert!(message.contains(part), "{message}");
        }
    }

    #[tokio::test]
    async fn the_first_check_gives_up_if_github_refuses() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({"message": "Not Found"})))
            .mount(&server)
            .await;
        let err = guard(&server, org(), &[]).first_check().await.unwrap_err();
        assert!(format!("{err:#}").contains("Not Found"), "{err:#}");
    }

    #[tokio::test]
    async fn a_block_starts_and_ends_and_survives_an_outage() {
        let server = MockServer::start().await;
        let guard = guard(&server, org(), &[]);
        let (result, seen) = watch::channel(Checked {
            at: Utc::now(),
            blocked_by: Vec::new(),
        });
        let (notifier, mut events) = Notifier::for_tests();
        let repos = format!("{GROUP}/repositories");

        mock(&server, GROUP, group("selected", true)).await;
        let public = json!({ "repositories": [repo("my-org/website", false)] });
        mock(&server, &repos, public).await;
        guard.check_again(&result, &notifier).await;
        guard.check_again(&result, &notifier).await;
        assert_eq!(seen.borrow().blocked_by, ["my-org/website"]);

        // GitHub can't be reached.
        server.reset().await;
        guard.check_again(&result, &notifier).await;
        assert_eq!(seen.borrow().blocked_by.len(), 1);

        mock(&server, GROUP, group("selected", false)).await;
        guard.check_again(&result, &notifier).await;
        guard.check_again(&result, &notifier).await;
        assert!(seen.borrow().blocked_by.is_empty());

        let sent: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .map(|event| event.event)
            .collect();
        assert_eq!(sent, ["public_repo_block", "public_repo_block_ended"]);
    }
}
