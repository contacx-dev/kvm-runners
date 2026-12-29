//! A `Hypervisor` in memory, for tests of the code that uses one.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Result, bail};
use async_trait::async_trait;

use super::{DomainInfo, DomainState, Hypervisor, VmSpec};

#[derive(Default)]
pub struct FakeHypervisor {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    domains: BTreeMap<String, Domain>,
    create_error: Option<String>,
    broken_guests: bool,
    /// How many domains `create_vm` has started.
    created: usize,
}

struct Domain {
    state: DomainState,
    base_disk: Option<PathBuf>,
    console_attached: bool,
}

impl FakeHypervisor {
    /// Makes every `create_vm` fail, or work again with `None`.
    pub fn fail_creates(&self, error: Option<&str>) {
        self.state.lock().unwrap().create_error = error.map(str::to_owned);
    }

    /// The guests of new VMs power off before they start their runner.
    pub fn break_guests(&self) {
        self.state.lock().unwrap().broken_guests = true;
    }

    pub fn created(&self) -> usize {
        self.state.lock().unwrap().created
    }

    /// The guest powers off by itself.
    pub fn power_off(&self, name: &str) {
        self.state.lock().unwrap().domains.remove(name);
    }

    /// Adds a domain that `create_vm` didn't start.
    pub fn add_domain(&self, name: &str) {
        self.insert(name, None);
    }

    pub fn add_domain_on(&self, name: &str, base_disk: PathBuf) {
        self.insert(name, Some(base_disk));
    }

    fn insert(&self, name: &str, base_disk: Option<PathBuf>) {
        self.state.lock().unwrap().domains.insert(
            name.to_owned(),
            Domain {
                state: DomainState::Running,
                base_disk,
                console_attached: false,
            },
        );
    }

    pub fn console_attached(&self, name: &str) -> bool {
        let state = self.state.lock().unwrap();
        state.domains.get(name).is_some_and(|d| d.console_attached)
    }
}

#[async_trait]
impl Hypervisor for FakeHypervisor {
    async fn ensure_network(&self) -> Result<()> {
        Ok(())
    }

    async fn list_domains(&self, prefix: &str) -> Result<Vec<DomainInfo>> {
        let state = self.state.lock().unwrap();
        Ok(state
            .domains
            .iter()
            .filter(|(name, _)| name.starts_with(prefix))
            .map(|(name, domain)| DomainInfo {
                name: name.clone(),
                state: domain.state,
            })
            .collect())
    }

    async fn disks_in_use(&self) -> Result<HashSet<PathBuf>> {
        let state = self.state.lock().unwrap();
        let disks = state.domains.values();
        Ok(disks.filter_map(|vm| vm.base_disk.clone()).collect())
    }

    async fn create_vm(&self, spec: VmSpec) -> Result<()> {
        if let Some(error) = &self.state.lock().unwrap().create_error {
            bail!("{error}");
        }
        self.insert(&spec.name, Some(spec.base_disk));
        let console = spec.folder.console();
        self.attach_console(&spec.name, &console).await?;
        let broken = {
            let mut state = self.state.lock().unwrap();
            state.created += 1;
            state.broken_guests
        };
        if broken {
            self.power_off(&spec.name);
        } else {
            // Like the real one, after some output of the kernel and a prompt.
            let _ = std::fs::write(console, "Linux\r\nubuntu login: KVMR: runner-starting\r\n");
        }
        Ok(())
    }

    async fn attach_console(&self, name: &str, _log: &Path) -> Result<()> {
        match self.state.lock().unwrap().domains.get_mut(name) {
            Some(domain) => domain.console_attached = true,
            None => bail!("there is no domain {name}"),
        }
        Ok(())
    }

    async fn destroy(&self, name: &str) -> Result<()> {
        self.power_off(name);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_vm_from_creation_to_destruction() {
        let fake = FakeHypervisor::default();
        let spec = || VmSpec::example("ubuntu24/20261129.29");
        let name = spec().name;
        fake.fail_creates(Some("no space"));
        assert!(fake.create_vm(spec()).await.is_err());
        fake.fail_creates(None);
        fake.create_vm(spec()).await.unwrap();
        fake.add_domain("other");
        assert!(fake.console_attached(&name) && !fake.console_attached("other"));

        let listed = fake.list_domains("kvmr-bm01-").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].state, DomainState::Running);

        fake.destroy(&name).await.unwrap();
        fake.destroy(&name).await.unwrap();
        assert!(fake.list_domains("kvmr-").await.unwrap().is_empty());
    }
}
