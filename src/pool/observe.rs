//! Finds out what's running, and keeps what one look alone can't tell.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use tracing::{debug, info};

use super::execute::Executor;
use super::plan::{LocalVm, Observed, OrphanRunner, PoolStatus, RunnerState};
use crate::config::Config;
use crate::github::Runner;
use crate::images::{ImageId, Status};
use crate::state::PoolState;
use crate::vms;

/// After a longer gap between two looks, times that were measured before it say
/// little.
const MAX_GAP: TimeDelta = TimeDelta::minutes(2);

/// What this process remembers from one pass to the next.
#[derive(Default)]
pub struct Tracker {
    vms: HashMap<String, VmTrack>,
    pools: HashMap<String, PoolTrack>,
    last_look: Option<DateTime<Utc>>,
    settling_until: Option<DateTime<Utc>>,
}

#[derive(Default)]
struct VmTrack {
    last_online: Option<DateTime<Utc>>,
    seen_running: bool,
}

#[derive(Default)]
struct PoolTrack {
    /// The active image that the counters are about.
    image: Option<ImageId>,
    failures: u32,
    crash_loop_handled: bool,
    spawn_errors: u32,
    retry_spawn_at: Option<DateTime<Utc>>,
}

impl Tracker {
    /// A VM of this process started, so its end is worth looking at.
    pub fn spawned(&mut self, pool: &str, vm: &str) {
        self.vms.entry(vm.to_owned()).or_default().seen_running = true;
        let pool = self.pools.entry(pool.to_owned()).or_default();
        pool.spawn_errors = 0;
        pool.retry_spawn_at = None;
    }

    /// Returns how long to wait before the next try.
    pub fn spawn_failed(&mut self, pool: &str, now: DateTime<Utc>) -> TimeDelta {
        let pool = self.pools.entry(pool.to_owned()).or_default();
        let delay = TimeDelta::seconds((10 << pool.spawn_errors.min(5)).min(300));
        pool.spawn_errors += 1;
        pool.retry_spawn_at = Some(now + delay);
        delay
    }

    /// Whether something since the last look speaks against starting a VM.
    pub fn must_wait(&self, pool: &str, max_failures: u32, now: DateTime<Utc>) -> bool {
        self.pools.get(pool).is_some_and(|pool| {
            pool.failures >= max_failures || pool.retry_spawn_at.is_some_and(|at| now < at)
        })
    }

    /// Counts a VM whose runner never came online. Returns how many there have
    /// been in a row.
    pub fn vm_failed(&mut self, vm: &str, pool: &str, image: ImageId) -> u32 {
        // If the VM can't be cleaned up at once, it's seen again.
        self.vms.entry(vm.to_owned()).or_default().seen_running = false;
        let pool = self.pools.entry(pool.to_owned()).or_default();
        if pool.image == Some(image) {
            pool.failures += 1;
        }
        pool.failures
    }

    pub fn crash_loop_handled(&mut self, pool: &str) {
        if let Some(pool) = self.pools.get_mut(pool) {
            pool.crash_loop_handled = true;
        }
    }

    /// Forgets the failures of a pool, so it starts VMs again.
    pub fn reset_pool(&mut self, pool: &str) {
        self.pools.remove(pool);
    }

    fn is_settling(&mut self, now: DateTime<Utc>, register_timeout: TimeDelta) -> bool {
        if self.last_look.is_none_or(|at| now - at > MAX_GAP) {
            self.settling_until = Some(now + register_timeout);
        }
        self.last_look = Some(now);
        self.settling_until.is_some_and(|until| now < until)
    }

    fn pool_status(
        &mut self,
        name: &str,
        state: &PoolState,
        active: Option<ImageId>,
    ) -> PoolStatus {
        let track = self.pools.entry(name.to_owned()).or_default();
        if track.image != active {
            *track = PoolTrack {
                image: active,
                ..PoolTrack::default()
            };
        }
        PoolStatus {
            active,
            fallback: None,
            paused: state.paused,
            failures: track.failures,
            crash_loop_handled: track.crash_loop_handled,
            retry_spawn_at: track.retry_spawn_at,
        }
    }
}

