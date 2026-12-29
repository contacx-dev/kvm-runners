//! The space on the disk that holds `data_dir`.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use nix::sys::statvfs::statvfs;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::notify::{Event, Notifier};

const INTERVAL: Duration = Duration::from_secs(60);
/// People are told once it's this full, and again only after it went below the
/// second number.
const ALMOST_FULL_PERCENT: u64 = 85;
const FINE_AGAIN_PERCENT: u64 = 80;

/// In bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    pub size: u64,
    /// For users other than root.
    pub available: u64,
}

impl Space {
    pub fn of(path: &Path) -> Result<Self> {
        let disk = statvfs(path)
            .with_context(|| format!("can't read the free disk space of {}", path.display()))?;
        let unit = disk.fragment_size() as u64;
        Ok(Self {
            size: disk.blocks() as u64 * unit,
            available: disk.blocks_available() as u64 * unit,
        })
    }

    pub fn available_gb(&self) -> u64 {
        self.available >> 30
    }

    fn used_percent(&self) -> u64 {
        100 - self.available * 100 / self.size.max(1)
    }
}

/// When a disk is full, libvirt pauses the VMs on it in the middle of their jobs.
#[derive(Default)]
struct Alarm {
    raised: bool,
}

impl Alarm {
    /// Returns whether to tell people.
    fn look(&mut self, space: Space) -> bool {
        let used = space.used_percent();
        let before = self.raised;
        self.raised = used >= ALMOST_FULL_PERCENT || before && used >= FINE_AGAIN_PERCENT;
        self.raised && !before
    }
}

pub async fn watch(data_dir: &Path, notifier: Notifier, cancel: CancellationToken) {
    let mut alarm = Alarm::default();
    loop {
        match Space::of(data_dir) {
            Ok(space) if alarm.look(space) => {
                let message = format!(
                    "The disk with {} is {}% full, with {} GiB left. Once it's full, VMs stop in \
                     the middle of their jobs.",
                    data_dir.display(),
                    space.used_percent(),
                    space.available_gb()
                );
                warn!("{message}");
                notifier.send(Event::new("disk_almost_full", message));
            }
            Ok(_) => {}
            Err(e) => warn!("{e:#}"),
        }
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(INTERVAL) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn people_are_told_once_until_there_is_space_again() {
        let mut alarm = Alarm::default();
        let mut look = |available| {
            alarm.look(Space {
                size: 1000,
                available,
            })
        };
        assert!(!look(160));
        assert!(look(150));
        assert!(!look(20));
        assert!(!look(160), "it hovers around the limit");
        assert!(!look(150));
        assert!(!look(210));
        assert!(look(0));
    }

    #[test]
    fn the_space_of_a_real_disk() {
        let space = Space::of(Path::new("/")).unwrap();
        assert!(space.size >= space.available && space.size > 0);
        assert!(space.used_percent() <= 100);
        assert!(Space::of(Path::new("/does/not/exist")).is_err());
    }
}
