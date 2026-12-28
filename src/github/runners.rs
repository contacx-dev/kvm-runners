//! JIT configs, runners and runner groups, for an org or a repo (D16), and what
//! the public repo guard reads.

use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::json;

use super::{Client, Error, Result, Secret};
use crate::config::RunnerScope;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Runner {
    pub id: u64,
    pub name: String,
    /// "online" or "offline".
    pub status: String,
    pub busy: bool,
    pub labels: Vec<Label>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Label {
    pub name: String,
}

impl Runner {
    pub fn is_online(&self) -> bool {
        self.status == "online"
    }

    pub fn label_names(&self) -> Vec<&str> {
        self.labels
            .iter()
            .map(|label| label.name.as_str())
            .collect()
    }
}

/// A runner that GitHub has created, and the config its agent starts with.
#[derive(Debug, Deserialize)]
pub struct JitRunner {
    pub runner: Runner,
    pub encoded_jit_config: Secret,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RunnerGroup {
    pub name: String,
    pub visibility: String,
    pub allows_public_repositories: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Repo {
    pub full_name: String,
    pub private: bool,
}

impl RunnerScope {
    fn path(&self) -> String {
        match self {
            Self::Org(org) => format!("/orgs/{org}"),
            Self::Repo { owner, name } => format!("/repos/{owner}/{name}"),
        }
    }
}

impl Client {
    /// Creates a runner that takes one job. It gets exactly these labels.
    pub async fn create_jit_runner(
        &self,
        scope: &RunnerScope,
        name: &str,
        runner_group_id: u64,
        labels: &[String],
    ) -> Result<JitRunner> {
        // Repos have no runner groups, but their endpoint wants the field too.
        let runner_group_id = match scope {
            RunnerScope::Org(_) => runner_group_id,
            RunnerScope::Repo { .. } => 1,
        };
        self.post(
            &format!("{}/actions/runners/generate-jitconfig", scope.path()),
            &json!({
                "name": name,
                "runner_group_id": runner_group_id,
                "labels": labels,
                "work_folder": "_work",
            }),
        )
        .await
    }

    /// Every runner whose name starts with `prefix`.
    pub async fn list_runners(&self, scope: &RunnerScope, prefix: &str) -> Result<Vec<Runner>> {
        #[derive(Deserialize)]
        struct Page {
            runners: Vec<Runner>,
        }
        let path = format!("{}/actions/runners?per_page=100", scope.path());
        let mut runners = self.all_pages(&path, |page: Page| page.runners).await?;
        runners.retain(|runner| runner.name.starts_with(prefix));
        Ok(runners)
    }

    /// A runner, or `None` if it doesn't exist (any more).
    pub async fn get_runner(&self, scope: &RunnerScope, id: u64) -> Result<Option<Runner>> {
        match self
            .get(&format!("{}/actions/runners/{id}", scope.path()))
            .await
        {
            Ok(runner) => Ok(Some(runner)),
            Err(e) if e.status() == Some(StatusCode::NOT_FOUND) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Deletes a runner. One that's already gone counts as deleted. One that's
    /// running a job gives `Error::RunnerBusy`.
    pub async fn delete_runner(&self, scope: &RunnerScope, id: u64) -> Result<()> {
        let url = format!("{}{}/actions/runners/{id}", self.base, scope.path());
        match self.request(Method::DELETE, &url, None).await {
            Ok(_) => Ok(()),
            Err(e) => match e.status() {
                Some(StatusCode::NOT_FOUND) => Ok(()),
                Some(StatusCode::UNPROCESSABLE_ENTITY) => Err(Error::RunnerBusy(id)),
                _ => Err(e),
            },
        }
    }

    pub async fn runner_group(&self, org: &str, id: u64) -> Result<RunnerGroup> {
        self.get(&format!("/orgs/{org}/actions/runner-groups/{id}"))
            .await
    }

    /// The repos that may use a runner group whose visibility is "selected".
    pub async fn runner_group_repos(&self, org: &str, id: u64) -> Result<Vec<Repo>> {
        #[derive(Deserialize)]
        struct Page {
            repositories: Vec<Repo>,
        }
        let path = format!("/orgs/{org}/actions/runner-groups/{id}/repositories?per_page=100");
        self.all_pages(&path, |page: Page| page.repositories).await
    }

    pub async fn public_org_repos(&self, org: &str) -> Result<Vec<Repo>> {
        let path = format!("/orgs/{org}/repos?type=public&per_page=100");
        self.all_pages(&path, |page: Vec<Repo>| page).await
    }

    pub async fn repo(&self, owner: &str, name: &str) -> Result<Repo> {
        self.get(&format!("/repos/{owner}/{name}")).await
    }
}
