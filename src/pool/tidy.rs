//! Keeps the statuses of the images right, and deletes old ones (PLAN §7.4).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use chrono::Utc;
use tracing::{info, warn};

use super::execute::Executor;
use super::rollout::Rollout;
use crate::arch::ImageLine;
use crate::config::Config;
use crate::files;
use crate::images::{ImageId, ImageMeta, Status};
use crate::state::{State, StateStore};
use crate::upstream::ImageVersion;

impl Rollout {
    pub async fn tidy(&self) -> Result<()> {
        let config = self.config.clone();
        let executor = self.executor.clone();
        let state = self.state.clone();
        tokio::task::spawn_blocking(move || tidy(&config, &executor, &state)).await?
    }
}

fn tidy(config: &Config, executor: &Executor, state: &StateStore) -> Result<()> {
    for line in ImageLine::ALL {
        update_statuses(config, executor, state, line)?;
        delete_old_images(config, executor, state, line)?;
        executor.catalog.clean_up(line)?;
    }
    Ok(())
}

/// The images that the pools in the config use, and the ones to go back to.
struct InUse {
    active: HashSet<ImageId>,
    previous: HashSet<ImageId>,
}

impl InUse {
    fn new(config: &Config, state: &State) -> Self {
        let pools = || {
            let configured = config.pools.iter();
            configured.filter_map(|pool| state.pools.get(&pool.name))
        };
        Self {
            active: pools().filter_map(|pool| pool.active).collect(),
            previous: pools().filter_map(|pool| pool.previous).collect(),
        }
    }

    fn contains(&self, image: &ImageId) -> bool {
        self.active.contains(image) || self.previous.contains(image)
    }

    fn newest_active(&self, line: ImageLine) -> Option<ImageVersion> {
        let versions = self.active.iter().map(|image| image.version);
        versions
            .filter(|version| version.line == line)
            .max_by_key(|version| (version.date, version.build))
    }
}

/// An image without VMs that no pool uses any more is retired.
fn update_statuses(
    config: &Config,
    executor: &Executor,
    state: &StateStore,
    line: ImageLine,
) -> Result<()> {
    let with_vms = images_with_vms(executor)?;
    let in_use = InUse::new(config, &state.get());
    for (image, meta) in executor.catalog.list(line)? {
        let is_active = in_use.active.contains(&image);
        let status = match meta.status {
            Status::Active if !is_active && !with_vms.contains(&image) => Status::Retired,
            Status::Failed | Status::Active => continue,
            _ if is_active => Status::Active,
            _ => continue,
        };
        info!(%image, "the image is now {}", status.as_str());
        executor.catalog.mark(&image, status)?;
    }
    Ok(())
}

/// The images that could go, first to last. Images that may still go live stay
/// until a newer one has passed its test.
fn deletable(images: &[(ImageId, ImageMeta)], in_use: impl Fn(&ImageId) -> bool) -> Vec<ImageId> {
    let candidates = || {
        let images = images.iter();
        images.filter(|(image, meta)| !meta.status.is_pending() && !in_use(image))
    };
    let failed = candidates().filter(|(_, meta)| meta.status == Status::Failed);
    let others = candidates().filter(|(_, meta)| meta.status != Status::Failed);
    failed.chain(others).map(|(image, _)| *image).collect()
}

fn delete_old_images(
    config: &Config,
    executor: &Executor,
    state: &StateStore,
    line: ImageLine,
) -> Result<()> {
    let images = executor.catalog.list(line)?;
    let too_many = images
        .len()
        .saturating_sub(config.build.keep_images as usize);
    if too_many == 0 {
        return Ok(());
    }
    let with_vms = images_with_vms(executor)?;
    let in_use = InUse::new(config, &state.get());
    let candidates = deletable(&images, |image| {
        in_use.contains(image) || with_vms.contains(image)
    });
    if candidates.is_empty() {
        return Ok(());
    }
    // `vm.json` says it already. But without its image, a disk is lost.
    let backing_files = backing_files(executor.vms.root())?;
    for image in candidates.into_iter().take(too_many) {
        if backing_files.contains(&executor.catalog.disk(&image)) {
            warn!(%image, "not deleting the image, because the disk of a VM is based on it");
            continue;
        }
        // Nobody can activate it while the state is locked.
        let deleted = state.update(|state| {
            let in_use = InUse::new(config, state);
            if in_use.contains(&image) {
                return Ok(false);
            }
            if in_use.newest_active(line) < Some(image.version) {
                // Someone went back to an older image. Without this, the next
                // check would build this one again.
                state.give_up(&image, Utc::now());
            }
            executor.catalog.remove(&image)?;
            Ok(true)
        })?;
        if deleted {
            info!(%image, "deleted an old image");
        }
    }
    Ok(())
}

