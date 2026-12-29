//! The reconcile loop against a fake GitHub and a fake hypervisor, with a clock
//! that the tests set.

mod updates;

use tokio::sync::mpsc::UnboundedReceiver;

use super::plan::RunnerState;
use super::*;
use crate::config::Profile;
use crate::github::fake::FakeGithub;
use crate::hypervisor::Hypervisor;
use crate::hypervisor::fake::FakeHypervisor;
use crate::images::{Catalog, ImageMeta};

const OLD: &str = "ubuntu24/20261122.1";
const NEW: &str = "ubuntu24/20261129.29";

struct Setup {
    github: FakeGithub,
    hypervisor: Arc<FakeHypervisor>,
    executor: Arc<Executor>,
    state: Arc<StateStore>,
    config: Arc<Config>,
    guard: watch::Sender<guard::Checked>,
    notifier: Notifier,
    events: UnboundedReceiver<Event>,
    reconciler: Reconciler,
    now: DateTime<Utc>,
    dir: tempfile::TempDir,
}

fn image(s: &str) -> ImageId {
    s.parse().unwrap()
}

impl Setup {
    /// A pool "ubuntu24" with `size` VMs, and two images, of which `NEW` is
    /// active.
    async fn new(size: u32) -> Self {
        Self::with(size, |_| {}).await
    }

    async fn with(size: u32, change: impl FnOnce(&mut Config)) -> Self {
        let mut config =
            Config::parse(include_str!("../../packaging/config.example.toml")).unwrap();
        config.pools[0].size = size;
        change(&mut config);
        let config = Arc::new(config);
        let dir = tempfile::tempdir().unwrap();
        let github = FakeGithub::start().await;
        let hypervisor = Arc::new(FakeHypervisor::default());
        let executor = Executor::for_tests(&github.url(), hypervisor.clone(), dir.path());
        let executor = Arc::new(executor);
        for id in [OLD, NEW].map(image) {
            add_image(&executor.catalog, dir.path(), &id);
        }
        let state = Arc::new(StateStore::load(dir.path()).unwrap());
        state
            .update_pool("ubuntu24", |pool| {
                pool.activate(image(OLD));
                pool.activate(image(NEW));
            })
            .unwrap();
        let (guard, _) = watch::channel(guard::Checked {
            at: Utc::now(),
            blocked_by: Vec::new(),
        });
        let (notifier, events) = Notifier::for_tests();
        let reconciler = reconciler(&config, &executor, &state, &guard, notifier.clone());
        Self {
            github,
            hypervisor,
            executor,
            state,
            config,
            guard,
            notifier,
            events,
            reconciler,
            // `VmRecord::created_at` is the real time.
            now: Utc::now(),
            dir,
        }
    }

    /// The daemon is killed and starts again.
    fn restart(&mut self) {
        self.state = Arc::new(StateStore::load(self.dir.path()).unwrap());
        self.reconciler = reconciler(
            &self.config,
            &self.executor,
            &self.state,
            &self.guard,
            self.notifier.clone(),
        );
    }

    /// One pass, some seconds after the last one.
    async fn pass(&mut self, seconds: i64) -> bool {
        self.now += chrono::Duration::seconds(seconds);
        self.reconciler.pass(self.now).await.unwrap()
    }

    /// Passes for this many minutes.
    async fn minutes(&mut self, minutes: i64) {
        for _ in 0..minutes * 2 {
            self.pass(30).await;
        }
    }

    fn vms(&self) -> Vec<String> {
        let records = self.executor.vms.list().unwrap();
        records.into_iter().map(|record| record.name).collect()
    }

    fn all_online(&self) {
        for name in self.github.names() {
            self.github.set_online(&name);
        }
    }

    async fn filled(size: u32) -> Self {
        let mut setup = Self::new(size).await;
        setup.fill().await;
        setup
    }

    async fn fill(&mut self) {
        while self.vms().len() < self.config.pools[0].size as usize {
            self.pass(10).await;
        }
        self.all_online();
        self.pass(10).await;
    }

