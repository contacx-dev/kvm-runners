//! Turns Packer's output into a catalog image.

use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};

use crate::files;

/// What is only known once the disk is finished.
pub(super) struct Disk {
    pub sha256: String,
    pub bytes: u64,
}

/// Checks the disk image and makes it read-only. It may take minutes, so run it
/// on a blocking thread.
///
/// The image isn't converted: that needs room for a second copy, and the build
/// has already given its free space back.
pub(super) fn seal_disk(disk: &Path) -> Result<Disk> {
    files::run(Command::new("qemu-img").args(["check", "-q"]).arg(disk))
        .context("the finished disk image is damaged")?;
    let sha256 = files::sha256(disk)?;
    let seal = || -> std::io::Result<u64> {
        fs::set_permissions(disk, PermissionsExt::from_mode(0o444))?;
        let file = File::open(disk)?;
        file.sync_all()?;
        Ok(file.metadata()?.blocks() * 512)
    };
    let bytes = seal().with_context(|| format!("can't seal {}", disk.display()))?;
    Ok(Disk { sha256, bytes })
}
