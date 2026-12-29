//! The server inside the daemon.

use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::{self, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use tokio::net::UnixListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::{
    Activate, Build, Doing, Failure, Image, Pool, Problem, PublicRepos, ReadyImage, Status,
    Updates, Vm, VmState,
};
use crate::arch::{HostArch, ImageLine};
use crate::builder;
use crate::config::{Config, PoolConfig};
use crate::disk::Space;
use crate::guard;
use crate::images::{self, Catalog, ImageId, ImageMeta};
use crate::metrics;
use crate::pool::execute::Executor;
use crate::pool::plan::{LocalVm, RunnerState};
use crate::pool::rollout::{Progress, approve_command};
use crate::pool::{View, Wake};
use crate::scheduler::{self, BuildRequest, Request};
use crate::state::StateStore;
use crate::upstream::ImageVersion;

/// How long a request may wait for the scheduler. The client gives up after 30
/// seconds.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(25);

pub struct Api {
    pub config: Arc<Config>,
    pub arch: HostArch,
    pub state: Arc<StateStore>,
    pub executor: Arc<Executor>,
    pub view: watch::Receiver<View>,
    pub guard: watch::Receiver<guard::Checked>,
    pub wake: mpsc::Sender<Wake>,
    pub progress: watch::Receiver<Progress>,
    pub requests: mpsc::Sender<Request>,
}

type Refusal = (StatusCode, Json<Problem>);
type Answer<T> = Result<Json<T>, Refusal>;

/// Anyone who may write to the socket controls the service: its user and its
/// group.
pub fn bind(socket: &Path) -> Result<UnixListener> {
    // A killed service leaves its socket behind.
    match std::fs::remove_file(socket) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("can't replace {}", socket.display()));
        }
        _ => {}
    }
    let bind = || {
        let listener = UnixListener::bind(socket)?;
        std::fs::set_permissions(socket, PermissionsExt::from_mode(0o660))?;
        std::io::Result::Ok(listener)
    };
    bind().with_context(|| format!("can't listen on {}", socket.display()))
}

pub async fn serve(listener: UnixListener, api: Arc<Api>, cancel: CancellationToken) -> Result<()> {
    axum::serve(listener, router(api))
        .with_graceful_shutdown(cancel.cancelled_owned())
        .await
        .context("the control API failed")
}

fn router(api: Arc<Api>) -> Router {
    Router::new()
        .route("/v1/status", get(status))
        .route("/v1/images", get(images))
        .route("/v1/update-check", post(update_check))
        .route("/v1/builds", post(build))
        .route("/v1/pools/{name}/drain", post(drain))
        .route("/v1/pools/{name}/resume", post(resume))
        .route("/v1/pools/{name}/activate", post(activate))
        .with_state(api)
}

impl Api {
    fn pool(&self, name: &str) -> Result<&PoolConfig, Refusal> {
        self.config
            .pools
            .iter()
            .find(|pool| pool.name == name)
            .ok_or_else(|| {
                let names: Vec<_> = self.config.pools.iter().map(|p| p.name.as_str()).collect();
                problem(
                    StatusCode::NOT_FOUND,
                    format!(
                        "there is no pool {name:?}. The config has: {}",
                        names.join(", ")
                    ),
                )
            })
    }

    async fn wake(&self, wake: Wake) {
        // It only fails while the service is stopping.
        let _ = self.wake.send(wake).await;
    }