    fn sent(&mut self) -> Vec<&'static str> {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .map(|event| event.event)
            .collect()
    }
}

fn reconciler(
    config: &Arc<Config>,
    executor: &Arc<Executor>,
    state: &Arc<StateStore>,
    guard: &watch::Sender<guard::Checked>,
    notifier: Notifier,
) -> Reconciler {
    let (_, wake) = mpsc::channel(1);
    let (view, _) = watch::channel(View::default());
    Reconciler::new(
        config.clone(),
        executor.clone(),
        state.clone(),
        notifier,
        guard.subscribe(),
        wake,
        view,
        CancellationToken::new(),
    )
}

fn add_image(catalog: &Catalog, dir: &std::path::Path, id: &ImageId) {
    let staged = dir.join("staged");
    std::fs::create_dir(&staged).unwrap();
    let meta = ImageMeta {
        tag: id.version.to_string(),
        profile: Profile::Full,
        status: Status::Active,
        built_at: Utc::now(),
        build_seconds: 1,
        upstream_commit: "c".into(),
        runner_version: "2".into(),
        base_image_url: "u".into(),
        base_image_sha256: "s".into(),
        packer_version: "1".into(),
        sha256: "s".into(),
        disk_bytes: 1,
    };
    catalog.insert(&staged, id, &meta).unwrap();
}

#[tokio::test]
async fn a_pool_fills_up_and_replaces_each_vm_after_its_job() {
    let mut setup = Setup::new(3).await;
    setup.pass(10).await;
    assert_eq!(setup.vms().len(), 2, "two at a time");
    setup.pass(10).await;
    setup.pass(10).await;
    let before = setup.vms();
    assert_eq!(before.len(), 3);

    setup.github.start_job(&before[0]);
    setup.pass(10).await;
    setup.github.finish_job(&before[0]);
    setup.hypervisor.power_off(&before[0]);
    setup.pass(10).await;
    let after = setup.vms();
    assert_eq!(after.len(), 3);
    assert!(!after.contains(&before[0]));
    let mut runners = setup.github.names();
    runners.sort();
    assert_eq!(runners, after);
    assert!(setup.sent().is_empty());
}

#[tokio::test]
async fn a_restart_adopts_every_vm() {
    let mut setup = Setup::filled(3).await;
    let before = setup.vms();
    setup.github.start_job(&before[1]);
    setup.now += chrono::Duration::hours(1);
    setup.restart();
    setup.minutes(15).await;
    assert_eq!(setup.vms(), before);
    let view = setup.reconciler.view.borrow();
    let states: Vec<_> = view.seen.vms.iter().map(|vm| vm.runner).collect();
    assert_eq!(
        states,
        [RunnerState::Idle, RunnerState::Busy, RunnerState::Idle]
    );
}

#[tokio::test]
async fn after_a_host_restart_all_vms_are_replaced_and_none_counts_as_failed() {
    // More VMs than the threshold of the breaker.
    let mut setup = Setup::new(6).await;
    for _ in 0..3 {
        setup.pass(1).await;
    }
    let before = setup.vms();
    assert_eq!(before.len(), 6);
    for vm in &before {
        setup.hypervisor.power_off(vm);
    }
    setup.restart();
    for _ in 0..3 {
        setup.pass(10).await;
    }
    let after = setup.vms();
    assert_eq!(after.len(), 6);
    assert!(before.iter().all(|vm| !after.contains(vm)));
    assert!(setup.sent().is_empty());
}

#[tokio::test]
async fn an_outage_of_github_kills_nothing() {
    let mut setup = Setup::filled(2).await;
    let before = setup.vms();
    setup.github.set_down(true);
    assert!(setup.reconciler.pass(setup.now).await.is_err());
    setup.now += chrono::Duration::minutes(30);
    setup.github.set_down(false);
    // The runners connect again a little later.
    for name in &before {
        setup.github.finish_job(name);
    }
    setup.minutes(9).await;
    assert_eq!(setup.vms(), before);
    setup.minutes(2).await;
    assert!(setup.vms().iter().all(|vm| !before.contains(vm)));
}

