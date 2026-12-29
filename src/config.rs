//! `config.toml`: its structure, its defaults, and the checks that need only
//! the file and the host's architecture. `hostcheck` holds the checks that look
//! at the host itself.

use std::collections::HashSet;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use croner::Cron;
use croner::parser::{CronParser, Seconds, Year};
use globset::{GlobBuilder, GlobMatcher};
use regex::Regex;
use serde::Deserialize;

use crate::arch::{HostArch, ImageLine};

/// The size of the disk that images are built on. A VM's disk can't be smaller,
/// because it's an overlay on top of the image. Upstream uses 75 GB, but one of
/// its tests needs 17 GB to be free, and its x64 images have outgrown that.
pub const IMAGE_DISK_GB: u64 = 85;

/// Labels with this prefix belong to the canary VM (D14).
pub const CANARY_LABEL_PREFIX: &str = "kvmr-canary-";

const HOUR: Duration = Duration::from_secs(60 * 60);
const MINUTE: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub host_id: String,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    pub github: GithubConfig,
    #[serde(default)]
    pub upstream: UpstreamConfig,
    #[serde(default)]
    pub build: BuildConfig,
    #[serde(default)]
    pub libvirt: LibvirtConfig,
    #[serde(default)]
    pub egress: EgressConfig,
    #[serde(default)]
    pub pools: Vec<PoolConfig>,
    #[serde(default)]
    pub vm: VmConfig,
    #[serde(default)]
    pub rollout: RolloutConfig,
    #[serde(default)]
    pub control: ControlConfig,
    #[serde(default)]
    pub metrics: MetricsConfig,
    #[serde(default)]
    pub notify: NotifyConfig,
}

fn default_data_dir() -> PathBuf {
    "/var/lib/kvm-runners".into()
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubConfig {
    pub org: Option<String>,
    pub repo: Option<String>,
    #[serde(default)]
    pub allow_public_repos: Vec<String>,
    pub app_id: Option<u64>,
    pub installation_id: Option<u64>,
    pub private_key_path: Option<PathBuf>,
    pub token_path: Option<PathBuf>,
}

/// Where runners register (D16).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerScope {
    Org(String),
    Repo { owner: String, name: String },
}

/// How the service signs in to GitHub (D10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubAuth {
    App {
        app_id: u64,
        installation_id: u64,
        private_key_path: PathBuf,
    },
    Token {
        path: PathBuf,
    },
}

impl GithubConfig {
    pub fn scope(&self) -> Result<RunnerScope, String> {
        match (&self.org, &self.repo) {
            (Some(_), Some(_)) => Err(
                "github.org and github.repo are both set. Keep org for organization runners, \
                 or repo for repository runners"
                    .into(),
            ),
            (None, None) => Err(
                "neither github.org nor github.repo is set. Set org for organization runners, \
                 or repo for repository runners"
                    .into(),
            ),
            (Some(org), None) if OWNER.is_match(org) => Ok(RunnerScope::Org(org.clone())),
            (Some(org), None) => Err(format!(
                "github.org is {org:?}, which is not an organization name. Use the name from \
                 github.com/<name>, without a slash"
            )),
            (None, Some(repo)) => match split_repo(repo) {
                Some((owner, name)) => Ok(RunnerScope::Repo {
                    owner: owner.to_owned(),
                    name: name.to_owned(),
                }),
                None => Err(format!(
                    "github.repo is {repo:?}. Write it as owner/name, such as \"my-user/my-repo\""
                )),
            },
        }
    }