    /// Hands work to the scheduler, unless it's busy, and waits for its answer.
    async fn request(
        &self,
        request: impl FnOnce(scheduler::Answer) -> Request,
    ) -> Answer<Vec<String>> {
        let busy = || {
            let progress = self.progress.borrow();
            let image = progress.doing.as_ref().and_then(|doing| doing.image);
            let work = image.map_or("another request".to_owned(), |image| image.to_string());
            problem(
                StatusCode::CONFLICT,
                format!("the service is busy with {work}. See `kvm-runners status`"),
            )
        };
        if self.progress.borrow().doing.is_some() {
            return Err(busy());
        }
        let (sender, answer) = oneshot::channel();
        self.requests
            .try_send(request(sender))
            .map_err(|_| busy())?;
        match tokio::time::timeout(ANSWER_TIMEOUT, answer).await {
            Ok(Ok(Ok(lines))) => Ok(Json(lines)),
            Ok(Ok(Err(e))) => Err(problem(StatusCode::BAD_REQUEST, e)),
            Ok(Err(_)) => Err(problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "the service is stopping",
            )),
            Err(_) => Err(problem(
                StatusCode::GATEWAY_TIMEOUT,
                "the service is still working on it. See `kvm-runners status`",
            )),
        }
    }

    fn catalog(&self) -> &Catalog {
        &self.executor.catalog
    }

    /// Every image on this host.
    fn images(&self) -> Result<Vec<(ImageId, ImageMeta)>> {
        let mut images = Vec::new();
        for line in self.arch.lines() {
            images.extend(self.catalog().list(line)?);
        }
        Ok(images)
    }

    /// The same for the client.
    fn image_list(&self) -> Result<Vec<Image>> {
        let state = self.state.get();
        let describe = |(id, meta): (ImageId, ImageMeta)| {
            let uses_it = |pool: &&PoolConfig| {
                let state = state.pools.get(&pool.name);
                state.is_some_and(|state| state.active == Some(id))
            };
            let pools = self.config.pools.iter().filter(uses_it);
            Image {
                image: id.to_string(),
                status: meta.status,
                pools: pools.map(|pool| pool.name.clone()).collect(),
                built_at: meta.built_at,
                build_seconds: meta.build_seconds,
                runner_version: meta.runner_version,
                disk_bytes: meta.disk_bytes,
            }
        };
        Ok(self.images()?.into_iter().map(describe).collect())
    }

    /// The page for Prometheus.
    pub fn metrics(&self) -> String {
        // The rest is worth showing without them.
        let images = self.image_list().unwrap_or_default();
        let disk = Space::of(&self.config.data_dir).ok();
        metrics::render(&self.status(), &images, &self.executor.counters, disk)
    }

    fn updates(&self) -> Updates {
        let state = self.state.get();
        let progress = self.progress.borrow().clone();
        // The rest of the status is worth showing without it.
        let images = self.images().unwrap_or_else(|e| {
            warn!("can't list the images: {e:#}");
            Vec::new()
        });
        let ready = images
            .iter()
            .filter(|(_, meta)| meta.status == images::Status::Ready)
            .map(|(id, _)| ReadyImage {
                image: id.to_string(),
                approve: self
                    .config
                    .pools
                    .iter()
                    .filter(|pool| pool.image == id.version.line.as_str())
                    .map(|pool| approve_command(&pool.name, id))
                    .collect(),
            });
        Updates {
            last_check: state.last_check,
            next_check: progress.next_check,
            doing: progress.doing.map(|doing| Doing {
                activity: doing.activity,
                image: doing.image.map(|id| id.to_string()),
                since: doing.since,
            }),
            ready: ready.collect(),
            failures: state
                .failures
                .iter()
                .map(|failure| Failure {
                    image: failure.image.to_string(),
                    tries: failure.tries,
                    last_try: failure.last_try,
                    given_up: failure.given_up,
                })
                .collect(),
        }
    }

    fn status(&self) -> Status {
        let updates = self.updates();
        let view = self.view.borrow();
        let guard = self.guard.borrow();
        let pools = self.config.pools.iter().map(|pool| {
            let state = self.state.pool(&pool.name);
            let seen = view.seen.pools.get(&pool.name);
            let failures = seen.map_or(0, |status| status.failures);
            Pool {
                name: pool.name.clone(),
                image: pool.image.clone(),
                size: pool.size,
                active: state.active.map(|id| id.to_string()),
                previous: state.previous.map(|id| id.to_string()),
                paused: state.paused,
                failures,
                crash_loop: failures >= self.config.vm.crashloop_threshold,
            }
        });
        Status {
            version: env!("CARGO_PKG_VERSION").into(),
            host_id: self.config.host_id.clone(),
            arch: self.arch.to_string(),
            looked_at: view.at,
            error: view.error.clone(),
            public_repos: PublicRepos {
                checked_at: guard.at,
                blocked_by: guard.blocked_by.clone(),
            },
            updates,
            pools: pools.collect(),
            vms: view.seen.vms.iter().map(describe).collect(),
        }
    }
}

