//! Tests a new image with one VM that no pool uses (PLAN §7.7, step 3).

use std::future::pending;

use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use tokio::time::Instant;
use tracing::{info, warn};

use super::execute::NewVm;
use super::rollout::{Activity, Rollout, Stop};
use crate::config::{CANARY_LABEL_PREFIX, CanaryWorkflow};
use crate::images::{ImageId, Status};
use crate::vms::{self, VmRecord};

/// The bootstrap script in the guest prints it to the console.
const RUNNER_STARTING: &str = "KVMR: runner-starting";

impl Rollout {
    /// Starts a VM from the image and waits for its runner to come online. If the
    /// config names a workflow, it also has to pass on that runner.
    pub(super) async fn test(&self, image: &ImageId) -> Result<(), Stop> {
        self.doing(Activity::Testing, Some(image));
        let catalog = &self.executor.catalog;
        catalog.mark(image, Status::Canary)?;
        let result = self.run_canary(image).await;
        match &result {
            Ok(()) => {
                info!(%image, "the image passed its test");
                catalog.mark(image, Status::Ready)?;
                // Only the newest image waits to go live.
                for (older, meta) in catalog.list(image.version.line)? {
                    if older.version < image.version && meta.status.is_pending() {
                        catalog.mark(&older, Status::Retired)?;
                    }
                }
            }
            Err(_) => catalog.mark(image, Status::Built)?,
        }
        result
    }

    async fn run_canary(&self, image: &ImageId) -> Result<(), Stop> {
        // A label is no protection: a public repo could send a job to the canary.
        if !self.guard.borrow().blocked_by.is_empty() {
            return Err(blocked());
        }
        self.remove_canaries().await?;
        let line = image.version.line;
        let pool = self
            .pools_of(line)
            .next()
            .with_context(|| format!("no pool uses {line}, so there's no test for it"))?;
        let label = format!("{CANARY_LABEL_PREFIX}{}", self.config.host_id);
        let vm = NewVm {
            name: vms::new_canary_name(&self.config.host_id),
            pool,
            image: *image,
            labels: std::slice::from_ref(&label),
        };
        let record = self
            .executor
            .spawn(vm, Utc::now())
            .await
            .context("can't start a VM from the image")?;

        let result = tokio::select! {
            result = self.watch_canary(&record, &label) => result.map_err(Stop::Failed),
            () = self.cancel.cancelled() => Err(Stop::Cancelled),
            () = self.until_blocked() => Err(blocked()),
        };
        let name = record.name.as_str();
        let result = match result {
            Err(Stop::Failed(e)) => {
                if let Err(e) = self.executor.keep_console(name) {
                    warn!(vm = name, "can't keep the console log: {e:#}");
                }
                let console = self.executor.failed_vms.join(name).join("console.log");
                Err(Stop::Failed(if console.exists() {
                    anyhow!("{e:#}. The console log of its VM is {}", console.display())
                } else {
                    e
                }))
            }
            other => other,
        };
        if let Err(e) = self.executor.remove(name, Some(record.runner_id)).await {
            // GitHub keeps a runner for a while whose VM ended in a job.
            warn!(vm = name, "can't remove the VM of the test yet: {e:#}");
        }
        result
    }

    async fn watch_canary(&self, record: &VmRecord, label: &str) -> Result<()> {
        let timeout = self.config.rollout.canary_timeout;
        let limit = humantime_serde::re::humantime::format_duration(timeout);
        let deadline = Instant::now() + timeout;
        while !self.is_up(record).await? {
            if Instant::now() > deadline {
                return Err(anyhow!("its runner wasn't online within {limit}"));
            }
            tokio::time::sleep(self.poll).await;
        }
        match &self.config.rollout.canary_workflow {
            Some(workflow) => self.run_workflow(workflow, label, &limit.to_string()).await,
            None => Ok(()),
        }
    }

    /// Whether the runner is online. Fails if it never will be.
    async fn is_up(&self, record: &VmRecord) -> Result<bool> {
        let executor = &self.executor;
        // Look at the domain first, so that a VM that ends right now has written
        // its console log.
        let domains = executor.hypervisor.list_domains(&record.name).await?;
        let console = executor.vms.folder(&record.name).console();
        let console = std::fs::read(console).unwrap_or_default();
        let started = String::from_utf8_lossy(&console).contains(RUNNER_STARTING);
        let runner = executor
            .client
            .get_runner(&executor.scope, record.runner_id)
            .await;
        match runner {
            Ok(Some(runner)) if started && runner.is_online() => return Ok(true),
            Ok(_) => {}
            // GitHub may work again before the time is up.
            Err(e) => warn!("can't look up the runner of the test: {e}"),
        }
        if domains.is_empty() {
            return Err(anyhow!("its VM ended before the runner was online"));
        }
        Ok(false)
    }

    async fn run_workflow(
        &self,
        workflow: &CanaryWorkflow,
        label: &str,
        limit: &str,
    ) -> Result<()> {
        let client = &self.executor.client;
        let name = &workflow.workflow;
        let run = client
            .dispatch_canary(workflow, label)
            .await
            .with_context(|| format!("can't start the canary workflow {name}"))?;
        info!(url = run.html_url, "started the canary workflow");
        let deadline = Instant::now() + self.config.rollout.canary_timeout;
        while Instant::now() < deadline {
            match client
                .workflow_run(&workflow.repo, run.workflow_run_id)
                .await
            {
                Ok(state) if state.status == "completed" => {
                    let conclusion = state.conclusion.unwrap_or_default();
                    if conclusion == "success" {
                        return Ok(());
                    }
                    return Err(anyhow!(
                        "the canary workflow ended with {conclusion:?}: {}",
                        run.html_url
                    ));
                }
                Ok(_) => {}
                Err(e) => warn!("can't look up the run of the canary workflow: {e}"),
            }
            tokio::time::sleep(self.poll).await;
        }
        let cancelled = client.cancel_workflow_run(&workflow.repo, run.workflow_run_id);
        if let Err(e) = cancelled.await {
            warn!("can't cancel the run of the canary workflow: {e}");
        }
        Err(anyhow!(
            "the canary workflow didn't finish within {limit}: {}",
            run.html_url
        ))
    }

    async fn until_blocked(&self) {
        let mut guard = self.guard.clone();
        let blocked = guard.wait_for(|checked| !checked.blocked_by.is_empty());
        if blocked.await.is_err() {
            // The guard has stopped, and so will everything else.
            pending::<()>().await;
        }
    }

    /// Removes what's left of earlier tests, such as one that was going on when
    /// the service was killed.
    pub async fn remove_canaries(&self) -> Result<()> {
        let executor = &self.executor;
        let prefix = vms::canary_prefix(&self.config.host_id);
        for domain in executor.hypervisor.list_domains(&prefix).await? {
            info!(vm = domain.name, "removing the VM of an earlier test");
            executor.hypervisor.destroy(&domain.name).await?;
        }
        for runner in executor
            .client
            .list_runners(&executor.scope, &prefix)
            .await?
        {
            let deleted = executor.client.delete_runner(&executor.scope, runner.id);
            if let Err(e) = deleted.await {
                warn!(
                    runner = runner.name,
                    "can't delete the runner of an earlier test: {e}"
                );
            }
        }
        for record in executor.vms.list()? {
            if record.name.starts_with(&prefix) {
                executor.vms.remove(&record.name)?;
            }
        }
        Ok(())
    }
}

fn blocked() -> Stop {
    Stop::NotNow("a public repo can use the runners without being allowed to".into())
}
