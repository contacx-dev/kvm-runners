//! The control API on a Unix socket, and its client (PLAN §7.8).

pub mod client;
pub mod server;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::arch::ImageLine;
use crate::config::Profile;
use crate::pool::rollout::Activity;

/// The answer to `GET /v1/status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub version: String,
    pub host_id: String,
    pub arch: String,
    /// When the service last looked at its VMs and runners.
    pub looked_at: Option<DateTime<Utc>>,
    /// Why it couldn't look since then.
    pub error: Option<String>,
    pub public_repos: PublicRepos,
    pub updates: Updates,
    pub pools: Vec<Pool>,
    pub vms: Vec<Vm>,
}

/// New images: when the service looks for them, and what it does about them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Updates {
    /// When the last finished check started.
    pub last_check: Option<DateTime<Utc>>,
    pub next_check: Option<DateTime<Utc>>,
    /// `None` if it's doing nothing.
    pub doing: Option<Doing>,
    /// Images that passed their test and wait for approval.
    pub ready: Vec<ReadyImage>,
    pub failures: Vec<Failure>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Doing {
    pub activity: Activity,
    pub image: Option<String>,
    pub since: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadyImage {
    pub image: String,
    /// One command for each pool.
    pub approve: Vec<String>,
}

/// A release that couldn't be built, or whose image didn't pass its test.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub image: String,
    pub tries: u32,
    pub last_try: DateTime<Utc>,
    pub given_up: bool,
}

/// One entry of the answer to `GET /v1/images`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    pub image: String,
    pub status: crate::images::Status,
    /// The pools that use it.
    pub pools: Vec<String>,
    pub built_at: DateTime<Utc>,
    pub build_seconds: u64,
    pub runner_version: String,
    pub disk_bytes: u64,
}

/// The last result of the public repo guard.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublicRepos {
    pub checked_at: DateTime<Utc>,
    /// The repos because of which no VMs start.
    pub blocked_by: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pool {
    pub name: String,
    /// The image line, such as `ubuntu24`.
    pub image: String,
    pub size: u32,
    pub active: Option<String>,
    pub previous: Option<String>,
    pub paused: bool,
    /// How many VMs in a row never came online.
    pub failures: u32,
    /// There were too many of them, so no VMs start.
    pub crash_loop: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Vm {
    pub name: String,
    pub pool: String,
    pub image: String,
    pub state: VmState,
    pub runner_id: u64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VmState {
    /// Its runner isn't online yet.
    Starting,
    Idle,
    Busy,
    /// Its runner was online, but isn't any more. Usually the job is done and
    /// the VM is shutting down.
    Stopping,
    /// Gone, and about to be cleaned up.
    Ended,
}

#[derive(Debug, Serialize, Deserialize)]
struct Activate {
    version: String,
}

/// The body of `POST /v1/builds`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Build {
    pub line: ImageLine,
    /// Such as `20261129.29`. The latest one if it's left out.
    pub version: Option<String>,
    pub profile: Option<Profile>,
    pub promote: bool,
}

/// The body of every answer that isn't a success.
#[derive(Debug, Serialize, Deserialize)]
struct Problem {
    error: String,
}

impl VmState {
    pub const ALL: [Self; 5] = [
        Self::Starting,
        Self::Idle,
        Self::Busy,
        Self::Stopping,
        Self::Ended,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Idle => "idle",
            Self::Busy => "busy",
            Self::Stopping => "stopping",
            Self::Ended => "ended",
        }
    }
}

impl Status {
    /// The status for people.
    pub fn table(&self, now: DateTime<Utc>) -> String {
        let mut text = format!(
            "kvm-runners {} on {} ({})\n",
            self.version, self.host_id, self.arch
        );
        match (&self.error, self.looked_at) {
            (Some(error), _) => text += &format!("PROBLEM: {error}\n"),
            (None, None) => text += "It has only just started. Try again in some seconds.\n",
            (None, Some(_)) => {}
        }
        if !self.public_repos.blocked_by.is_empty() {
            text += &format!(
                "BLOCKED: these public repos can use the runners, but aren't in \
                 github.allow_public_repos: {}\n",
                self.public_repos.blocked_by.join(", ")
            );
        }

        text += &self.updates.lines(now);

        let pools = self.pools.iter().map(|pool| {
            let count = |state: VmState| {
                let vms = self.vms.iter();
                vms.filter(|vm| vm.pool == pool.name && vm.state == state)
                    .count()
                    .to_string()
            };
            [
                pool.name.clone(),
                pool.active.clone().unwrap_or_else(|| "none".into()),
                pool.size.to_string(),
                count(VmState::Idle),
                count(VmState::Busy),
                count(VmState::Starting),
                self.pool_state(pool).to_owned(),
            ]
        });
        text += "\n";
        text += &table(
            ["POOL", "IMAGE", "SIZE", "IDLE", "BUSY", "STARTING", "STATE"],
            pools,
        );
        if !self.vms.is_empty() {
            let vms = self.vms.iter().map(|vm| {
                [
                    vm.name.clone(),
                    vm.image.clone(),
                    vm.state.as_str().to_owned(),
                    age(vm.created_at, now),
                ]
            });
            text += "\n";
            text += &table(["VM", "IMAGE", "STATE", "AGE"], vms);
        }
        text
    }

