//! Updates from a new upstream release to the last replaced VM, with the
//! reconcile loop, a fake GitHub, a fake hypervisor and a fake build.

use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;

use super::*;
use crate::builder::{self, BuildImage};
use crate::config::CanaryWorkflow;
use crate::pool::rollout::{Progress, Rollout};
use crate::scheduler::{BuildRequest, Request, Scheduler};

const LATEST: &str = "ubuntu24/20261206.31";
const CANARY: &str = "canary-bm01-";
/// For tests that wait for it to pass.
const SHORT: Duration = Duration::from_millis(300);

/// Puts an empty image into the catalog, unless it's told to do something else.
struct FakeBuild {
    catalog: Catalog,
    dir: PathBuf,
    started: Mutex<Vec<String>>,
    how: Mutex<How>,
}

#[derive(Clone, Copy, PartialEq)]
enum How {
    Works,
    Fails,
    /// Until it's cancelled.
    TakesForever,
    IsBusy,
}

#[async_trait]
impl BuildImage for FakeBuild {
    async fn build(&self, id: &ImageId, cancel: &CancellationToken) -> Result<PathBuf> {
        self.started.lock().unwrap().push(id.to_string());
        let how = *self.how.lock().unwrap();
        match how {
            How::Works => {
                add_image(&self.catalog, &self.dir, id);
                self.catalog.mark(id, Status::Built)?;
                Ok(self.catalog.dir(id))
            }
            How::Fails => anyhow::bail!("no space left"),
            How::TakesForever => {
                cancel.cancelled().await;
                anyhow::bail!("the build was cancelled")
            }
            How::IsBusy => Err(builder::Busy.into()),
        }
    }
}

struct Updates {
    setup: Setup,
    scheduler: Scheduler,
    requests: mpsc::Sender<Request>,
    build: Arc<FakeBuild>,
}

impl Updates {
    /// A pool of two VMs on `NEW`, while upstream has released `LATEST`.
    async fn new() -> Self {
        Self::with(|_| {}).await
    }

    async fn with(change: impl FnOnce(&mut Config)) -> Self {
        let mut setup = Setup::with(2, change).await;
        setup.fill().await;
        for tag in [OLD, NEW, LATEST] {
            setup.github.release(tag);
        }
        // Other lines are none of this host's business.
        setup.github.release("ubuntu26/20261214.36");
        setup.github.come_online_at_once(CANARY);

        let build = Arc::new(FakeBuild {
            catalog: Catalog::new(setup.dir.path()),
            dir: setup.dir.path().to_owned(),
            started: Mutex::default(),
            how: Mutex::new(How::Works),
        });
        let (requests, receiver) = mpsc::channel(1);
        let rollout = Rollout {
            config: setup.config.clone(),
            executor: setup.executor.clone(),
            state: setup.state.clone(),
            builder: build.clone(),
            notifier: setup.notifier.clone(),
            guard: setup.guard.subscribe(),
            wake: mpsc::channel(1).0,
            progress: watch::channel(Progress::default()).0,
            cancel: CancellationToken::new(),
            poll: Duration::from_millis(5),
        };
        Self {
            scheduler: Scheduler::new(rollout, receiver).unwrap(),
            setup,
            requests,
            build,
        }
    }

    async fn check(&mut self) {
        self.scheduler.check(None, Utc::now()).await;
    }

    /// What `kvm-runners update --now` does.
    async fn check_now(&mut self) -> Result<Vec<String>, String> {
        let (answer, answered) = tokio::sync::oneshot::channel();
        self.scheduler.check(Some(answer), Utc::now()).await;
        answered.await.unwrap()
    }

    fn builds_will(&self, how: How) {
        *self.build.how.lock().unwrap() = how;
    }

    fn builds(&self) -> usize {
        self.build.started.lock().unwrap().len()
    }

    fn status(&self, id: &str) -> Option<Status> {
        let catalog = &self.setup.executor.catalog;
        catalog.get(&image(id)).unwrap().map(|meta| meta.status)
    }

    fn active(&self) -> Option<ImageId> {
        self.setup.state.pool("ubuntu24").active
    }

    /// The time of the last try moves into the past.
    fn days_pass(&self, days: i64) {
        let change = |state: &mut crate::state::State| {
            for failure in &mut state.failures {
                failure.last_try -= chrono::Duration::days(days);
            }
            Ok(())
        };
        self.setup.state.update(change).unwrap();
    }

