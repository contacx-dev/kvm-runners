//! `kvm-runners debug`: tools for development and troubleshooting.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::config::{Config, RunnerScope};
use crate::github::{Client, Secret};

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
