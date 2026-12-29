//! Prometheus metrics (PLAN §7.8).
//!
//! Most of them come from the status at the moment someone asks, so they can't
//! be out of date. Only what happens in between has to be counted.

use std::collections::BTreeMap;
use std::fmt::{Display, Formatter, Write};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result};
use axum::Router;
use axum::http::header::CONTENT_TYPE;
use axum::routing::get;
use chrono::{DateTime, Utc};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::control::server::Api;
use crate::control::{Image, Status, VmState};
use crate::disk::Space;

/// Why a VM never took a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VmFailure {
    /// It couldn't be created.
    Start,
    /// It ended before its runner came online.
    EndedEarly,
    /// Its runner didn't come online in time.
    RegisterTimeout,
}

impl VmFailure {
    const ALL: [Self; 3] = [Self::Start, Self::EndedEarly, Self::RegisterTimeout];

    fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::EndedEarly => "ended_early",
            Self::RegisterTimeout => "register_timeout",
        }
    }
}

/// What a build of an image failed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BuildFailure {
    Build,
    Canary,
}

impl Display for VmFailure {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Start => "it couldn't be created",
            Self::EndedEarly => "it ended before its runner came online",
            Self::RegisterTimeout => "its runner didn't come online in time",
        })
    }
}

impl BuildFailure {
    const ALL: [Self; 2] = [Self::Build, Self::Canary];

    fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Canary => "canary",
        }
    }
}

/// The upper ends of the histogram's buckets, in seconds.
const BUCKETS: [u32; 9] = [15, 30, 45, 60, 90, 120, 180, 300, 600];

#[derive(Default)]
struct Histogram {
    /// How many values fall into each bucket and no lower one.
    buckets: [u64; BUCKETS.len()],
    count: u64,
    sum: f64,
}

/// What this process has counted since it started.
#[derive(Default)]
pub struct Counters(Mutex<Counts>);

#[derive(Default)]
struct Counts {
    /// By pool.
    boots: BTreeMap<String, Histogram>,
    vm_failures: BTreeMap<(String, VmFailure), u64>,
    build_failures: BTreeMap<BuildFailure, u64>,
}

impl Counters {
    fn lock(&self) -> MutexGuard<'_, Counts> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn vm_online(&self, pool: &str, seconds: f64) {
        let mut counts = self.lock();
        let histogram = counts.boots.entry(pool.to_owned()).or_default();
        let bucket = BUCKETS.iter().position(|end| seconds <= f64::from(*end));
        if let Some(bucket) = bucket {
            histogram.buckets[bucket] += 1;
        }
        histogram.count += 1;
        histogram.sum += seconds;
    }

    pub fn vm_failed(&self, pool: &str, why: VmFailure) {
        let key = (pool.to_owned(), why);
        *self.lock().vm_failures.entry(key).or_default() += 1;
    }

    pub fn build_failed(&self, why: BuildFailure) {
        *self.lock().build_failures.entry(why).or_default() += 1;
    }

    /// How many VMs of the pool came online.
    #[cfg(test)]
    pub fn boots(&self, pool: &str) -> u64 {
        self.lock().boots.get(pool).map_or(0, |boots| boots.count)
    }

    #[cfg(test)]
    pub fn vm_failures(&self, pool: &str, why: VmFailure) -> u64 {
        let key = (pool.to_owned(), why);
        self.lock().vm_failures.get(&key).copied().unwrap_or(0)
    }

    #[cfg(test)]
    pub fn build_failures(&self, why: BuildFailure) -> u64 {
        self.lock().build_failures.get(&why).copied().unwrap_or(0)
    }
}

/// Text in Prometheus' format. The labels need no escaping: they hold names that
/// the config limits to a few characters, and versions.
#[derive(Default)]
struct Page(String);

impl Page {
    fn metric(&mut self, name: &str, kind: &str, help: &str) {
        let _ = writeln!(self.0, "# HELP {name} {help}\n# TYPE {name} {kind}");
    }

    fn sample(&mut self, name: &str, labels: &[(&str, &dyn Display)], value: impl Display) {
        self.0.push_str(name);
        for (i, (label, text)) in labels.iter().enumerate() {
            let start = if i == 0 { '{' } else { ',' };
            let _ = write!(self.0, "{start}{label}=\"{text}\"");
        }
        let end = if labels.is_empty() { "" } else { "}" };
        let _ = writeln!(self.0, "{end} {value}");
    }

    /// A metric with one sample and no labels. Left out if there's no value.
    fn gauge(&mut self, name: &str, help: &str, value: Option<impl Display>) {
        if let Some(value) = value {
            self.metric(name, "gauge", help);
            self.sample(name, &[], value);
        }
    }

    fn time(&mut self, name: &str, help: &str, time: Option<DateTime<Utc>>) {
        self.gauge(name, help, time.map(|time| time.timestamp()));
    }
}

