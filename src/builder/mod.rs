//! Builds images with Packer from the upstream templates (PLAN §7.3).

mod assets;
mod fetch;
mod finalize;
mod packer;
mod patch;

use std::fs::{self, DirBuilder, File};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use nix::sys::statvfs::statvfs;
use tokio_util::sync::CancellationToken;

use crate::arch::{HostArch, ImageLine};
use crate::config::{Config, IMAGE_DISK_GB, Profile};
use crate::files;
use crate::github::{Client, runner_asset};
use crate::images::{Catalog, ImageId, ImageMeta, Status};
use assets::PackerVars;
use packer::Packer;

/// Upstream's folder for Ubuntu images, inside the work folder.
const UPSTREAM_FOLDER: &str = "src/images/ubuntu";

pub struct Builder<'a> {
    pub config: &'a Config,
    pub client: &'a Client,
    pub arch: HostArch,
}

/// What a build has staged before Packer starts.
struct Prepared {
    templates: PathBuf,
    output: PathBuf,
    upstream_commit: String,
    runner_version: String,
    base_image_url: String,
    base_image_sha256: String,
}

impl Builder<'_> {
    /// Builds an image and puts it into the catalog with the status `built`.
    /// Returns its folder.
    pub async fn build(&self, id: &ImageId, cancel: &CancellationToken) -> Result<PathBuf> {
        let started = Instant::now();
        let data_dir = &self.config.data_dir;
        let catalog = Catalog::new(data_dir);
        fs::create_dir_all(data_dir)
            .with_context(|| format!("can't create {}", data_dir.display()))?;
        // Only one build runs on this host, in the service or from the command
        // line.
        let _lock = files::lock(&data_dir.join("build.lock"))?
            .context("another build is running on this host")?;
        if catalog.dir(id).exists() {
            bail!(
                "{} exists already. Delete it first to build it again",
                catalog.dir(id).display()
            );
        }
        let packer_version = self.preflight().await?;

        let work = data_dir
            .join("build")
            .join(format!("{}-{}", id.version.line, id.folder()));
        remove_dir(&work)?;
        // Only for this user, because it holds the build's SSH key.
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&work)
            .with_context(|| format!("can't create {}", work.display()))?;

        tracing::info!(image = %id, "build started");
        let result = async {
            let prepared = tokio::select! {
                prepared = self.prepare(id, &work) => prepared?,
                () = cancel.cancelled() => bail!("the build was cancelled"),
            };
            self.run_packer(&prepared, &work, cancel).await?;
            let staged = self
                .stage(id, prepared, &work, started, packer_version)
                .await?;
            catalog.insert(&staged.0, id, &staged.1)
        }
        .await;

        let result = result.map_err(|e| match keep_logs(&catalog, id, &work) {
            Some(log) => e.context(format!(
                "building {id} failed. Its log is {}",
                log.display()
            )),
            None => e.context(format!("building {id} failed")),
        });
        remove_dir(&work)?;
        let folder = result?;
        tracing::info!(image = %id, seconds = started.elapsed().as_secs(), "build finished");
        Ok(folder)
    }

    /// Checks what a build needs from the host. Returns Packer's version.
    async fn preflight(&self) -> Result<String> {
        let data_dir = &self.config.data_dir;
        let disk = statvfs(data_dir).context("can't read the free disk space")?;
        let free_gb = disk.blocks_available() as u64 * disk.fragment_size() as u64 / (1 << 30);
        let needed_gb = self.config.build.min_free_disk_gb;
        if free_gb < needed_gb {
            bail!(
                "{} has {free_gb} GB free, but build.min_free_disk_gb is {needed_gb}",
                data_dir.display()
            );
        }
        File::options()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .context("can't open /dev/kvm")?;
        Packer::version(&self.config.build.packer_bin, data_dir).await
    }

    /// Downloads and writes everything that Packer needs.
    async fn prepare(&self, id: &ImageId, work: &Path) -> Result<Prepared> {
        let line = id.version.line;
        let upstream_commit = self
            .client
            .tag_commit(&self.config.upstream.repo, &id.version.to_string())
            .await?;

        if id.profile == Profile::Full {
            tracing::info!("downloading the upstream source");
            let tarball = work.join("src.tar.gz");
            self.client
                .download_tarball(
                    &self.config.upstream.repo,
                    &id.version.to_string(),
                    &tarball,
                )
                .await?;
            let src = work.join("src");
            tokio::task::spawn_blocking(move || fetch::extract_tarball(&tarball, &src)).await??;
        }

        let release = self
            .client
            .runner_release(&self.config.build.runner_version)
            .await?;
        let asset = runner_asset(&release, self.arch)?;
        let runner_tarball = work.join("actions-runner.tar.gz");
        tracing::info!(asset = asset.name, "downloading the runner agent");
        self.client.download_runner(&asset, &runner_tarball).await?;

        let base_image_url = format!("{}/{}", line.cloud_image_folder(), line.cloud_image_name());
        let sums = self
            .client
            .public_text(&format!("{}/SHA256SUMS", line.cloud_image_folder()))
            .await?;
        let base_image_sha256 = find_checksum(&sums, &line.cloud_image_name())
            .with_context(|| {
                format!(
                    "Ubuntu's SHA256SUMS doesn't list {}",
                    line.cloud_image_name()
                )
            })?
            .to_owned();

        let ssh_key = work.join("ssh_key");
        files::run(
            Command::new("ssh-keygen")
                .args([
                    "-q",
                    "-t",
                    "ed25519",
                    "-N",
                    "",
                    "-C",
                    "kvm-runners-build",
                    "-f",
                ])
                .arg(&ssh_key),
        )?;
        let public_key = fs::read_to_string(ssh_key.with_extension("pub"))?;
        let seed = work.join("seed");
        assets::write_seed(&seed, public_key.trim())?;

        // Upstream's templates expect to sit in a folder next to its scripts.
        let templates = work.join(UPSTREAM_FOLDER).join("templates-kvm");
        let output = work.join("output");
        let vars = PackerVars {
            image_os: line.as_str(),
            image_version: &id.version.number(),
            os_disk_size_gb: IMAGE_DISK_GB,
            kvm_base_image_url: &base_image_url,
            kvm_base_image_checksum: &format!("sha256:{base_image_sha256}"),
            kvm_cpus: self.config.build.cpus,
            kvm_memory_mb: self.config.build.memory_mb,
            kvm_ssh_private_key_file: &ssh_key,
            kvm_seed_dir: &seed,
            kvm_runner_tarball: &runner_tarball,
            kvm_output_dir: &output,
            kvm_console_log: &work.join("console.log"),
        };
        match id.profile {
            Profile::Minimal => assets::write_minimal_templates(&templates, self.arch, &vars)?,
            Profile::Full => {
                let upstream = work.join(UPSTREAM_FOLDER);
                patch::backport_fixes(&upstream)?;
                assets::write_full_templates(&templates, &upstream.join("templates"), line, &vars)?
            }
        }
        Ok(Prepared {
            templates,
            output,
            upstream_commit,
            runner_version: release.tag_name.trim_start_matches('v').to_owned(),
            base_image_url,
            base_image_sha256,
        })
    }

    async fn run_packer(
        &self,
        prepared: &Prepared,
        work: &Path,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let packer = Packer {
            bin: &self.config.build.packer_bin,
            templates: &prepared.templates,
            data_dir: &self.config.data_dir,
            log: &work.join("build.log"),
            deadline: tokio::time::Instant::now() + self.config.build.timeout,
            cancel,
        };
        packer.run(&["init", "."]).await?;
        packer.run(&["validate", "."]).await?;
        packer
            .run(&[
                "build",
                "-color=false",
                "-timestamp-ui",
                "-on-error=cleanup",
                ".",
            ])
            .await
    }

    /// Puts the image's folder together inside the work folder.
    async fn stage(
        &self,
        id: &ImageId,
        prepared: Prepared,
        work: &Path,
        started: Instant,
        packer_version: String,
    ) -> Result<(PathBuf, ImageMeta)> {
        let staged = work.join("image");
        fs::create_dir(&staged)?;
        let disk = staged.join("disk.qcow2");
        fs::rename(prepared.output.join("disk.qcow2"), &disk)
            .context("Packer left no disk image")?;
        fs::rename(work.join("build.log"), staged.join("build.log"))
            .context("Packer left no log")?;
        if id.profile == Profile::Full {
            let upstream = work.join(UPSTREAM_FOLDER);
            for (from, to) in [
                (id.version.line.software_report(), "software-report.md"),
                ("software-report.json", "software-report.json"),
            ] {
                fs::rename(upstream.join(from), staged.join(to))
                    .with_context(|| format!("the build left no {from}"))?;
            }
        }
        tracing::info!("checking the disk image");
        let sealed = tokio::task::spawn_blocking(move || finalize::seal_disk(&disk)).await??;
        let meta = ImageMeta {
            tag: id.version.to_string(),
            profile: id.profile,
            status: Status::Built,
            built_at: Utc::now(),
            build_seconds: started.elapsed().as_secs(),
            upstream_commit: prepared.upstream_commit,
            runner_version: prepared.runner_version,
            base_image_url: prepared.base_image_url,
            base_image_sha256: prepared.base_image_sha256,
            packer_version,
            sha256: sealed.sha256,
            disk_bytes: sealed.bytes,
        };
        Ok((staged, meta))
    }
}