    fn pool_state(&self, pool: &Pool) -> &'static str {
        if !self.public_repos.blocked_by.is_empty() {
            "blocked"
        } else if pool.paused {
            "paused"
        } else if pool.active.is_none() {
            "no image"
        } else if pool.crash_loop {
            "crash loop"
        } else {
            "ok"
        }
    }
}

impl Updates {
    fn lines(&self, now: DateTime<Utc>) -> String {
        let mut text = String::new();
        // A try counts from its start, so the one that's going on is in there too.
        let in_progress = |failure: &&Failure| {
            let doing = self.doing.as_ref();
            doing.is_some_and(|doing| doing.image.as_ref() == Some(&failure.image))
        };
        if let Some(doing) = &self.doing {
            let what = match (doing.activity, &doing.image) {
                (Activity::Checking, _) => "Looking for new images".to_owned(),
                (Activity::Building, image) => format!("Building {}", or_an_image(image)),
                (Activity::Testing, image) => format!("Testing {}", or_an_image(image)),
            };
            text += &format!("{what} for {}", age(doing.since, now));
            if let Some(tried) = self.failures.iter().find(in_progress)
                && tried.tries > 1
            {
                text += &format!(". This is try {}", tried.tries);
            }
            text.push('\n');
        } else if let Some(next) = self.next_check {
            let last = self.last_check.map_or_else(
                || "never".to_owned(),
                |last| format!("{} ago", age(last, now)),
            );
            text += &format!(
                "Next check for new images: {}. Last one: {last}\n",
                next.to_rfc3339_opts(SecondsFormat::Secs, true)
            );
        }
        for ready in &self.ready {
            text += &format!(
                "WAITING: {} passed its test. To roll it out:\n",
                ready.image
            );
            for command in &ready.approve {
                text += &format!("  {command}\n");
            }
        }
        for failure in self.failures.iter().filter(|failure| !in_progress(failure)) {
            if failure.tries == 0 {
                text += &format!(
                    "SKIPPED: {}. The pools went back to an older image, so it isn't built again\n",
                    failure.image
                );
                continue;
            }
            let next = if failure.given_up {
                "It isn't tried again"
            } else {
                "It's tried again later"
            };
            let times = match failure.tries {
                1 => "once".to_owned(),
                tries => format!("{tries} times"),
            };
            text += &format!(
                "FAILED: {} {times}, last {} ago. {next}\n",
                failure.image,
                age(failure.last_try, now)
            );
        }
        text
    }
}

fn or_an_image(image: &Option<String>) -> &str {
    image.as_deref().unwrap_or("an image")
}

/// The list of images for people.
pub fn image_table(images: &[Image], now: DateTime<Utc>) -> String {
    if images.is_empty() {
        return "There are no images yet\n".to_owned();
    }
    let rows = images.iter().map(|image| {
        [
            image.image.clone(),
            image.status.as_str().to_owned(),
            match image.pools.as_slice() {
                [] => "-".to_owned(),
                pools => pools.join(", "),
            },
            format!("{:.1} GiB", image.disk_bytes as f64 / f64::from(1 << 30)),
            age(image.built_at, now),
        ]
    });
    table(["IMAGE", "STATUS", "POOLS", "DISK", "AGE"], rows)
}

/// Columns that are as wide as their longest value.
fn table<const N: usize>(header: [&str; N], rows: impl Iterator<Item = [String; N]>) -> String {
    let rows: Vec<[String; N]> = std::iter::once(header.map(str::to_owned))
        .chain(rows)
        .collect();
    let widths: [usize; N] =
        std::array::from_fn(|i| rows.iter().map(|row| row[i].len()).max().unwrap_or(0));
    let mut text = String::new();
    for row in &rows {
        let cells: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:width$}"))
            .collect();
        text += cells.join("  ").trim_end();
        text.push('\n');
    }
    text
}

