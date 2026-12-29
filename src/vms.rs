//! The VM folders under `vms/`: the service's own record of its VMs (D6, D9).

use std::ffi::OsStr;
use std::fs::{self, DirBuilder, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::files;
use crate::images::ImageId;

const RECORD: &str = "vm.json";

/// `kvmr-<host_id>-`: how a host finds its own VMs and runners (D21).
pub fn prefix(host_id: &str) -> String {
    format!("kvmr-{host_id}-")
}

/// The VM that tests a new image. The pools' prefix doesn't match it, so the
/// reconciler leaves it alone.
pub fn canary_prefix(host_id: &str) -> String {
    format!("canary-{host_id}-")
}

/// The VMs of `kvm-runners debug spawn`.
pub fn debug_prefix(host_id: &str) -> String {
    format!("debug-{host_id}-")
}

pub fn new_debug_name(host_id: &str) -> String {
    format!("{}{:08x}", debug_prefix(host_id), rand::random::<u32>())
}

pub fn new_canary_name(host_id: &str) -> String {
    format!("{}{:08x}", canary_prefix(host_id), rand::random::<u32>())
}

pub fn new_name(host_id: &str, pool: &str) -> String {
    format!("{}{pool}-{:08x}", prefix(host_id), rand::random::<u32>())
}

/// `vm.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmRecord {
    pub name: String,
    pub pool: String,
    pub image: ImageId,
    pub runner_id: u64,
    pub created_at: DateTime<Utc>,
}

/// The folder of one VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmFolder(PathBuf);

impl VmFolder {
    #[cfg(test)]
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
    pub fn overlay(&self) -> PathBuf {
        self.0.join("overlay.qcow2")
    }
    pub fn seed(&self) -> PathBuf {
        self.0.join("seed.iso")
    }
    pub fn console(&self) -> PathBuf {
        self.0.join("console.log")
    }
    /// The UEFI variables of the VM. Only on arm64.
    pub fn nvram(&self) -> PathBuf {
        self.0.join("nvram.fd")
    }

    /// Lets QEMU, which runs as another user, open the files in the folder by
    /// name. Until then, only the service's user gets in. Afterwards, the files'
    /// own modes protect them.
    pub fn open_to_qemu(&self) -> Result<()> {
        fs::set_permissions(&self.0, Permissions::from_mode(0o711))
            .with_context(|| format!("can't change the mode of {}", self.0.display()))
    }
}

pub struct VmStore {
    root: PathBuf,
}

impl VmStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("vms"),
        }
    }

    pub fn folder(&self, name: &str) -> VmFolder {
        VmFolder(self.root.join(name))
    }

    /// Creates the folder of a new VM. It appears with its `vm.json` in it, or
    /// not at all.
    pub fn create(&self, record: &VmRecord) -> Result<VmFolder> {
        let folder = self.folder(&record.name);
        let new = self.root.join(format!(".new-{}", record.name));
        let create = || -> Result<()> {
            fs::create_dir_all(&self.root)?;
            DirBuilder::new().mode(0o700).create(&new)?;
            files::write_atomic(&new.join(RECORD), &serde_json::to_vec_pretty(record)?)?;
            Ok(fs::rename(&new, folder.path())?)
        };
        create().with_context(|| format!("can't create {}", folder.path().display()))?;
        Ok(folder)
    }

    pub fn get(&self, name: &str) -> Result<Option<VmRecord>> {
        let path = self.root.join(name).join(RECORD);
        match fs::read(&path) {
            Ok(text) => serde_json::from_slice(&text)
                .map(Some)
                .with_context(|| format!("can't parse {}", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("can't read {}", path.display())),
        }
    }

    /// All VMs that have a folder, sorted by name.
    pub fn list(&self) -> Result<Vec<VmRecord>> {
        let mut records = Vec::new();
        for name in self.names()? {
            if !name.starts_with('.')
                && let Some(record) = self.get(&name)?
            {
                records.push(record);
            }
        }
        records.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(records)
    }

    /// Deletes a VM's folder. Succeeds if it's gone already.
    pub fn remove(&self, name: &str) -> Result<()> {
        // If this stops halfway, no folder without its vm.json is left.
        let removed = self.root.join(format!(".removed-{name}"));
        match fs::rename(self.root.join(name), &removed) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("can't delete the folder of {name}")),
        }
        fs::remove_dir_all(&removed).with_context(|| format!("can't delete {}", removed.display()))
    }

    /// Deletes what a crash in `create` or `remove` left behind. Call it only
    /// before any VMs are created or removed.
    pub fn clean_up(&self) -> Result<()> {
        for name in self.names()? {
            if name.starts_with(".new-") || name.starts_with(".removed-") {
                let folder = self.root.join(name);
                fs::remove_dir_all(&folder)
                    .with_context(|| format!("can't delete {}", folder.display()))?;
            }
        }
        Ok(())
    }

    /// The names of all folders, also of those without a `vm.json`.
    pub fn names(&self) -> Result<Vec<String>> {
        let read = || match fs::read_dir(&self.root) {
            Ok(entries) => entries
                .map(|entry| Ok(entry?.file_name()))
                .collect::<std::io::Result<Vec<_>>>(),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        };
        let names = read().with_context(|| format!("can't read {}", self.root.display()))?;
        Ok(names
            .iter()
            .filter_map(|name| OsStr::to_str(name))
            .map(str::to_owned)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: &str) -> VmRecord {
        VmRecord {
            name: name.into(),
            pool: "ubuntu24".into(),
            image: "ubuntu24/20261129.29".parse().unwrap(),
            runner_id: 7,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn names_are_unique_and_fit_a_hostname() {
        let name = new_name("abcdefghijkl", &"p".repeat(32));
        assert_eq!(name.len(), 59);
        assert!(name.starts_with(&prefix("abcdefghijkl")));
        assert_ne!(new_name("a", "b"), new_name("a", "b"));
    }

    #[test]
    fn a_vm_from_creation_to_removal() {
        let dir = tempfile::tempdir().unwrap();
        let store = VmStore::new(dir.path());
        assert!(store.list().unwrap().is_empty());

        let (a, b) = (record("a"), record("b"));
        store.create(&b).unwrap();
        let folder = store.create(&a).unwrap();
        assert_eq!(store.list().unwrap(), [a.clone(), b.clone()]);
        assert!(store.create(&a).is_err(), "the name is taken");

        let mode = |folder: &VmFolder| folder.path().metadata().unwrap().permissions().mode();
        assert_eq!(mode(&folder) & 0o777, 0o700);
        folder.open_to_qemu().unwrap();
        assert_eq!(mode(&folder) & 0o777, 0o711);

        fs::write(folder.overlay(), "disk").unwrap();
        store.remove("a").unwrap();
        store.remove("a").unwrap();
        assert_eq!(store.get("a").unwrap(), None);
        assert_eq!(store.list().unwrap(), [b]);
    }

    #[test]
    fn leftovers_of_a_crash_are_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let store = VmStore::new(dir.path());
        store.clean_up().unwrap();
        store.create(&record("a")).unwrap();
        for leftover in [".new-b", ".removed-c"] {
            fs::create_dir(dir.path().join("vms").join(leftover)).unwrap();
        }
        assert_eq!(store.list().unwrap().len(), 1);
        store.clean_up().unwrap();
        assert_eq!(store.names().unwrap(), ["a"]);
    }
}