/// The images of all VMs with a folder, including those that end just now and
/// those of `debug spawn`.
fn images_with_vms(executor: &Executor) -> Result<HashSet<ImageId>> {
    let records = executor.vms.list()?;
    Ok(records.into_iter().map(|record| record.image).collect())
}

/// The images that the disks in the VM folders are based on.
fn backing_files(vms: &Path) -> Result<HashSet<PathBuf>> {
    let mut files = HashSet::new();
    let folders = match std::fs::read_dir(vms) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(files),
        folders => folders.with_context(|| format!("can't read {}", vms.display()))?,
    };
    for folder in folders {
        let overlay = folder?.path().join("overlay.qcow2");
        if !overlay.exists() {
            continue;
        }
        let output = files::run(
            Command::new("qemu-img")
                // -U, because a running VM holds a lock on it.
                .args(["info", "-U", "--output=json"])
                .arg(&overlay),
        );
        let output = match output {
            Ok(output) => output,
            // The VM is gone by now.
            Err(_) if !overlay.exists() => continue,
            Err(e) => return Err(e),
        };
        let info: serde_json::Value = serde_json::from_str(&output)?;
        if let Some(file) = info["full-backing-filename"].as_str() {
            files.insert(PathBuf::from(file));
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Profile;

    fn image(number: &str) -> ImageId {
        ImageId {
            version: format!("ubuntu24/{number}").parse().unwrap(),
            profile: Profile::Full,
        }
    }

    fn meta(status: Status) -> ImageMeta {
        ImageMeta {
            tag: String::new(),
            profile: Profile::Full,
            status,
            built_at: Utc::now(),
            build_seconds: 0,
            upstream_commit: String::new(),
            runner_version: String::new(),
            base_image_url: String::new(),
            base_image_sha256: String::new(),
            packer_version: String::new(),
            sha256: String::new(),
            disk_bytes: 0,
        }
    }

    #[test]
    fn failed_images_go_first_and_waiting_ones_stay() {
        let images = [
            ("20261101.1", Status::Retired),
            ("20261108.1", Status::Retired),
            ("20261115.1", Status::Active),
            ("20261122.1", Status::Failed),
            ("20261129.1", Status::Built),
            ("20261206.1", Status::Ready),
        ]
        .map(|(number, status)| (image(number), meta(status)));
        let in_use = |id: &ImageId| *id == image("20261115.1");
        let expected = ["20261122.1", "20261101.1", "20261108.1"].map(image);
        assert_eq!(deletable(&images, in_use), expected);
    }

    #[test]
    fn the_disks_of_vms_name_their_images() {
        let dir = tempfile::tempdir().unwrap();
        let vms = dir.path().join("vms");
        assert!(backing_files(&vms).unwrap().is_empty());
        let base = dir.path().join("disk.qcow2");
        let create = |args: &[&str], file: &Path| {
            let mut command = Command::new("qemu-img");
            files::run(
                command
                    .args(["create", "-q", "-f", "qcow2"])
                    .args(args)
                    .arg(file),
            )
        };
        std::fs::create_dir_all(vms.join("a")).unwrap();
        std::fs::create_dir_all(vms.join("without-a-disk")).unwrap();
        files::run(
            Command::new("qemu-img")
                .args(["create", "-q", "-f", "qcow2"])
                .arg(&base)
                .arg("1M"),
        )
        .unwrap();
        let backing = base.to_str().unwrap();
        create(
            &["-F", "qcow2", "-b", backing],
            &vms.join("a/overlay.qcow2"),
        )
        .unwrap();
        assert_eq!(backing_files(&vms).unwrap(), HashSet::from([base]));
    }
}