fn age(since: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let seconds = (now - since).num_seconds().max(0);
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h{}m", seconds / 3600, seconds % 3600 / 60),
        _ => format!("{}d{}h", seconds / 86400, seconds % 86400 / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::Space;
    use crate::metrics::{BuildFailure, Counters, VmFailure, render};

    fn now() -> DateTime<Utc> {
        "2026-12-29T12:00:00Z".parse().unwrap()
    }

    fn status() -> Status {
        let vm = |name: &str, state, minutes| Vm {
            name: format!("kvmr-bm01-ubuntu24-{name}"),
            pool: "ubuntu24".into(),
            image: "ubuntu24/20261129.29".into(),
            state,
            runner_id: 1,
            created_at: now() - chrono::Duration::minutes(minutes),
        };
        Status {
            version: "0.1.0".into(),
            host_id: "bm01".into(),
            arch: "x64".into(),
            looked_at: Some(now()),
            error: None,
            public_repos: PublicRepos {
                checked_at: now(),
                blocked_by: Vec::new(),
            },
            updates: Updates {
                last_check: Some(now() - chrono::Duration::hours(50)),
                next_check: Some("2027-01-06T02:00:00Z".parse().unwrap()),
                ..Updates::default()
            },
            pools: vec![
                Pool {
                    name: "ubuntu24".into(),
                    image: "ubuntu24".into(),
                    size: 3,
                    active: Some("ubuntu24/20261129.29".into()),
                    previous: None,
                    paused: false,
                    failures: 0,
                    crash_loop: false,
                },
                Pool {
                    name: "new".into(),
                    image: "ubuntu26".into(),
                    size: 1,
                    active: None,
                    previous: None,
                    paused: false,
                    failures: 0,
                    crash_loop: false,
                },
            ],
            vms: vec![
                vm("0a1b2c3d", VmState::Idle, 3000),
                vm("1a1b2c3d", VmState::Busy, 75),
                vm("2a1b2c3d", VmState::Starting, 0),
            ],
        }
    }

    #[test]
    fn healthy_status() {
        insta::assert_snapshot!(status().table(now()));
    }

    #[test]
    fn status_with_problems() {
        let mut status = status();
        status.error = Some("can't list the runners on GitHub: timeout".into());
        status.public_repos.blocked_by = vec!["my-org/website".into()];
        status.vms.clear();
        status.updates.failures = vec![Failure {
            image: "ubuntu26/20261214.36".into(),
            tries: 2,
            last_try: now() - chrono::Duration::hours(3),
            given_up: false,
        }];
        // One that was rolled back and then deleted.
        status.updates.failures.push(Failure {
            image: "ubuntu24/20261206.31".into(),
            tries: 0,
            last_try: now(),
            given_up: true,
        });
        insta::assert_snapshot!(status.table(now()));
    }

    #[test]
    fn status_during_an_update() {
        let mut status = status();
        status.updates.doing = Some(Doing {
            activity: Activity::Building,
            image: Some("ubuntu26/20261214.36".into()),
            since: now() - chrono::Duration::minutes(35),
        });
        status.updates.failures = vec![Failure {
            image: "ubuntu26/20261214.36".into(),
            tries: 2,
            last_try: now() - chrono::Duration::minutes(35),
            given_up: false,
        }];
        status.updates.ready = vec![ReadyImage {
            image: "ubuntu24/20261206.31".into(),
            approve: vec!["kvm-runners image activate ubuntu24 20261206.31".into()],
        }];
        insta::assert_snapshot!(status.table(now()));
    }

    #[test]
    fn metrics_page() {
        let mut status = status();
        status.updates.ready = vec![ReadyImage {
            image: "ubuntu24/20261206.31".into(),
            approve: Vec::new(),
        }];
        let images = [Image {
            image: "ubuntu24/20261129.29".into(),
            status: crate::images::Status::Active,
            pools: vec!["ubuntu24".into()],
            built_at: now(),
            build_seconds: 4900,
            runner_version: "2.339.1".into(),
            disk_bytes: 1,
        }];
        let counters = Counters::default();
        for seconds in [33.0, 45.0, 700.5] {
            counters.vm_online("ubuntu24", seconds);
        }
        counters.vm_failed("ubuntu24", VmFailure::EndedEarly);
        counters.build_failed(BuildFailure::Canary);
        let disk = Space {
            size: 1000,
            available: 400,
        };
        insta::assert_snapshot!(render(&status, &images, &counters, Some(disk)));
    }

    #[test]
    fn list_of_images() {
        let image = |image: &str, status, pools: &[&str]| Image {
            image: image.into(),
            status,
            pools: pools.iter().map(|s| s.to_string()).collect(),
            built_at: now() - chrono::Duration::days(8),
            build_seconds: 4900,
            runner_version: "2.339.1".into(),
            disk_bytes: 58_000_000_000,
        };
        use crate::images::Status::{Active, Retired};
        let images = [
            image("ubuntu24/20261129.29", Retired, &[]),
            image("ubuntu24/20261206.31", Active, &["a", "b"]),
        ];
        insta::assert_snapshot!(image_table(&images, now()));
    }
}
