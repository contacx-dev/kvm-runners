//! The cloud-init seed ISO that gives a VM its name and its JIT config (D7).

use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use serde_json::json;

use super::VmSpec;
use crate::files;

/// Writes the ISO. The JIT config is in it, so the caller has to keep other
/// users out of its folder.
pub fn write_iso(spec: &VmSpec, iso: &Path) -> Result<()> {
    let folder = iso.with_extension("tmp");
    DirBuilder::new()
        .mode(0o700)
        .create(&folder)
        .with_context(|| format!("can't create {}", folder.display()))?;
    fs::write(folder.join("meta-data"), meta_data(&spec.name))?;
    fs::write(folder.join("user-data"), user_data(spec))?;
    files::run(
        Command::new("xorriso")
            .args(["-as", "mkisofs", "-quiet", "-V", "cidata", "-J", "-r", "-o"])
            .arg(iso)
            .arg(&folder),
    )?;
    fs::remove_dir_all(&folder).with_context(|| format!("can't delete {}", folder.display()))
}

// cloud-init reads YAML, and JSON is YAML. So serde does all the escaping.

fn meta_data(name: &str) -> String {
    pretty(&json!({ "instance-id": name, "local-hostname": name }))
}

fn user_data(spec: &VmSpec) -> String {
    let mut data = json!({
        // Without this, cloud-init creates its default user.
        "users": [],
        "write_files": [{
            "path": "/run/kvm-runner/jitconfig",
            "permissions": "0600",
            "content": spec.jit_config.expose(),
        }],
    });
    if spec.swap_gb > 0 {
        let size = format!("{}G", spec.swap_gb);
        data["swap"] = json!({ "filename": "/swapfile", "size": size, "maxsize": size });
    }
    format!("#cloud-config\n{}", pretty(&data))
}

fn pretty(value: &serde_json::Value) -> String {
    format!("{value:#}\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::Secret;

    fn spec(jit_config: &str, swap_gb: u64) -> VmSpec {
        VmSpec {
            jit_config: Secret::new(jit_config),
            swap_gb,
            ..VmSpec::example("ubuntu24/20261129.29")
        }
    }

    #[test]
    fn cloud_init_files() {
        let spec = VmSpec::example("ubuntu24/20261129.29");
        insta::assert_snapshot!(format!(
            "--- meta-data\n{}--- user-data\n{}",
            meta_data(&spec.name),
            user_data(&spec)
        ));
    }

    #[test]
    fn no_swap() {
        assert!(!user_data(&spec("x", 0)).contains("swap"));
    }

    #[test]
    fn odd_values_are_escaped() {
        let odd = "a\"b\\c\n- d: 'e'";
        let data = user_data(&spec(odd, 0));
        let json: serde_json::Value =
            serde_json::from_str(data.strip_prefix("#cloud-config\n").unwrap()).unwrap();
        assert_eq!(json["write_files"][0]["content"], odd);
    }

    #[test]
    fn the_iso_holds_both_files_and_leaves_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("seed.iso");
        write_iso(&spec("the-jit-config", 0), &iso).unwrap();
        let listing = files::run(Command::new("xorriso").args(["-indev"]).arg(&iso).args([
            "-pvd_info",
            "-find",
            "/",
        ]))
        .unwrap();
        for expected in ["cidata", "'/meta-data'", "'/user-data'"] {
            assert!(listing.contains(expected), "{listing}");
        }
        let left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["seed.iso"]);
    }
}
