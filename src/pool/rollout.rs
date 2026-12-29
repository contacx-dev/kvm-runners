//! Builds, tests and rolls out new images (PLAN §7.7). `scheduler` decides when.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::Wake;
use super::execute::Executor;
use crate::arch::ImageLine;
use crate::builder::{self, BuildImage};
use crate::config::{BuildConfig, Config, PoolConfig};
use crate::guard;
use crate::images::{ImageId, Status};
use crate::metrics::BuildFailure;
use crate::notify::{Event, Notifier};
use crate::state::{Failure, StateStore};
use crate::upstream::{self, ImageVersion};

/// What the scheduler is doing, for `status`.
#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub doing: Option<Doing>,
    pub next_check: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct Doing {
    pub activity: Activity,
    pub image: Option<ImageId>,
    pub since: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Activity {
    Checking,
    Building,
    Testing,
}

/// Why an image didn't go live.
#[derive(Debug)]
pub enum Stop {
    /// The service is stopping.
    Cancelled,
    /// Something else is in the way, so this says nothing about the image.
    NotNow(String),
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for Stop {
    fn from(e: anyhow::Error) -> Self {
        Self::Failed(e)
    }
}

/// What a check found out about an image line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub line: ImageLine,
    /// The image of the latest release, if there is one.
    pub image: Option<ImageId>,
    pub step: Step,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Upstream has no release of this line.
    NoRelease,
    /// Nothing is newer than what the pools use, or it was in use before.
    UpToDate,
    Build,
    /// It's built, but hasn't passed its test.
    Test,
    /// It passed its test.
    Promote,
    /// It passed its test, but someone has to approve it.
    AwaitApproval,
    /// It failed a short time ago.
    RetryAt(DateTime<Utc>),
    /// It failed too often, or never worked in a pool.
    GivenUp,
}

impl fmt::Display for Update {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(image) = &self.image else {
            return write!(f, "{}: upstream has no release", self.line);
        };
        match self.step {
            Step::NoRelease => write!(f, "{}: upstream has no release", self.line),
            Step::UpToDate => write!(f, "{image}: there is nothing newer to roll out"),
            Step::Build => write!(f, "{image}: new, so it's built and tested now"),
            Step::Test => write!(f, "{image}: built already, so it's tested now"),
            Step::Promote => write!(f, "{image}: tested already, so it goes live now"),
            Step::AwaitApproval => write!(f, "{image}: waits for approval"),
            Step::RetryAt(at) => write!(f, "{image}: failed. The next try is at {}", time(at)),
            Step::GivenUp => write!(
                f,
                "{image}: failed too often, so it's skipped. To try it again: {}",
                try_again(image)
            ),
        }
    }
}

fn try_again(image: &ImageId) -> String {
    let version = image.version;
    format!(
        "kvm-runners build {} {} --promote",
        version.line,
        version.number()
    )
}

fn time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// What this host knows about the latest release of a line.
struct Known<'a> {
    /// Its status, if it's in the catalog.
    status: Option<Status>,
    /// The newest image that a pool uses.
    newest_active: Option<ImageVersion>,
    failure: Option<&'a Failure>,
}

/// `forced` means that someone asked for the check, so a failure isn't waited
/// out.
fn next_step(
    latest: ImageVersion,
    known: &Known<'_>,
    build: &BuildConfig,
    auto_promote: bool,
    forced: bool,
    now: DateTime<Utc>,
) -> Step {
    if known.newest_active.is_some_and(|active| latest <= active) {
        return Step::UpToDate;
    }
    let step = match known.status {
        None => Step::Build,
        Some(Status::Built | Status::Canary) => Step::Test,
        Some(Status::Ready) if auto_promote => return Step::Promote,
        Some(Status::Ready) => return Step::AwaitApproval,
        // Someone went back to an older image, and that's respected.
        Some(Status::Active | Status::Retired) => return Step::UpToDate,
        Some(Status::Failed) => return Step::GivenUp,
    };
    match known.failure {
        Some(failure) if failure.given_up => Step::GivenUp,
        Some(failure) if !forced && now < failure.last_try + build.retry_after => {
            Step::RetryAt(failure.last_try + build.retry_after)
        }
        _ => step,
    }
}

pub struct Rollout {
    pub config: Arc<Config>,
    pub executor: Arc<Executor>,
    pub state: Arc<StateStore>,
    pub builder: Arc<dyn BuildImage>,
    pub notifier: Notifier,
    pub guard: watch::Receiver<guard::Checked>,
    pub wake: mpsc::Sender<Wake>,
    pub progress: watch::Sender<Progress>,
    pub cancel: CancellationToken,
    /// How often to look at a VM or a workflow run that's being waited for.
    pub poll: Duration,
}

