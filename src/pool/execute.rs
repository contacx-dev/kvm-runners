//! Creates and removes VMs, each with its runner and its folder.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use tracing::{info, warn};

use crate::arch::HostArch;
use crate::config::{Config, PoolConfig, RunnerScope};
use crate::github::{self, Client};
use crate::hypervisor::libvirt::LibvirtHypervisor;
use crate::hypervisor::{Hypervisor, VmSpec};
use crate::images::{Catalog, ImageId};
use crate::metrics::Counters;
use crate::vms::{VmRecord, VmStore};

/// How many console logs of failed VMs to keep.
const KEEP_FAILED_VMS: usize = 20;

pub struct Executor {
    pub client: Arc<Client>,
    pub scope: RunnerScope,
    pub hypervisor: Arc<dyn Hypervisor>,
    pub vms: VmStore,
    pub catalog: Catalog,
    pub failed_vms: PathBuf,
    pub counters: Counters,
}

pub struct NewVm<'a> {
    pub name: String,
    /// Sets the runner group and the size of the VM.
    pub pool: &'a PoolConfig,
    pub image: ImageId,
    pub labels: &'a [String],
}

impl Executor {
    pub fn new(config: &Config, arch: HostArch) -> Result<Self> {
        let auth = config.github.auth().map_err(anyhow::Error::msg)?;
        Ok(Self {
            client: Arc::new(Client::new(&auth)?),
            scope: config.github.scope().map_err(anyhow::Error::msg)?,
            hypervisor: Arc::new(LibvirtHypervisor::new(config, arch)?),
            vms: VmStore::new(&config.data_dir),
            catalog: Catalog::new(&config.data_dir),
            failed_vms: config.data_dir.join("failed-vms"),
            counters: Counters::default(),
        })
    }

    #[cfg(test)]
    pub fn for_tests(github: &str, hypervisor: Arc<dyn Hypervisor>, dir: &std::path::Path) -> Self {
        Self {
            client: Arc::new(Client::for_tests(github)),
            scope: RunnerScope::Org("my-org".into()),
            hypervisor,
            vms: VmStore::new(dir),
            catalog: Catalog::new(dir),
            failed_vms: dir.join("failed-vms"),
            counters: Counters::default(),
        }
    }

    /// Creates the runner on GitHub, then the VM for it. If the VM fails, both
    /// are removed again.
    pub async fn spawn(&self, vm: NewVm<'_>, now: DateTime<Utc>) -> Result<VmRecord> {
        let pool = vm.pool;
        let group = pool.runner_group_id.unwrap_or(1);
        let jit = self
            .client
            .create_jit_runner(&self.scope, &vm.name, group, vm.labels)
            .await?;
        let record = VmRecord {
            name: vm.name.clone(),
            pool: pool.name.clone(),
            image: vm.image,
            runner_id: jit.runner.id,
            created_at: now,
        };
        let create = async {
            let folder = self.vms.create(&record)?;
            self.hypervisor
                .create_vm(VmSpec {
                    name: vm.name,
                    folder,
                    pool: pool.name.clone(),
                    image: vm.image,
                    base_disk: self.catalog.disk(&vm.image),
                    runner_id: jit.runner.id,
                    jit_config: jit.encoded_jit_config,
                    vcpus: pool.vcpus,
                    memory_mb: pool.memory_mb,
                    disk_gb: pool.disk_gb,
                    swap_gb: pool.swap_gb,
                })
                .await
        };
        if let Err(e) = create.await {
            if let Err(e) = self.remove(&record.name, Some(record.runner_id)).await {
                warn!(vm = record.name, "can't clean up after the VM: {e:#}");
            }
            return Err(e);
        }
        info!(vm = record.name, image = %record.image, "started a VM");
        Ok(record)
    }

