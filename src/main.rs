//! kvm-runners: ephemeral GitHub Actions runners in KVM virtual machines.

// Each phase of the plan adds modules before the code that uses all of them.
// Remove this once the daemon is complete.
#![allow(dead_code)]

mod arch;
mod builder;
mod config;
mod control;
mod debug;
mod files;
mod firewall;
mod github;
mod guard;
mod hostcheck;
mod hypervisor;
mod images;
mod metrics;
mod notify;
mod pool;
mod scheduler;
mod service;
mod state;
mod templates;
mod upstream;
mod vms;

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use crate::arch::{HostArch, ImageLine};
use crate::builder::{BuildImage, Builder};
use crate::config::{Config, ControlConfig, Profile, Report, UpstreamConfig};
use crate::github::Client;
use crate::hostcheck::HostFacts;
use crate::images::ImageId;
use crate::pool::execute::Executor;
use crate::upstream::ImageVersion;

const DEFAULT_CONFIG: &str = "/etc/kvm-runners/config.toml";

#[derive(Parser)]
#[command(
    version,
    about = "Ephemeral GitHub Actions runners in KVM virtual machines"
)]
struct Cli {
    /// The config file [default: /etc/kvm-runners/config.toml]
    #[arg(short, long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,

    /// The format of the log. RUST_LOG sets the level
    #[arg(long, global = true, value_enum, default_value_t = LogFormat::Text)]
    log_format: LogFormat,

    #[command(subcommand)]
    command: Command,
}

