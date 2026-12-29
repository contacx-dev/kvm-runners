//! Keeps each pool at its size (PLAN §7.6): look, `plan`, act, again and again.

mod canary;
pub mod execute;
#[cfg(test)]
mod host_test;
mod observe;
pub mod plan;
pub mod rollout;
#[cfg(test)]
mod tests;
mod tidy;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use self::execute::{Executor, NewVm};
use self::observe::Tracker;
use self::plan::{Action, KillReason, Observed};
use crate::config::Config;
use crate::github;
use crate::guard;
use crate::images::{ImageId, Status};
use crate::metrics::VmFailure;
use crate::notify::{Event, Notifier};
use crate::state::StateStore;
use crate::vms::{self, VmRecord};

const INTERVAL: Duration = Duration::from_secs(10);

/// Makes the reconciler start its next pass at once.
#[derive(Debug)]
pub enum Wake {
    Now,
    /// Also forget the failures of this pool.
    ResetPool(String),
}

/// What the last pass found, for `status`.
#[derive(Debug, Default)]
pub struct View {
    pub at: Option<DateTime<Utc>>,
    pub seen: Observed,
    /// Why the last pass failed, if it did. `seen` is then from an earlier one.
    pub error: Option<String>,
}

pub struct Reconciler {
    config: Arc<Config>,
    executor: Arc<Executor>,
    state: Arc<StateStore>,
    notifier: Notifier,
    guard: watch::Receiver<guard::Checked>,
    wake: mpsc::Receiver<Wake>,
    view: watch::Sender<View>,
    cancel: CancellationToken,
    tracker: Tracker,
}

