//! The control API on a Unix socket, and its client (PLAN §7.8).

pub mod client;
pub mod server;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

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
    pub pools: Vec<Pool>,
    pub vms: Vec<Vm>,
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

/// The body of every answer that isn't a success.
#[derive(Debug, Serialize, Deserialize)]
struct Problem {
    error: String,
}

impl VmState {
    fn as_str(self) -> &'static str {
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
        insta::assert_snapshot!(status.table(now()));
    }
}
