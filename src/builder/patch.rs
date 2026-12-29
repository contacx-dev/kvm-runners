//! Patches the upstream templates. Every patch asserts what it expects to find,
//! and fails with the file's name if it finds something else.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};

/// A fix that upstream has made since a release that is still the latest one of
/// its line. Without it, that release can't be built any more, because its
/// scripts look for the newest version of a tool.
struct Backport {
    /// In upstream's folder for Ubuntu images.
    file: &'static str,
    from: &'static str,
    to: &'static str,
}

const BACKPORTS: [Backport; 1] = [
    // Kotlin 2.5.0 has a second file that the old filter matches. Fixed upstream
    // in ubuntu24-arm64/20261213.212 and ubuntu26/20261214.36.
    Backport {
        file: "scripts/build/install-kotlin.sh",
        from: r#""contains(\"kotlin-compiler\") and endswith(\".zip\")""#,
        to: r#""test(\"/kotlin-compiler-[0-9][0-9.]*zip$\")""#,
    },
];

/// Applies the backports that this release still needs. Unlike the other
/// patches, one that finds nothing to replace is no error.
pub(super) fn backport_fixes(upstream: &Path) -> Result<()> {
    for fix in &BACKPORTS {
        let path = upstream.join(fix.file);
        let Ok(script) = fs::read_to_string(&path) else {
            continue;
        };
        if script.contains(fix.from) {
            tracing::info!(file = fix.file, "applying a later fix from upstream");
            fs::write(&path, script.replace(fix.from, fix.to))
                .with_context(|| format!("can't write {}", path.display()))?;
        }
    }
    Ok(())
}

/// Takes the place of the line that names upstream's Azure source. Packer
/// connects as soon as SSH is up. Without the wait, cloud-init could still
/// rewrite the apt sources after upstream's scripts have changed them.
const QEMU_SOURCE: &str = r#"  sources = ["source.qemu.image"]

  # Added by kvm-runners. Exit code 2 means finished, but with warnings.
  provisioner "shell" {
    inline = ["cloud-init status --wait || [ $? -eq 2 ]"]
  }
"#;

/// The end of upstream's last step on Azure.
const DEPROVISION: &str = "/usr/sbin/waagent -force -deprovision+user && ";
/// The same, but only where the Azure agent is installed.
const DEPROVISION_ON_AZURE: &str = "if [ -x /usr/sbin/waagent ] && [ -f /etc/waagent.conf ]; \
     then /usr/sbin/waagent -force -deprovision+user; fi && ";

/// Applies every patch that an upstream build file needs.
pub(super) fn patch_build_file(file: &str, build: &str, provisioners: &str) -> Result<String> {
    let build = use_qemu_source(file, build)?;
    let build = skip_deprovision_without_agent(file, &build)?;
    append_provisioners(file, &build, provisioners)
}

/// Builds from our source instead of the Azure one, and waits for cloud-init
/// first.
fn use_qemu_source(file: &str, build: &str) -> Result<String> {
    // Not the `sources = [` list of a file provisioner.
    let is_source = |line: &str| {
        line.trim_start()
            .strip_prefix("sources")
            .is_some_and(|rest| rest.trim_start().starts_with('='))
            && line.contains("\"source.azure-arm.image\"")
    };
    let found = build.lines().filter(|line| is_source(line)).count();
    if found != 1 {
        bail!("{file}: expected one `sources` line with source.azure-arm.image, but found {found}");
    }
    let lines = build.split_inclusive('\n');
    Ok(lines
        .map(|line| if is_source(line) { QEMU_SOURCE } else { line })
        .collect())
}

/// Upstream's arm64 files run the Azure agent without checking that it's there.
/// Changes nothing once they check for it, as the x64 files do.
fn skip_deprovision_without_agent(file: &str, build: &str) -> Result<String> {
    let bare = build.matches(DEPROVISION).count();
    let checked = build.matches(DEPROVISION_ON_AZURE).count();
    match (bare, checked) {
        (1, 0) => Ok(build.replace(DEPROVISION, DEPROVISION_ON_AZURE)),
        (0, 1) => Ok(build.to_owned()),
        _ => bail!(
            "{file}: expected one waagent step, but found {bare} without a check for the agent \
             and {checked} with one"
        ),
    }
}