/// Looks at the domains first, then the folders, then GitHub. So when a VM has
/// ended here, GitHub has had time to delete its runner.
pub async fn observe(
    executor: &Executor,
    config: &Config,
    state: impl Fn(&str) -> PoolState,
    tracker: &mut Tracker,
    now: DateTime<Utc>,
) -> Result<Observed> {
    let prefix = vms::prefix(&config.host_id);
    let domains: HashSet<String> = executor
        .hypervisor
        .list_domains(&prefix)
        .await?
        .into_iter()
        .map(|domain| domain.name)
        .collect();
    let mut records = executor.vms.list()?;
    records.retain(|record| record.name.starts_with(&prefix));
    let runners = executor
        .client
        .list_runners(&executor.scope, &prefix)
        .await
        .context("can't list the runners on GitHub")?;

    let settling = tracker.is_settling(now, TimeDelta::from_std(config.vm.register_timeout)?);
    let mut pools = std::collections::BTreeMap::new();
    for pool in &config.pools {
        let state = state(&pool.name);
        // After a change of the pool's image line, its old images don't count.
        let of_line = |id: &ImageId| id.version.line.as_str() == pool.image;
        let mut status = tracker.pool_status(&pool.name, &state, state.active.filter(of_line));
        if let Some(previous) = state.previous.filter(of_line) {
            let meta = executor.catalog.get(&previous)?;
            status.fallback = meta
                .is_some_and(|meta| meta.status != Status::Failed)
                .then_some(previous);
        }
        pools.insert(pool.name.clone(), status);
    }

    let folders: HashSet<&str> = records.iter().map(|record| record.name.as_str()).collect();
    let orphan_domains = domains
        .iter()
        .filter(|name| !folders.contains(name.as_str()))
        .cloned()
        .collect();
    let orphan_runners = runners
        .iter()
        .filter(|runner| {
            !folders.contains(runner.name.as_str()) && !runner.is_online() && !runner.busy
        })
        .map(|runner| OrphanRunner {
            id: runner.id,
            name: runner.name.clone(),
        })
        .collect();

    tracker
        .vms
        .retain(|name, _| folders.contains(name.as_str()));
    let by_id: HashMap<u64, &Runner> = runners.iter().map(|runner| (runner.id, runner)).collect();
    let mut vms = Vec::new();
    for record in records {
        let has_domain = domains.contains(&record.name);
        let runner = match by_id.get(&record.runner_id) {
            None => RunnerState::Missing,
            Some(runner) if runner.busy => RunnerState::Busy,
            Some(runner) if runner.is_online() => RunnerState::Idle,
            Some(_) => RunnerState::Offline,
        };
        let new = !tracker.vms.contains_key(&record.name);
        let track = tracker.vms.entry(record.name.clone()).or_default();
        if has_domain {
            if new {
                info!(vm = record.name, pool = record.pool, "found a running VM");
            }
            track.seen_running = true;
            // Does nothing for the VMs whose console is read already.
            let console = executor.vms.folder(&record.name).console();
            if let Err(e) = executor
                .hypervisor
                .attach_console(&record.name, &console)
                .await
            {
                debug!(vm = record.name, "{e:#}");
            }
        }
        if matches!(runner, RunnerState::Idle | RunnerState::Busy) {
            if track.last_online.is_none() {
                // One that was online before this process started says nothing
                // about how long that took.
                if !new {
                    let took = now - record.created_at;
                    executor
                        .counters
                        .vm_online(&record.pool, took.as_seconds_f64());
                    info!(
                        vm = record.name,
                        pool = record.pool,
                        seconds = took.num_seconds(),
                        "the runner is online"
                    );
                }
                if let Some(pool) = tracker.pools.get_mut(&record.pool)
                    && pool.image == Some(record.image)
                {
                    pool.failures = 0;
                    pool.crash_loop_handled = false;
                    if let Some(status) = pools.get_mut(&record.pool) {
                        status.failures = 0;
                        status.crash_loop_handled = false;
                    }
                }
            }
            track.last_online = Some(now);
        }
        vms.push(LocalVm {
            has_domain,
            runner,
            last_online: track.last_online,
            seen_running: track.seen_running,
            record,
        });
    }
    Ok(Observed {
        vms,
        orphan_domains,
        orphan_runners,
        pools,
        public_repo_block: false,
        settling,
    })
}