    pub fn auth(&self) -> Result<GithubAuth, String> {
        let app_fields = [
            ("app_id", self.app_id.is_some()),
            ("installation_id", self.installation_id.is_some()),
            ("private_key_path", self.private_key_path.is_some()),
        ];
        let any_app = app_fields.iter().any(|(_, set)| *set);
        match (
            self.app_id,
            self.installation_id,
            &self.private_key_path,
            &self.token_path,
        ) {
            (_, _, _, Some(_)) if any_app => Err(
                "github has both GitHub App fields and token_path set. Keep app_id, \
                 installation_id and private_key_path for a GitHub App, or token_path for a \
                 fine-grained PAT"
                    .into(),
            ),
            (_, _, _, Some(path)) => Ok(GithubAuth::Token { path: path.clone() }),
            (Some(app_id), Some(installation_id), Some(key), None) => Ok(GithubAuth::App {
                app_id,
                installation_id,
                private_key_path: key.clone(),
            }),
            _ if any_app => {
                let missing: Vec<_> = app_fields
                    .iter()
                    .filter(|(_, set)| !set)
                    .map(|(name, _)| format!("github.{name}"))
                    .collect();
                Err(format!(
                    "GitHub App auth needs app_id, installation_id and private_key_path. \
                     Missing: {}",
                    missing.join(", ")
                ))
            }
            _ => Err(
                "no GitHub auth is set. Set github.app_id, github.installation_id and \
                 github.private_key_path for a GitHub App, or github.token_path for a \
                 fine-grained PAT"
                    .into(),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpstreamConfig {
    pub repo: String,
    pub check_schedule: String,
    pub timezone: String,
    pub include_prereleases: bool,
}

impl Default for UpstreamConfig {
    fn default() -> Self {
        Self {
            repo: "actions/runner-images".into(),
            check_schedule: "0 2 * * WED".into(),
            timezone: "UTC".into(),
            include_prereleases: false,
        }
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, serde::Serialize, clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    /// Every upstream provisioner
    Full,
    /// A small image for development: Docker and the runner only
    Minimal,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BuildConfig {
    pub cpus: u32,
    pub memory_mb: u64,
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
    pub min_free_disk_gb: u64,
    pub keep_images: u32,
    pub max_attempts_per_tag: u32,
    #[serde(with = "humantime_serde")]
    pub retry_after: Duration,
    pub packer_bin: String,
    pub runner_version: String,
    pub profile: Profile,
}

impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            cpus: 8,
            memory_mb: 16384,
            timeout: 6 * HOUR,
            min_free_disk_gb: 100,
            keep_images: 2,
            max_attempts_per_tag: 3,
            retry_after: 24 * HOUR,
            packer_bin: "packer".into(),
            runner_version: "latest".into(),
            profile: Profile::Full,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LibvirtConfig {
    pub uri: String,
    pub network: String,
    pub network_cidr: String,
    pub bridge: String,
}

impl Default for LibvirtConfig {
    fn default() -> Self {
        Self {
            uri: "qemu:///system".into(),
            network: "kvm-runners".into(),
            network_cidr: "10.211.0.0/22".into(),
            bridge: "kvmr0".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EgressConfig {
    pub internet_only: bool,
    /// There is no default, because interface names differ from host to host.
    pub uplink: Option<String>,
    pub allow: Vec<String>,
    pub block_extra: Vec<String>,
    pub dns_forwarders: Vec<String>,
}

impl Default for EgressConfig {
    fn default() -> Self {
        Self {
            internet_only: true,
            uplink: None,
            allow: Vec::new(),
            block_extra: Vec::new(),
            dns_forwarders: vec!["1.1.1.1".into(), "8.8.8.8".into()],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolConfig {
    pub name: String,
    /// An `ImageLine`. It stays a string here so that a wrong one gets an error
    /// that names the right line for the host.
    pub image: String,
    pub size: u32,
    /// Org runners only. Unset means 1, the org's Default group.
    pub runner_group_id: Option<u64>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default = "default_vcpus")]
    pub vcpus: u32,
    #[serde(default = "default_memory_mb")]
    pub memory_mb: u64,
    #[serde(default = "default_disk_gb")]
    pub disk_gb: u64,
    #[serde(default = "default_swap_gb")]
    pub swap_gb: u64,
}

fn default_vcpus() -> u32 {
    4
}
fn default_memory_mb() -> u64 {
    16384
}
fn default_disk_gb() -> u64 {
    100
}
fn default_swap_gb() -> u64 {
    4
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VmConfig {
    #[serde(with = "humantime_serde")]
    pub register_timeout: Duration,
    #[serde(with = "humantime_serde")]
    pub idle_recycle_after: Duration,
    #[serde(with = "humantime_serde")]
    pub max_lifetime: Duration,
    pub spawn_concurrency: u32,
    pub crashloop_threshold: u32,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            register_timeout: 10 * MINUTE,
            idle_recycle_after: 24 * HOUR,
            max_lifetime: 72 * HOUR,
            spawn_concurrency: 2,
            crashloop_threshold: 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RolloutConfig {
    pub batch_size: u32,
    #[serde(with = "humantime_serde")]
    pub canary_timeout: Duration,
    pub auto_rollback: bool,
    pub auto_promote: bool,
    pub canary_workflow: Option<CanaryWorkflow>,
}

impl Default for RolloutConfig {
    fn default() -> Self {
        Self {
            batch_size: 2,
            canary_timeout: 10 * MINUTE,
            auto_rollback: true,
            auto_promote: true,
            canary_workflow: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanaryWorkflow {
    pub repo: String,
    pub workflow: String,
    #[serde(rename = "ref", default = "default_ref")]
    pub git_ref: String,
}

fn default_ref() -> String {
    "main".into()
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ControlConfig {
    pub socket: PathBuf,
}

impl Default for ControlConfig {
    fn default() -> Self {
        Self {
            socket: "/run/kvm-runners/control.sock".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetricsConfig {
    /// Empty turns metrics off.
    pub listen: String,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:9466".into(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifyConfig {
    /// Empty turns notifications off.
    pub webhook_url: String,
}

/// An IPv4 or IPv6 network, such as `10.0.0.0/8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    pub addr: IpAddr,
    pub prefix: u8,
}

impl Cidr {
    /// The first address, which is the network's own.
    pub fn first(&self) -> IpAddr {
        match self.addr {
            IpAddr::V4(addr) => Ipv4Addr::from_bits(addr.to_bits() & !self.v4_hosts()).into(),
            IpAddr::V6(addr) => Ipv6Addr::from_bits(addr.to_bits() & !self.v6_hosts()).into(),
        }
    }

    /// The last address. In an IPv4 network, it's the broadcast address.
    pub fn last(&self) -> IpAddr {
        match self.addr {
            IpAddr::V4(addr) => Ipv4Addr::from_bits(addr.to_bits() | self.v4_hosts()).into(),
            IpAddr::V6(addr) => Ipv6Addr::from_bits(addr.to_bits() | self.v6_hosts()).into(),
        }
    }

    /// The bits that differ between the addresses of the network.
    fn v4_hosts(&self) -> u32 {
        u32::MAX.checked_shr(self.prefix.into()).unwrap_or(0)
    }

    fn v6_hosts(&self) -> u128 {
        u128::MAX.checked_shr(self.prefix.into()).unwrap_or(0)
    }
}

impl FromStr for Cidr {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let bad = || format!("{s:?} is not an IPv4 or IPv6 network, such as \"10.0.0.0/8\"");
        let Some((addr, prefix)) = s.split_once('/') else {
            return Err(match s.parse::<IpAddr>() {
                Ok(IpAddr::V4(_)) => format!("{s:?} has no prefix length. Write \"{s}/32\""),
                Ok(IpAddr::V6(_)) => format!("{s:?} has no prefix length. Write \"{s}/128\""),
                Err(_) => bad(),
            });
        };
        let addr: IpAddr = addr.parse().map_err(|_| bad())?;
        // u8's parser takes a leading "+", which nft doesn't.
        if !prefix.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        let prefix: u8 = prefix.parse().map_err(|_| bad())?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        if prefix > max {
            return Err(format!(
                "{s:?} has a prefix length over {max}, the most this kind of address can have"
            ));
        }
        Ok(Self { addr, prefix })
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

/// What a check found. Errors stop the service. Warnings don't.
#[derive(Debug, Default)]
pub struct Report {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl Report {
    pub fn error(&mut self, message: impl Into<String>) {
        self.errors.push(message.into());
    }

    pub fn warn(&mut self, message: impl Into<String>) {
        self.warnings.push(message.into());
    }

    pub fn merge(&mut self, other: Report) {
        self.errors.extend(other.errors);
        self.warnings.extend(other.warnings);
    }
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("the pattern is a constant")
}

/// No hyphen: a host finds its own runners by the prefix `kvmr-<host_id>-`, and
/// with one, the prefix of host `bm` would also match the runners of `bm-1`.
static HOST_ID: LazyLock<Regex> = LazyLock::new(|| regex(r"^[a-z0-9]{1,12}$"));
static POOL_NAME: LazyLock<Regex> = LazyLock::new(|| regex(r"^[a-z0-9-]{1,32}$"));
static BRIDGE: LazyLock<Regex> = LazyLock::new(|| regex(r"^[a-z0-9-]{1,15}$"));
/// No quotes and no `*`: the name goes into the nftables ruleset, where a
/// trailing `*` would match every interface that starts the same way.
static UPLINK: LazyLock<Regex> = LazyLock::new(|| regex(r"^[A-Za-z0-9_.-]{1,15}$"));
static OWNER: LazyLock<Regex> = LazyLock::new(|| regex(r"^[A-Za-z0-9_-]+$"));
static REPO_NAME: LazyLock<Regex> = LazyLock::new(|| regex(r"^[A-Za-z0-9._-]+$"));
static RUNNER_VERSION: LazyLock<Regex> = LazyLock::new(|| regex(r"^(latest|\d+\.\d+\.\d+)$"));
/// The labels of GitHub's own hosted runners, such as `ubuntu-24.04-arm`.
static HOSTED_LABEL: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)^(ubuntu|windows|macos)-(latest|slim|\d+)([.-].*)?$"));

/// Splits `owner/name`, or returns `None` if it has another form.
pub fn split_repo(repo: &str) -> Option<(&str, &str)> {
    let (owner, name) = repo.split_once('/')?;
    (OWNER.is_match(owner) && REPO_NAME.is_match(name)).then_some((owner, name))
}

impl Config {
    /// Reads the file without validating it.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("can't read the config file {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("can't parse {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }

    /// Runs every check that needs only the file and the architecture. It
    /// collects all problems, so one run shows everything there is to fix.
    pub fn validate(&self, arch: HostArch) -> Report {
        let mut report = Report::default();
        if !HOST_ID.is_match(&self.host_id) {
            report.error(format!(
                "host_id is {:?}. Use 1 to 12 characters from a-z and 0-9",
                self.host_id
            ));
        }
        if !self.data_dir.is_absolute() {
            report.error(format!(
                "data_dir is {}. Use an absolute path, because libvirt opens files in it too",
                self.data_dir.display()
            ));
        }
        self.validate_github(&mut report);
        self.validate_upstream(&mut report);
        self.validate_build(&mut report);
        self.validate_network(&mut report);
        self.validate_pools(arch, &mut report);
        self.validate_services(&mut report);
        self.validate_minimums(&mut report);
        report
    }

    fn validate_github(&self, report: &mut Report) {
        if let Err(e) = self.github.auth() {
            report.error(e);
        }
        for pattern in &self.github.allow_public_repos {
            if let Err(e) = repo_pattern(pattern) {
                report.error(format!("github.allow_public_repos: {e}"));
            }
        }
        let scope = match self.github.scope() {
            Ok(scope) => scope,
            Err(e) => {
                report.error(e);
                return;
            }
        };
        if let RunnerScope::Repo { .. } = scope {
            for pool in self.pools.iter().filter(|p| p.runner_group_id.is_some()) {
                report.error(format!(
                    "pool {:?}: runner_group_id is only for organization runners. Remove it, \
                     because github.repo is set and repositories have no runner groups",
                    pool.name
                ));
            }
        }
        if let Some(canary) = &self.rollout.canary_workflow {
            validate_canary(canary, &scope, report);
        }
    }

    fn validate_upstream(&self, report: &mut Report) {
        if split_repo(&self.upstream.repo).is_none() {
            report.error(format!(
                "upstream.repo is {:?}. Write it as owner/name, such as \"actions/runner-images\"",
                self.upstream.repo
            ));
        }
        if let Err(e) = parse_cron(&self.upstream.check_schedule) {
            report.error(format!(
                "upstream.check_schedule is {:?}, which is not a 5-field cron schedule, such as \
                 \"0 2 * * WED\": {e}",
                self.upstream.check_schedule
            ));
        }
        if self.upstream.timezone.parse::<chrono_tz::Tz>().is_err() {
            report.error(format!(
                "upstream.timezone is {:?}. Use a name from the tz database, such as \"UTC\" or \
                 \"Europe/Berlin\"",
                self.upstream.timezone
            ));
        }
    }

    fn validate_build(&self, report: &mut Report) {
        if !RUNNER_VERSION.is_match(&self.build.runner_version) {
            report.error(format!(
                "build.runner_version is {:?}. Use \"latest\" or a version such as \"2.339.1\", \
                 without a v",
                self.build.runner_version
            ));
        }
    }

    fn validate_network(&self, report: &mut Report) {
        if !BRIDGE.is_match(&self.libvirt.bridge) {
            report.error(format!(
                "libvirt.bridge is {:?}. Use 1 to 15 characters from a-z, 0-9 and -",
                self.libvirt.bridge
            ));
        }
        match self.libvirt.network_cidr.parse::<Cidr>() {
            Ok(cidr) if cidr.addr.is_ipv6() => {
                report.error("libvirt.network_cidr is an IPv6 network. The VM network is IPv4 only")
            }
            Ok(cidr) if cidr.prefix > 29 => report.error(format!(
                "libvirt.network_cidr is {cidr}, which has too few addresses. Use a /29 or larger, \
                 such as \"10.211.0.0/22\""
            )),
            Ok(_) => {}
            Err(e) => report.error(format!("libvirt.network_cidr: {e}")),
        }

        let egress = &self.egress;
        for (field, entries) in [
            ("allow", &egress.allow),
            ("block_extra", &egress.block_extra),
        ] {
            for entry in entries {
                if let Err(e) = entry.parse::<Cidr>() {
                    report.error(format!("egress.{field}: {e}"));
                }
            }
        }
        for forwarder in &egress.dns_forwarders {
            if forwarder.parse::<IpAddr>().is_err() {
                report.error(format!(
                    "egress.dns_forwarders: {forwarder:?} is not an IP address"
                ));
            }
        }
        match &egress.uplink {
            Some(uplink) if !UPLINK.is_match(uplink) => report.error(format!(
                "egress.uplink is {uplink:?}, which is not an interface name. List them with \
                 `ip -br link`"
            )),
            None if egress.internet_only => report.error(
                "egress.uplink is not set. Set it to the host's internet interface, which \
                 `ip route show default` names after \"dev\"",
            ),
            _ => {}
        }
        if !egress.internet_only {
            report.warn(
                "egress.internet_only is false, so jobs can reach the LAN, VPNs and every other \
                 network this host routes to",
            );
            if !egress.allow.is_empty() || !egress.block_extra.is_empty() {
                report.warn(
                    "egress.allow and egress.block_extra are ignored while egress.internet_only \
                     is false",
                );
            }
        }
    }

    fn validate_pools(&self, arch: HostArch, report: &mut Report) {
        if self.pools.is_empty() {
            report.error("no pool is configured. Add at least one [[pools]] section");
        }
        let mut names = HashSet::new();
        for pool in &self.pools {
            let name = &pool.name;
            if !POOL_NAME.is_match(name) {
                report.error(format!(
                    "pool {name:?}: the name must be 1 to 32 characters from a-z, 0-9 and -"
                ));
            }
            if !names.insert(name) {
                report.error(format!(
                    "pool {name:?} is configured twice. Give each pool its own name"
                ));
            }
            if let Err(e) = check_image(&pool.image, arch) {
                report.error(format!("pool {name:?}: {e}"));
            }
            if pool.disk_gb < IMAGE_DISK_GB {
                report.error(format!(
                    "pool {name:?}: disk_gb is {}. It must be at least {IMAGE_DISK_GB}, the size of \
                     the base image",
                    pool.disk_gb
                ));
            }
            if pool.vcpus == 0 || pool.memory_mb == 0 {
                report.error(format!(
                    "pool {name:?}: vcpus and memory_mb must be more than 0"
                ));
            }
            validate_labels(pool, report);
        }
    }

    fn validate_services(&self, report: &mut Report) {
        let listen = &self.metrics.listen;
        if !listen.is_empty() && listen.parse::<SocketAddr>().is_err() {
            report.error(format!(
                "metrics.listen is {listen:?}. Use an address and a port, such as \
                 \"127.0.0.1:9466\", or \"\" to turn metrics off"
            ));
        }
        // The message leaves the URL out, because a webhook URL is a secret.
        let url = &self.notify.webhook_url;
        if !url.is_empty() && !url.starts_with("https://") && !url.starts_with("http://") {
            report.error("notify.webhook_url must start with https:// or http://");
        }
    }

    /// With any of these at 0, the service would run but never do its work.
    fn validate_minimums(&self, report: &mut Report) {
        for (field, value) in [
            ("build.cpus", u64::from(self.build.cpus)),
            ("build.memory_mb", self.build.memory_mb),
            ("build.keep_images", self.build.keep_images.into()),
            (
                "build.max_attempts_per_tag",
                self.build.max_attempts_per_tag.into(),
            ),
            ("vm.spawn_concurrency", self.vm.spawn_concurrency.into()),
            ("vm.crashloop_threshold", self.vm.crashloop_threshold.into()),
            ("rollout.batch_size", self.rollout.batch_size.into()),
        ] {
            if value == 0 {
                report.error(format!("{field} is 0. It must be at least 1"));
            }
        }
    }
}

/// `upstream.check_schedule`: minute, hour, day of the month, month and weekday.
pub fn parse_cron(schedule: &str) -> Result<Cron, String> {
    let cron = CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .build()
        .parse(schedule)
        .map_err(|e| e.to_string())?;
    match cron.find_next_occurrence(&Utc::now(), false) {
        Ok(_) => Ok(cron),
        Err(_) => Err("it names a date that doesn't exist".into()),
    }
}

/// An entry of `github.allow_public_repos`. GitHub's names ignore case. `*`
/// doesn't match the `/`.
pub fn repo_pattern(pattern: &str) -> Result<GlobMatcher, String> {
    let has_form = pattern
        .split_once('/')
        .is_some_and(|(owner, name)| !owner.is_empty() && !name.is_empty() && !name.contains('/'));
    if !has_form {
        return Err(format!(
            "{pattern:?} must have the form owner/name, such as \"my-org/docs-*\""
        ));
    }
    GlobBuilder::new(pattern)
        .case_insensitive(true)
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|e| format!("{pattern:?} is not a valid pattern: {}", e.kind()))
}

fn validate_canary(canary: &CanaryWorkflow, scope: &RunnerScope, report: &mut Report) {
    let Some((canary_owner, canary_name)) = split_repo(&canary.repo) else {
        report.error(format!(
            "rollout.canary_workflow: repo is {:?}. Write it as owner/name",
            canary.repo
        ));
        return;
    };
    match scope {
        RunnerScope::Repo { owner, name } => {
            if !canary_owner.eq_ignore_ascii_case(owner) || !canary_name.eq_ignore_ascii_case(name)
            {
                report.error(format!(
                    "rollout.canary_workflow: repo is {:?}, but it must be github.repo \
                     ({owner}/{name}), because repository runners only take jobs from their own \
                     repository",
                    canary.repo
                ));
            }
        }
        RunnerScope::Org(org) => {
            if !canary_owner.eq_ignore_ascii_case(org) {
                report.error(format!(
                    "rollout.canary_workflow: repo is {:?}, but it must belong to github.org \
                     ({org}), because organization runners only take jobs from that organization",
                    canary.repo
                ));
            }
        }
    }
}

fn check_image(image: &str, arch: HostArch) -> Result<ImageLine, String> {
    let supported = arch.lines().map(ImageLine::as_str).join(" or ");
    let line: ImageLine = image
        .parse()
        .map_err(|e| format!("image: {e}. On this {arch} host, use {supported}"))?;
    if line.arch() != arch {
        return Err(format!(
            "image {line} is for {} hosts, but this host is {arch}. Use {} instead",
            line.arch(),
            line.counterpart()
        ));
    }
    Ok(line)
}

fn validate_labels(pool: &PoolConfig, report: &mut Report) {
    let name = &pool.name;
    if pool.labels.is_empty() {
        report.error(format!(
            "pool {name:?} has no labels, so no workflow could reach it. Add one, such as \
             labels = [\"kvm\"]"
        ));
    }
    for label in &pool.labels {
        if label.trim().is_empty() {
            report.error(format!("pool {name:?} has an empty label"));
        }
        if label.to_lowercase().starts_with(CANARY_LABEL_PREFIX) {
            report.error(format!(
                "pool {name:?}: label {label:?} starts with {CANARY_LABEL_PREFIX}, which is \
                 reserved for the VM that tests a new image"
            ));
        }
        if HOSTED_LABEL.is_match(label) {
            report.warn(format!(
                "pool {name:?}: GitHub-hosted runners also use the label {label:?}, so it is \
                 unclear where a job that asks for it runs"
            ));
        }
    }
}

#[cfg(test)]
mod tests;