    /// Removes a VM unless it's running a job. GitHub decides that: it doesn't
    /// delete a busy runner, and gives no job to a deleted one. Returns whether
    /// the VM is gone.
    pub async fn drain(&self, name: &str, runner_id: u64) -> Result<bool> {
        match self.client.delete_runner(&self.scope, runner_id).await {
            Ok(()) => {}
            Err(github::Error::RunnerBusy(_)) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        self.remove(name, None).await?;
        Ok(true)
    }

    /// Destroys a VM, and deletes its runner and its folder. Whatever is gone
    /// already is skipped. The folder goes last, so a failure can be retried.
    pub async fn remove(&self, name: &str, runner_id: Option<u64>) -> Result<()> {
        self.hypervisor.destroy(name).await?;
        if let Some(id) = runner_id {
            self.client
                .delete_runner(&self.scope, id)
                .await
                .with_context(|| format!("can't delete the runner of {name}"))?;
        }
        self.vms.remove(name)
    }

    /// Keeps the console log of a VM that failed, because its folder goes.
    pub fn keep_console(&self, name: &str) -> Result<()> {
        let console = self.vms.folder(name).console();
        if !console.exists() {
            return Ok(());
        }
        let folder = self.failed_vms.join(name);
        fs::create_dir_all(&folder)?;
        fs::copy(console, folder.join("console.log"))?;

        let mut kept = fs::read_dir(&self.failed_vms)?
            .map(|entry| {
                let entry = entry?;
                Ok((entry.metadata()?.modified()?, entry.path()))
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        kept.sort();
        for (_, old) in kept.iter().rev().skip(KEEP_FAILED_VMS) {
            fs::remove_dir_all(old)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::Profile;
    use crate::hypervisor::fake::FakeHypervisor;

    const NAME: &str = "kvmr-bm01-ubuntu24-0a1b2c3d";

    struct Setup {
        executor: Executor,
        hypervisor: Arc<FakeHypervisor>,
        config: Config,
        _dir: tempfile::TempDir,
        server: MockServer,
    }

    async fn setup() -> Setup {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/orgs/my-org/actions/runners/generate-jitconfig"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "runner": {
                    "id": 7, "name": NAME, "status": "offline", "busy": false, "labels": [],
                },
                "encoded_jit_config": "abc",
            })))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let hypervisor = Arc::new(FakeHypervisor::default());
        Setup {
            executor: Executor::for_tests(&server.uri(), hypervisor.clone(), dir.path()),
            hypervisor,
            config: Config::parse(include_str!("../../packaging/config.example.toml")).unwrap(),
            _dir: dir,
            server,
        }
    }

    impl Setup {
        async fn on_delete(&self, status: u16) {
            Mock::given(method("DELETE"))
                .and(path("/orgs/my-org/actions/runners/7"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&self.server)
                .await;
        }

        fn new_vm(&self) -> NewVm<'_> {
            let pool = &self.config.pools[0];
            NewVm {
                name: NAME.into(),
                pool,
                image: ImageId {
                    version: "ubuntu24/20261129.29".parse().unwrap(),
                    profile: Profile::Minimal,
                },
                labels: &pool.labels,
            }
        }
    }

    #[tokio::test]
    async fn a_vm_from_spawn_to_removal() {
        let setup = setup().await;
        let executor = &setup.executor;
        let record = executor.spawn(setup.new_vm(), Utc::now()).await.unwrap();
        assert_eq!(record.runner_id, 7);
        assert_eq!(record.image.to_string(), "ubuntu24/20261129.29-minimal");
        assert_eq!(executor.vms.get(NAME).unwrap(), Some(record));
        assert!(setup.hypervisor.console_attached(NAME));

        setup.on_delete(204).await;
        executor.remove(NAME, Some(7)).await.unwrap();
        assert!(executor.vms.list().unwrap().is_empty());
        assert!(setup.hypervisor.list_domains("").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_spawn_leaves_nothing_behind() {
        let setup = setup().await;
        setup.hypervisor.fail_creates(Some("no space left"));
        setup.on_delete(204).await;
        let err = setup
            .executor
            .spawn(setup.new_vm(), Utc::now())
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("no space left"));
        assert!(setup.executor.vms.list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_folder_stays_until_the_runner_is_gone() {
        let setup = setup().await;
        setup
            .executor
            .spawn(setup.new_vm(), Utc::now())
            .await
            .unwrap();
        setup.on_delete(422).await;
        assert!(setup.executor.remove(NAME, Some(7)).await.is_err());
        assert_eq!(setup.executor.vms.list().unwrap().len(), 1);
    }
}
