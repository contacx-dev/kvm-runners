//! Upstream image versions, and finding the latest release (PLAN §7.2).

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use chrono::{NaiveDate, TimeDelta};
use regex::Regex;

use crate::arch::ImageLine;
use crate::github::{self, Client, Release};

/// How far the release list may be out of order. Past a release this much older
/// than the best match, no newer match is expected.
const LIST_DISORDER: TimeDelta = TimeDelta::days(14);
/// How many pages of 100 releases to read when none of them match.
const MAX_PAGES: usize = 10;

/// A release of an image line, such as `ubuntu24/20261129.29`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageVersion {
    pub line: ImageLine,
    pub date: NaiveDate,
    /// Orders releases of the same date only. It can go down from one date to
    /// the next.
    pub build: u32,
}

/// Versions of different lines have no order.
impl PartialOrd for ImageVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        (self.line == other.line).then(|| (self.date, self.build).cmp(&(other.date, other.build)))
    }
}

impl ImageVersion {
    /// The version without its line, such as `20261129.29`.
    pub fn number(&self) -> String {
        format!("{}.{}", self.date.format("%Y%m%d"), self.build)
    }

    pub fn from_number(line: ImageLine, number: &str) -> Option<Self> {
        static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^([0-9]{8})\.([0-9]+)$").expect("the pattern is a constant")
        });
        let parts = NUMBER.captures(number)?;
        Some(Self {
            line,
            date: NaiveDate::parse_from_str(&parts[1], "%Y%m%d").ok()?,
            build: parts[2].parse().ok()?,
        })
    }
}

/// The upstream tag.
impl fmt::Display for ImageVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.line, self.number())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0:?} is not a tag of a supported image line")]
pub struct BadTag(String);

impl FromStr for ImageVersion {
    type Err = BadTag;

    fn from_str(tag: &str) -> Result<Self, Self::Err> {
        tag.split_once('/')
            .and_then(|(line, number)| Self::from_number(line.parse().ok()?, number))
            .ok_or_else(|| BadTag(tag.to_owned()))
    }
}

/// The highest released version of `line`, or `None` if the releases that were
/// read hold none.
pub async fn latest(
    client: &Client,
    repo: &str,
    line: ImageLine,
    include_prereleases: bool,
) -> github::Result<Option<ImageVersion>> {
    let version_of = |release: &Release| -> Option<ImageVersion> {
        let version: ImageVersion = release.tag_name.parse().ok()?;
        let wanted =
            version.line == line && !release.draft && (include_prereleases || !release.prerelease);
        wanted.then_some(version)
    };

    let mut best: Option<(ImageVersion, chrono::DateTime<chrono::Utc>)> = None;
    let mut next = None;
    for page in 1.. {
        let (releases, following) = client.releases_page(repo, next).await?;
        for release in &releases {
            if let Some(version) = version_of(release)
                && best.is_none_or(|(highest, _)| version > highest)
            {
                best = Some((version, release.created_at));
            }
        }
        let done = match best {
            // The list isn't strictly sorted, so the first match may not be the
            // newest. Read on until everything on a page is clearly older.
            Some((_, created)) => releases
                .iter()
                .all(|release| release.created_at < created - LIST_DISORDER),
            None => page >= MAX_PAGES,
        };
        if done || following.is_none() {
            break;
        }
        next = following;
    }
    Ok(best.map(|(version, _)| version))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(tag: &str) -> ImageVersion {
        tag.parse().unwrap()
    }

    #[test]
    fn tags_round_trip() {
        for tag in ["ubuntu24/20261129.29", "ubuntu26-arm64/20261213.214"] {
            assert_eq!(v(tag).to_string(), tag);
        }
        assert_eq!(v("ubuntu24/20261129.29").number(), "20261129.29");
    }

    #[test]
    fn other_tags_are_refused() {
        for tag in [
            "win25/20261129.29",
            "ubuntu22/20261213.390",
            "ubuntu24",
            "ubuntu24/20261129",
            "ubuntu24/20261329.1",
            "ubuntu24/20261129.",
            "ubuntu24/20261129.29-minimal",
            "ubuntu24/20261129.99999999999",
            "x/ubuntu24/20261129.29",
        ] {
            assert!(tag.parse::<ImageVersion>().is_err(), "{tag}");
        }
    }

    #[test]
    fn versions_order_as_numbers() {
        assert!(v("ubuntu24/20261129.29") < v("ubuntu24/20261206.3"));
        assert!(v("ubuntu24/20261116.376") < v("ubuntu24/20261122.23"));
        assert!(v("ubuntu24/20261129.9") < v("ubuntu24/20261129.10"));
        assert_eq!(v("ubuntu24/20261129.29"), v("ubuntu24/20261129.29"));
    }

    #[test]
    fn lines_never_match_each_other() {
        assert_eq!(v("ubuntu24/20261129.29").line, ImageLine::Ubuntu24);
        assert_eq!(
            v("ubuntu24-arm64/20261129.29").line,
            ImageLine::Ubuntu24Arm64
        );
        assert_eq!(
            v("ubuntu24/20261129.29").partial_cmp(&v("ubuntu24-arm64/20261129.30")),
            None
        );
    }
}
