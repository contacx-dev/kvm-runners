//! Decides when to look for new images (PLAN §7.7), and does on demand what the
//! CLI asks for. One thing at a time.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use chrono_tz::Tz;
use croner::Cron;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::arch::ImageLine;
use crate::config::{Config, Profile, UpstreamConfig, parse_cron};
use crate::images::ImageId;
use crate::notify::{Event, Notifier};
use crate::pool::rollout::{Activity, Rollout, Stop, Update};
use crate::state::{State, StateStore};
use crate::upstream::{self, ImageVersion};

/// How often to clean up, and to look at the clock, which someone may set.
const TICK: Duration = Duration::from_secs(10 * 60);
/// Two checks are never closer than this, unless someone asks for one.
const MIN_GAP: TimeDelta = TimeDelta::minutes(1);
/// The first delay after a check that didn't work. It doubles each time.
const FIRST_RETRY: TimeDelta = TimeDelta::minutes(10);
const LAST_RETRY: TimeDelta = TimeDelta::hours(6);
/// After this many failed checks in a row, which takes half an hour, people are
/// told.
const CHECKS_UNTIL_NOTIFIED: u32 = 3;

/// `upstream.check_schedule` in `upstream.timezone`.
pub struct Schedule {
    cron: Cron,
    timezone: Tz,
}

impl Schedule {
    pub fn new(config: &UpstreamConfig) -> Result<Self> {
        Ok(Self {
            cron: parse_cron(&config.check_schedule).map_err(anyhow::Error::msg)?,
            timezone: config.timezone.parse().map_err(anyhow::Error::msg)?,
        })
    }

    /// The config doesn't accept a schedule without a next time.
    pub fn next_after(&self, time: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let time = time.with_timezone(&self.timezone);
        let next = self.cron.find_next_occurrence(&time, false).ok()?;
        Some(next.with_timezone(&Utc))
    }

    /// When the next check is due. One that was missed is due at once.
    fn next_check(
        &self,
        state: &State,
        config: &Config,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let regular = match state.last_check {
            None => Some(now),
            Some(last) => self.next_after(last),
        };
        let is_used = |line: ImageLine| config.pools.iter().any(|p| p.image == line.as_str());
        let retries = state
            .failures
            .iter()
            .filter(|f| !f.given_up && is_used(f.image.version.line))
            .map(|f| f.last_try + config.build.retry_after);
        retries.chain(regular).min()
    }
}

/// What the CLI can ask for. The answer comes before the long work starts, and
/// says what that is.
pub enum Request {
    Check(Answer),
    Build(BuildRequest, Answer),
}

pub type Answer = oneshot::Sender<Result<Vec<String>, String>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildRequest {
    pub line: ImageLine,
    /// The latest one if it's left out.
    pub version: Option<ImageVersion>,
    /// `build.profile` if it's left out.
    pub profile: Option<Profile>,
    pub promote: bool,
}

pub struct Scheduler {
    config: Arc<Config>,
    state: Arc<StateStore>,
    notifier: Notifier,
    cancel: CancellationToken,
    schedule: Schedule,
    pub(crate) rollout: Rollout,
    requests: mpsc::Receiver<Request>,
    /// How many checks in a row didn't work, and when to try again.
    failed_checks: u32,
    postponed_until: Option<DateTime<Utc>>,
    last_started: Option<DateTime<Utc>>,
}

impl Scheduler {
    pub fn new(rollout: Rollout, requests: mpsc::Receiver<Request>) -> Result<Self> {
        Ok(Self {
            config: rollout.config.clone(),
            state: rollout.state.clone(),
            notifier: rollout.notifier.clone(),
            cancel: rollout.cancel.clone(),
            schedule: Schedule::new(&rollout.config.upstream)?,
            rollout,
            requests,
            failed_checks: 0,
            postponed_until: None,
            last_started: None,
        })
    }

    /// Runs until it's cancelled. That also stops a build.
    pub async fn run(mut self) {
        let cancel = self.cancel.clone();
        let removed = cancel.run_until_cancelled(self.rollout.remove_canaries());
        if let Some(Err(e)) = removed.await {
            warn!("can't remove the VM of an earlier test: {e:#}");
        }
        // A new pool shouldn't wait for days.
        let mut check_now = self.rollout.a_pool_has_no_image().unwrap_or(true);
        while !self.cancel.is_cancelled() {
            if check_now {
                self.check(None, Utc::now()).await;
                check_now = false;
            }
            if let Err(e) = self.rollout.tidy().await {
                warn!("can't clean up the images: {e:#}");
            }
            let now = Utc::now();
            let due = self.due(now);
            self.rollout.progress.send_modify(|progress| {
                progress.doing = None;
                progress.next_check = due;
            });
            let wait = due.map_or(TICK, |due| (due - now).to_std().unwrap_or_default());
            tokio::select! {
                () = self.cancel.cancelled() => {}
                () = tokio::time::sleep(wait.min(TICK)) => {
                    check_now = due.is_some_and(|due| due <= Utc::now());
                }
                Some(request) = self.requests.recv() => self.handle(request).await,
            }
        }
    }

