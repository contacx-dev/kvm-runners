//! `kvm-runners debug audit`: finds what has been left behind, by comparing the
//! VM folders, libvirt's domains and the runners on GitHub.

use std::collections::{BTreeMap, BTreeSet};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;

use crate::pool::execute::Executor;
use crate::vms;

/// VMs come and go all the time, and not in all three places at once. So only
/// what's wrong in every look counts.
const LOOKS: u32 = 6;
const PAUSE: Duration = Duration::from_secs(20);

/// Where a VM can leave traces.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Traces {
    folder: bool,
    /// The folder has a `vm.json`.
    record: bool,
    domain: bool,
    runner: Option<u64>,
    /// GitHub counts a job on the runner as running.
    busy: bool,
}

impl Traces {
    /// The VM ended in the middle of a job. GitHub takes some minutes to give up
    /// on that, and doesn't let anyone delete the runner before.
    fn waits_for_github(&self) -> bool {
        self.folder && self.record && !self.domain && self.busy
    }

    /// What's wrong, if anything is.
    fn problem(&self) -> Option<String> {
        let complete = self.folder && self.record && self.domain && self.runner.is_some();
        if complete || self.waits_for_github() {
            return None;
        }
        let runner = self.runner.map(|id| format!("runner {id} on GitHub"));
        let places = [
            (self.folder, "a folder".to_owned()),
            (self.domain, "a VM in libvirt".to_owned()),
            (runner.is_some(), runner.unwrap_or("a runner".to_owned())),
        ];
        let list = |wanted: bool| {
            let places = places.iter().filter(|(exists, _)| *exists == wanted);
            let names: Vec<_> = places.map(|(_, name)| name.as_str()).collect();
            names.join(" and ")
        };
        Some(match list(false) {
            missing if missing.is_empty() => "its folder has no vm.json".to_owned(),
            missing => format!("has {}, but not {missing}", list(true)),
        })
    }
}

type Found = BTreeMap<String, Traces>;

async fn look(host_id: &str, executor: &Executor) -> Result<Found> {
    let prefixes = [
        vms::prefix(host_id),
        vms::canary_prefix(host_id),
        vms::debug_prefix(host_id),
    ];
    let mut found = Found::new();
    // Whatever is in the folder, a VM put it there.
    for name in executor.vms.names()? {
        let traces = found.entry(name.clone()).or_default();
        traces.folder = true;
        traces.record = executor.vms.get(&name)?.is_some();
    }
    for prefix in &prefixes {
        for domain in executor.hypervisor.list_domains(prefix).await? {
            found.entry(domain.name).or_default().domain = true;
        }
    }
    let runners = executor.client.list_runners(&executor.scope, "").await?;
    for runner in runners {
        if prefixes
            .iter()
            .any(|prefix| runner.name.starts_with(prefix))
        {
            let traces = found.entry(runner.name).or_default();
            traces.runner = Some(runner.id);
            traces.busy = runner.busy;
        }
    }
    Ok(found)
}

/// Looks until nothing is wrong, or often enough to be sure that something is.
async fn audit(
    host_id: &str,
    executor: &Executor,
    pause: Duration,
) -> Result<(Found, BTreeSet<String>)> {
    let mut wrong: Option<BTreeSet<String>> = None;
    let mut looks = 1;
    loop {
        let found = look(host_id, executor).await?;
        let now = found
            .iter()
            .filter(|(_, traces)| traces.problem().is_some())
            .map(|(name, _)| name.clone());
        let still_wrong: BTreeSet<String> = match wrong {
            None => now.collect(),
            Some(before) => now.filter(|name| before.contains(name)).collect(),
        };
        if still_wrong.is_empty() || looks == LOOKS {
            return Ok((found, still_wrong));
        }
        wrong = Some(still_wrong);
        looks += 1;
        tokio::time::sleep(pause).await;
    }
}