pub fn render(
    status: &Status,
    images: &[Image],
    counters: &Counters,
    disk: Option<Space>,
) -> String {
    let mut page = Page::default();

    let name = "kvmr_info";
    page.metric(name, "gauge", "The version of kvm-runners. Always 1.");
    page.sample(name, &[("version", &status.version)], 1);

    let name = "kvmr_pool_desired";
    page.metric(name, "gauge", "The size of the pool in the config.");
    for pool in &status.pools {
        page.sample(name, &[("pool", &pool.name)], pool.size);
    }
    let name = "kvmr_pool_vms";
    page.metric(name, "gauge", "The VMs of the pool in each state.");
    let count = |pool: &str, state| {
        let vms = status.vms.iter();
        vms.filter(|vm| vm.pool == pool && vm.state == state)
            .count()
    };
    for pool in &status.pools {
        for state in VmState::ALL {
            page.sample(
                name,
                &[("pool", &pool.name), ("state", &state.as_str())],
                count(&pool.name, state),
            );
        }
    }
    let name = "kvmr_runner_busy";
    page.metric(name, "gauge", "The runners of the pool that have a job.");
    for pool in &status.pools {
        let busy = count(&pool.name, VmState::Busy);
        page.sample(name, &[("pool", &pool.name)], busy);
    }
    let name = "kvmr_pool_paused";
    page.metric(name, "gauge", "1 if someone drained the pool.");
    for pool in &status.pools {
        let paused = u8::from(pool.paused);
        page.sample(name, &[("pool", &pool.name)], paused);
    }
    let name = "kvmr_pool_crash_loop";
    let help = "1 if the pool starts no VMs, because too many in a row never came online.";
    page.metric(name, "gauge", help);
    for pool in &status.pools {
        let crash_loop = u8::from(pool.crash_loop);
        page.sample(name, &[("pool", &pool.name)], crash_loop);
    }

    let counts = counters.lock();
    let name = "kvmr_vm_boot_to_online_seconds";
    let help = "The time from the creation of a VM until its runner is online.";
    page.metric(name, "histogram", help);
    for pool in &status.pools {
        let empty = Histogram::default();
        let histogram = counts.boots.get(&pool.name).unwrap_or(&empty);
        let bucket = format!("{name}_bucket");
        let mut total = 0;
        for (end, count) in BUCKETS.iter().zip(histogram.buckets) {
            total += count;
            page.sample(&bucket, &[("pool", &pool.name), ("le", end)], total);
        }
        page.sample(
            &bucket,
            &[("pool", &pool.name), ("le", &"+Inf")],
            histogram.count,
        );
        page.sample(
            &format!("{name}_sum"),
            &[("pool", &pool.name)],
            histogram.sum,
        );
        page.sample(
            &format!("{name}_count"),
            &[("pool", &pool.name)],
            histogram.count,
        );
    }
    let name = "kvmr_vm_failures_total";
    page.metric(name, "counter", "VMs that never took a job.");
    for pool in &status.pools {
        for why in VmFailure::ALL {
            let key = (pool.name.clone(), why);
            page.sample(
                name,
                &[("pool", &pool.name), ("reason", &why.as_str())],
                counts.vm_failures.get(&key).unwrap_or(&0),
            );
        }
    }

    let name = "kvmr_build_duration_seconds";
    page.metric(name, "gauge", "How long the build of each image took.");
    for image in images {
        page.sample(name, &[("image", &image.image)], image.build_seconds);
    }
    let name = "kvmr_build_failures_total";
    let help = "New images that couldn't be built, or didn't pass their test.";
    page.metric(name, "counter", help);
    for why in BuildFailure::ALL {
        let failures = counts.build_failures.get(&why).unwrap_or(&0);
        page.sample(name, &[("stage", &why.as_str())], failures);
    }
    drop(counts);
    page.time(
        "kvmr_last_update_check_timestamp",
        "When the last finished check for new images started.",
        status.updates.last_check,
    );
    let name = "kvmr_active_image_info";
    page.metric(name, "gauge", "The active image of the pool. Always 1.");
    for pool in &status.pools {
        if let Some(active) = &pool.active {
            page.sample(name, &[("pool", &pool.name), ("version", active)], 1);
        }
    }
    let name = "kvmr_ready_image_info";
    page.metric(name, "gauge", "An image that waits for approval. Always 1.");
    for ready in &status.updates.ready {
        let (line, _) = ready.image.split_once('/').unwrap_or((&ready.image, ""));
        page.sample(name, &[("line", &line), ("version", &ready.image)], 1);
    }

    page.gauge(
        "kvmr_public_repo_block",
        "1 if no VMs start, because a public repo that isn't allowed can reach the runners.",
        Some(u8::from(!status.public_repos.blocked_by.is_empty())),
    );
    page.time(
        "kvmr_public_repo_check_timestamp",
        "When the service last checked which public repos can reach the runners.",
        Some(status.public_repos.checked_at),
    );
    page.time(
        "kvmr_last_look_timestamp",
        "When the service last compared its VMs with GitHub.",
        status.looked_at,
    );
    page.gauge(
        "kvmr_disk_size_bytes",
        "The size of the disk that holds data_dir.",
        disk.map(|disk| disk.size),
    );
    page.gauge(
        "kvmr_disk_available_bytes",
        "The free space on the disk that holds data_dir.",
        disk.map(|disk| disk.available),
    );
    page.0
}

/// `None` if `metrics.listen` is empty.
pub async fn bind(listen: &str) -> Result<Option<TcpListener>> {
    if listen.is_empty() {
        return Ok(None);
    }
    let listener = TcpListener::bind(listen).await;
    let listener = listener.with_context(|| format!("can't listen on metrics.listen, {listen}"))?;
    Ok(Some(listener))
}

pub async fn serve(
    listener: Option<TcpListener>,
    api: Arc<Api>,
    cancel: CancellationToken,
) -> Result<()> {
    let Some(listener) = listener else {
        return Ok(());
    };
    let page = async move || {
        let kind = "text/plain; version=0.0.4; charset=utf-8";
        ([(CONTENT_TYPE, kind)], api.metrics())
    };
    axum::serve(listener, Router::new().route("/metrics", get(page)))
        .with_graceful_shutdown(cancel.cancelled_owned())
        .await
        .context("the metrics server failed")
}