    pub(crate) fn due(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let next = || {
            self.schedule
                .next_check(&self.state.get(), &self.config, now)
        };
        let due = self.postponed_until.or_else(next)?;
        Some(match self.last_started {
            Some(last) => due.max(last + MIN_GAP),
            None => due,
        })
    }

    async fn handle(&mut self, request: Request) {
        match request {
            Request::Check(answer) => self.check(Some(answer), Utc::now()).await,
            Request::Build(request, answer) => self.build(request, answer).await,
        }
    }

    /// Looks for new releases, and builds, tests and rolls them out. With an
    /// `answer`, someone asked for it.
    pub(crate) async fn check(&mut self, answer: Option<Answer>, now: DateTime<Utc>) {
        self.last_started = Some(now);
        let forced = answer.is_some();
        let cancel = self.cancel.clone();
        let look = self.rollout.look(forced, now);
        let Some(updates) = cancel.run_until_cancelled(look).await else {
            return;
        };
        let updates = match updates {
            Ok(updates) => updates,
            Err(e) => {
                let e = format!("{e:#}");
                warn!("can't look for new images: {e}");
                match answer {
                    Some(answer) => drop(answer.send(Err(e))),
                    None => self.check_failed(&e, now),
                }
                return;
            }
        };
        self.failed_checks = 0;
        self.postponed_until = None;
        if let Some(answer) = answer {
            // Whoever asked may have gone.
            let _ = answer.send(Ok(updates.iter().map(Update::to_string).collect()));
        }
        for update in &updates {
            match self.rollout.apply(update).await {
                Ok(()) => {}
                // The check isn't over, so the next start does it again.
                Err(Stop::Cancelled) => return,
                Err(Stop::NotNow(why)) => {
                    warn!("can't update {} right now: {why}", update.line);
                    self.postponed_until = Some(Utc::now() + FIRST_RETRY);
                    return;
                }
                Err(Stop::Failed(e)) => error!("can't update {}: {e:#}", update.line),
            }
        }
        let done = self.state.update(|state| {
            state.last_check = Some(now);
            Ok(())
        });
        if let Err(e) = done {
            // Without this, the next check would follow at once.
            self.postponed_until = Some(Utc::now() + FIRST_RETRY);
            error!("can't save the time of the check: {e:#}");
        }
    }

    fn check_failed(&mut self, e: &str, now: DateTime<Utc>) {
        let delay = (FIRST_RETRY * (1 << self.failed_checks.min(10))).min(LAST_RETRY);
        self.postponed_until = Some(now + delay);
        self.failed_checks += 1;
        if self.failed_checks == CHECKS_UNTIL_NOTIFIED {
            self.notifier.send(Event::new(
                "missed_check",
                format!(
                    "The check for new images is overdue, because it doesn't work: {e}. The \
                     service keeps trying."
                ),
            ));
        }
    }

    async fn build(&mut self, request: BuildRequest, answer: Answer) {
        self.rollout.doing(Activity::Checking, None);
        let image = match self.resolve(&request).await {
            Ok(image) => image,
            Err(e) => return drop(answer.send(Err(format!("{e:#}")))),
        };
        let then = if request.promote {
            ", then tests it and rolls it out"
        } else {
            ""
        };
        info!(%image, promote = request.promote, "someone asked for a build");
        let _ = answer.send(Ok(vec![format!("the service builds {image}{then}")]));
        match self.rollout.build(&image, request.promote).await {
            Ok(()) | Err(Stop::Cancelled) => {}
            Err(Stop::NotNow(why)) => warn!("can't build {image} right now: {why}"),
            Err(Stop::Failed(e)) => error!("can't build {image}: {e:#}"),
        }
    }