    async fn canaries_left(&self) -> usize {
        let domains = self.setup.hypervisor.list_domains(CANARY).await.unwrap();
        let named = |names: Vec<String>| names.iter().filter(|n| n.starts_with(CANARY)).count();
        domains.len() + named(self.setup.vms()) + named(self.setup.github.names())
    }

    async fn tidy(&self) {
        self.scheduler.rollout.tidy().await.unwrap();
    }

    fn image_of_vms(&self) -> Vec<String> {
        let records = self.setup.executor.vms.list().unwrap();
        records.iter().map(|r| r.image.to_string()).collect()
    }
}

async fn until(condition: impl Fn() -> bool) {
    while !condition() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test]
async fn a_new_release_reaches_every_vm_but_no_running_job() {
    let mut updates = Updates::new().await;
    let busy = updates.setup.vms()[0].clone();
    updates.setup.github.start_job(&busy);
    updates.check().await;
    assert_eq!(*updates.build.started.lock().unwrap(), [LATEST]);
    assert_eq!(updates.setup.sent(), ["promoted"]);
    assert_eq!(updates.active(), Some(image(LATEST)));
    assert_eq!(updates.status(LATEST), Some(Status::Active));
    assert_eq!(updates.canaries_left().await, 0);
    let state = updates.setup.state.get();
    assert!(state.last_check.is_some() && state.failures.is_empty());

    for _ in 0..5 {
        updates.setup.pass(10).await;
        updates.setup.all_online();
        updates.tidy().await;
    }
    assert!(updates.setup.vms().contains(&busy));
    let mut images = updates.image_of_vms();
    images.sort();
    assert_eq!(images, [NEW, LATEST]);
    assert_eq!(
        updates.status(NEW),
        Some(Status::Active),
        "its VM has a job"
    );
    assert_eq!(updates.status(OLD), None, "keep_images is 2");

    updates.setup.github.finish_job(&busy);
    updates.setup.hypervisor.power_off(&busy);
    updates.setup.pass(10).await;
    updates.setup.pass(10).await;
    updates.tidy().await;
    assert_eq!(updates.image_of_vms(), [LATEST, LATEST]);
    assert_eq!(updates.status(NEW), Some(Status::Retired));

    updates.check().await;
    assert_eq!(updates.builds(), 1);
    assert!(updates.setup.sent().is_empty());
}

#[tokio::test]
async fn without_auto_promote_an_image_waits_for_approval() {
    let mut updates = Updates::with(|config| config.rollout.auto_promote = false).await;
    let before = updates.setup.vms();
    updates.check().await;
    assert_eq!(updates.setup.sent(), ["awaiting_approval"]);
    assert_eq!(updates.status(LATEST), Some(Status::Ready));
    for _ in 0..5 {
        updates.setup.pass(10).await;
        updates.tidy().await;
    }
    assert_eq!(updates.setup.vms(), before);
    assert_eq!(updates.status(LATEST), Some(Status::Ready), "it's kept");

    // The next check only reminds people.
    updates.check().await;
    assert_eq!(updates.builds(), 1);
    assert_eq!(updates.setup.sent(), ["awaiting_approval"]);

    // A newer one takes its place.
    let newer = "ubuntu24/20261213.2";
    updates.setup.github.release(newer);
    updates.check().await;
    assert_eq!(updates.status(LATEST), Some(Status::Retired));
    assert_eq!(updates.status(newer), Some(Status::Ready));
    assert_eq!(updates.setup.sent(), ["awaiting_approval"]);
    assert_eq!(updates.active(), Some(image(NEW)));

    // What `image activate` does.
    let approve = |pool: &mut crate::state::PoolState| pool.activate(image(newer));
    updates
        .setup
        .state
        .update_pool("ubuntu24", approve)
        .unwrap();
    for _ in 0..5 {
        updates.setup.pass(10).await;
        updates.setup.all_online();
    }
    updates.tidy().await;
    assert_eq!(updates.image_of_vms(), [newer, newer]);
    assert_eq!(updates.status(newer), Some(Status::Active));
    updates.check().await;
    assert!(updates.setup.sent().is_empty());
}

