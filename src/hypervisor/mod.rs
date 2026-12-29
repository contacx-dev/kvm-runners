//! VMs, disks and networks behind the `Hypervisor` trait (D4, PLAN §7.5).

#[cfg(test)]
pub mod fake;
pub mod libvirt;
mod network;
mod seed;
mod xml;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use async_trait::async_trait;

use crate::github::Secret;
use crate::images::ImageId;
use crate::vms::VmFolder;

#[async_trait]
pub trait Hypervisor: Send + Sync {
    /// Creates and starts the network of the VMs. Fails if it exists but doesn't
    /// match the config.
    async fn ensure_network(&self) -> Result<()>;

    /// The domains whose names start with `prefix`.
    async fn list_domains(&self, prefix: &str) -> Result<Vec<DomainInfo>>;

    /// All files under the disks of all domains, whatever their names are. That
    /// includes the base disks.
    async fn disks_in_use(&self) -> Result<HashSet<PathBuf>>;

    /// Creates the disks in the VM's folder and starts the domain. If this
    /// fails, no domain is left, but the folder may hold files.
    async fn create_vm(&self, spec: VmSpec) -> Result<()>;

    /// Appends the output of the serial console to `log` until the VM ends.
    /// Does nothing if this process already does that.
    async fn attach_console(&self, name: &str, log: &Path) -> Result<()>;

    /// Ends the domain at once. Succeeds if it's gone already.
    async fn destroy(&self, name: &str) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainInfo {
    pub name: String,
    pub state: DomainState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomainState {
    Running,
    /// Being created, or stopped by QEMU because the host's disk is full.
    Paused,
    /// On its way out.
    Other,
}

/// Everything needed to start a VM.
pub struct VmSpec {
    pub name: String,
    /// Must exist.
    pub folder: VmFolder,
    pub pool: String,
    pub image: ImageId,
    pub base_disk: PathBuf,
    pub runner_id: u64,
    pub jit_config: Secret,
    pub vcpus: u32,
    pub memory_mb: u64,
    pub disk_gb: u64,
    pub swap_gb: u64,
}

#[cfg(test)]
impl VmSpec {
    fn example(tag: &str) -> Self {
        let name = "kvmr-bm01-kvm-0a1b2c3d";
        Self {
            name: name.into(),
            folder: VmFolder::new(Path::new("/var/lib/kvm-runners/vms").join(name)),
            pool: "kvm".into(),
            image: ImageId {
                version: tag.parse().unwrap(),
                profile: crate::config::Profile::Full,
            },
            base_disk: "/base.qcow2".into(),
            runner_id: 42,
            jit_config: Secret::new("dGhlLWppdC1jb25maWc="),
            vcpus: 4,
            memory_mb: 16384,
            disk_gb: 100,
            swap_gb: 4,
        }
    }
}