fn remove_dir(dir: &Path) -> Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("can't delete {}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// Saves the logs of a failed build. Returns the path of Packer's log, if there
/// is one.
fn keep_logs(catalog: &Catalog, id: &ImageId, work: &Path) -> Option<PathBuf> {
    let folder = catalog.failed_dir(id.version.line);
    let name = format!("{}-{}", id.folder(), Utc::now().format("%Y%m%dT%H%M%SZ"));
    let keep = |from: &str, to: String| -> Option<PathBuf> {
        let from = work.join(from);
        if !from.exists() {
            return None;
        }
        let to = folder.join(to);
        let copied = fs::create_dir_all(&folder).and_then(|()| fs::copy(&from, &to));
        match copied {
            Ok(_) => Some(to),
            Err(e) => {
                tracing::warn!("can't save {}: {e}", to.display());
                None
            }
        }
    };
    keep("console.log", format!("{name}.console.log"));
    keep("build.log", format!("{name}.log"))
}

/// Finds a file's checksum in the output of `sha256sum`.
fn find_checksum<'a>(sums: &'a str, file: &str) -> Option<&'a str> {
    sums.lines().find_map(|line| {
        let (sum, name) = line.split_once(' ')?;
        let is_sum = sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit());
        (is_sum && name.trim_start_matches([' ', '*']) == file).then_some(sum)
    })
}

