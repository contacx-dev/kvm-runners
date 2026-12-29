//! Tests with real VMs. They need KVM, libvirt, a built image and GitHub:
//!
//! ```text
//! KVMR_TEST_CONFIG=config.toml cargo test -- --ignored
//! ```

use std::path::Path;
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::sync::Mutex;

use super::execute::{Executor, NewVm};
use crate::arch::HostArch;
use crate::config::Config;
use crate::debug::choose_image;
use crate::github::Secret;
use crate::hypervisor::{DomainState, VmSpec};
use crate::images::ImageId;
use crate::vms::{VmFolder, VmStore};

struct Host {
    config: Config,
    executor: Executor,
    image: ImageId,
}

impl Host {
    async fn new() -> Self {
        let path = std::env::var("KVMR_TEST_CONFIG").expect("set KVMR_TEST_CONFIG");
        let config = Config::load(Path::new(&path)).unwrap();
        let executor = Executor::new(&config, HostArch::detect().unwrap()).unwrap();
        let line = config.pools[0].image.parse().unwrap();
        let image = choose_image(&executor.catalog, line, None).unwrap();
        // The tests run at the same time, and only one can create the network.
        // The second call finds the network that the first one left.
        static NETWORK: Mutex<()> = Mutex::const_new(());
        let _lock = NETWORK.lock().await;
        executor.hypervisor.ensure_network().await.unwrap();
        executor.hypervisor.ensure_network().await.unwrap();
        Self {
            config,
            executor,
            image,
        }
    }

    async fn state(&self, name: &str) -> Option<DomainState> {
        let domains = self.executor.hypervisor.list_domains(name).await.unwrap();
        domains.first().map(|domain| domain.state)
    }
}

fn name(test: &str) -> String {
    format!("test-{test}-{:08x}", rand::random::<u32>())
}

/// libvirt's own folder for UEFI variables. Only root can list it, so this
/// checks only the name libvirt would use.
fn has_nvram_file(name: &str) -> bool {
    Path::new("/var/lib/libvirt/qemu/nvram")
        .join(format!("{name}_VARS.fd"))
        .exists()
}

#[tokio::test]
#[ignore = "needs KVM, libvirt, an image and GitHub"]
async fn a_vm_is_removed_without_a_trace() {
    let host = Host::new().await;
    let executor = &host.executor;
    let name = name("remove");
    let record = executor
        .spawn(
            NewVm {
                name: name.clone(),
                pool: &host.config.pools[0],
                image: host.image,
                labels: std::slice::from_ref(&name),
            },
            Utc::now(),
        )
        .await
        .unwrap();
    assert_eq!(host.state(&name).await, Some(DomainState::Running));
    let runner = async || {
        executor
            .client
            .get_runner(&executor.scope, record.runner_id)
            .await
            .unwrap()
    };
    assert_eq!(runner().await.unwrap().name, name);
    let folder = executor.vms.folder(&name);
    assert!(folder.overlay().is_file() && folder.console().is_file());
    let disks = executor.hypervisor.disks_in_use().await.unwrap();
    assert!(disks.contains(&executor.catalog.disk(&host.image)));
    // Give the firmware and the kernel time to use everything they can.
    tokio::time::sleep(Duration::from_secs(15)).await;

    executor
        .remove(&name, Some(record.runner_id))
        .await
        .unwrap();
    assert_eq!(host.state(&name).await, None);
    assert_eq!(runner().await, None);
    assert!(!folder.path().exists());
    assert!(!has_nvram_file(&name));
    assert!(executor.catalog.disk(&host.image).is_file());
    // Removing it again does no harm.
    executor
        .remove(&name, Some(record.runner_id))
        .await
        .unwrap();
}

/// The runner agent refuses the JIT config, so the guest powers off by itself.
#[tokio::test]
#[ignore = "needs KVM, libvirt and an image"]
async fn a_vm_that_powers_off_disappears_and_leaves_its_console() {
    let host = Host::new().await;
    let name = name("poweroff");
    let dir = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o711))
        .tempdir_in(&host.config.data_dir)
        .unwrap();
    let vms = VmStore::new(dir.path());
    let folder: VmFolder = vms.folder(&name);
    std::fs::create_dir_all(folder.path()).unwrap();
    let pool = &host.config.pools[0];
    host.executor
        .hypervisor
        .create_vm(VmSpec {
            name: name.clone(),
            folder: folder.clone(),
            pool: pool.name.clone(),
            image: host.image,
            base_disk: host.executor.catalog.disk(&host.image),
            runner_id: 0,
            jit_config: Secret::new("bm90IGEgSklUIGNvbmZpZw=="),
            vcpus: pool.vcpus,
            memory_mb: pool.memory_mb,
            disk_gb: pool.disk_gb,
            swap_gb: pool.swap_gb,
        })
        .await
        .unwrap();
    let start = Instant::now();
    while host.state(&name).await.is_some() {
        if start.elapsed() > Duration::from_secs(180) {
            host.executor.hypervisor.destroy(&name).await.unwrap();
            let console = std::fs::read(folder.console()).unwrap();
            panic!("still running: {}", String::from_utf8_lossy(&console));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let console = std::fs::read(folder.console()).unwrap();
    let console = String::from_utf8_lossy(&console);
    for line in ["KVMR: runner-starting", "KVMR: runner-exited "] {
        assert!(console.contains(line), "{console}");
    }
    assert!(!has_nvram_file(&name));
}