#[tokio::test]
async fn an_image_that_does_not_start_never_reaches_the_pool() {
    let mut updates = Updates::new().await;
    updates.setup.hypervisor.break_guests();
    for try_number in 1..=3 {
        assert_eq!(updates.active(), Some(image(NEW)));
        updates.check().await;
        assert_eq!(updates.setup.sent(), ["canary_failed"]);
        let failures = updates.setup.state.get().failures;
        assert_eq!(failures[0].tries, try_number);
        // Too early for the next try.
        updates.check().await;
        assert!(updates.setup.sent().is_empty());
        updates.days_pass(1);
    }
    assert_eq!(updates.builds(), 1, "only the test is repeated");
    assert_eq!(updates.status(LATEST), Some(Status::Failed));
    assert_eq!(updates.canaries_left().await, 0);
    let answer = updates.check_now().await.unwrap();
    assert!(
        answer[0].contains("ubuntu24 20261206.31 --promote"),
        "{answer:?}"
    );
    assert!(updates.setup.sent().is_empty());
    assert_eq!(updates.active(), Some(image(NEW)));
}

#[tokio::test]
async fn a_runner_that_does_not_come_online_fails_the_test() {
    let mut updates = Updates::with(|config| config.rollout.canary_timeout = SHORT).await;
    updates.setup.github.come_online_at_once("nothing");
    updates.check().await;
    let event = updates.setup.events.try_recv().unwrap();
    assert!(event.message.contains("within 300ms"), "{}", event.message);
    let kept = std::fs::read_dir(&updates.setup.executor.failed_vms).unwrap();
    assert_eq!(kept.count(), 1);
    assert_eq!(updates.canaries_left().await, 0);
}

#[tokio::test]
async fn a_failed_build_is_tried_again_later_or_on_demand() {
    let mut updates = Updates::new().await;
    updates.builds_will(How::Fails);
    updates.check().await;
    updates.check().await;
    assert_eq!(updates.builds(), 1);
    let event = updates.setup.events.try_recv().unwrap();
    assert_eq!(event.event, "build_failed");
    assert!(event.message.contains("no space left"), "{}", event.message);
    assert!(updates.setup.sent().is_empty());

    updates.builds_will(How::Works);
    let answer = updates.check_now().await.unwrap();
    assert_eq!(answer.len(), 1, "one line: {answer:?}");
    assert_eq!(updates.setup.sent(), ["promoted"]);
    assert!(updates.setup.state.get().failures.is_empty());
}

#[tokio::test]
async fn the_canary_workflow_has_to_pass() {
    let with_workflow = |config: &mut Config, timeout| {
        config.rollout.canary_timeout = timeout;
        config.rollout.canary_workflow = Some(CanaryWorkflow {
            repo: "my-org/canary".into(),
            workflow: "canary.yml".into(),
            git_ref: "main".into(),
        });
    };
    let long = Duration::from_secs(60);
    for (conclusion, timeout, event, status) in [
        (Some("success"), long, "promoted", Status::Active),
        (Some("failure"), long, "canary_failed", Status::Built),
        // The runner is online in this time, or the test fails for no run.
        (None, 5 * SHORT, "canary_failed", Status::Built),
    ] {
        let mut updates = Updates::with(|config| with_workflow(config, timeout)).await;
        if let Some(conclusion) = conclusion {
            updates.setup.github.finish_runs(conclusion);
        }
        updates.check().await;
        assert_eq!(updates.setup.sent(), [event], "{conclusion:?}");
        assert_eq!(updates.status(LATEST), Some(status));
        let runs = updates.setup.github.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].workflow, "canary.yml");
        assert_eq!(runs[0].runner_label, "kvmr-canary-bm01");
        // Without that, its job would wait for a runner for a day.
        assert_eq!(runs[0].cancelled, conclusion.is_none());
    }
}

#[tokio::test]
async fn a_restart_during_a_build_costs_no_try() {
    let mut updates = Updates::new().await;
    updates.builds_will(How::TakesForever);
    let cancel = updates.scheduler.rollout.cancel.clone();
    let build = updates.build.clone();
    let stop = async {
        until(|| !build.started.lock().unwrap().is_empty()).await;
        cancel.cancel();
    };
    tokio::join!(updates.check(), stop);
    let state = updates.setup.state.get();
    assert_eq!(updates.builds(), 1);
    assert!(state.failures.is_empty() && state.last_check.is_none());
    assert!(updates.setup.sent().is_empty());
}