/// Adds our provisioners at the end of the build block, which has to be the last
/// thing in the file.
pub(super) fn append_provisioners(file: &str, build: &str, provisioners: &str) -> Result<String> {
    let blocks = build
        .lines()
        .filter(|line| line.trim_end() == "build {")
        .count();
    if blocks != 1 {
        bail!("{file}: expected one `build {{` line, but found {blocks}");
    }
    let Some(body) = build.trim_end().strip_suffix("\n}") else {
        bail!("{file}: expected the build block's closing brace at the end of the file");
    };
    Ok(format!(
        "{}\n{}}}\n",
        body.trim_end(),
        provisioners.trim_end().to_owned() + "\n"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::ImageLine;

    /// The build file of every line, from the release that was the latest one on
    /// 2026-12-29.
    fn upstream_build_files() -> [(ImageLine, &'static str); 4] {
        macro_rules! fixture {
            ($path:literal) => {
                include_str!(concat!("../../tests/fixtures/runner-images/", $path))
            };
        }
        [
            (
                ImageLine::Ubuntu24,
                fixture!("ubuntu24/20261129.29/build.ubuntu-24_04.pkr.hcl"),
            ),
            (
                ImageLine::Ubuntu26,
                fixture!("ubuntu26/20261214.36/build.ubuntu-26_04.pkr.hcl"),
            ),
            (
                ImageLine::Ubuntu24Arm64,
                fixture!("ubuntu24-arm64/20261213.212/build.ubuntu-24_04-arm64.pkr.hcl"),
            ),
            (
                ImageLine::Ubuntu26Arm64,
                fixture!("ubuntu26-arm64/20261213.214/build.ubuntu-26_04-arm64.pkr.hcl"),
            ),
        ]
    }

    /// The lines that are only in `new`, and those only in `old`.
    fn changes<'a>(old: &'a str, new: &'a str) -> (Vec<&'a str>, Vec<&'a str>) {
        let only_in = |a: &'a str, b: &'a str| {
            let b: Vec<_> = b.lines().collect();
            a.lines().filter(|line| !b.contains(line)).collect()
        };
        (only_in(new, old), only_in(old, new))
    }

    #[test]
    fn upstream_build_files_change_only_where_they_must() {
        for (line, build) in upstream_build_files() {
            let patched = patch_build_file(line.build_file(), build, "\n  # ours\n").unwrap();
            let (added, removed) = changes(build, &patched);
            // The lines of ours that upstream's file doesn't have anywhere.
            let known: Vec<_> = build.lines().collect();
            let mut expected: Vec<_> = QEMU_SOURCE
                .lines()
                .filter(|line| !known.contains(line))
                .collect();
            // Only the arm64 files call the agent without a check.
            let unchecked = build.contains(&format!("\"{DEPROVISION}"));
            assert_eq!(
                unchecked,
                line.arch() == crate::arch::HostArch::Arm64,
                "{line}"
            );
            let waagent = format!(
                "    inline          = [\"sleep 30\", \"{DEPROVISION_ON_AZURE}export HISTSIZE=0 && \
                 sync\"]"
            );
            assert_eq!(patched.matches(waagent.as_str()).count(), 1, "{line}");
            if unchecked {
                expected.push(&waagent);
            }
            expected.push("  # ours");
            assert_eq!(added, expected, "{line}");
            // The Azure source, and the unchecked call of the agent.
            assert_eq!(removed.len(), 1 + usize::from(unchecked), "{line}");
            assert!(removed[0].contains("source.azure-arm.image"), "{line}");
            assert!(patched.ends_with("  }\n\n  # ours\n}\n"), "{line}");
        }
    }

    #[test]
    fn only_old_scripts_get_the_fixes() {
        let dir = tempfile::tempdir().unwrap();
        // A release without the script at all
        backport_fixes(dir.path()).unwrap();

        let script = dir.path().join(BACKPORTS[0].file);
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        let old = include_str!(
            "../../tests/fixtures/runner-images/ubuntu24/20261129.29/install-kotlin.sh"
        );
        fs::write(&script, old).unwrap();
        backport_fixes(dir.path()).unwrap();
        let fixed = fs::read_to_string(&script).unwrap();
        let (added, removed) = changes(old, &fixed);
        assert_eq!((added.len(), removed.len()), (1, 1));

        let new = include_str!(
            "../../tests/fixtures/runner-images/ubuntu24-arm64/20261213.212/install-kotlin.sh"
        );
        // The fix is upstream's own.
        assert!(added[0].contains(BACKPORTS[0].to) && new.contains(BACKPORTS[0].to));
        fs::write(&script, new).unwrap();
        backport_fixes(dir.path()).unwrap();
        assert_eq!(fs::read_to_string(&script).unwrap(), new);
    }

    #[test]
    fn a_checked_waagent_step_stays_as_it_is() {
        let (_, build) = upstream_build_files()[2];
        let patched = skip_deprovision_without_agent("f", build).unwrap();
        assert_ne!(patched, build);
        assert_eq!(
            skip_deprovision_without_agent("f", &patched).unwrap(),
            patched
        );
    }

    #[test]
    fn a_file_provisioners_sources_are_not_the_builds() {
        let build = "build {\n  sources=[\"source.azure-arm.image\"]\n  sources = [\n  ]\n}\n";
        assert_eq!(
            use_qemu_source("f", build).unwrap(),
            format!("build {{\n{QEMU_SOURCE}  sources = [\n  ]\n}}\n")
        );
    }

    #[test]
    fn upstream_changes_that_break_a_patch_are_errors() {
        let (line, build) = upstream_build_files()[0];
        let file = line.build_file();
        for (from, to, expected) in [
            (
                "source.azure-arm.image",
                "source.azure-new.image",
                "source.azure-arm.image",
            ),
            ("-deprovision+user", "-deprovision", "waagent"),
            ("build {", "build  {", "`build {`"),
        ] {
            let err = patch_build_file(file, &build.replace(from, to), "").unwrap_err();
            let err = err.to_string();
            assert!(err.starts_with(file) && err.contains(expected), "{err}");
        }
        let twice = format!("{build}{build}");
        assert!(patch_build_file(file, &twice, "").is_err());
    }

    #[test]
    fn provisioners_go_to_the_end_of_the_build_block() {
        let build = "locals {\n}\n\nbuild {\n  provisioner \"a\" {\n  }\n\n}\n\n";
        assert_eq!(
            append_provisioners("f", build, "\n  provisioner \"b\" {\n  }\n").unwrap(),
            "locals {\n}\n\nbuild {\n  provisioner \"a\" {\n  }\n\n  provisioner \"b\" {\n  }\n}\n"
        );
    }

    #[test]
    fn unexpected_files_are_refused() {
        for build in [
            "locals {\n}\n",
            "build {\n}\nbuild {\n}\n",
            "build {\n}\n# the end\n",
        ] {
            let err = append_provisioners("build.x.pkr.hcl", build, "").unwrap_err();
            assert!(
                err.to_string().starts_with("build.x.pkr.hcl: expected"),
                "{err}"
            );
        }
    }
}
