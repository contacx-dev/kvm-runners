//! `kvm-runners debug`: tools for development and troubleshooting.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::Utc;

use crate::SpawnArgs;
use crate::arch::ImageLine;
use crate::config::{Config, RunnerScope};
use crate::github::{Client, Secret};
use crate::images::{Catalog, ImageId};
use crate::pool::execute::{Executor, NewVm};

fn connect(config: &Config) -> Result<(Client, RunnerScope)> {
    let scope = config.github.scope().map_err(anyhow::Error::msg)?;
    let auth = config.github.auth().map_err(anyhow::Error::msg)?;
    Ok((Client::new(&auth)?, scope))
}

/// Creates a JIT runner and shows what GitHub made of it. Then deletes it, or
/// writes its config to `keep`.
pub async fn jit(
    config: &Config,
    name: &str,
    labels: &[String],
    keep: Option<&Path>,
) -> Result<()> {
    let (client, scope) = connect(config)?;
    let pool = config.pools.first();
    let labels = match (labels, pool) {
        ([], Some(pool)) => &pool.labels,
        _ => labels,
    };
    let group = pool.and_then(|pool| pool.runner_group_id).unwrap_or(1);

    let jit = client
        .create_jit_runner(&scope, name, group, labels)
        .await?;
    let id = jit.runner.id;
    println!("created runner {id}");
    let result = async {
        show(&client, &scope, id, labels).await?;
        match keep {
            Some(file) => write_secret(file, &jit.encoded_jit_config),
            None => Ok(()),
        }
    }
    .await;
    if keep.is_some() && result.is_ok() {
        return Ok(());
    }
    // Whatever went wrong, the runner must not stay behind.
    client
        .delete_runner(&scope, id)
        .await
        .with_context(|| format!("runner {id} ({name}) is still on GitHub"))?;
    if client.get_runner(&scope, id).await?.is_some() {
        bail!("GitHub still lists runner {id} after deleting it");
    }
    println!("deleted runner {id}");
    result
}

pub async fn delete_runner(config: &Config, id: u64) -> Result<()> {
    let (client, scope) = connect(config)?;
    client.delete_runner(&scope, id).await?;
    println!("runner {id} is deleted");
    Ok(())
}

/// Starts a VM and stays until it ends, because this process writes its
/// console.log. The VM's folder stays, so the log can be read.
pub async fn spawn(config: &Config, executor: &Executor, args: &SpawnArgs) -> Result<()> {
    let pool = match &args.pool {
        Some(name) => config.pools.iter().find(|pool| &pool.name == name),
        None => config.pools.first(),
    }
    .context("the config has no such pool")?;
    let image = choose_image(
        &executor.catalog,
        pool.image.parse()?,
        args.image.as_deref(),
    )?;
    // Without the prefix of the service's own VMs, the service leaves it alone.
    let name = format!("debug-{}-{:08x}", config.host_id, rand::random::<u32>());
    let labels = match args.labels.as_slice() {
        [] => std::slice::from_ref(&name),
        labels => labels,
    };

    executor.hypervisor.ensure_network().await?;
    println!("starting {name} from {image}");
    let record = executor
        .spawn(
            NewVm {
                name: name.clone(),
                pool,
                image,
                labels,
            },
            Utc::now(),
        )
        .await?;
    let console = executor.vms.folder(&name).console();
    println!(
        "  runner:  {} with labels {}",
        record.runner_id,
        labels.join(", ")
    );
    println!("  console: {}", console.display());
    println!("  delete:  kvm-runners debug destroy {name}");
    println!("waiting for the VM to end. Ctrl-C leaves it running, without a console log");
    tokio::select! {
        ended = wait_until_gone(executor, &name) => ended?,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            println!("{name} may still run");
            return Ok(());
        }
    }
    println!("{name} has ended. It printed:");
    let log =
        std::fs::read(&console).with_context(|| format!("can't read {}", console.display()))?;
    for line in String::from_utf8_lossy(&log).lines() {
        if let Some(at) = line.find("KVMR: ") {
            println!("  {}", line[at..].trim_end());
        }
    }
    Ok(())
}

async fn wait_until_gone(executor: &Executor, name: &str) -> Result<()> {
    while !executor.hypervisor.list_domains(name).await?.is_empty() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(())
}

/// The image in the folder `wanted`, or the newest one of the line.
pub fn choose_image(catalog: &Catalog, line: ImageLine, wanted: Option<&str>) -> Result<ImageId> {
    let images = catalog.list(line)?;
    let found = match wanted {
        Some(folder) => images.iter().find(|(id, _)| id.folder() == folder),
        None => images.last(),
    };
    match found {
        Some((id, _)) => Ok(*id),
        None => bail!(
            "there is no image {line}{}. Build one with `kvm-runners build {line} --foreground`",
            wanted
                .map(|folder| format!("/{folder}"))
                .unwrap_or_default()
        ),
    }
}

pub async fn destroy(executor: &Executor, name: &str) -> Result<()> {
    let record = executor.vms.get(name)?;
    if record.is_none() && executor.hypervisor.list_domains(name).await?.is_empty() {
        bail!("there is no VM {name}");
    }
    executor
        .remove(name, record.map(|record| record.runner_id))
        .await?;
    println!("{name} is gone");
    Ok(())
}

async fn show(client: &Client, scope: &RunnerScope, id: u64, expected: &[String]) -> Result<()> {
    let listed = client.list_runners(scope, "").await?;
    let runner = listed
        .iter()
        .find(|runner| runner.id == id)
        .with_context(|| format!("GitHub doesn't list runner {id}"))?;
    println!("  name:   {}", runner.name);
    println!("  status: {}", runner.status);
    println!("  labels: {}", runner.label_names().join(", "));
    if runner.label_names() != expected {
        bail!("GitHub gave the runner other labels than {expected:?}");
    }
    Ok(())
}

/// Writes a new file that only this user can read.
fn write_secret(path: &Path, secret: &Secret) -> Result<()> {
    let write = || -> std::io::Result<()> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?
            .write_all(secret.expose().as_bytes())
    };
    write().with_context(|| format!("can't write the JIT config to {}", path.display()))
}