#[tokio::test]
async fn an_update_waits_while_something_is_in_the_way() {
    let mut updates = Updates::new().await;
    updates.builds_will(How::IsBusy);
    updates.check().await;
    updates.builds_will(How::Works);
    updates.setup.guard.send_replace(guard::Checked {
        at: Utc::now(),
        blocked_by: vec!["my-org/website".into()],
    });
    updates.check().await;
    assert_eq!(updates.status(LATEST), Some(Status::Built));
    let created = updates.setup.hypervisor.created();
    assert_eq!(created, 2, "only the VMs of the pool");
    let state = updates.setup.state.get();
    assert!(state.failures.is_empty() && state.last_check.is_none());
    assert!(updates.setup.sent().is_empty());
}

#[tokio::test]
async fn a_public_repo_ends_a_running_test() {
    let limit = Duration::from_secs(20);
    let mut updates = Updates::with(|config| config.rollout.canary_timeout = limit).await;
    updates.setup.github.come_online_at_once("nothing");
    let guard = updates.setup.guard.clone();
    let hypervisor = updates.setup.hypervisor.clone();
    let block = async {
        until(|| hypervisor.created() == 3).await;
        guard.send_replace(guard::Checked {
            at: Utc::now(),
            blocked_by: vec!["my-org/website".into()],
        });
    };
    tokio::join!(updates.check(), block);
    assert_eq!(updates.setup.hypervisor.created(), 3);
    assert_eq!(updates.canaries_left().await, 0);
    assert!(updates.setup.state.get().failures.is_empty());
}

#[tokio::test]
async fn an_image_that_was_rolled_back_is_not_built_again() {
    let mut updates = Updates::new().await;
    updates.check().await;
    assert_eq!(updates.setup.sent(), ["promoted"]);
    // Its VMs work in the test, but never in the pool.
    updates.setup.minutes(60).await;
    assert_eq!(updates.setup.sent(), ["rollback"]);
    assert_eq!(updates.active(), Some(image(NEW)));
    assert_eq!(updates.status(LATEST), Some(Status::Failed));
    assert_eq!(updates.status(NEW), Some(Status::Active));
    updates.check().await;

    // Even once its files are gone, because someone went further back.
    let activate = |pool: &mut crate::state::PoolState| pool.activate(image(OLD));
    updates
        .setup
        .state
        .update_pool("ubuntu24", activate)
        .unwrap();
    updates.tidy().await;
    assert_eq!(updates.status(LATEST), None);
    updates.check().await;
    updates.check_now().await.unwrap();
    assert_eq!(updates.builds(), 1);
    assert_eq!(updates.active(), Some(image(OLD)));
}

#[tokio::test]
async fn an_image_stays_as_long_as_a_vm_uses_it() {
    let mut updates = Updates::new().await;
    // One of `kvm-runners debug spawn`.
    let record = VmRecord {
        name: "debug-bm01-0a1b2c3d".into(),
        pool: "ubuntu24".into(),
        image: image(OLD),
        runner_id: 99,
        created_at: Utc::now(),
    };
    updates.setup.executor.vms.create(&record).unwrap();
    updates.check().await;
    assert_eq!(updates.setup.sent(), ["promoted"]);
    updates.tidy().await;
    assert_eq!(updates.status(OLD), Some(Status::Active));

    // One whose vm.json is lost.
    let lost = updates.setup.dir.path().join("vms/lost");
    std::fs::create_dir(&lost).unwrap();
    let base = updates.setup.executor.catalog.disk(&image(OLD));
    let mut create = std::process::Command::new("qemu-img");
    create.args(["create", "-q", "-u", "-f", "qcow2", "-F", "qcow2", "-b"]);
    create.arg(&base).arg(lost.join("overlay.qcow2")).arg("1M");
    crate::files::run(&mut create).unwrap();
    updates.setup.executor.vms.remove(&record.name).unwrap();
    updates.tidy().await;
    assert_eq!(updates.status(OLD), Some(Status::Retired));

    std::fs::remove_dir_all(lost).unwrap();
    updates.tidy().await;
    assert_eq!(updates.status(OLD), None);
}