#[tokio::test]
async fn a_drained_pool_keeps_only_busy_vms_and_fills_up_again() {
    let mut setup = Setup::filled(3).await;
    let busy = setup.vms()[0].clone();
    setup.github.start_job(&busy);
    let pause = |setup: &Setup, paused| {
        let change = |pool: &mut crate::state::PoolState| pool.paused = paused;
        setup.state.update_pool("ubuntu24", change).unwrap();
    };
    pause(&setup, true);
    assert!(setup.pass(10).await, "the next pass follows at once");
    assert_eq!(setup.vms().as_slice(), std::slice::from_ref(&busy));
    setup.github.finish_job(&busy);
    setup.hypervisor.power_off(&busy);
    setup.restart();
    setup.pass(10).await;
    setup.pass(10).await;
    assert!(setup.vms().is_empty(), "the pause survives a restart");
    pause(&setup, false);
    setup.pass(10).await;
    assert_eq!(setup.vms().len(), 2);
}

#[tokio::test]
async fn a_new_image_replaces_the_vms_but_no_running_job() {
    let mut setup = Setup::filled(4).await;
    let busy = setup.vms()[0].clone();
    setup.github.start_job(&busy);
    let activate = |pool: &mut crate::state::PoolState| pool.activate(image(OLD));
    setup.state.update_pool("ubuntu24", activate).unwrap();
    let mut fewest = 4;
    for _ in 0..8 {
        setup.pass(10).await;
        fewest = fewest.min(setup.vms().len());
        setup.pass(10).await;
        setup.all_online();
    }
    assert_eq!(fewest, 2, "at most two are out of service");
    let records = setup.executor.vms.list().unwrap();
    let outdated: Vec<_> = records
        .iter()
        .filter(|record| record.image == image(NEW))
        .map(|record| record.name.as_str())
        .collect();
    assert_eq!((records.len(), outdated), (4, vec![busy.as_str()]));
}

#[tokio::test]
async fn an_image_that_never_registers_is_rolled_back() {
    let mut setup = Setup::new(2).await;
    // Three rounds of two VMs, each given up after 10 minutes.
    setup.minutes(35).await;
    let pool = setup.state.pool("ubuntu24");
    assert_eq!(pool.active, Some(image(OLD)));
    let meta = setup.executor.catalog.get(&image(NEW)).unwrap().unwrap();
    assert_eq!(meta.status, Status::Failed);
    assert_eq!(setup.sent(), ["rollback"]);
    let timeouts = VmFailure::RegisterTimeout;
    let counters = &setup.executor.counters;
    assert_eq!(counters.vm_failures("ubuntu24", timeouts), 6);

    // The old image fails too. There's nothing left to go back to.
    setup.minutes(60).await;
    assert_eq!(setup.state.pool("ubuntu24").active, Some(image(OLD)));
    assert_eq!(setup.sent(), ["crash_loop"]);
    assert!(setup.vms().is_empty());

    setup
        .reconciler
        .handle(Wake::ResetPool("ubuntu24".to_owned()));
    setup.pass(10).await;
    assert_eq!(setup.vms().len(), 2);
}

#[tokio::test]
async fn vms_that_end_at_once_count_as_failed_and_leave_their_console() {
    let mut setup = Setup::new(1).await;
    setup
        .state
        .update_pool("ubuntu24", |pool| pool.previous = None)
        .unwrap();
    for _ in 0..9 {
        setup.pass(10).await;
        if let [vm] = setup.vms().as_slice() {
            let console = setup.executor.vms.folder(vm).console();
            std::fs::write(console, "KVMR: no-jitconfig").unwrap();
            setup.hypervisor.power_off(vm);
        }
    }
    assert_eq!(setup.sent(), ["crash_loop"]);
    let kept = std::fs::read_dir(&setup.executor.failed_vms).unwrap();
    assert_eq!(kept.count(), 5);
    let counters = &setup.executor.counters;
    assert_eq!(counters.vm_failures("ubuntu24", VmFailure::EndedEarly), 5);
    assert_eq!(counters.boots("ubuntu24"), 0);
    assert!(setup.github.names().is_empty());
}

