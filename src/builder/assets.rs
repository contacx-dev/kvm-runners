//! The Packer and guest files that a build adds to the upstream tree.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use minijinja::context;
use serde::Serialize;

use super::patch;
use crate::arch::{HostArch, ImageLine};
use crate::templates::render;

const PLUGINS: &str = include_str!("../../assets/packer/plugins.pkr.hcl");
const SOURCE: &str = include_str!("../../assets/packer/source.qemu.pkr.hcl.j2");
const VARIABLES: &str = include_str!("../../assets/packer/variable.kvm.pkr.hcl");
const PROVISIONERS: &str = include_str!("../../assets/packer/provisioners.kvm.hcl");
const MINIMAL_BUILD: &str = include_str!("../../assets/packer/build.minimal.pkr.hcl");
const USER_DATA: &str = include_str!("../../assets/packer/build-user-data.yaml.j2");

/// Files for the build VM, in the folder `kvm` next to the templates.
const GUEST_FILES: [(&str, &str); 4] = [
    (
        "finalize.sh",
        include_str!("../../assets/guest/finalize.sh"),
    ),
    ("minimal.sh", include_str!("../../assets/guest/minimal.sh")),
    (
        "runner-bootstrap.service",
        include_str!("../../assets/guest/runner-bootstrap.service"),
    ),
    (
        "runner-bootstrap.sh",
        include_str!("../../assets/guest/runner-bootstrap.sh"),
    ),
];

/// The values of the Packer variables. The names are those in the templates.
#[derive(Debug, Serialize)]
pub(super) struct PackerVars<'a> {
    pub image_os: &'a str,
    pub image_version: &'a str,
    pub os_disk_size_gb: u64,
    pub kvm_base_image_url: &'a str,
    pub kvm_base_image_checksum: &'a str,
    pub kvm_cpus: u32,
    pub kvm_memory_mb: u64,
    pub kvm_ssh_private_key_file: &'a Path,
    pub kvm_seed_dir: &'a Path,
    pub kvm_runner_tarball: &'a Path,
    pub kvm_output_dir: &'a Path,
    pub kvm_console_log: &'a Path,
}

fn source(arch: HostArch) -> Result<String> {
    render(
        "source.qemu.pkr.hcl",
        SOURCE,
        context! {
            qemu_binary => arch.qemu_binary(),
            machine_type => arch.machine_type(),
            uefi => arch.uefi().map(|uefi| context! { code => uefi.code, vars => uefi.vars }),
        },
    )
}

/// cloud-init's user-data for the build VM.
fn user_data(ssh_public_key: &str) -> Result<String> {
    render("user-data", USER_DATA, context! { ssh_public_key })
}

/// Writes the cloud-init files that give the build's SSH key access to the VM.
pub(super) fn write_seed(folder: &Path, ssh_public_key: &str) -> Result<()> {
    write(folder, "user-data", &user_data(ssh_public_key)?)?;
    write(folder, "meta-data", "instance-id: kvm-runners-build\n")
}

/// Fills the template folder of a minimal build.
pub(super) fn write_minimal_templates(
    folder: &Path,
    arch: HostArch,
    vars: &PackerVars,
) -> Result<()> {
    write_shared_templates(folder, arch, vars)?;
    write(
        folder,
        "build.minimal.pkr.hcl",
        &patch::append_provisioners("build.minimal.pkr.hcl", MINIMAL_BUILD, PROVISIONERS)?,
    )
}

/// The upstream files that a full build takes over unchanged. Not
/// `source.ubuntu.pkr.hcl`: its plugins for Azure and AWS aren't installed.
const UPSTREAM_TEMPLATES: [&str; 2] = ["variable.ubuntu.pkr.hcl", "locals.ubuntu.pkr.hcl"];

/// Fills the template folder of a full build from upstream's `templates`.
pub(super) fn write_full_templates(
    folder: &Path,
    upstream: &Path,
    line: ImageLine,
    vars: &PackerVars,
) -> Result<()> {
    let read = |name: &str| {
        fs::read_to_string(upstream.join(name))
            .with_context(|| format!("the upstream release has no usable {name}"))
    };
    write_shared_templates(folder, line.arch(), vars)?;
    for name in UPSTREAM_TEMPLATES {
        write(folder, name, &read(name)?)?;
    }
    let build = line.build_file();
    write(
        folder,
        build,
        &patch::patch_build_file(build, &read(build)?, PROVISIONERS)?,
    )
}

/// Writes what both profiles need besides their build file.
fn write_shared_templates(folder: &Path, arch: HostArch, vars: &PackerVars) -> Result<()> {
    write(folder, "plugins.pkr.hcl", PLUGINS)?;
    write(folder, "source.qemu.pkr.hcl", &source(arch)?)?;
    write(folder, "variable.kvm.pkr.hcl", VARIABLES)?;
    // Packer reads files with this suffix by itself.
    write(
        folder,
        "kvm.auto.pkrvars.json",
        &serde_json::to_string_pretty(vars)?,
    )?;
    for (name, content) in GUEST_FILES {
        write(&folder.join("kvm"), name, content)?;
    }
    Ok(())
}

fn write(folder: &Path, name: &str, content: &str) -> Result<()> {
    let path = folder.join(name);
    fs::create_dir_all(folder)
        .and_then(|()| fs::write(&path, content))
        .with_context(|| format!("can't write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_for_x64() {
        insta::assert_snapshot!(source(HostArch::X64).unwrap());
    }

    #[test]
    fn source_for_arm64() {
        insta::assert_snapshot!(source(HostArch::Arm64).unwrap());
    }

    #[test]
    fn build_user_data() {
        insta::assert_snapshot!(user_data("ssh-ed25519 AAAAexample build").unwrap());
    }

    #[test]
    fn a_full_build_gets_only_the_files_it_needs() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/runner-images");
        let dir = tempfile::tempdir().unwrap();
        let path = Path::new("/x");
        let vars = PackerVars {
            image_os: "ubuntu24",
            image_version: "20261129.29",
            os_disk_size_gb: 85,
            kvm_base_image_url: "",
            kvm_base_image_checksum: "",
            kvm_cpus: 4,
            kvm_memory_mb: 4096,
            kvm_ssh_private_key_file: path,
            kvm_seed_dir: path,
            kvm_runner_tarball: path,
            kvm_output_dir: path,
            kvm_console_log: path,
        };
        let upstream = fixtures.join("ubuntu24/20261129.29");
        write_full_templates(dir.path(), &upstream, ImageLine::Ubuntu24, &vars).unwrap();
        let mut names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "build.ubuntu-24_04.pkr.hcl",
                "kvm",
                "kvm.auto.pkrvars.json",
                "locals.ubuntu.pkr.hcl",
                "plugins.pkr.hcl",
                "source.qemu.pkr.hcl",
                "variable.kvm.pkr.hcl",
                "variable.ubuntu.pkr.hcl",
            ]
        );

        let err = write_full_templates(dir.path(), &upstream, ImageLine::Ubuntu26, &vars);
        let err = err.unwrap_err().to_string();
        assert!(err.contains("build.ubuntu-26_04.pkr.hcl"), "{err}");
    }

    #[test]
    fn minimal_build_file() {
        insta::assert_snapshot!(
            patch::append_provisioners("build.minimal.pkr.hcl", MINIMAL_BUILD, PROVISIONERS)
                .unwrap()
        );
    }
}
