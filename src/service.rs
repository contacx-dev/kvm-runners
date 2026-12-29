//! `kvm-runners run`: starts the parts of the service and stops them again.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::arch::HostArch;
use crate::builder::Builder;
use crate::config::Config;
use crate::control::server::{self, Api};
use crate::disk;
use crate::files;
use crate::guard::Guard;
use crate::hostcheck::{self, HostFacts};
use crate::metrics;
use crate::notify::Notifier;
use crate::pool::execute::Executor;
use crate::pool::rollout::{Progress, Rollout};
use crate::pool::{Reconciler, View};
use crate::scheduler::Scheduler;
use crate::state::StateStore;

/// How often to look at a VM that's being tested.
const CANARY_POLL: Duration = Duration::from_secs(5);

/// Runs until `cancel`. The VMs keep running after that, and the next start
/// takes them over.
pub async fn run(config: Config, arch: HostArch, cancel: CancellationToken) -> Result<()> {
    let mut report = config.validate(arch);
    report.merge(hostcheck::check(&config, &HostFacts::probe(&config, arch)));
    for warning in &report.warnings {
        warn!("{warning}");
    }
    for problem in &report.errors {
        error!("{problem}");
    }
    if !report.errors.is_empty() {
        bail!("the config or the host has errors");
    }

    let config = Arc::new(config);
    let data_dir = config.data_dir.as_path();
    let _lock = files::lock(&data_dir.join("service.lock"))?.with_context(|| {
        format!(
            "another kvm-runners service already uses {}",
            data_dir.display()
        )
    })?;
    let executor = Arc::new(Executor::new(&config, arch)?);
    executor.vms.clean_up()?;
    let state = Arc::new(StateStore::load(data_dir)?);
    executor.hypervisor.ensure_network().await?;

    let guard = Guard::new(&config, executor.client.clone(), executor.scope.clone())?;
    let Some(checked) = cancel.run_until_cancelled(guard.first_check()).await else {
        return Ok(());
    };
    let (guard_sender, guard_result) = watch::channel(checked?);

    let notifier = Notifier::new(&config.notify.webhook_url, &config.host_id);
    let (wake_sender, wake) = mpsc::channel(16);
    let (view_sender, view) = watch::channel(View::default());
    let (progress_sender, progress) = watch::channel(Progress::default());
    let (request_sender, requests) = mpsc::channel(1);
    let scheduler = Scheduler::new(
        Rollout {
            config: config.clone(),
            executor: executor.clone(),
            state: state.clone(),
            builder: Arc::new(Builder {
                config: config.clone(),
                client: executor.client.clone(),
                arch,
            }),
            notifier: notifier.clone(),
            guard: guard_result.clone(),
            wake: wake_sender.clone(),
            progress: progress_sender,
            cancel: cancel.clone(),
            poll: CANARY_POLL,
        },
        requests,
    )?;
    let metrics_listener = metrics::bind(&config.metrics.listen).await?;
    let listener = server::bind(&config.control.socket)?;
    let api = Arc::new(Api {
        config: config.clone(),
        arch,
        state: state.clone(),
        executor: executor.clone(),
        view,
        guard: guard_result.clone(),
        wake: wake_sender,
        progress,
        requests: request_sender,
    });
    let reconciler = Reconciler::new(
        config.clone(),
        executor,
        state,
        notifier.clone(),
        guard_result,
        wake,
        view_sender,
        cancel.clone(),
    );
    info!(
        host_id = config.host_id,
        %arch,
        "kvm-runners {} is ready",
        env!("CARGO_PKG_VERSION")
    );
    let control = async {
        let result = server::serve(listener, api.clone(), cancel.clone()).await;
        // Without it nobody can control the service, so the rest stops too.
        cancel.cancel();
        result
    };
    let metrics = async {
        if let Err(e) = metrics::serve(metrics_listener, api.clone(), cancel.clone()).await {
            error!("{e:#}");
        }
    };
    let (result, (), (), (), (), ()) = tokio::join!(
        control,
        metrics,
        disk::watch(data_dir, notifier.clone(), cancel.clone()),
        reconciler.run(),
        scheduler.run(),
        guard.watch(guard_sender, notifier, cancel.clone()),
    );
    info!("stopped. The VMs keep running");
    result
}