fn describe(vm: &LocalVm) -> Vm {
    let state = match (vm.has_domain, vm.runner) {
        (false, _) => VmState::Ended,
        (true, RunnerState::Busy) => VmState::Busy,
        (true, RunnerState::Idle) => VmState::Idle,
        (true, _) if vm.last_online.is_some() => VmState::Stopping,
        (true, _) => VmState::Starting,
    };
    Vm {
        name: vm.record.name.clone(),
        pool: vm.record.pool.clone(),
        image: vm.record.image.to_string(),
        state,
        runner_id: vm.record.runner_id,
        created_at: vm.record.created_at,
    }
}

fn problem(status: StatusCode, error: impl ToString) -> Refusal {
    let error = error.to_string();
    (status, Json(Problem { error }))
}

fn internal(e: anyhow::Error) -> Refusal {
    problem(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

async fn status(State(api): State<Arc<Api>>) -> Json<Status> {
    Json(api.status())
}

async fn images(State(api): State<Arc<Api>>) -> Answer<Vec<Image>> {
    api.image_list().map(Json).map_err(internal)
}

async fn update_check(State(api): State<Arc<Api>>) -> Answer<Vec<String>> {
    api.request(Request::Check).await
}

async fn build(State(api): State<Arc<Api>>, Json(build): Json<Build>) -> Answer<Vec<String>> {
    let request = read_build(&build, api.arch)
        .map_err(|e| problem(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    api.request(|answer| Request::Build(request, answer)).await
}

fn read_build(build: &Build, arch: HostArch) -> Result<BuildRequest> {
    let line: ImageLine = build.line;
    builder::check_line(line, arch)?;
    let version = match &build.version {
        Some(number) => Some(
            ImageVersion::from_number(line, number)
                .with_context(|| format!("{number:?} is not a version, such as 20261129.29"))?,
        ),
        None => None,
    };
    Ok(BuildRequest {
        line,
        version,
        profile: build.profile,
        promote: build.promote,
    })
}

async fn drain(
    State(api): State<Arc<Api>>,
    extract::Path(name): extract::Path<String>,
) -> Answer<()> {
    api.pool(&name)?;
    api.state
        .update_pool(&name, |pool| pool.paused = true)
        .map_err(internal)?;
    info!(pool = name, "the pool is paused and drains");
    api.wake(Wake::Now).await;
    Ok(Json(()))
}

async fn resume(
    State(api): State<Arc<Api>>,
    extract::Path(name): extract::Path<String>,
) -> Answer<()> {
    api.pool(&name)?;
    api.state
        .update_pool(&name, |pool| pool.paused = false)
        .map_err(internal)?;
    info!(pool = name, "the pool starts VMs again");
    api.wake(Wake::ResetPool(name)).await;
    Ok(Json(()))
}

async fn activate(
    State(api): State<Arc<Api>>,
    extract::Path(name): extract::Path<String>,
    Json(Activate { version }): Json<Activate>,
) -> Answer<()> {
    let pool = api.pool(&name)?;
    let line = pool
        .image
        .parse()
        .map_err(|e| internal(anyhow::Error::from(e)))?;
    let image = ImageId::from_folder(line, &version);
    let exists = match &image {
        Some(id) => api.catalog().get(id).map_err(internal)?.is_some(),
        None => false,
    };
    let Some(image) = image.filter(|_| exists) else {
        let images = api.catalog().list(line).map_err(internal)?;
        let folders: Vec<_> = images.iter().map(|(id, _)| id.folder()).collect();
        return Err(problem(
            StatusCode::NOT_FOUND,
            format!(
                "there is no image {line}/{version}. This host has: {}",
                match folders.as_slice() {
                    [] => "none".to_owned(),
                    folders => folders.join(", "),
                }
            ),
        ));
    };
    let activate = |state: &mut crate::state::State| {
        // Old images are deleted while the state is locked, as it is here.
        if api.catalog().get(&image)?.is_none() {
            anyhow::bail!("image {image} was deleted just now");
        }
        state.pools.entry(name.clone()).or_default().activate(image);
        Ok(())
    };
    api.state
        .update(activate)
        .and_then(|()| api.catalog().mark(&image, images::Status::Active))
        .map_err(internal)?;
    info!(pool = name, %image, "activated an image");
    api.wake(Wake::ResetPool(name)).await;
    Ok(Json(()))
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::control::client::Client;
    use crate::hypervisor::fake::FakeHypervisor;
    use crate::images::ImageMeta;
    use crate::pool::plan::{Observed, PoolStatus};
    use crate::vms::VmRecord;

    struct Setup {
        client: Client,
        state: Arc<StateStore>,
        view: watch::Sender<View>,
        wake: mpsc::Receiver<Wake>,
        progress: watch::Sender<Progress>,
        requests: mpsc::Receiver<Request>,
        _guard: watch::Sender<guard::Checked>,
        metrics_url: String,
        dir: tempfile::TempDir,
    }

    async fn setup() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::parse(include_str!("../../packaging/config.example.toml")).unwrap();
        let state = Arc::new(StateStore::load(dir.path()).unwrap());
        let (view, view_seen) = watch::channel(View::default());
        let (guard, guard_seen) = watch::channel(guard::Checked {
            at: Utc::now(),
            blocked_by: Vec::new(),
        });
        let (wake_sender, wake) = mpsc::channel(4);
        let (progress, progress_seen) = watch::channel(Progress::default());
        let (request_sender, requests) = mpsc::channel(1);
        let hypervisor = Arc::new(FakeHypervisor::default());
        let api = Arc::new(Api {
            config: Arc::new(config),
            arch: HostArch::X64,
            state: state.clone(),
            executor: Arc::new(Executor::for_tests(
                "http://[::1]:1",
                hypervisor,
                dir.path(),
            )),
            view: view_seen,
            guard: guard_seen,
            wake: wake_sender,
            progress: progress_seen,
            requests: request_sender,
        });
        let metrics = metrics::bind("127.0.0.1:0").await.unwrap().unwrap();
        let metrics_url = format!("http://{}/metrics", metrics.local_addr().unwrap());
        let cancel = CancellationToken::new();
        tokio::spawn(metrics::serve(Some(metrics), api.clone(), cancel.clone()));
        let socket = dir.path().join("control.sock");
        // Like the one that a killed service leaves behind.
        drop(bind(&socket).unwrap());
        let listener = bind(&socket).unwrap();
        tokio::spawn(serve(listener, api, cancel));
        Setup {
            client: Client::new(&socket).unwrap(),
            state,
            view,
            wake,
            progress,
            requests,
            _guard: guard,
            metrics_url,
            dir,
        }
    }

    #[tokio::test]
    async fn only_the_group_can_use_the_socket() {
        let setup = setup().await;
        let socket = setup.dir.path().join("control.sock");
        let mode = socket.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o660);
    }

    #[tokio::test]
    async fn prometheus_gets_its_page() {
        let setup = setup().await;
        add_image(&setup);
        let answer = reqwest::get(&setup.metrics_url).await.unwrap();
        let kind = answer.headers()["content-type"].to_str().unwrap();
        assert!(kind.starts_with("text/plain; version=0.0.4"), "{kind}");
        let page = answer.text().await.unwrap();
        for line in [
            "kvmr_pool_vms{pool=\"ubuntu24\",state=\"idle\"} 0\n",
            "kvmr_build_duration_seconds{image=\"ubuntu24/20261129.29\"} 1\n",
        ] {
            assert!(page.contains(line), "{page}");
        }
        assert!(metrics::bind("").await.unwrap().is_none());
        let taken = setup.metrics_url.trim_start_matches("http://");
        let taken = taken.trim_end_matches("/metrics");
        let err = metrics::bind(taken).await.unwrap_err().to_string();
        assert!(err.contains("metrics.listen"), "{err}");
    }

    #[tokio::test]
    async fn status_shows_what_the_last_pass_found() {
        let setup = setup().await;
        let before = setup.client.status().await.unwrap();
        assert_eq!((before.looked_at, before.vms.len()), (None, 0));

        let image: ImageId = "ubuntu24/20261129.29".parse().unwrap();
        let vm = |name: &str, has_domain, runner, online: bool| LocalVm {
            record: VmRecord {
                name: name.into(),
                pool: "ubuntu24".into(),
                image,
                runner_id: 7,
                created_at: Utc::now(),
            },
            has_domain,
            runner,
            last_online: online.then(Utc::now),
            seen_running: true,
        };
        let failing = PoolStatus {
            failures: 5,
            ..PoolStatus::default()
        };
        setup.view.send_replace(View {
            at: Some(Utc::now()),
            seen: Observed {
                vms: vec![
                    vm("a", true, RunnerState::Offline, false),
                    vm("b", true, RunnerState::Idle, true),
                    vm("c", true, RunnerState::Busy, true),
                    vm("d", true, RunnerState::Missing, true),
                    vm("e", false, RunnerState::Missing, true),
                ],
                pools: [("ubuntu24".to_owned(), failing)].into(),
                ..Observed::default()
            },
            error: Some("no network".into()),
        });
        let after = setup.client.status().await.unwrap();
        let states: Vec<_> = after.vms.iter().map(|vm| vm.state).collect();
        use VmState::*;
        assert_eq!(states, [Starting, Idle, Busy, Stopping, Ended]);
        assert_eq!(after.error.as_deref(), Some("no network"));
        assert!(after.pools[0].crash_loop);
    }

    #[tokio::test]
    async fn drain_and_resume_change_the_state_and_wake_the_loop() {
        let mut setup = setup().await;
        setup.client.drain("ubuntu24").await.unwrap();
        assert!(setup.state.pool("ubuntu24").paused);
        assert!(matches!(setup.wake.recv().await, Some(Wake::Now)));
        setup.client.resume("ubuntu24").await.unwrap();
        assert!(!setup.state.pool("ubuntu24").paused);
        assert!(
            matches!(setup.wake.recv().await, Some(Wake::ResetPool(pool)) if pool == "ubuntu24")
        );
    }

    #[tokio::test]
    async fn an_unknown_pool_is_refused() {
        let setup = setup().await;
        let err = setup.client.drain("other").await.unwrap_err().to_string();
        assert!(err.contains("other") && err.contains("ubuntu24"), "{err}");
        assert!(setup.state.get().pools.is_empty());
        assert!(setup.client.drain("../status").await.is_err());
    }

    /// Adds an image with the status `ready`.
    fn add_image(setup: &Setup) -> (Catalog, ImageId) {
        let id: ImageId = "ubuntu24/20261129.29".parse().unwrap();
        let staged = setup.dir.path().join("staged");
        std::fs::create_dir(&staged).unwrap();
        let meta: ImageMeta = serde_json::from_value(serde_json::json!({
            "tag": "ubuntu24/20261129.29", "profile": "full", "status": "ready",
            "built_at": "2026-12-01T00:00:00Z", "build_seconds": 1, "upstream_commit": "c",
            "runner_version": "2", "base_image_url": "u", "base_image_sha256": "s",
            "packer_version": "1", "sha256": "s", "disk_bytes": 1,
        }))
        .unwrap();
        let catalog = Catalog::new(setup.dir.path());
        catalog.insert(&staged, &id, &meta).unwrap();
        (catalog, id)
    }

    #[tokio::test]
    async fn status_and_the_list_of_images_show_what_waits_for_approval() {
        let setup = setup().await;
        let (_, id) = add_image(&setup);
        let status = setup.client.status().await.unwrap();
        let [ready] = status.updates.ready.as_slice() else {
            panic!("{status:?}");
        };
        assert_eq!(ready.image, id.to_string());
        let command = "kvm-runners image activate ubuntu24 20261129.29";
        assert_eq!(ready.approve, [command]);

        let listed = setup.client.images().await.unwrap();
        assert_eq!(listed[0].status, images::Status::Ready);
        assert!(listed[0].pools.is_empty());
        let activate = setup.client.activate("ubuntu24", "20261129.29");
        activate.await.unwrap();
        let listed = setup.client.images().await.unwrap();
        assert_eq!(listed[0].pools, ["ubuntu24"]);
        assert!(
            setup
                .client
                .status()
                .await
                .unwrap()
                .updates
                .ready
                .is_empty()
        );
    }

    #[tokio::test]
    async fn requests_go_to_the_scheduler_one_at_a_time() {
        let mut setup = setup().await;
        let build = |version: &str| Build {
            line: ImageLine::Ubuntu24,
            version: Some(version.into()),
            profile: None,
            promote: true,
        };
        let scheduler = async {
            let Some(Request::Build(request, answer)) = setup.requests.recv().await else {
                panic!("no build was asked for");
            };
            assert!(request.promote);
            assert_eq!(request.version, "ubuntu24/20261129.29".parse().ok());
            answer.send(Ok(vec!["fine".into()])).unwrap();
        };
        let wanted = build("20261129.29");
        let (lines, ()) = tokio::join!(setup.client.build(&wanted), scheduler);
        assert_eq!(lines.unwrap(), ["fine"]);

        let wrong = setup.client.build(&build("20261129")).await.unwrap_err();
        assert!(wrong.to_string().contains("not a version"), "{wrong}");
        let other_arch = Build {
            line: ImageLine::Ubuntu24Arm64,
            ..build("20261129.29")
        };
        let wrong = setup.client.build(&other_arch).await.unwrap_err();
        assert!(wrong.to_string().contains("this host is x64"), "{wrong}");

        setup.progress.send_modify(|progress| {
            progress.doing = Some(crate::pool::rollout::Doing {
                activity: crate::pool::rollout::Activity::Building,
                image: "ubuntu24/20261206.31".parse().ok(),
                since: Utc::now(),
            });
        });
        let busy = setup.client.update().await.unwrap_err().to_string();
        assert!(busy.contains("busy with ubuntu24/20261206.31"), "{busy}");
    }

    #[tokio::test]
    async fn only_an_image_in_the_catalog_can_be_activated() {
        let setup = setup().await;
        let (catalog, id) = add_image(&setup);

        for wrong in ["20261206.31", "nonsense", "../20261129.29"] {
            let err = setup.client.activate("ubuntu24", wrong).await.unwrap_err();
            assert!(err.to_string().contains("20261129.29"), "{err}");
        }
        assert_eq!(setup.state.pool("ubuntu24").active, None);
        setup
            .client
            .activate("ubuntu24", "20261129.29")
            .await
            .unwrap();
        assert_eq!(setup.state.pool("ubuntu24").active, Some(id));
        let meta = catalog.get(&id).unwrap().unwrap();
        assert_eq!(meta.status, images::Status::Active);
    }

    #[test]
    fn a_service_that_does_not_run_gets_a_hint() {
        let dir = tempfile::tempdir().unwrap();
        let err = Client::new(&dir.path().join("none")).err().unwrap();
        assert!(format!("{err:#}").contains("systemctl status"), "{err:#}");
    }
}
