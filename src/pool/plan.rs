//! Decides what one reconcile pass does (PLAN §7.6). Pure: everything it needs
//! is in its arguments, so the tests cover each rule.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::config::{Config, PoolConfig};
use crate::images::ImageId;
use crate::vms::VmRecord;

/// What a pass found on this host and on GitHub.
#[derive(Debug, Default)]
pub struct Observed {
    /// One for each VM folder.
    pub vms: Vec<LocalVm>,
    /// Our domains that have no folder.
    pub orphan_domains: Vec<String>,
    /// Our runners on GitHub that have no folder and are offline.
    pub orphan_runners: Vec<OrphanRunner>,
    /// By name. A pool without an entry has no image and starts no VMs.
    pub pools: BTreeMap<String, PoolStatus>,
    /// A public repo that isn't allowed can reach the runners (7.10).
    pub public_repo_block: bool,
    /// The service has only just started, or couldn't look for a while. What
    /// seems overdue may only look like that, so nothing is killed.
    pub settling: bool,
}

#[derive(Debug, Clone)]
pub struct LocalVm {
    pub record: VmRecord,
    pub has_domain: bool,
    pub runner: RunnerState,
    /// When this process last saw its runner online.
    pub last_online: Option<DateTime<Utc>>,
    /// This process has seen the domain running.
    pub seen_running: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerState {
    /// Not on GitHub. That's also how it looks after its job.
    Missing,
    Offline,
    Idle,
    Busy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanRunner {
    pub id: u64,
    pub name: String,
}

#[derive(Debug, Clone, Default)]
pub struct PoolStatus {
    pub active: Option<ImageId>,
    /// The image to go back to, unless that one has failed too.
    pub fallback: Option<ImageId>,
    pub paused: bool,
    /// How many VMs of the active image in a row never came online.
    pub failures: u32,
    /// The crash loop has been dealt with already.
    pub crash_loop_handled: bool,
    /// Starting VMs failed. Try again after this.
    pub retry_spawn_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// The domain is gone: delete the runner and the folder. `failed` means
    /// that the runner never came online.
    Cleanup {
        vm: String,
        failed: bool,
    },
    DestroyOrphanDomain {
        name: String,
    },
    DeleteOrphanRunner(OrphanRunner),
    /// Destroy the VM whether or not it's running a job.
    Kill {
        vm: String,
        reason: KillReason,
    },
    /// Delete the runner. Only if GitHub does that, so there's no job on it,
    /// destroy the VM.
    Drain {
        vm: String,
        reason: DrainReason,
    },
    /// Too many VMs in a row never came online. Go back to the other image, if
    /// there is one.
    CrashLoop {
        pool: String,
        image: ImageId,
        fallback: Option<ImageId>,
    },
    Spawn {
        pool: String,
        image: ImageId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillReason {
    /// The runner never came online.
    RegisterTimeout,
    /// The runner was online, but hasn't been for a long time.
    RunnerLost,
    MaxLifetime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainReason {
    PublicRepo,
    PoolPaused,
    /// The pool isn't in the config any more.
    PoolGone,
    /// The pool has more VMs than it should.
    Excess,
    Outdated,
    Recycle,
}

pub fn plan(seen: &Observed, config: &Config, now: DateTime<Utc>) -> Vec<Action> {
    let mut actions = Vec::new();
    // Rule 1. Not a failure if GitHub has deleted the runner, because it does
    // that after a job, which may have been too short to be seen. Nor if this
    // process never saw the VM run: the host may have restarted.
    for vm in seen.vms.iter().filter(|vm| !vm.has_domain) {
        actions.push(Action::Cleanup {
            vm: vm.record.name.clone(),
            failed: vm.seen_running
                && vm.last_online.is_none()
                && vm.runner == RunnerState::Offline,
        });
    }
    // Rule 2
    for name in &seen.orphan_domains {
        actions.push(Action::DestroyOrphanDomain { name: name.clone() });
    }
    for runner in &seen.orphan_runners {
        actions.push(Action::DeleteOrphanRunner(runner.clone()));
    }
    // Rules 3 and 4
    let mut running: Vec<&LocalVm> = seen.vms.iter().filter(|vm| vm.has_domain).collect();
    if !seen.settling {
        running.retain(|vm| match kill_reason(vm, config, now) {
            Some(reason) => {
                actions.push(Action::Kill {
                    vm: vm.record.name.clone(),
                    reason,
                });
                false
            }
            None => true,
        });
    }

    for pool in &config.pools {
        let vms = running
            .iter()
            .filter(|vm| vm.record.pool == pool.name)
            .copied()
            .collect();
        plan_pool(seen, config, pool, vms, now, &mut actions);
    }
    let pools: HashSet<&str> = config.pools.iter().map(|p| p.name.as_str()).collect();
    for vm in running {
        if vm.runner == RunnerState::Idle && !pools.contains(vm.record.pool.as_str()) {
            actions.push(drain(vm, DrainReason::PoolGone));
        }
    }
    actions
}

fn kill_reason(vm: &LocalVm, config: &Config, now: DateTime<Utc>) -> Option<KillReason> {
    let online = matches!(vm.runner, RunnerState::Idle | RunnerState::Busy);
    let offline_since = vm.last_online.unwrap_or(vm.record.created_at);
    if !online && is_older(offline_since, config.vm.register_timeout, now) {
        return Some(match vm.last_online {
            None => KillReason::RegisterTimeout,
            Some(_) => KillReason::RunnerLost,
        });
    }
    is_older(vm.record.created_at, config.vm.max_lifetime, now).then_some(KillReason::MaxLifetime)
}

/// Rules 5 to 9, for the VMs of a pool that run and aren't killed.
fn plan_pool(
    seen: &Observed,
    config: &Config,
    pool: &PoolConfig,
    vms: Vec<&LocalVm>,
    now: DateTime<Utc>,
    actions: &mut Vec<Action>,
) {
    let status = seen.pools.get(&pool.name).cloned().unwrap_or_default();
    let size = pool.size as usize;
    let idle = || vms.iter().filter(|vm| vm.runner == RunnerState::Idle);

    // Rule 9, and `pool drain`: every idle VM goes, and none is started.
    let empty_it = if seen.public_repo_block {
        Some(DrainReason::PublicRepo)
    } else if status.paused {
        Some(DrainReason::PoolPaused)
    } else {
        None
    };
    if let Some(reason) = empty_it {
        actions.extend(idle().map(|vm| drain(vm, reason)));
        return;
    }

    // Rules 5 and 6. Together with the VMs that aren't there or aren't online
    // yet, at most `batch_size` VMs of the pool are out of service.
    let outdated = |vm: &LocalVm| status.active.is_some_and(|image| image != vm.record.image);
    let online = vms
        .iter()
        .filter(|vm| matches!(vm.runner, RunnerState::Idle | RunnerState::Busy))
        .count();
    let batch = (config.rollout.batch_size as usize + online).saturating_sub(size);
    let mut candidates: Vec<(DrainReason, &LocalVm)> = idle()
        .filter_map(|vm| {
            if outdated(vm) {
                Some((DrainReason::Outdated, *vm))
            } else if is_older(vm.record.created_at, config.vm.idle_recycle_after, now) {
                Some((DrainReason::Recycle, *vm))
            } else {
                None
            }
        })
        .collect();
    candidates.sort_by_key(|(reason, vm)| (*reason != DrainReason::Outdated, vm.record.created_at));
    candidates.truncate(batch);

    // The pool may have been made smaller. VMs that go anyway count first.
    let excess = vms.len().saturating_sub(size + candidates.len());
    let extra: Vec<_> = idle()
        .filter(|vm| {
            !candidates
                .iter()
                .any(|(_, other)| other.record.name == vm.record.name)
        })
        .take(excess)
        .map(|vm| (DrainReason::Excess, *vm))
        .collect();
    candidates.extend(extra);
    actions.extend(candidates.iter().map(|(reason, vm)| drain(vm, *reason)));

    let Some(image) = status.active else {
        return;
    };
    // Rule 8
    if status.failures >= config.vm.crashloop_threshold {
        if !status.crash_loop_handled {
            actions.push(Action::CrashLoop {
                pool: pool.name.clone(),
                image,
                fallback: status.fallback.filter(|_| config.rollout.auto_rollback),
            });
        }
        return;
    }
    // Rule 7. A drain can still fail because a job has just started, so its VM
    // is replaced in the next pass, once it's gone.
    if status.retry_spawn_at.is_some_and(|at| now < at) {
        return;
    }
    let missing = size.saturating_sub(vms.len());
    let spawn = missing.min(config.vm.spawn_concurrency as usize);
    actions.extend((0..spawn).map(|_| Action::Spawn {
        pool: pool.name.clone(),
        image,
    }));
}

fn drain(vm: &LocalVm, reason: DrainReason) -> Action {
    Action::Drain {
        vm: vm.record.name.clone(),
        reason,
    }
}

fn is_older(since: DateTime<Utc>, limit: Duration, now: DateTime<Utc>) -> bool {
    // A clock that was set back makes it negative, which isn't older.
    (now - since).to_std().is_ok_and(|age| age > limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "ubuntu24/20261122.1";
    const NEW: &str = "ubuntu24/20261129.29";

    fn now() -> DateTime<Utc> {
        "2026-12-29T12:00:00Z".parse().unwrap()
    }

    fn minutes_ago(minutes: i64) -> DateTime<Utc> {
        now() - chrono::Duration::minutes(minutes)
    }

    /// One pool, "a", with 4 VMs. The other values are the defaults: 10 minutes
    /// to register, 2 VMs at a time, 5 failures.
    fn config() -> Config {
        let mut config =
            Config::parse(include_str!("../../packaging/config.example.toml")).unwrap();
        config.pools[0].name = "a".into();
        config
    }

    /// A VM that runs the new image and started 5 minutes ago.
    fn vm(name: &str, runner: RunnerState) -> LocalVm {
        LocalVm {
            record: VmRecord {
                name: name.into(),
                pool: "a".into(),
                image: NEW.parse().unwrap(),
                runner_id: 1,
                created_at: minutes_ago(5),
            },
            has_domain: true,
            runner,
            last_online: matches!(runner, RunnerState::Idle | RunnerState::Busy).then(now),
            seen_running: true,
        }
    }

    impl LocalVm {
        fn image(mut self, image: &str) -> Self {
            self.record.image = image.parse().unwrap();
            self
        }
        fn age(mut self, minutes: i64) -> Self {
            self.record.created_at = minutes_ago(minutes);
            self
        }
        fn last_online(mut self, minutes: i64) -> Self {
            self.last_online = Some(minutes_ago(minutes));
            self
        }
        fn pool(mut self, pool: &str) -> Self {
            self.record.pool = pool.into();
            self
        }
        fn ended(mut self) -> Self {
            self.has_domain = false;
            self
        }
    }

    fn seen(vms: Vec<LocalVm>) -> Observed {
        Observed {
            vms,
            pools: BTreeMap::from([(
                "a".to_owned(),
                PoolStatus {
                    active: Some(NEW.parse().unwrap()),
                    fallback: Some(OLD.parse().unwrap()),
                    ..PoolStatus::default()
                },
            )]),
            ..Observed::default()
        }
    }

    /// The actions in a short form, such as "spawn a" or "drain x Outdated".
    fn planned(seen: &Observed, config: &Config) -> Vec<String> {
        plan(seen, config, now())
            .into_iter()
            .map(|action| match action {
                Action::Cleanup { vm, failed: false } => format!("cleanup {vm}"),
                Action::Cleanup { vm, failed: true } => format!("cleanup {vm} failed"),
                Action::DestroyOrphanDomain { name } => format!("destroy {name}"),
                Action::DeleteOrphanRunner(runner) => format!("delete runner {}", runner.id),
                Action::Kill { vm, reason } => format!("kill {vm} {reason:?}"),
                Action::Drain { vm, reason } => format!("drain {vm} {reason:?}"),
                Action::CrashLoop { fallback, .. } => match fallback {
                    Some(image) => format!("crash loop, back to {image}"),
                    None => "crash loop".into(),
                },
                Action::Spawn { pool, image } => {
                    assert_eq!(image.to_string(), NEW);
                    format!("spawn {pool}")
                }
            })
            .collect()
    }

    fn assert_plan(seen: &Observed, expected: &[&str]) {
        assert_eq!(planned(seen, &config()), expected);
    }

    fn idle(name: &str) -> LocalVm {
        vm(name, RunnerState::Idle)
    }
    fn busy(name: &str) -> LocalVm {
        vm(name, RunnerState::Busy)
    }
    fn starting(name: &str) -> LocalVm {
        vm(name, RunnerState::Offline)
    }
    fn full() -> Vec<LocalVm> {
        vec![idle("w"), idle("x"), busy("y"), busy("z")]
    }

    #[test]
    fn a_healthy_pool_needs_nothing() {
        assert_plan(&seen(full()), &[]);
    }

    #[test]
    fn rule_1_an_ended_vm_is_cleaned_up_and_replaced() {
        let mut vms = full();
        vms[3] = vm("z", RunnerState::Missing).ended().last_online(1);
        assert_plan(&seen(vms), &["cleanup z", "spawn a"]);
    }

    #[test]
    fn rule_1_a_vm_that_ended_before_it_came_online_has_failed() {
        let mut vms = full();
        vms[3] = starting("z").ended();
        assert_plan(&seen(vms.clone()), &["cleanup z failed", "spawn a"]);
        // GitHub deleted the runner, so it had a job.
        vms[3] = vm("z", RunnerState::Missing).ended();
        assert_plan(&seen(vms.clone()), &["cleanup z", "spawn a"]);
        // The host restarted, so nobody knows.
        vms[3] = starting("z").ended();
        vms[3].seen_running = false;
        assert_plan(&seen(vms), &["cleanup z", "spawn a"]);
    }

    #[test]
    fn rule_2_orphans_are_removed() {
        let mut seen = seen(full());
        seen.orphan_domains = vec!["d".into()];
        seen.orphan_runners = vec![OrphanRunner {
            id: 9,
            name: "r".into(),
        }];
        assert_plan(&seen, &["destroy d", "delete runner 9"]);
    }

    #[test]
    fn rule_3_a_runner_that_never_registers() {
        let mut vms = full();
        vms[0] = starting("w").age(10);
        assert_plan(&seen(vms.clone()), &[]);
        vms[0] = starting("w").age(11);
        let expected = ["kill w RegisterTimeout", "spawn a"];
        assert_plan(&seen(vms.clone()), &expected);
        vms[0] = vm("w", RunnerState::Missing).age(11);
        assert_plan(&seen(vms), &expected);
    }

    #[test]
    fn rule_3_a_runner_that_is_gone_for_too_long() {
        let mut vms = full();
        vms[0] = starting("w").age(300).last_online(9);
        assert_plan(&seen(vms.clone()), &[]);
        vms[0] = starting("w").age(300).last_online(11);
        assert_plan(&seen(vms.clone()), &["kill w RunnerLost", "spawn a"]);
        // It ran its job, but its VM doesn't end.
        vms[0] = vm("w", RunnerState::Missing).age(300).last_online(11);
        assert_plan(&seen(vms), &["kill w RunnerLost", "spawn a"]);
    }

    #[test]
    fn rule_4_max_lifetime_ends_busy_vms_too() {
        let mut vms = full();
        vms[3] = busy("z").age(72 * 60);
        assert_plan(&seen(vms.clone()), &[]);
        vms[3] = busy("z").age(72 * 60 + 1);
        assert_plan(&seen(vms), &["kill z MaxLifetime", "spawn a"]);
    }

    #[test]
    fn after_a_restart_nothing_is_killed() {
        let adopted = |mut vm: LocalVm| {
            vm.last_online = None;
            vm
        };
        let mut seen = seen(vec![
            adopted(idle("w").age(300)),
            adopted(busy("x").age(5000)),
            adopted(starting("y").age(300)),
            adopted(vm("z", RunnerState::Missing).age(300)),
        ]);
        seen.settling = true;
        assert_plan(&seen, &[]);
        seen.settling = false;
        assert_plan(
            &seen,
            &[
                "kill x MaxLifetime",
                "kill y RegisterTimeout",
                "kill z RegisterTimeout",
                "spawn a",
                "spawn a",
            ],
        );
    }

    #[test]
    fn rule_5_outdated_vms_go_in_batches_and_only_when_idle() {
        let outdated = |vm: LocalVm| vm.image(OLD);
        let vms = vec![
            outdated(idle("v").age(1)),
            outdated(idle("w").age(3)),
            outdated(idle("x").age(2)),
            outdated(busy("y")),
        ];
        assert_plan(&seen(vms), &["drain w Outdated", "drain x Outdated"]);
    }

    #[test]
    fn rule_5_waits_until_the_replacements_are_online() {
        let old = |name| idle(name).image(OLD);
        // Two replacements are starting: the whole batch is out of service.
        let vms = vec![old("w"), old("x"), starting("y"), starting("z")];
        assert_plan(&seen(vms), &[]);
        let vms = vec![old("w"), old("x"), idle("y"), starting("z")];
        assert_plan(&seen(vms), &["drain w Outdated"]);
        // Two have just been drained and aren't replaced yet.
        let vms = vec![old("w"), old("x")];
        assert_plan(&seen(vms), &["spawn a", "spawn a"]);
    }

    #[test]
    fn rule_5_needs_an_active_image() {
        let mut seen = seen(vec![idle("w").image(OLD)]);
        seen.pools.get_mut("a").unwrap().active = None;
        assert_plan(&seen, &[]);
    }

    #[test]
    fn rule_6_old_idle_vms_are_recycled_after_outdated_ones() {
        let day = 24 * 60;
        let vms = vec![
            idle("w").age(day + 5),
            idle("x").age(day + 9),
            idle("y").age(10).image(OLD),
            busy("z").age(day + 1),
        ];
        assert_plan(&seen(vms), &["drain y Outdated", "drain x Recycle"]);
    }

    #[test]
    fn rule_7_fills_the_pool_a_few_at_a_time() {
        assert_plan(&seen(vec![]), &["spawn a", "spawn a"]);
        assert_plan(
            &seen(vec![starting("w"), starting("x"), busy("y")]),
            &["spawn a"],
        );
        let vms = vec![starting("v"), starting("w"), starting("x"), starting("y")];
        assert_plan(&seen(vms), &[]);
    }

    #[test]
    fn rule_7_an_empty_pool_with_no_image_stays_empty() {
        assert_plan(&Observed::default(), &[]);
    }

    #[test]
    fn rule_7_waits_after_a_failed_start() {
        let mut seen = seen(vec![]);
        seen.pools.get_mut("a").unwrap().retry_spawn_at =
            Some(now() + chrono::Duration::seconds(1));
        assert_plan(&seen, &[]);
        seen.pools.get_mut("a").unwrap().retry_spawn_at = Some(now());
        assert_plan(&seen, &["spawn a", "spawn a"]);
    }

    #[test]
    fn rule_8_a_crash_loop_opens_the_breaker_once() {
        let mut seen = seen(vec![]);
        seen.pools.get_mut("a").unwrap().failures = 4;
        assert_plan(&seen, &["spawn a", "spawn a"]);
        seen.pools.get_mut("a").unwrap().failures = 5;
        let back = format!("crash loop, back to {OLD}");
        assert_plan(&seen, &[&back]);

        let mut config = config();
        config.rollout.auto_rollback = false;
        assert_eq!(planned(&seen, &config), ["crash loop"]);
        seen.pools.get_mut("a").unwrap().fallback = None;
        assert_plan(&seen, &["crash loop"]);

        seen.pools.get_mut("a").unwrap().crash_loop_handled = true;
        assert_plan(&seen, &[]);
    }

    #[test]
    fn rule_9_a_public_repo_empties_the_pools_without_a_limit() {
        let mut seen = seen(vec![idle("w"), idle("x"), idle("y"), busy("z")]);
        seen.public_repo_block = true;
        assert_plan(
            &seen,
            &[
                "drain w PublicRepo",
                "drain x PublicRepo",
                "drain y PublicRepo",
            ],
        );
        seen.vms.clear();
        assert_plan(&seen, &[]);
    }

    #[test]
    fn a_paused_pool_empties_itself() {
        let mut seen = seen(vec![idle("w"), idle("x"), starting("y"), busy("z")]);
        seen.pools.get_mut("a").unwrap().paused = true;
        // Also right after a restart: an idle runner is safe to delete.
        seen.settling = true;
        assert_plan(&seen, &["drain w PoolPaused", "drain x PoolPaused"]);
    }

    #[test]
    fn a_smaller_pool_loses_idle_vms() {
        let vms = ["u", "v", "w", "x", "y"].map(idle).to_vec();
        assert_plan(&seen(vms), &["drain u Excess"]);
        // The outdated one goes anyway.
        let mut vms = ["u", "v", "w", "x"].map(idle).to_vec();
        vms.push(idle("y").image(OLD));
        assert_plan(&seen(vms), &["drain y Outdated"]);
    }

    #[test]
    fn a_pool_that_left_the_config_empties_itself() {
        let mut vms = full();
        vms.push(idle("s").pool("gone"));
        vms.push(busy("t").pool("gone"));
        vms.push(starting("u").pool("gone").age(11));
        assert_plan(&seen(vms), &["kill u RegisterTimeout", "drain s PoolGone"]);
    }

    #[test]
    fn pools_are_planned_one_by_one() {
        let mut config = config();
        let mut b = config.pools[0].clone();
        b.name = "b".into();
        b.size = 1;
        config.pools.push(b);
        let mut seen = seen(full());
        let status = seen.pools["a"].clone();
        seen.pools.insert("b".into(), status);
        assert_eq!(planned(&seen, &config), ["spawn b"]);
    }

    #[test]
    fn a_clock_set_back_kills_nothing() {
        let mut vms = full();
        vms[0] = starting("w").age(-60);
        assert_plan(&seen(vms), &[]);
    }
}