impl Cli {
    fn config_path(&self) -> &Path {
        self.config.as_deref().unwrap_or(Path::new(DEFAULT_CONFIG))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum LogFormat {
    Text,
    Json,
}

#[derive(Subcommand)]
enum Command {
    /// Run the service
    Run,
    /// Build an image
    Build(BuildArgs),
    /// Look for new upstream releases, and build and roll them out
    Update {
        /// Check now instead of at the next scheduled time
        #[arg(long, required = true)]
        now: bool,
    },
    /// Query the upstream image releases
    #[command(subcommand)]
    Upstream(UpstreamCommand),
    /// Manage built images
    #[command(subcommand)]
    Image(ImageCommand),
    /// Manage runner pools
    #[command(subcommand)]
    Pool(PoolCommand),
    /// Show pools, VMs, images and the next update check
    Status {
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Work with the config file
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Work with the host firewall rules
    #[command(subcommand)]
    Firewall(FirewallCommand),
    /// Tools for development and troubleshooting
    #[command(subcommand)]
    Debug(DebugCommand),
}

#[derive(Args)]
struct BuildArgs {
    /// The image line, such as ubuntu24
    line: ImageLine,
    /// The version, such as 20261129.29. The latest if left out
    version: Option<String>,
    /// Overrides build.profile
    #[arg(long, value_enum)]
    profile: Option<Profile>,
    /// Build in this process, without the service
    #[arg(long, conflicts_with = "promote")]
    foreground: bool,
    /// Test the image with a canary VM and roll it out
    #[arg(long)]
    promote: bool,
}

#[derive(Subcommand)]
enum UpstreamCommand {
    /// Print the latest release of an image line. Works without a config file
    Latest { line: ImageLine },
}

#[derive(Subcommand)]
enum ImageCommand {
    /// List the built images
    List,
    /// Make an image the active one: approve it, or roll back to it
    Activate { pool: String, version: String },
}

#[derive(Subcommand)]
enum PoolCommand {
    /// Remove all idle VMs and start no new ones. Running jobs finish
    Drain { pool: String },
    /// Start VMs again after a drain
    Resume { pool: String },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Check the config file and print every problem in it
    Validate {
        /// Check it for a host of this architecture instead of this one
        #[arg(long, value_enum)]
        arch: Option<HostArch>,
        /// Also check that this host has what the service needs
        #[arg(long, conflicts_with = "arch")]
        host: bool,
    },
}

#[derive(Subcommand)]
enum FirewallCommand {
    /// Print the nftables ruleset for the config
    Render {
        /// Write it to a file instead
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum DebugCommand {
    /// Create a JIT runner on GitHub, show it, and delete it again
    Jit {
        #[arg(long)]
        name: String,
        /// Can be repeated. The labels of the first pool if left out
        #[arg(long = "label", value_name = "LABEL")]
        labels: Vec<String>,
        /// Keep the runner, and write its JIT config to this file
        #[arg(long, value_name = "FILE")]
        keep: Option<PathBuf>,
    },
    /// Delete a runner from GitHub
    DeleteRunner { id: u64 },
    /// Start one VM outside the pools, and write its console.log until it ends.
    /// Doesn't check that the host firewall rules are loaded
    Spawn(SpawnArgs),
    /// Destroy a VM, and delete its folder and its runner on GitHub
    Destroy { name: String },
    /// Compare VM folders, libvirt domains and GitHub runners
    Audit,
}

#[derive(Args)]
struct SpawnArgs {
    /// The pool to take the image line and the VM's size from. The first one if
    /// left out
    #[arg(long)]
    pool: Option<String>,
    /// The image, such as 20261129.29-minimal. The newest one if left out
    #[arg(long)]
    image: Option<String>,
    /// Can be repeated. The VM takes a job that asks for these labels. The VM's
    /// own name if left out
    #[arg(long = "label", value_name = "LABEL")]
    labels: Vec<String>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(&cli);
    match run(&cli).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// The service logs to stdout, which goes to the journal. Every other command
/// logs to stderr, so its output can be piped.
fn init_logging(cli: &Cli) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let to_stdout = matches!(cli.command, Command::Run);
    let log = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(if to_stdout {
            std::io::stdout().is_terminal()
        } else {
            std::io::stderr().is_terminal()
        });
    match (to_stdout, cli.log_format) {
        (true, LogFormat::Text) => log.init(),
        (true, LogFormat::Json) => log.json().init(),
        (false, LogFormat::Text) => log.with_writer(std::io::stderr).init(),
        (false, LogFormat::Json) => log.json().with_writer(std::io::stderr).init(),
    }
}

async fn run(cli: &Cli) -> Result<ExitCode> {
    match &cli.command {
        Command::Config(ConfigCommand::Validate { arch, host }) => {
            validate_config(cli.config_path(), *arch, *host)
        }
        Command::Run => {
            let config = Config::load(cli.config_path())?;
            service::run(config, HostArch::detect()?, cancel_on_signal()?).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Build(args) if args.foreground => build_foreground(cli, args).await,
        Command::Build(args) => {
            let build = control::Build {
                line: args.line,
                version: args.version.clone(),
                profile: args.profile,
                promote: args.promote,
            };
            print_lines(&control(cli)?.build(&build).await?);
            println!("follow it with `kvm-runners status` or `journalctl -fu kvm-runners`");
            Ok(ExitCode::SUCCESS)
        }
        Command::Update { .. } => {
            print_lines(&control(cli)?.update().await?);
            Ok(ExitCode::SUCCESS)
        }
        Command::Upstream(UpstreamCommand::Latest { line }) => upstream_latest(cli, *line).await,
        Command::Image(ImageCommand::List) => {
            let images = control(cli)?.images().await?;
            print!("{}", control::image_table(&images, chrono::Utc::now()));
            Ok(ExitCode::SUCCESS)
        }
        Command::Image(ImageCommand::Activate { pool, version }) => {
            control(cli)?.activate(pool, version).await?;
            println!("pool {pool} now uses {version}. Idle VMs are replaced a few at a time");
            Ok(ExitCode::SUCCESS)
        }
        Command::Pool(PoolCommand::Drain { pool }) => {
            control(cli)?.drain(pool).await?;
            println!("pool {pool} is paused. Its idle VMs go now, and busy ones after their job");
            Ok(ExitCode::SUCCESS)
        }
        Command::Pool(PoolCommand::Resume { pool }) => {
            control(cli)?.resume(pool).await?;
            println!("pool {pool} starts VMs again");
            Ok(ExitCode::SUCCESS)
        }
        Command::Status { json } => {
            let status = control(cli)?.status().await?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                print!("{}", status.table(chrono::Utc::now()));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Firewall(FirewallCommand::Render { output }) => {
            render_firewall(cli.config_path(), output.as_deref())
        }
        Command::Debug(DebugCommand::Jit { name, labels, keep }) => {
            let config = Config::load(cli.config_path())?;
            debug::jit(&config, name, labels, keep.as_deref()).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Debug(DebugCommand::DeleteRunner { id }) => {
            debug::delete_runner(&Config::load(cli.config_path())?, *id).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Debug(DebugCommand::Audit) => not_built_yet("debug audit", 7),
        Command::Debug(DebugCommand::Spawn(args)) => {
            let config = load_valid_config(cli.config_path())?;
            let executor = Executor::new(&config, HostArch::detect()?)?;
            debug::spawn(&config, &executor, args).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Debug(DebugCommand::Destroy { name }) => {
            let config = Config::load(cli.config_path())?;
            let executor = Executor::new(&config, HostArch::detect()?)?;
            debug::destroy(&executor, name).await?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn print_lines(lines: &[String]) {
    for line in lines {
        println!("{line}");
    }
}

fn not_built_yet(command: &str, phase: u8) -> Result<ExitCode> {
    bail!("`{command}` is not implemented yet. It comes in phase {phase} of the plan")
}

/// The client for the running service.
fn control(cli: &Cli) -> Result<control::client::Client> {
    // People who may use the socket needn't be able to read the config, so
    // without one, the default path is tried.
    let socket = match Config::load(cli.config_path()) {
        Ok(config) => config.control.socket,
        Err(_) if cli.config.is_none() => ControlConfig::default().socket,
        Err(e) => return Err(e),
    };
    control::client::Client::new(&socket)
}

/// Cancelled by Ctrl-C and by systemd's SIGTERM.
fn cancel_on_signal() -> Result<CancellationToken> {
    let cancel = CancellationToken::new();
    let on_signal = cancel.clone();
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
        on_signal.cancel();
    });
    Ok(cancel)
}

async fn build_foreground(cli: &Cli, args: &BuildArgs) -> Result<ExitCode> {
    let arch = HostArch::detect()?;
    builder::check_line(args.line, arch)?;
    let config = Arc::new(Config::load(cli.config_path())?);
    let auth = config.github.auth().map_err(anyhow::Error::msg)?;
    let client = Arc::new(Client::new(&auth)?);
    let version = match &args.version {
        Some(number) => ImageVersion::from_number(args.line, number)
            .with_context(|| format!("{number:?} is not a version. Write it like 20261129.29"))?,
        None => {
            let upstream = &config.upstream;
            upstream::latest(
                &client,
                &upstream.repo,
                args.line,
                upstream.include_prereleases,
            )
            .await?
            .with_context(|| format!("{} has no release of {}", upstream.repo, args.line))?
        }
    };
    let id = ImageId {
        version,
        profile: args.profile.unwrap_or(config.build.profile),
    };

    let cancel = cancel_on_signal()?;
    let builder = Builder {
        config,
        client,
        arch,
    };
    let folder = builder.build(&id, &cancel).await?;
    println!("{}", folder.display());
    Ok(ExitCode::SUCCESS)
}

async fn upstream_latest(cli: &Cli, line: ImageLine) -> Result<ExitCode> {
    // The releases are public, so this also works before anything is set up.
    let (client, upstream) = if cli.config.is_none() && !cli.config_path().exists() {
        (Client::anonymous()?, UpstreamConfig::default())
    } else {
        let config = Config::load(cli.config_path())?;
        let auth = config.github.auth().map_err(anyhow::Error::msg)?;
        (Client::new(&auth)?, config.upstream)
    };
    let latest = upstream::latest(&client, &upstream.repo, line, upstream.include_prereleases)
        .await?
        .with_context(|| format!("{} has no release of {line}", upstream.repo))?;
    println!("{latest}");
    Ok(ExitCode::SUCCESS)
}

/// Loads the config, and fails if anything in it is wrong for this host.
/// Warnings go to stderr.
fn load_valid_config(path: &Path) -> Result<Config> {
    let config = Config::load(path)?;
    let report = config.validate(HostArch::detect()?);
    print_report(&report);
    if !report.errors.is_empty() {
        bail!("{} has errors", path.display());
    }
    Ok(config)
}

fn print_report(report: &Report) {
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    for error in &report.errors {
        eprintln!("error: {error}");
    }
}

fn render_firewall(config: &Path, output: Option<&Path>) -> Result<ExitCode> {
    let rules = firewall::render(&load_valid_config(config)?)?;
    match output {
        Some(file) => files::write_atomic(file, rules.as_bytes())?,
        None => print!("{rules}"),
    }
    Ok(ExitCode::SUCCESS)
}

fn validate_config(path: &Path, arch: Option<HostArch>, host: bool) -> Result<ExitCode> {
    let arch = match arch {
        Some(arch) => arch,
        None => HostArch::detect()?,
    };
    let config = Config::load(path)?;
    let mut report = config.validate(arch);
    if host {
        report.merge(hostcheck::check(&config, &HostFacts::probe(&config, arch)));
    }
    print_report(&report);
    if report.errors.is_empty() {
        println!("{} is valid for an {arch} host", path.display());
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn config_flag_works_after_the_subcommand() {
        let cli = Cli::parse_from(["kvm-runners", "config", "validate", "-c", "x.toml"]);
        assert_eq!(cli.config_path(), Path::new("x.toml"));
    }
}
