//! The catalog of built images (PLAN §7.4): one folder for each image, with its
//! disk and an `image.json`.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::arch::ImageLine;
use crate::config::Profile;
use crate::files;
use crate::upstream::ImageVersion;

const META: &str = "image.json";
const MINIMAL_SUFFIX: &str = "-minimal";
/// An image that's being deleted. The leading dot keeps it out of the catalog.
const DELETED: &str = ".deleted-";

/// An image that is or can be in the catalog. Written as
/// `ubuntu24/20261129.29-minimal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ImageId {
    pub version: ImageVersion,
    pub profile: Profile,
}

impl ImageId {
    /// The name of the image's folder, such as `20261129.29-minimal`.
    pub fn folder(&self) -> String {
        let suffix = match self.profile {
            Profile::Full => "",
            Profile::Minimal => MINIMAL_SUFFIX,
        };
        format!("{}{suffix}", self.version.number())
    }

    pub fn from_folder(line: ImageLine, folder: &str) -> Option<Self> {
        let (number, profile) = match folder.strip_suffix(MINIMAL_SUFFIX) {
            Some(number) => (number, Profile::Minimal),
            None => (folder, Profile::Full),
        };
        Some(Self {
            version: ImageVersion::from_number(line, number)?,
            profile,
        })
    }
}

impl fmt::Display for ImageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.version.line, self.folder())
    }
}

impl FromStr for ImageId {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        s.split_once('/')
            .and_then(|(line, folder)| Self::from_folder(line.parse().ok()?, folder))
            .ok_or_else(|| format!("{s:?} is not an image, such as \"ubuntu24/20261129.29\""))
    }
}

impl TryFrom<String> for ImageId {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        s.parse()
    }
}

impl From<ImageId> for String {
    fn from(id: ImageId) -> Self {
        id.to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Not tested yet.
    Built,
    /// Being tested.
    Canary,
    /// Passed its test and waits for approval.
    Ready,
    /// In use, or it was until a moment ago.
    Active,
    /// Not in use any more, or a newer one passed its test first.
    Retired,
    /// Failed its test, or its VMs never came online.
    Failed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Built => "built",
            Self::Canary => "canary",
            Self::Ready => "ready",
            Self::Active => "active",
            Self::Retired => "retired",
            Self::Failed => "failed",
        }
    }

    /// Whether the image may still go live.
    pub fn is_pending(self) -> bool {
        matches!(self, Self::Built | Self::Canary | Self::Ready)
    }
}

/// `image.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageMeta {
    /// The upstream release, such as `ubuntu24/20261129.29`.
    pub tag: String,
    pub profile: Profile,
    pub status: Status,
    pub built_at: DateTime<Utc>,
    pub build_seconds: u64,
    pub upstream_commit: String,
    pub runner_version: String,
    pub base_image_url: String,
    pub base_image_sha256: String,
    pub packer_version: String,
    /// The SHA-256 of `disk.qcow2`.
    pub sha256: String,
    /// The space that `disk.qcow2` takes up on the host. Its length is larger,
    /// because it has holes.
    pub disk_bytes: u64,
}

pub struct Catalog {
    root: PathBuf,
}

impl Catalog {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("images"),
        }
    }

    pub fn dir(&self, id: &ImageId) -> PathBuf {
        self.root.join(id.version.line.as_str()).join(id.folder())
    }

    pub fn disk(&self, id: &ImageId) -> PathBuf {
        self.dir(id).join("disk.qcow2")
    }

    /// Where the logs of failed builds go.
    pub fn failed_dir(&self, line: ImageLine) -> PathBuf {
        self.root.join(line.as_str()).join("_failed")
    }

    pub fn get(&self, id: &ImageId) -> Result<Option<ImageMeta>> {
        let path = self.dir(id).join(META);
        match std::fs::read(&path) {
            Ok(text) => serde_json::from_slice(&text)
                .map(Some)
                .with_context(|| format!("can't parse {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("can't read {}", path.display())),
        }
    }

    /// The images of a line, oldest first.
    pub fn list(&self, line: ImageLine) -> Result<Vec<(ImageId, ImageMeta)>> {
        let folder = self.root.join(line.as_str());
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(e).with_context(|| format!("can't read {}", folder.display()));
            }
        };
        let mut images = Vec::new();
        for entry in entries {
            let name = entry?.file_name();
            if let Some(id) = name.to_str().and_then(|n| ImageId::from_folder(line, n))
                && let Some(meta) = self.get(&id)?
            {
                images.push((id, meta));
            }
        }
        images.sort_by_key(|(id, _)| (id.version.date, id.version.build, id.folder()));
        Ok(images)
    }

    /// Moves a finished image folder into the catalog. It appears there complete
    /// or not at all.
    pub fn insert(&self, staged: &Path, id: &ImageId, meta: &ImageMeta) -> Result<PathBuf> {
        let dir = self.dir(id);
        if dir.exists() {
            bail!("{} exists already", dir.display());
        }
        write_meta(staged, meta)?;
        let line_folder = self.root.join(id.version.line.as_str());
        std::fs::create_dir_all(&line_folder)
            .with_context(|| format!("can't create {}", line_folder.display()))?;
        match std::fs::rename(staged, &dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
                // The leading dot keeps a half-copied folder out of the catalog.
                let incoming = line_folder.join(format!(".incoming-{}", id.folder()));
                if incoming.exists() {
                    std::fs::remove_dir_all(&incoming)?;
                }
                files::run(
                    std::process::Command::new("cp")
                        .args(["-a", "--sparse=always"])
                        .arg(staged)
                        .arg(&incoming),
                )?;
                std::fs::rename(&incoming, &dir)?;
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("can't move {} to {}", staged.display(), dir.display())
                });
            }
        }
        Ok(dir)
    }

    pub fn mark(&self, id: &ImageId, status: Status) -> Result<()> {
        let mut meta = self
            .get(id)?
            .with_context(|| format!("there is no image {id}"))?;
        if meta.status == status {
            return Ok(());
        }
        meta.status = status;
        write_meta(&self.dir(id), &meta)
    }

    /// Takes an image out of the catalog at once. `clean_up` then frees its
    /// space, which may take a while.
    pub fn remove(&self, id: &ImageId) -> Result<()> {
        let to = self
            .root
            .join(id.version.line.as_str())
            .join(format!("{DELETED}{}", id.folder()));
        std::fs::rename(self.dir(id), to).with_context(|| format!("can't delete image {id}"))
    }

    /// Deletes what `remove` took out, now or before a crash.
    pub fn clean_up(&self, line: ImageLine) -> Result<()> {
        let entries = match std::fs::read_dir(self.root.join(line.as_str())) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            entries => entries.with_context(|| format!("can't list the images of {line}"))?,
        };
        for entry in entries {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(DELETED) {
                std::fs::remove_dir_all(entry.path())
                    .with_context(|| format!("can't delete {}", entry.path().display()))?;
            }
        }
        Ok(())
    }
}

