//! kvm-runners: ephemeral GitHub Actions runners in KVM virtual machines.

// Each phase of the plan adds modules before the code that uses all of them.
// Remove this once the daemon is complete.
#![allow(dead_code)]

mod arch;
mod builder;
mod config;
mod control;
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
mod state;
mod upstream;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use tracing_subscriber::EnvFilter;

use crate::arch::HostArch;
use crate::config::{Config, Profile};
use crate::hostcheck::HostFacts;

#[derive(Parser)]
#[command(
    version,
    about = "Ephemeral GitHub Actions runners in KVM virtual machines"
)]
struct Cli {
    /// The config file
    #[arg(
        short,
        long,
        global = true,
        value_name = "FILE",
        default_value = "/etc/kvm-runners/config.toml"
    )]
    config: PathBuf,

    /// The format of the log. RUST_LOG sets the level
    #[arg(long, global = true, value_enum, default_value_t = LogFormat::Text)]
    log_format: LogFormat,

    #[command(subcommand)]
    command: Command,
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
    line: String,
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
    /// Print the latest release of an image line
    Latest { line: String },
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
    },
    /// Start one VM outside the pools
    Spawn,
    /// Destroy a VM and everything that belongs to it
    Destroy { name: String },
    /// Compare VM folders, libvirt domains and GitHub runners
    Audit,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(&cli);
    match run(&cli) {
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
    let log = tracing_subscriber::fmt().with_env_filter(filter);
    match (matches!(cli.command, Command::Run), cli.log_format) {
        (true, LogFormat::Text) => log.init(),
        (true, LogFormat::Json) => log.json().init(),
        (false, LogFormat::Text) => log.with_writer(std::io::stderr).init(),
        (false, LogFormat::Json) => log.json().with_writer(std::io::stderr).init(),
    }
}

fn run(cli: &Cli) -> Result<ExitCode> {
    match &cli.command {
        Command::Config(ConfigCommand::Validate { arch, host }) => {
            validate_config(&cli.config, *arch, *host)
        }
        Command::Run => not_built_yet("run", 4),
        Command::Build(_) => not_built_yet("build", 2),
        Command::Update { .. } => not_built_yet("update", 6),
        Command::Upstream(_) => not_built_yet("upstream", 1),
        Command::Image(_) => not_built_yet("image", 6),
        Command::Pool(_) => not_built_yet("pool", 4),
        Command::Status { .. } => not_built_yet("status", 4),
        Command::Firewall(_) => not_built_yet("firewall", 3),
        Command::Debug(DebugCommand::Jit { .. }) => not_built_yet("debug jit", 1),
        Command::Debug(DebugCommand::Audit) => not_built_yet("debug audit", 7),
        Command::Debug(_) => not_built_yet("debug", 3),
    }
}

fn not_built_yet(command: &str, phase: u8) -> Result<ExitCode> {
    bail!("`{command}` is not implemented yet. It comes in phase {phase} of the plan")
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
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    for error in &report.errors {
        eprintln!("error: {error}");
    }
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
        assert_eq!(cli.config, Path::new("x.toml"));
    }
}
