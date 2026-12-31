//! Startup checks that look at the host (PLAN §6). `HostFacts::probe` gathers
//! the facts and `check` judges them, so tests need no particular host.

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::arch::HostArch;
use crate::config::{Config, Report};
use crate::disk::Space;
use crate::hypervisor::libvirt;

#[derive(Debug, Clone)]
pub struct HostFacts {
    pub missing_programs: Vec<String>,
    pub missing_firmware: Vec<String>,
    /// Why `/dev/kvm` can't be opened, if it can't.
    pub kvm_error: Option<String>,
    pub uplink_exists: bool,
    /// Where `data_dir` is, or will be: the service creates it at its first start.
    pub free_disk_gb: Option<u64>,
    /// From libvirt, or why the connection to it doesn't work.
    pub capacity: Result<Capacity, String>,
}

#[derive(Debug, Clone, Copy)]
pub struct Capacity {
    pub cpus: u64,
    pub memory_mb: u64,
}

impl HostFacts {
    pub fn probe(config: &Config, arch: HostArch) -> Self {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let missing_programs = [
            config.build.packer_bin.as_str(),
            "xorriso",
            "qemu-img",
            arch.qemu_binary(),
        ]
        .into_iter()
        .filter(|program| !is_on_path(program, &path))
        .map(str::to_owned)
        .collect();
        let missing_firmware = arch
            .uefi()
            .iter()
            .flat_map(|uefi| [uefi.code, uefi.vars])
            .filter(|file| !Path::new(file).is_file())
            .map(str::to_owned)
            .collect();
        let uplink_exists = config
            .egress
            .uplink
            .as_ref()
            .is_some_and(|uplink| Path::new("/sys/class/net").join(uplink).exists());
        Self {
            missing_programs,
            missing_firmware,
            kvm_error: OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/kvm")
                .err()
                .map(|e| e.to_string()),
            uplink_exists,
            free_disk_gb: config
                .data_dir
                .ancestors()
                .find(|dir| dir.exists())
                .and_then(|dir| Space::of(dir).ok())
                .map(|space| space.available_gb()),
            capacity: libvirt::capacity(&config.libvirt.uri).map_err(|e| format!("{e:#}")),
        }
    }
}

/// `program` is a name to look up in `path`, or a path of its own.
fn is_on_path(program: &str, path: &OsStr) -> bool {
    let is_executable = |file: &Path| {
        file.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        return is_executable(Path::new(program));
    }
    std::env::split_paths(path).any(|dir| is_executable(&dir.join(program)))
}

pub fn check(config: &Config, facts: &HostFacts) -> Report {
    let mut report = Report::default();
    for program in &facts.missing_programs {
        report.error(format!(
            "{program} is not on PATH. Install the packages listed in INSTALL.md"
        ));
    }
    for file in &facts.missing_firmware {
        report.error(format!(
            "the UEFI firmware file {file} is missing. Install the package qemu-efi-aarch64"
        ));
    }
    if let Some(e) = &facts.kvm_error {
        report.error(format!(
            "/dev/kvm can't be opened: {e}. Turn on virtualization in the firmware, and add this \
             user to the kvm group"
        ));
    }
    // Only a warning: without its uplink a VM has no internet, which is safe.
    if config.egress.internet_only
        && !facts.uplink_exists
        && let Some(uplink) = &config.egress.uplink
    {
        report.warn(format!(
            "egress.uplink is {uplink:?}, but this host has no such interface, so VMs will have \
             no internet. List the interfaces with `ip -br link`"
        ));
    }
    // Only a warning: the pools keep running with the images they have.
    let needed_gb = config.build.min_free_disk_gb;
    if let Some(free_gb) = facts.free_disk_gb
        && free_gb < needed_gb
    {
        report.warn(format!(
            "{} has {free_gb} GB free, but an image build only starts with {needed_gb} GB \
             (build.min_free_disk_gb). INSTALL.md says how to check and enlarge the disk",
            config.data_dir.display()
        ));
    }
    match &facts.capacity {
        Ok(capacity) => check_capacity(config, *capacity, &mut report),
        Err(e) => report.error(format!(
            "{e}. Install libvirt-daemon-system, and add this user to the libvirt group"
        )),
    }
    report
}