#[tokio::test]
async fn a_failure_that_no_longer_matters_makes_no_check_due() {
    let mut updates = Updates::new().await;
    updates.setup.hypervisor.break_guests();
    updates.check().await;
    // Someone activates the image all the same. The time for the retry comes.
    let activate = |pool: &mut crate::state::PoolState| pool.activate(image(LATEST));
    updates
        .setup
        .state
        .update_pool("ubuntu24", activate)
        .unwrap();
    updates.days_pass(2);
    let soon = Utc::now() + chrono::Duration::minutes(1);
    assert!(updates.scheduler.due(Utc::now()).unwrap() <= soon);
    updates.check().await;
    assert!(updates.setup.state.get().failures.is_empty());
}

#[tokio::test]
async fn checks_never_follow_each_other_at_once() {
    let mut updates = Updates::with(|config| {
        config.upstream.check_schedule = "* * * * *".into();
    })
    .await;
    let started = Utc::now();
    updates.scheduler.check(None, started).await;
    let due = updates.scheduler.due(Utc::now()).unwrap();
    assert!(due >= started + chrono::Duration::minutes(1));
}

#[tokio::test]
async fn a_pool_without_an_image_gets_the_newest_tested_one() {
    let mut updates = Updates::new().await;
    let forget = |pool: &mut crate::state::PoolState| *pool = Default::default();
    updates.setup.state.update_pool("ubuntu24", forget).unwrap();
    assert!(updates.scheduler.rollout.a_pool_has_no_image().unwrap());
    updates.builds_will(How::Fails);
    updates.check().await;
    assert_eq!(updates.active(), Some(image(NEW)));
    assert!(!updates.scheduler.rollout.a_pool_has_no_image().unwrap());
}

#[tokio::test]
async fn leftovers_of_an_interrupted_test_are_removed() {
    let updates = Updates::new().await;
    let name = format!("{CANARY}0a1b2c3d");
    updates.setup.hypervisor.add_domain(&name);
    updates.setup.github.add_offline_runner(&name);
    let record = VmRecord {
        name: name.clone(),
        pool: "ubuntu24".into(),
        image: image(NEW),
        runner_id: 99,
        created_at: Utc::now(),
    };
    updates.setup.executor.vms.create(&record).unwrap();
    assert_eq!(updates.canaries_left().await, 3);
    updates.scheduler.rollout.remove_canaries().await.unwrap();
    assert_eq!(updates.canaries_left().await, 0);
    assert_eq!(updates.setup.vms().len(), 2);
}

#[tokio::test]
async fn people_hear_once_that_the_check_does_not_work() {
    let mut updates = Updates::new().await;
    updates.setup.github.set_down(true);
    assert!(updates.check_now().await.is_err());
    for _ in 0..6 {
        updates.check().await;
    }
    assert_eq!(updates.setup.sent(), ["missed_check"]);
    updates.setup.github.set_down(false);
    updates.check().await;
    assert_eq!(updates.setup.sent(), ["promoted"]);
}

#[tokio::test]
async fn a_build_on_demand_goes_live_only_if_asked_to() {
    let updates = Updates::with(|config| config.rollout.auto_promote = false).await;
    let requests = updates.requests.clone();
    let cancel = updates.scheduler.rollout.cancel.clone();
    let mut progress = updates.scheduler.rollout.progress.subscribe();
    // Nothing is due for a while.
    let checked = |state: &mut crate::state::State| {
        state.last_check = Some(Utc::now());
        Ok(())
    };
    updates.setup.state.update(checked).unwrap();
    let running = tokio::spawn(updates.scheduler.run());

    let mut build = async |promote| {
        let (answer, answered) = tokio::sync::oneshot::channel();
        let request = BuildRequest {
            line: crate::arch::ImageLine::Ubuntu24,
            version: None,
            profile: None,
            promote,
        };
        requests
            .send(Request::Build(request, answer))
            .await
            .unwrap();
        let answer = answered.await.unwrap();
        progress.wait_for(|p| p.doing.is_none()).await.unwrap();
        answer
    };
    let active = || updates.setup.state.pool("ubuntu24").active;
    assert!(build(false).await.unwrap()[0].contains(LATEST));
    assert_eq!(active(), Some(image(NEW)));
    let again = build(false).await.unwrap_err();
    assert!(again.contains("--promote"), "{again}");
    // Whoever asks for it approves it.
    build(true).await.unwrap();
    assert_eq!(active(), Some(image(LATEST)));
    assert_eq!(updates.build.started.lock().unwrap().len(), 1);

    cancel.cancel();
    let stopped = tokio::time::timeout(Duration::from_secs(5), running).await;
    stopped.unwrap().unwrap();
}