pub async fn run(host_id: &str, executor: &Executor) -> Result<ExitCode> {
    let (found, wrong) = audit(host_id, executor, PAUSE).await?;
    for (name, _) in found.iter().filter(|(_, traces)| traces.waits_for_github()) {
        println!("{name}: ended during a job. It's cleaned up once GitHub gives up on the job");
    }
    if wrong.is_empty() {
        let vms = found.values().filter(|traces| traces.domain).count();
        println!("nothing is left behind. VMs right now: {vms}");
        return Ok(ExitCode::SUCCESS);
    }
    for name in &wrong {
        let problem = found.get(name).and_then(Traces::problem);
        println!("{name}: {}", problem.unwrap_or_default());
    }
    Ok(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::Utc;

    use super::*;
    use crate::config::Config;
    use crate::github::fake::FakeGithub;
    use crate::hypervisor::fake::FakeHypervisor;
    use crate::pool::execute::NewVm;

    const PAUSE: Duration = Duration::from_millis(20);

    struct Setup {
        github: FakeGithub,
        hypervisor: Arc<FakeHypervisor>,
        executor: Executor,
        _dir: tempfile::TempDir,
    }

    impl Setup {
        /// One VM of each kind, and a VM and a runner of another host.
        async fn new() -> Self {
            let config = include_str!("../packaging/config.example.toml");
            let config = Config::parse(config).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let github = FakeGithub::start().await;
            let hypervisor = Arc::new(FakeHypervisor::default());
            let executor = Executor::for_tests(&github.url(), hypervisor.clone(), dir.path());
            for name in ["kvmr-a-pool-1", "canary-a-2", "debug-a-3"] {
                let vm = NewVm {
                    name: name.into(),
                    pool: &config.pools[0],
                    image: "ubuntu24/20261129.29".parse().unwrap(),
                    labels: &[],
                };
                executor.spawn(vm, Utc::now()).await.unwrap();
            }
            hypervisor.add_domain("kvmr-b-pool-4");
            github.add_offline_runner("kvmr-b-pool-4");
            Self {
                github,
                hypervisor,
                executor,
                _dir: dir,
            }
        }

        async fn problems(&self) -> Vec<String> {
            let (found, wrong) = audit("a", &self.executor, PAUSE).await.unwrap();
            let line = |name: &String| format!("{name} {}", found[name].problem().unwrap());
            wrong.iter().map(line).collect()
        }
    }

    #[tokio::test]
    async fn each_kind_of_leftover_is_found() {
        let setup = Setup::new().await;
        assert!(setup.problems().await.is_empty());

        setup.hypervisor.power_off("kvmr-a-pool-1");
        setup.hypervisor.add_domain("kvmr-a-pool-5");
        setup.github.add_offline_runner("canary-a-6");
        let vms = setup.executor.vms.folder("canary-a-2");
        std::fs::remove_file(vms.path().join("vm.json")).unwrap();
        let half_deleted = vms.path().with_file_name(".removed-kvmr-a-pool-7");
        std::fs::create_dir(half_deleted).unwrap();

        let problems = setup.problems().await;
        let expected = [
            ".removed-kvmr-a-pool-7 has a folder, but not a VM in libvirt and a runner",
            "canary-a-2 its folder has no vm.json",
            "canary-a-6 has runner",
            "kvmr-a-pool-1 has a folder and runner",
            "kvmr-a-pool-5 has a VM in libvirt, but not a folder and a runner",
        ];
        assert_eq!(problems.len(), expected.len(), "{problems:#?}");
        for (problem, expected) in problems.iter().zip(expected) {
            assert!(problem.starts_with(expected), "{problems:#?}");
        }
    }

    #[tokio::test]
    async fn a_vm_that_waits_for_github_is_no_problem() {
        let setup = Setup::new().await;
        setup.github.start_job("kvmr-a-pool-1");
        setup.hypervisor.power_off("kvmr-a-pool-1");
        let (found, wrong) = audit("a", &setup.executor, PAUSE).await.unwrap();
        assert!(wrong.is_empty(), "{wrong:?}");
        assert!(found["kvmr-a-pool-1"].waits_for_github());
        assert!(!found["canary-a-2"].waits_for_github());

        // Without its folder, the service doesn't know about it any more.
        let folder = setup.executor.vms.folder("kvmr-a-pool-1");
        std::fs::remove_dir_all(folder.path()).unwrap();
        assert_eq!(setup.problems().await.len(), 1);
    }

    #[tokio::test]
    async fn a_vm_that_is_just_ending_is_no_problem() {
        let setup = Setup::new().await;
        setup.hypervisor.power_off("kvmr-a-pool-1");
        let clean_up = async {
            tokio::time::sleep(PAUSE).await;
            setup.executor.remove("kvmr-a-pool-1", None).await.unwrap();
            setup.github.finish_job("kvmr-a-pool-1");
        };
        let (problems, ()) = tokio::join!(setup.problems(), clean_up);
        assert!(problems.is_empty(), "{problems:#?}");
    }
}