    /// Finds the image to build, and refuses what can't work.
    async fn resolve(&self, request: &BuildRequest) -> Result<ImageId> {
        let config = &self.config;
        let line = request.line;
        if request.promote && !self.rollout.lines().contains(&line) {
            anyhow::bail!("no pool uses {line}, so it can't be rolled out");
        }
        let client = &self.rollout.executor.client;
        let repo = &config.upstream.repo;
        let version = match request.version {
            Some(version) => {
                let commit = client.tag_commit(repo, &version.to_string()).await;
                commit.with_context(|| format!("can't find {version} in {repo}"))?;
                version
            }
            None => upstream::latest(client, repo, line, config.upstream.include_prereleases)
                .await?
                .with_context(|| format!("{repo} has no release of {line}"))?,
        };
        let image = ImageId {
            version,
            profile: request.profile.unwrap_or(config.build.profile),
        };
        if !request.promote && self.rollout.executor.catalog.get(&image)?.is_some() {
            anyhow::bail!(
                "{image} is built already. Use --promote to roll it out, or delete {} to build it \
                 again",
                self.rollout.executor.catalog.dir(&image).display()
            );
        }
        Ok(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Failure;

    fn at(time: &str) -> DateTime<Utc> {
        time.parse().unwrap()
    }

    fn config(cron: &str, timezone: &str) -> Config {
        let mut config = Config::parse(include_str!("../packaging/config.example.toml")).unwrap();
        config.upstream.check_schedule = cron.into();
        config.upstream.timezone = timezone.into();
        config
    }

    fn next(cron: &str, timezone: &str, after: &str) -> Option<DateTime<Utc>> {
        let schedule = Schedule::new(&config(cron, timezone).upstream).unwrap();
        schedule.next_after(at(after))
    }

    #[test]
    fn the_default_schedule_is_wednesday_at_two() {
        let next = |after| next("0 2 * * WED", "UTC", after).unwrap();
        // 2026-12-30 is a Wednesday.
        let wednesday = at("2026-12-30T02:00:00Z");
        assert_eq!(next("2026-12-29T12:00:00Z"), wednesday);
        assert_eq!(next("2026-12-30T01:59:59Z"), wednesday);
        assert_eq!(next("2026-12-30T02:00:00Z"), at("2027-01-06T02:00:00Z"));
    }

    #[test]
    fn the_schedule_follows_its_time_zone() {
        let next = |after| next("0 2 * * WED", "Europe/Berlin", after).unwrap();
        // Winter time is UTC+1, summer time UTC+2.
        assert_eq!(next("2026-12-29T12:00:00Z"), at("2026-12-30T01:00:00Z"));
        assert_eq!(next("2027-06-01T12:00:00Z"), at("2027-06-02T00:00:00Z"));
    }

    #[test]
    fn a_change_of_the_clock_neither_skips_nor_repeats_a_check() {
        let next = |after| next("30 2 * * *", "Europe/Berlin", after).unwrap();
        // On 28 March 2027 the clock goes from 2:00 to 3:00.
        assert_eq!(next("2027-03-27T12:00:00Z"), at("2027-03-28T01:00:00Z"));
        assert_eq!(next("2027-03-28T01:00:00Z"), at("2027-03-29T00:30:00Z"));
        // On 31 October 2027 it goes from 3:00 back to 2:00.
        assert_eq!(next("2027-10-30T12:00:00Z"), at("2027-10-31T00:30:00Z"));
        assert_eq!(next("2027-10-31T00:30:00Z"), at("2027-11-01T01:30:00Z"));
    }

    fn next_check(state: &State, now: &str) -> Option<DateTime<Utc>> {
        let config = config("0 2 * * WED", "UTC");
        let schedule = Schedule::new(&config.upstream).unwrap();
        schedule.next_check(state, &config, at(now))
    }

    #[test]
    fn a_check_that_was_missed_is_due_at_once() {
        let mut state = State::default();
        let now = "2026-12-29T12:00:00Z";
        assert_eq!(next_check(&state, now), Some(at(now)), "never checked");
        state.last_check = Some(at("2026-12-23T02:00:01Z"));
        assert_eq!(next_check(&state, now), Some(at("2026-12-30T02:00:00Z")));
        // The host was off from Wednesday at 1:00 to Thursday.
        let due = next_check(&state, "2026-12-31T08:00:00Z").unwrap();
        assert!(due < at("2026-12-31T08:00:00Z"));
        // It was off for a month.
        assert!(next_check(&state, "2027-02-01T00:00:00Z").unwrap() < at("2027-02-01T00:00:00Z"));
    }

    #[test]
    fn a_failed_image_is_due_again_before_the_next_check() {
        let mut state = State {
            last_check: Some(at("2026-12-30T02:00:00Z")),
            ..State::default()
        };
        let mut failure = Failure {
            image: "ubuntu24/20261206.31".parse().unwrap(),
            tries: 1,
            last_try: at("2026-12-30T02:00:10Z"),
            given_up: false,
        };
        let now = "2026-12-30T04:00:00Z";
        let regular = Some(at("2027-01-06T02:00:00Z"));
        state.failures = vec![failure.clone()];
        assert_eq!(next_check(&state, now), Some(at("2026-12-31T02:00:10Z")));
        failure.given_up = true;
        state.failures = vec![failure.clone()];
        assert_eq!(next_check(&state, now), regular);
        // Of a line that no pool uses any more.
        failure.given_up = false;
        failure.image = "ubuntu26/20261206.31".parse().unwrap();
        state.failures = vec![failure];
        assert_eq!(next_check(&state, now), regular);
    }
}
