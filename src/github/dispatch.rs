//! Dispatching the canary workflow and following its run.

use serde::Deserialize;
use serde_json::json;

use super::{Client, Result};
use crate::config::CanaryWorkflow;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DispatchedRun {
    pub workflow_run_id: u64,
    pub html_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WorkflowRun {
    pub status: String,
    /// `None` until the run is completed.
    pub conclusion: Option<String>,
}

impl Client {
    /// Starts the canary workflow on the runner with `runner_label`.
    pub async fn dispatch_canary(
        &self,
        canary: &CanaryWorkflow,
        runner_label: &str,
    ) -> Result<DispatchedRun> {
        self.post(
            &format!(
                "/repos/{}/actions/workflows/{}/dispatches",
                canary.repo, canary.workflow
            ),
            &json!({
                "ref": canary.git_ref,
                "inputs": { "runner_label": runner_label },
                "return_run_details": true,
            }),
        )
        .await
    }

    /// Stops a run whose job may still wait for a runner.
    pub async fn cancel_workflow_run(&self, repo: &str, id: u64) -> Result<()> {
        let path = format!("/repos/{repo}/actions/runs/{id}/cancel");
        let _: serde_json::Value = self.post(&path, &json!({})).await?;
        Ok(())
    }

    pub async fn workflow_run(&self, repo: &str, id: u64) -> Result<WorkflowRun> {
        self.get(&format!("/repos/{repo}/actions/runs/{id}")).await
    }
}
