//! Keeps the statuses of the images right, and deletes old ones (PLAN §7.4).

use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::Result;
use chrono::Utc;
use tracing::{info, warn};

use super::execute::Executor;
use super::rollout::Rollout;
use crate::arch::ImageLine;
use crate::config::Config;
use crate::images::{ImageId, ImageMeta, Status};
use crate::state::{State, StateStore};
use crate::upstream::ImageVersion;

impl Rollout {
    pub async fn tidy(&self) -> Result<()> {
        let config = self.config.clone();
        let executor = self.executor.clone();
        let state = self.state.clone();
        let disks = executor.hypervisor.disks_in_use().await?;
        tokio::task::spawn_blocking(move || tidy(&config, &executor, &state, &disks)).await?
    }
}

fn tidy(
    config: &Config,
    executor: &Executor,
    state: &StateStore,
    disks_in_use: &HashSet<PathBuf>,
) -> Result<()> {
    for line in ImageLine::ALL {
        update_statuses(config, executor, state, line)?;
        delete_old_images(config, executor, state, disks_in_use, line)?;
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
    disks_in_use: &HashSet<PathBuf>,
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
    // Nobody can activate an image while the state is locked.
    state.update(|state| {
        let in_use = InUse::new(config, state);
        let candidates = deletable(&images, |image| {
            in_use.contains(image)
                || with_vms.contains(image)
                // `vm.json` says it already. But a VM can't live without it.
                || disks_in_use.contains(&executor.catalog.disk(image))
        });
        for image in candidates.into_iter().take(too_many) {
            if let Err(e) = executor.catalog.remove(&image) {
                warn!("{e:#}");
                continue;
            }
            info!(%image, "deleted an old image");
            if in_use.newest_active(line) < Some(image.version) {
                // Someone went back to an older image. Without this, the next
                // check would build this one again.
                state.give_up(&image, Utc::now());
            }
        }
        Ok(())
    })
}

/// The images of all VMs with a folder, including those that end just now and
/// those of `debug spawn`.
fn images_with_vms(executor: &Executor) -> Result<HashSet<ImageId>> {
    let records = executor.vms.list()?;
    Ok(records.into_iter().map(|record| record.image).collect())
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
}