#[tokio::test]
async fn one_vm_that_comes_online_ends_the_count() {
    let mut setup = Setup::new(1).await;
    for _ in 0..4 {
        setup.pass(10).await;
        setup.hypervisor.power_off(&setup.vms()[0]);
    }
    setup.pass(10).await;
    setup.all_online();
    setup.pass(10).await;
    setup.github.finish_job(&setup.vms()[0]);
    for _ in 0..4 {
        setup.hypervisor.power_off(&setup.vms()[0]);
        setup.pass(10).await;
    }
    assert!(setup.sent().is_empty());
}

#[tokio::test]
async fn orphans_are_removed_but_other_hosts_and_debug_vms_are_not() {
    let mut setup = Setup::filled(1).await;
    for name in ["kvmr-bm01-old-1", "kvmr-bm012-x-1", "debug-bm01-1"] {
        setup.hypervisor.add_domain(name);
        setup.github.add_offline_runner(name);
    }
    setup.pass(10).await;
    let left = setup.hypervisor.list_domains("").await.unwrap();
    let left: Vec<_> = left.into_iter().map(|domain| domain.name).collect();
    let expected = ["debug-bm01-1", &setup.vms()[0], "kvmr-bm012-x-1"];
    assert_eq!(left, expected);
    let mut runners = setup.github.names();
    runners.sort();
    assert_eq!(runners, expected);
}

#[tokio::test]
async fn a_public_repo_empties_the_pool_until_it_is_gone() {
    let mut setup = Setup::filled(2).await;
    let block = |setup: &Setup, repos: &[&str]| {
        setup.guard.send_replace(guard::Checked {
            at: Utc::now(),
            blocked_by: repos.iter().map(|s| s.to_string()).collect(),
        });
    };
    block(&setup, &["my-org/website"]);
    setup.pass(10).await;
    setup.pass(10).await;
    assert!(setup.vms().is_empty() && setup.github.names().is_empty());
    block(&setup, &[]);
    setup.pass(10).await;
    assert_eq!(setup.vms().len(), 2);
}

#[tokio::test]
async fn failed_starts_are_tried_less_and_less_often() {
    let mut setup = Setup::new(2).await;
    setup.hypervisor.fail_creates(Some("no space left"));
    let mut tries = 0;
    for _ in 0..60 {
        let before = setup.github.last_id();
        setup.pass(10).await;
        tries += setup.github.last_id() - before;
    }
    assert!((3..=8).contains(&tries), "{tries} tries in 10 minutes");
    let counters = &setup.executor.counters;
    assert_eq!(counters.vm_failures("ubuntu24", VmFailure::Start), tries);
    assert!(setup.vms().is_empty() && setup.github.names().is_empty());
    setup.hypervisor.fail_creates(None);
    setup.minutes(6).await;
    assert_eq!(setup.vms().len(), 2);
}

#[tokio::test]
async fn the_loop_wakes_up_and_stops() {
    let setup = Setup::new(2).await;
    let (wake, receiver) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let mut reconciler = setup.reconciler;
    reconciler.wake = receiver;
    reconciler.cancel = cancel.clone();
    let mut view = reconciler.view.subscribe();
    let task = tokio::spawn(reconciler.run());
    view.wait_for(|view| view.at.is_some()).await.unwrap();
    let first = view.borrow().at;
    // Much sooner than the usual interval.
    wake.send(Wake::Now).await.unwrap();
    let next = view.wait_for(|view| view.at != first);
    tokio::time::timeout(Duration::from_secs(5), next)
        .await
        .unwrap()
        .unwrap();
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(setup.executor.vms.list().unwrap().len(), 2);
}
