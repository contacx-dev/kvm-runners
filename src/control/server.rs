//! The server inside the daemon.

use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::extract::{self, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use tokio::net::UnixListener;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::info;

use super::{Activate, Pool, Problem, PublicRepos, Status, Vm, VmState};
use crate::arch::HostArch;
use crate::config::{Config, PoolConfig};
use crate::guard;
use crate::images::{self, Catalog, ImageId};
use crate::pool::plan::{LocalVm, RunnerState};
use crate::pool::{View, Wake};
use crate::state::StateStore;

pub struct Api {
    pub config: Arc<Config>,
    pub arch: HostArch,
    pub state: Arc<StateStore>,
    pub catalog: Catalog,
    pub view: watch::Receiver<View>,
    pub guard: watch::Receiver<guard::Checked>,
    pub wake: mpsc::Sender<Wake>,
}

type Answer<T> = Result<Json<T>, (StatusCode, Json<Problem>)>;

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

pub async fn serve(listener: UnixListener, api: Api, cancel: CancellationToken) -> Result<()> {
    axum::serve(listener, router(api))
        .with_graceful_shutdown(cancel.cancelled_owned())
        .await
        .context("the control API failed")
}

fn router(api: Api) -> Router {
    Router::new()
        .route("/v1/status", get(status))
        .route("/v1/pools/{name}/drain", post(drain))
        .route("/v1/pools/{name}/resume", post(resume))
        .route("/v1/pools/{name}/activate", post(activate))
        .with_state(Arc::new(api))
}

impl Api {
    fn pool(&self, name: &str) -> Result<&PoolConfig, (StatusCode, Json<Problem>)> {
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

    fn status(&self) -> Status {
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

fn problem(status: StatusCode, error: impl ToString) -> (StatusCode, Json<Problem>) {
    let error = error.to_string();
    (status, Json(Problem { error }))
}

fn internal(e: anyhow::Error) -> (StatusCode, Json<Problem>) {
    problem(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

async fn status(State(api): State<Arc<Api>>) -> Json<Status> {
    Json(api.status())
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
        Some(id) => api.catalog.get(id).map_err(internal)?.is_some(),
        None => false,
    };
    let Some(image) = image.filter(|_| exists) else {
        let images = api.catalog.list(line).map_err(internal)?;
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
    api.state
        .update_pool(&name, |pool| pool.activate(image))
        .and_then(|()| api.catalog.mark(&image, images::Status::Active))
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
    use crate::images::ImageMeta;
    use crate::pool::plan::{Observed, PoolStatus};
    use crate::vms::VmRecord;

    struct Setup {
        client: Client,
        state: Arc<StateStore>,
        view: watch::Sender<View>,
        wake: mpsc::Receiver<Wake>,
        _guard: watch::Sender<guard::Checked>,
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
        let api = Api {
            config: Arc::new(config),
            arch: HostArch::X64,
            state: state.clone(),
            catalog: Catalog::new(dir.path()),
            view: view_seen,
            guard: guard_seen,
            wake: wake_sender,
        };
        let socket = dir.path().join("control.sock");
        // Like the one that a killed service leaves behind.
        drop(bind(&socket).unwrap());
        let listener = bind(&socket).unwrap();
        tokio::spawn(serve(listener, api, CancellationToken::new()));
        Setup {
            client: Client::new(&socket).unwrap(),
            state,
            view,
            wake,
            _guard: guard,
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

    #[tokio::test]
    async fn only_an_image_in_the_catalog_can_be_activated() {
        let setup = setup().await;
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