fn write_meta(folder: &Path, meta: &ImageMeta) -> Result<()> {
    files::write_atomic(&folder.join(META), &serde_json::to_vec_pretty(meta)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(tag: &str, profile: Profile) -> ImageId {
        ImageId {
            version: tag.parse().unwrap(),
            profile,
        }
    }

    fn meta(id: &ImageId) -> ImageMeta {
        ImageMeta {
            tag: id.version.to_string(),
            profile: id.profile,
            status: Status::Built,
            built_at: "2026-12-29T00:00:00Z".parse().unwrap(),
            build_seconds: 60,
            upstream_commit: "abc".into(),
            runner_version: "2.339.1".into(),
            base_image_url: "https://example/base.img".into(),
            base_image_sha256: "0".repeat(64),
            packer_version: "1.16.3".into(),
            sha256: "1".repeat(64),
            disk_bytes: 1,
        }
    }

    fn insert(catalog: &Catalog, work: &Path, id: &ImageId) -> Result<PathBuf> {
        let staged = work.join("staged");
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("disk.qcow2"), "disk").unwrap();
        catalog.insert(&staged, id, &meta(id))
    }

    #[test]
    fn folder_names_hold_the_profile() {
        let minimal = id("ubuntu24/20261129.29", Profile::Minimal);
        assert_eq!(minimal.folder(), "20261129.29-minimal");
        assert_eq!(minimal.to_string(), "ubuntu24/20261129.29-minimal");
        for id in [minimal, id("ubuntu24/20261129.29", Profile::Full)] {
            assert_eq!(
                ImageId::from_folder(ImageLine::Ubuntu24, &id.folder()),
                Some(id)
            );
        }
        for other in ["_failed", ".incoming-20261129.29", "20261129.29-max"] {
            assert_eq!(ImageId::from_folder(ImageLine::Ubuntu24, other), None);
        }
    }

    #[test]
    fn images_are_inserted_listed_and_marked() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = Catalog::new(dir.path());
        assert!(catalog.list(ImageLine::Ubuntu24).unwrap().is_empty());

        let newer = id("ubuntu24/20261206.3", Profile::Minimal);
        let older = id("ubuntu24/20261129.29", Profile::Minimal);
        for id in [&newer, &older] {
            let folder = insert(&catalog, dir.path(), id).unwrap();
            assert_eq!(catalog.disk(id), folder.join("disk.qcow2"));
            assert!(catalog.disk(id).is_file());
        }
        std::fs::create_dir(catalog.failed_dir(ImageLine::Ubuntu24)).unwrap();
        // A folder without image.json is no image.
        std::fs::create_dir(dir.path().join("images/ubuntu24/20261213.1")).unwrap();

        let listed = catalog.list(ImageLine::Ubuntu24).unwrap();
        let ids: Vec<_> = listed.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, [older, newer]);
        assert!(catalog.list(ImageLine::Ubuntu26).unwrap().is_empty());

        catalog.mark(&older, Status::Active).unwrap();
        assert_eq!(catalog.get(&older).unwrap().unwrap().status, Status::Active);
        let missing = id("ubuntu24/20250101.1", Profile::Full);
        assert_eq!(catalog.get(&missing).unwrap(), None);
        assert!(catalog.mark(&missing, Status::Active).is_err());
    }

    #[test]
    fn a_removed_image_is_gone_at_once_and_deleted_later() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = Catalog::new(dir.path());
        catalog.clean_up(ImageLine::Ubuntu24).unwrap();
        let id = id("ubuntu24/20261129.29", Profile::Minimal);
        insert(&catalog, dir.path(), &id).unwrap();
        catalog.remove(&id).unwrap();
        assert!(catalog.remove(&id).is_err());
        assert!(catalog.list(ImageLine::Ubuntu24).unwrap().is_empty());
        let line = dir.path().join("images/ubuntu24");
        assert_eq!(std::fs::read_dir(&line).unwrap().count(), 1);
        insert(&catalog, dir.path(), &id).unwrap();
        catalog.clean_up(ImageLine::Ubuntu24).unwrap();
        assert_eq!(std::fs::read_dir(&line).unwrap().count(), 1);
        assert!(catalog.get(&id).unwrap().is_some());
    }

    #[test]
    fn an_image_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = Catalog::new(dir.path());
        let id = id("ubuntu24/20261129.29", Profile::Minimal);
        insert(&catalog, dir.path(), &id).unwrap();
        let err = insert(&catalog, dir.path(), &id).unwrap_err();
        assert!(err.to_string().contains("exists already"), "{err}");
    }
}