impl Rollout {
    /// The image lines that the pools use, in the order of the config.
    pub fn lines(&self) -> Vec<ImageLine> {
        let mut lines = Vec::new();
        for pool in &self.config.pools {
            if let Ok(line) = pool.image.parse()
                && !lines.contains(&line)
            {
                lines.push(line);
            }
        }
        lines
    }

    pub(super) fn pools_of(&self, line: ImageLine) -> impl Iterator<Item = &PoolConfig> {
        let pools = self.config.pools.iter();
        pools.filter(move |pool| pool.image == line.as_str())
    }

    /// The image that a pool starts its VMs from, unless it's of another line or
    /// not there any more.
    fn active(&self, pool: &PoolConfig) -> Result<Option<ImageId>> {
        match self.state.pool(&pool.name).active {
            Some(id) if id.version.line.as_str() == pool.image => {
                Ok(self.executor.catalog.get(&id)?.map(|_| id))
            }
            _ => Ok(None),
        }
    }

    pub fn a_pool_has_no_image(&self) -> Result<bool> {
        for pool in &self.config.pools {
            if self.active(pool)?.is_none() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn doing(&self, activity: Activity, image: Option<&ImageId>) {
        self.progress.send_modify(|progress| {
            progress.doing = Some(Doing {
                activity,
                image: image.copied(),
                since: Utc::now(),
            });
        });
    }

    /// Finds out what's to do for each image line.
    pub async fn look(&self, forced: bool, now: DateTime<Utc>) -> Result<Vec<Update>> {
        self.doing(Activity::Checking, None);
        let mut updates = Vec::new();
        for line in self.lines() {
            let upstream = &self.config.upstream;
            let latest = upstream::latest(
                &self.executor.client,
                &upstream.repo,
                line,
                upstream.include_prereleases,
            )
            .await
            .with_context(|| format!("can't find out the latest release of {line}"))?;
            let update = match latest {
                Some(latest) => self.judge(latest, forced, now)?,
                None => Update {
                    line,
                    image: None,
                    step: Step::NoRelease,
                },
            };
            info!("{update}");
            self.forget_old_failures(&update)?;
            updates.push(update);
        }
        Ok(updates)
    }

    fn judge(&self, latest: ImageVersion, forced: bool, now: DateTime<Utc>) -> Result<Update> {
        let line = latest.line;
        let image = ImageId {
            version: latest,
            profile: self.config.build.profile,
        };
        let mut newest_active: Option<ImageVersion> = None;
        for pool in self.pools_of(line) {
            if let Some(active) = self.active(pool)?
                && newest_active.is_none_or(|newest| active.version > newest)
            {
                newest_active = Some(active.version);
            }
        }
        let state = self.state.get();
        let known = Known {
            status: self.executor.catalog.get(&image)?.map(|meta| meta.status),
            newest_active,
            failure: state.failure(&image),
        };
        Ok(Update {
            line,
            image: Some(image),
            step: next_step(
                latest,
                &known,
                &self.config.build,
                self.config.rollout.auto_promote,
                forced,
                now,
            ),
        })
    }

    /// Only the latest release is ever tried again. Any other failure would make
    /// the next check due for nothing.
    fn forget_old_failures(&self, update: &Update) -> Result<()> {
        let matters = matches!(
            update.step,
            Step::Build | Step::Test | Step::RetryAt(_) | Step::GivenUp
        );
        self.state.update(|state| {
            state.failures.retain(|failure| {
                failure.image.version.line != update.line
                    || (matters && update.image == Some(failure.image))
            });
            Ok(())
        })
    }

    /// Does what a check found. An image that fails is dealt with in here.
    pub async fn apply(&self, update: &Update) -> Result<(), Stop> {
        self.fill_empty_pools(update.line).await?;
        if let Some(image) = &update.image {
            match update.step {
                Step::Build | Step::Test => self.try_image(image).await?,
                Step::Promote => self.promote(image).await?,
                _ => {}
            }
        }
        if !self.config.rollout.auto_promote {
            self.ask_for_approval(update.line)?;
        }
        Ok(())
    }

    /// Gives a pool without an image one that has been in use, so that it needn't
    /// wait for a build.
    async fn fill_empty_pools(&self, line: ImageLine) -> Result<()> {
        if !self.config.rollout.auto_promote {
            return Ok(());
        }
        let images = self.executor.catalog.list(line)?;
        let tested = images.iter().rev().find(|(_, meta)| {
            matches!(
                meta.status,
                Status::Active | Status::Ready | Status::Retired
            )
        });
        let Some((image, _)) = tested else {
            return Ok(());
        };
        for pool in self.pools_of(line) {
            if self.active(pool)?.is_none() {
                self.activate(image, &[pool]).await?;
                info!(pool = pool.name, %image, "the pool had no image, so it gets this one");
            }
        }
        Ok(())
    }

    /// Builds and tests an image, and rolls it out unless that needs approval.
    async fn try_image(&self, image: &ImageId) -> Result<(), Stop> {
        let started = Utc::now();
        let tries = self
            .state
            .update(|state| Ok(state.begin_try(image, started)))?;
        match self.build_and_test(image).await {
            Ok(()) => {}
            Err(Stop::Failed(e)) => {
                let max = self.config.build.max_attempts_per_tag;
                let next = if tries >= max {
                    self.state.update(|state| {
                        state.give_up(image, Utc::now());
                        Ok(())
                    })?;
                    if self.executor.catalog.get(image)?.is_some() {
                        self.executor.catalog.mark(image, Status::Failed)?;
                    }
                    format!(
                        "That was the last of {max} tries. To try it again: {}",
                        try_again(image)
                    )
                } else {
                    let at = started + self.config.build.retry_after;
                    format!(
                        "That was try {tries} of {max}. The next one is at {}",
                        time(at)
                    )
                };
                self.report_failure(image, &e, &next)?;
                return Ok(());
            }
            Err(interrupted) => {
                self.state.update(|state| {
                    state.undo_try(image);
                    Ok(())
                })?;
                return Err(interrupted);
            }
        }
        self.state.update(|state| {
            state.forget_failure(image);
            Ok(())
        })?;
        if self.config.rollout.auto_promote {
            self.promote(image).await?;
        }
        Ok(())
    }

    /// Does what `kvm-runners build` asks for.
    pub async fn build(&self, image: &ImageId, promote: bool) -> Result<(), Stop> {
        let result = if promote {
            self.build_and_test(image).await
        } else {
            self.build_only(image).await
        };
        if let Err(Stop::Failed(e)) = result {
            self.report_failure(image, &e, "")?;
            return Ok(());
        }
        result?;
        if promote {
            self.state.update(|state| {
                state.forget_failure(image);
                Ok(())
            })?;
            self.promote(image).await?;
        }
        Ok(())
    }

    fn report_failure(&self, image: &ImageId, e: &anyhow::Error, next: &str) -> Result<()> {
        // With an image, the build has worked.
        let (event, what, failure) = match self.executor.catalog.get(image)? {
            None => ("build_failed", "couldn't be built", BuildFailure::Build),
            Some(_) => (
                "canary_failed",
                "didn't pass its test",
                BuildFailure::Canary,
            ),
        };
        self.executor.counters.build_failed(failure);
        let message = format!("{image} {what}, so the pools keep their image. {next}\n{e:#}");
        warn!("{message}");
        self.notifier.send(Event::new(event, message).image(image));
        Ok(())
    }

    async fn build_and_test(&self, image: &ImageId) -> Result<(), Stop> {
        let status = self.executor.catalog.get(image)?.map(|meta| meta.status);
        match status {
            None => self.build_only(image).await?,
            Some(Status::Ready | Status::Active | Status::Retired) => return Ok(()),
            Some(Status::Built | Status::Canary | Status::Failed) => {}
        }
        self.test(image).await
    }

    async fn build_only(&self, image: &ImageId) -> Result<(), Stop> {
        // The build may need the space of the old images.
        if let Err(e) = self.tidy().await {
            warn!("can't clean up the images: {e:#}");
        }
        self.doing(Activity::Building, Some(image));
        match self.builder.build(image, &self.cancel).await {
            Ok(_) => Ok(()),
            Err(_) if self.cancel.is_cancelled() => Err(Stop::Cancelled),
            Err(e) if e.is::<builder::Busy>() => Err(Stop::NotNow(e.to_string())),
            Err(e) => Err(Stop::Failed(e)),
        }
    }

    /// Makes an image the active one of every pool that uses its line.
    async fn promote(&self, image: &ImageId) -> Result<()> {
        let pools: Vec<_> = self.pools_of(image.version.line).collect();
        self.activate(image, &pools).await?;
        let names: Vec<_> = pools.iter().map(|pool| pool.name.as_str()).collect();
        let message = format!(
            "{image} passed its test and is now the image of {}. Idle VMs are replaced a few at a \
             time, and busy ones after their job.",
            names.join(", ")
        );
        info!("{message}");
        let event = Event::new("promoted", message).image(image);
        self.notifier.send(match names.as_slice() {
            [only] => event.pool(only),
            _ => event,
        });
        Ok(())
    }

    async fn activate(&self, image: &ImageId, pools: &[&PoolConfig]) -> Result<()> {
        self.state.update(|state| {
            for pool in pools {
                let pool = state.pools.entry(pool.name.clone()).or_default();
                pool.activate(*image);
            }
            Ok(())
        })?;
        self.executor.catalog.mark(image, Status::Active)?;
        for pool in pools {
            // It only fails while the service is stopping.
            let _ = self.wake.send(Wake::ResetPool(pool.name.clone())).await;
        }
        Ok(())
    }

    /// Reminds people of the image that waits for them, if there is one.
    fn ask_for_approval(&self, line: ImageLine) -> Result<()> {
        let images = self.executor.catalog.list(line)?;
        let waiting = images
            .iter()
            .rev()
            .find(|(_, meta)| meta.status == Status::Ready);
        if let Some((image, _)) = waiting {
            let commands: Vec<_> = self
                .pools_of(line)
                .map(|pool| approve_command(&pool.name, image))
                .collect();
            let message = format!(
                "{image} passed its test and waits for approval. To roll it out:\n{}",
                commands.join("\n")
            );
            info!("{message}");
            self.notifier
                .send(Event::new("awaiting_approval", message).image(image));
        }
        Ok(())
    }
}

pub fn approve_command(pool: &str, image: &ImageId) -> String {
    format!("kvm-runners image activate {pool} {}", image.folder())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LATEST: &str = "ubuntu24/20261206.31";
    const OLDER: &str = "ubuntu24/20261129.29";

    fn now() -> DateTime<Utc> {
        "2026-12-29T12:00:00Z".parse().unwrap()
    }

    fn step(status: Option<Status>, active: Option<&str>, failure: Option<&Failure>) -> Step {
        step_if(status, active, failure, true, false)
    }

    /// With the defaults: 3 tries, 24 hours apart.
    fn step_if(
        status: Option<Status>,
        active: Option<&str>,
        failure: Option<&Failure>,
        auto_promote: bool,
        forced: bool,
    ) -> Step {
        let known = Known {
            status,
            newest_active: active.map(|tag| tag.parse().unwrap()),
            failure,
        };
        let build = BuildConfig::default();
        let latest = LATEST.parse().unwrap();
        next_step(latest, &known, &build, auto_promote, forced, now())
    }

    fn failed(hours_ago: i64, given_up: bool) -> Failure {
        Failure {
            image: LATEST.parse().unwrap(),
            tries: 1,
            last_try: now() - chrono::Duration::hours(hours_ago),
            given_up,
        }
    }

    #[test]
    fn only_a_newer_release_is_built() {
        assert_eq!(step(None, Some(OLDER), None), Step::Build);
        assert_eq!(step(None, None, None), Step::Build);
        for active in [LATEST, "ubuntu24/20261213.1"] {
            assert_eq!(step(None, Some(active), None), Step::UpToDate);
        }
    }

    #[test]
    fn an_interrupted_update_goes_on_where_it_was() {
        for status in [Status::Built, Status::Canary] {
            assert_eq!(step(Some(status), Some(OLDER), None), Step::Test);
        }
        assert_eq!(step(Some(Status::Ready), Some(OLDER), None), Step::Promote);
    }

    #[test]
    fn without_auto_promote_a_tested_image_waits() {
        let waiting = step_if(Some(Status::Ready), Some(OLDER), None, false, true);
        assert_eq!(waiting, Step::AwaitApproval);
        assert_eq!(step_if(None, Some(OLDER), None, false, false), Step::Build);
    }

    #[test]
    fn an_image_that_was_rolled_back_stays_out() {
        for status in [Status::Active, Status::Retired] {
            assert_eq!(step(Some(status), Some(OLDER), None), Step::UpToDate);
        }
        for forced in [false, true] {
            let step = step_if(Some(Status::Failed), Some(OLDER), None, true, forced);
            assert_eq!(step, Step::GivenUp);
        }
    }

    #[test]
    fn a_failure_is_waited_out_unless_someone_asks() {
        let recent = failed(23, false);
        let at = now() + chrono::Duration::hours(1);
        for (status, retry) in [(None, Step::Build), (Some(Status::Built), Step::Test)] {
            assert_eq!(step(status, Some(OLDER), Some(&recent)), Step::RetryAt(at));
            let old = failed(24, false);
            assert_eq!(step(status, Some(OLDER), Some(&old)), retry);
            let forced = step_if(status, Some(OLDER), Some(&recent), true, true);
            assert_eq!(forced, retry);
            for forced in [false, true] {
                let failure = failed(100, true);
                let step = step_if(status, Some(OLDER), Some(&failure), true, forced);
                assert_eq!(step, Step::GivenUp);
            }
        }
    }
}