/// Reads an image line and checks that this host can build it.
pub fn check_line(line: ImageLine, arch: HostArch) -> Result<()> {
    if line.arch() != arch {
        bail!(
            "{line} is for {} hosts, but this host is {arch}. Use {} instead",
            line.arch(),
            line.counterpart()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_are_found_by_the_whole_name() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let sums = format!("{a} *noble-amd64.img.manifest\n{b} *noble-amd64.img\nshort *x\n");
        assert_eq!(find_checksum(&sums, "noble-amd64.img"), Some(b.as_str()));
        assert_eq!(find_checksum(&sums, "noble-arm64.img"), None);
        assert_eq!(find_checksum(&sums, "x"), None);
        assert_eq!(
            find_checksum(&format!("{a}  text-mode"), "text-mode"),
            Some(a.as_str())
        );
    }

    #[test]
    fn logs_of_a_failed_build_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = Catalog::new(dir.path());
        let id = ImageId {
            version: "ubuntu24/20261129.29".parse().unwrap(),
            profile: Profile::Minimal,
        };
        assert_eq!(keep_logs(&catalog, &id, dir.path()), None);
        fs::write(dir.path().join("build.log"), "log").unwrap();
        let log = keep_logs(&catalog, &id, dir.path()).unwrap();
        assert!(log.starts_with(dir.path().join("images/ubuntu24/_failed")));
        assert_eq!(fs::read_to_string(log).unwrap(), "log");
        assert!(catalog.list(ImageLine::Ubuntu24).unwrap().is_empty());
    }

    #[test]
    fn lines_of_the_other_architecture_are_refused() {
        check_line(ImageLine::Ubuntu24, HostArch::X64).unwrap();
        let err = check_line(ImageLine::Ubuntu24, HostArch::Arm64).unwrap_err();
        assert!(err.to_string().contains("ubuntu24-arm64"), "{err}");
    }
}
