//! Safely unpacks the upstream source.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, symlink};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use tar::{Archive, EntryType};

/// Unpacks a GitHub source tarball into `dest`, without its top-level folder.
/// Refuses the whole archive if any entry could write outside `dest`.
pub fn extract_tarball(tarball: &Path, dest: &Path) -> Result<()> {
    let file = File::open(tarball).with_context(|| format!("can't open {}", tarball.display()))?;
    extract(GzDecoder::new(io::BufReader::new(file)), dest)
        .with_context(|| format!("can't unpack {}", tarball.display()))
}

fn extract(tar: impl io::Read, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    let mut links = HashSet::new();
    for entry in Archive::new(tar).entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind == EntryType::XGlobalHeader {
            continue; // git archive puts the commit in here
        }
        let name = entry.path()?.into_owned();
        let shown = name.display().to_string();
        let Some(path) = inside(&name).with_context(|| format!("refusing {shown:?}"))? else {
            continue; // the top-level folder itself
        };
        // Links are checked by their names. A path through another link could
        // lead somewhere else than its name says.
        if path.ancestors().any(|part| links.contains(part)) {
            bail!("refusing {shown:?}: its path goes through a link");
        }
        let target = dest.join(&path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        match kind {
            EntryType::Directory => fs::create_dir_all(&target)?,
            EntryType::Regular => {
                let executable = entry.header().mode()? & 0o100 != 0;
                let mut file = File::options()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(if executable { 0o755 } else { 0o644 })
                    .open(&target)
                    .with_context(|| format!("can't create {}", target.display()))?;
                io::copy(&mut entry, &mut file)?;
            }
            EntryType::Symlink => {
                let to = entry.link_name()?.context("a link has no target")?;
                if !stays_inside(&path, &to) {
                    bail!("refusing {shown:?}: it links to {to:?}, outside the source");
                }
                symlink(&to, &target)
                    .with_context(|| format!("can't create the link {}", target.display()))?;
                links.insert(path);
            }
            // git archive writes no hard links, devices or pipes.
            other => bail!("refusing {shown:?}: unexpected entry type {other:?}"),
        }
    }
    Ok(())
}

/// The entry's path without the top-level folder, or `None` for that folder.
fn inside(name: &Path) -> Result<Option<PathBuf>> {
    let mut parts = Vec::new();
    for part in name.components() {
        match part {
            Component::Normal(part) => parts.push(part),
            Component::CurDir => {}
            Component::ParentDir => bail!("its path contains .."),
            Component::RootDir | Component::Prefix(_) => bail!("its path is absolute"),
        }
    }
    let path: PathBuf = parts.into_iter().skip(1).collect();
    Ok((!path.as_os_str().is_empty()).then_some(path))
}

/// Whether a link at `link` that points to `to` stays inside the source.
fn stays_inside(link: &Path, to: &Path) -> bool {
    let mut depth = link.components().count() - 1;
    for part in to.components() {
        match part {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir if depth > 0 => depth -= 1,
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    enum Item<'a> {
        File(&'a str, u32, &'a str),
        Link(&'a str, &'a str),
        Hard(&'a str, &'a str),
        Dir(&'a str),
    }
    use Item::*;

    /// Writes names straight into the headers, because the tar crate refuses to
    /// create the bad ones itself.
    fn tarball(items: &[Item]) -> Vec<u8> {
        let mut out = Vec::new();
        for item in items {
            let (name, kind, mode, target, content) = match *item {
                File(name, mode, content) => (name, EntryType::Regular, mode, "", content),
                Link(name, to) => (name, EntryType::Symlink, 0o777, to, ""),
                Hard(name, to) => (name, EntryType::Link, 0o644, to, ""),
                Dir(name) => (name, EntryType::Directory, 0o755, "", ""),
            };
            let mut header = tar::Header::new_ustar();
            header.set_entry_type(kind);
            header.set_mode(mode);
            header.set_size(content.len() as u64);
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.as_mut_bytes()[157..157 + target.len()].copy_from_slice(target.as_bytes());
            header.set_cksum();
            out.extend_from_slice(header.as_bytes());
            out.extend_from_slice(content.as_bytes());
            out.resize(out.len().next_multiple_of(512), 0);
        }
        out.resize(out.len() + 1024, 0);
        out
    }

    fn unpack(items: &[Item]) -> (tempfile::TempDir, Result<()>) {
        let dir = tempfile::tempdir().unwrap();
        let result = extract(tarball(items).as_slice(), &dir.path().join("src"));
        (dir, result)
    }

    #[track_caller]
    fn assert_refused(items: &[Item], reason: &str) {
        let (dir, result) = unpack(items);
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains(reason), "no {reason:?} in {err:?}");
        let outside: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(outside, ["src"], "something was written outside src/");
    }

    #[test]
    fn unpacks_without_the_top_folder() {
        let (dir, result) = unpack(&[
            Dir("repo-abc/"),
            Dir("repo-abc/images/"),
            File("repo-abc/images/build.hcl", 0o664, "build"),
            File("repo-abc/run.sh", 0o775, "#!/bin/sh"),
            Link("repo-abc/images/run", "../run.sh"),
        ]);
        result.unwrap();
        let src = dir.path().join("src");
        assert_eq!(
            fs::read_to_string(src.join("images/build.hcl")).unwrap(),
            "build"
        );
        assert_eq!(
            fs::read_to_string(src.join("images/run")).unwrap(),
            "#!/bin/sh"
        );
        let mode = |file: &str| fs::metadata(src.join(file)).unwrap().permissions().mode();
        assert_ne!(mode("run.sh") & 0o100, 0);
        assert_eq!(mode("images/build.hcl") & 0o111, 0);
    }

    #[test]
    fn reads_a_gzipped_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("src.tar.gz");
        let mut gz = flate2::write::GzEncoder::new(
            fs::File::create(&path).unwrap(),
            flate2::Compression::fast(),
        );
        gz.write_all(&tarball(&[File("top/a", 0o644, "a")]))
            .unwrap();
        gz.finish().unwrap();
        extract_tarball(&path, &dir.path().join("src")).unwrap();
        assert!(dir.path().join("src/a").is_file());
        fs::write(&path, "not gzip").unwrap();
        assert!(extract_tarball(&path, &dir.path().join("src2")).is_err());
    }

    #[test]
    fn refuses_paths_that_leave_the_folder() {
        assert_refused(&[File("top/../../evil", 0o644, "x")], "contains ..");
        assert_refused(&[File("../evil", 0o644, "x")], "contains ..");
        assert_refused(&[File("/tmp/evil", 0o644, "x")], "absolute");
    }

    #[test]
    fn refuses_links_that_leave_the_folder() {
        assert_refused(&[Link("top/a", "/etc/passwd")], "outside the source");
        assert_refused(&[Link("top/a", "../evil")], "outside the source");
        assert_refused(&[Link("top/dir/a", "../../evil")], "outside the source");
        assert_refused(&[Link("top/a", "b/../../evil")], "outside the source");
        assert_refused(&[Hard("top/a", "top/b")], "entry type");
    }

    #[test]
    fn refuses_paths_through_links() {
        // `x` really is the top folder, so the second link would point outside.
        assert_refused(
            &[
                Dir("top/deep/er"),
                Link("top/deep/er/x", "../.."),
                Link("top/deep/er/x/l", "../../.."),
            ],
            "through a link",
        );
        // Writing to a link's own name would write to its target.
        assert_refused(
            &[Link("top/a", "b"), File("top/a", 0o644, "x")],
            "through a link",
        );
    }
}