impl Reconciler {
    #[expect(clippy::too_many_arguments, reason = "it's called in one place")]
    pub fn new(
        config: Arc<Config>,
        executor: Arc<Executor>,
        state: Arc<StateStore>,
        notifier: Notifier,
        guard: watch::Receiver<guard::Checked>,
        wake: mpsc::Receiver<Wake>,
        view: watch::Sender<View>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            config,
            executor,
            state,
            notifier,
            guard,
            wake,
            view,
            cancel,
            tracker: Tracker::default(),
        }
    }

    /// Runs until it's cancelled. The VMs keep running after that.
    pub async fn run(mut self) {
        loop {
            let again = self.pass_and_report(Utc::now()).await;
            if again && !self.cancel.is_cancelled() {
                continue;
            }
            tokio::select! {
                () = self.cancel.cancelled() => return,
                () = tokio::time::sleep(INTERVAL) => {}
                // It fails when the guard has stopped, which happens at the end.
                Ok(()) = self.guard.changed() => {}
                Some(wake) = self.wake.recv() => self.handle(wake),
            }
            while let Ok(wake) = self.wake.try_recv() {
                self.handle(wake);
            }
        }
    }

    fn handle(&mut self, wake: Wake) {
        if let Wake::ResetPool(pool) = wake {
            self.tracker.reset_pool(&pool);
        }
    }

    /// Returns whether to start the next pass at once.
    async fn pass_and_report(&mut self, now: DateTime<Utc>) -> bool {
        let result = self.pass(now).await;
        let error = result.as_ref().err().map(|e| format!("{e:#}"));
        let last = self.view.borrow().error.clone();
        match (&error, &last) {
            (Some(error), last) if Some(error) != last.as_ref() => {
                warn!("can't look after the pools: {error}");
            }
            (None, Some(_)) => info!("looking after the pools works again"),
            _ => {}
        }
        self.view.send_modify(|view| view.error = error);
        result.unwrap_or(false)
    }

    /// One look and what follows from it. Returns whether that made room for
    /// new VMs.
    async fn pass(&mut self, now: DateTime<Utc>) -> Result<bool> {
        let state = self.state.clone();
        let mut seen = observe::observe(
            &self.executor,
            &self.config,
            |pool| state.pool(pool),
            &mut self.tracker,
            now,
        )
        .await?;
        seen.public_repo_block = !self.guard.borrow_and_update().blocked_by.is_empty();
        let actions = plan::plan(&seen, &self.config, now);
        let records: HashMap<String, VmRecord> = seen
            .vms
            .iter()
            .map(|vm| (vm.record.name.clone(), vm.record.clone()))
            .collect();
        self.view.send_modify(|view| {
            view.at = Some(now);
            view.seen = seen;
        });

        let mut drained = false;
        for action in actions {
            if self.cancel.is_cancelled() {
                break;
            }
            let description = format!("{action:?}");
            match self.act(action, &records, now).await {
                Ok(made_room) => drained |= made_room,
                // The next pass sees what's left to do.
                Err(e) => warn!("{description} failed: {e:#}"),
            }
        }
        Ok(drained)
    }

    async fn act(
        &mut self,
        action: Action,
        records: &HashMap<String, VmRecord>,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let record = |vm: &str| records.get(vm).context("the VM has no record");
        match action {
            Action::Cleanup { vm, failed } => {
                let record = record(&vm)?;
                if failed {
                    self.vm_failed(record, VmFailure::EndedEarly);
                }
                let removed = self.executor.remove(&vm, Some(record.runner_id)).await;
                match removed.as_ref().map_err(|e| e.downcast_ref()) {
                    // It ended in the middle of a job. GitHub takes some minutes
                    // to give up on that.
                    Err(Some(github::Error::RunnerBusy(_))) => {
                        debug!(vm, "GitHub still waits for its job");
                    }
                    _ => {
                        removed?;
                        info!(vm, pool = record.pool, "removed an ended VM");
                    }
                }
            }
            Action::DestroyOrphanDomain { name } => {
                warn!(vm = name, "destroying a VM that has no folder");
                self.executor.hypervisor.destroy(&name).await?;
            }
            Action::DeleteOrphanRunner(runner) => {
                info!(runner = runner.name, "deleting a runner that has no VM");
                let client = &self.executor.client;
                client
                    .delete_runner(&self.executor.scope, runner.id)
                    .await?;
            }
            Action::Kill { vm, reason } => {
                let record = record(&vm)?;
                warn!(vm, pool = record.pool, ?reason, "destroying a VM");
                if reason == KillReason::RegisterTimeout {
                    self.vm_failed(record, VmFailure::RegisterTimeout);
                }
                self.executor.remove(&vm, Some(record.runner_id)).await?;
            }
            Action::Drain { vm, reason } => {
                let record = record(&vm)?;
                if self.executor.drain(&vm, record.runner_id).await? {
                    info!(vm, pool = record.pool, ?reason, "removed an idle VM");
                    return Ok(true);
                }
                debug!(vm, "got a job just now, so it stays until that's done");
            }
            Action::CrashLoop {
                pool,
                image,
                fallback,
            } => self.crash_loop(&pool, image, fallback)?,
            Action::Spawn { pool, image } => self.spawn(&pool, image, now).await?,
        }
        Ok(false)
    }

    async fn spawn(&mut self, pool: &str, image: ImageId, now: DateTime<Utc>) -> Result<()> {
        // A failure earlier in this pass counts for the rest of it.
        let max_failures = self.config.vm.crashloop_threshold;
        if self.tracker.must_wait(pool, max_failures, now) {
            return Ok(());
        }
        let config = self.config.clone();
        let pool = config
            .pools
            .iter()
            .find(|p| p.name == pool)
            .context("the config has no such pool")?;
        let vm = NewVm {
            name: vms::new_name(&config.host_id, &pool.name),
            pool,
            image,
            labels: &pool.labels,
        };
        match self.executor.spawn(vm, now).await {
            Ok(record) => {
                self.tracker.spawned(&pool.name, &record.name);
                Ok(())
            }
            Err(e) => {
                self.executor
                    .counters
                    .vm_failed(&pool.name, VmFailure::Start);
                let delay = self.tracker.spawn_failed(&pool.name, now);
                Err(e.context(format!("trying again in {} s", delay.num_seconds())))
            }
        }
    }

    fn vm_failed(&mut self, record: &VmRecord, why: VmFailure) {
        self.executor.counters.vm_failed(&record.pool, why);
        let failures = self
            .tracker
            .vm_failed(&record.name, &record.pool, record.image);
        warn!(
            vm = record.name,
            pool = record.pool,
            image = %record.image,
            failures,
            "a VM failed: {why}. Its console log is in {}",
            self.executor.failed_vms.join(&record.name).display()
        );
        if let Err(e) = self.executor.keep_console(&record.name) {
            warn!(vm = record.name, "can't keep the console log: {e:#}");
        }
    }

    /// Goes back to the other image, or stops starting VMs in the pool.
    fn crash_loop(&mut self, pool: &str, image: ImageId, fallback: Option<ImageId>) -> Result<()> {
        let limit = self.config.vm.crashloop_threshold;
        let failed = format!("{limit} VMs of pool {pool} in a row never came online with {image}.");
        let (event, message) = match fallback {
            Some(fallback) => {
                self.state.update_pool(pool, |state| {
                    state.activate(fallback);
                    // Nobody wants the failed image back, so it needn't stay.
                    state.previous = None;
                })?;
                for (image, status) in [(image, Status::Failed), (fallback, Status::Active)] {
                    if let Err(e) = self.executor.catalog.mark(&image, status) {
                        warn!("can't mark {image} as {}: {e:#}", status.as_str());
                    }
                }
                (
                    "rollback",
                    format!("{failed} The pool is back on {fallback}."),
                )
            }
            None => (
                "crash_loop",
                format!(
                    "{failed} It starts no more VMs until `kvm-runners pool resume {pool}`. The \
                     console logs are in {}.",
                    self.executor.failed_vms.display()
                ),
            ),
        };
        self.tracker.crash_loop_handled(pool);
        warn!("{message}");
        self.notifier
            .send(Event::new(event, message).pool(pool).image(&image));
        Ok(())
    }
}