/// Overcommitting may be on purpose, so it's only a warning.
fn check_capacity(config: &Config, capacity: Capacity, report: &mut Report) {
    let sum = |per_vm: fn(&crate::config::PoolConfig) -> u64| -> u64 {
        config
            .pools
            .iter()
            .map(|p| u64::from(p.size) * per_vm(p))
            .sum()
    };
    let cpus = sum(|p| p.vcpus.into()) + u64::from(config.build.cpus);
    let memory_mb = sum(|p| p.memory_mb) + config.build.memory_mb;
    if cpus > capacity.cpus {
        report.warn(format!(
            "all pools and a build together use {cpus} CPUs, but this host has {}",
            capacity.cpus
        ));
    }
    if memory_mb > capacity.memory_mb {
        report.warn(format!(
            "all pools and a build together use {memory_mb} MB of memory, but this host has {} MB",
            capacity.memory_mb
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Config {
        Config::parse(include_str!("../packaging/config.example.toml")).unwrap()
    }

    fn healthy() -> HostFacts {
        HostFacts {
            missing_programs: Vec::new(),
            missing_firmware: Vec::new(),
            kvm_error: None,
            uplink_exists: true,
            free_disk_gb: Some(100),
            capacity: Ok(Capacity {
                cpus: 24,
                memory_mb: 81920,
            }),
        }
    }

    #[test]
    fn a_healthy_host_passes() {
        let report = check(&example(), &healthy());
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    }

    #[test]
    fn missing_parts_are_errors() {
        let facts = HostFacts {
            missing_programs: vec!["packer".into()],
            missing_firmware: vec!["/usr/share/AAVMF/AAVMF_CODE.fd".into()],
            kvm_error: Some("Permission denied".into()),
            ..healthy()
        };
        let errors = check(&example(), &facts).errors;
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(errors[0].contains("packer is not on PATH"));
        assert!(errors[1].contains("qemu-efi-aarch64"));
        assert!(errors[2].contains("Permission denied"));
    }

    #[test]
    fn a_missing_uplink_is_a_warning() {
        let facts = HostFacts {
            uplink_exists: false,
            ..healthy()
        };
        let report = check(&example(), &facts);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.warnings[0].contains("eno1"), "{:?}", report.warnings);

        let mut config = example();
        config.egress.internet_only = false;
        assert!(check(&config, &facts).warnings.is_empty());
    }

    /// Ubuntu's installer gives `/` only 100 GB of a larger disk by default.
    #[test]
    fn too_little_disk_space_is_a_warning() {
        let facts = HostFacts {
            free_disk_gb: Some(85),
            ..healthy()
        };
        let report = check(&example(), &facts);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].contains("85 GB free"));
        assert!(report.warnings[0].contains("100 GB"));
    }

    /// The example needs 4 × 4 + 8 CPUs and 4 × 16384 + 16384 MB.
    #[test]
    fn overcommitting_is_a_warning() {
        let facts = HostFacts {
            capacity: Ok(Capacity {
                cpus: 23,
                memory_mb: 81919,
            }),
            ..healthy()
        };
        let report = check(&example(), &facts);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.warnings.len(), 2, "{:?}", report.warnings);
        assert!(report.warnings[0].contains("24 CPUs"));
        assert!(report.warnings[1].contains("81920 MB"));
    }

    #[test]
    fn programs_are_found_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("tool");
        std::fs::write(&tool, "").unwrap();
        let path = dir.path().as_os_str();
        assert!(!is_on_path("tool", path), "not executable yet");
        std::fs::set_permissions(&tool, PermissionsExt::from_mode(0o755)).unwrap();
        assert!(is_on_path("tool", path));
        assert!(is_on_path(tool.to_str().unwrap(), OsStr::new("")));
        assert!(!is_on_path("other", path));
    }
}
