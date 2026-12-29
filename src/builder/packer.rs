//! Runs Packer as a child process.

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// How long Packer may take to stop its VM and clean up.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// How many lines of output an error shows.
const TAIL_LINES: usize = 15;

pub(super) struct Packer<'a> {
    pub bin: &'a str,
    /// The folder with the templates.
    pub templates: &'a Path,
    pub data_dir: &'a Path,
    /// Packer's debug log.
    pub log: &'a Path,
    pub deadline: Instant,
    pub cancel: &'a CancellationToken,
}

/// A Packer command that keeps its files under `data_dir`, because the service
/// user has no home folder.
fn command(bin: &str, data_dir: &Path) -> Result<Command> {
    let mut command = Command::new(bin);
    command.env("CHECKPOINT_DISABLE", "1");
    for (variable, folder) in [
        ("PACKER_PLUGIN_PATH", "plugins"),
        ("PACKER_CONFIG_DIR", "config"),
        ("PACKER_CACHE_DIR", "cache"),
    ] {
        let folder = data_dir.join("packer").join(folder);
        std::fs::create_dir_all(&folder)
            .with_context(|| format!("can't create {}", folder.display()))?;
        command.env(variable, folder);
    }
    Ok(command)
}

impl Packer<'_> {
    pub async fn version(bin: &str, data_dir: &Path) -> Result<String> {
        let output = command(bin, data_dir)?
            .arg("version")
            .output()
            .await
            .with_context(|| format!("can't run {bin}"))?;
        let text = String::from_utf8_lossy(&output.stdout);
        match text.lines().next().and_then(|l| l.strip_prefix("Packer v")) {
            Some(version) if output.status.success() => Ok(version.trim().to_owned()),
            _ => bail!("`{bin} version` failed with {}: {text}", output.status),
        }
    }

    /// Runs one Packer command. Its output goes to the log line by line.
    pub async fn run(&self, args: &[&str]) -> Result<()> {
        let mut child = command(self.bin, self.data_dir)?
            .args(args)
            .current_dir(self.templates)
            .env("PACKER_LOG", "1")
            .env("PACKER_LOG_PATH", self.log)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // A group of its own, so that QEMU can be stopped along with it.
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("can't run {}", self.bin))?;
        let group = Pid::from_raw(child.id().context("Packer has no process ID")? as i32);

        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let readers = [
            tokio::spawn(follow(child.stdout.take(), tail.clone())),
            tokio::spawn(follow(child.stderr.take(), tail.clone())),
        ];

        let command = args.first().copied().unwrap_or_default();
        let result = tokio::select! {
            status = child.wait() => match status? {
                status if status.success() => Ok(()),
                status => Err(format!("packer {command} failed with {status}")),
            },
            () = tokio::time::sleep_until(self.deadline) => {
                stop(&mut child, group).await;
                Err(format!("packer {command} ran past build.timeout"))
            }
            () = self.cancel.cancelled() => {
                stop(&mut child, group).await;
                Err(format!("packer {command} was cancelled"))
            }
        };
        // Whatever is left of the group, such as a QEMU that didn't stop.
        let _ = killpg(group, Signal::SIGKILL);
        for reader in readers {
            let _ = tokio::time::timeout(Duration::from_secs(5), reader).await;
        }
        if let Err(problem) = result {
            let tail = tail.lock().expect("no panics hold it");
            let lines: Vec<_> = tail.iter().map(String::as_str).collect();
            bail!("{problem}. Its last output:\n{}", lines.join("\n"));
        }
        Ok(())
    }
}

/// Asks Packer to stop, which also cleans up, and waits for it.
async fn stop(child: &mut Child, group: Pid) {
    tracing::warn!("stopping Packer and its VM");
    let _ = killpg(group, Signal::SIGINT);
    if tokio::time::timeout(STOP_TIMEOUT, child.wait())
        .await
        .is_err()
    {
        let _ = killpg(group, Signal::SIGKILL);
        let _ = child.wait().await;
    }
}

async fn follow(output: Option<impl AsyncRead + Unpin>, tail: Arc<Mutex<VecDeque<String>>>) {
    let Some(output) = output else { return };
    let mut lines = BufReader::new(output).split(b'\n');
    while let Ok(Some(line)) = lines.next_segment().await {
        let line = String::from_utf8_lossy(&line).trim_end().to_owned();
        if line.is_empty() {
            continue;
        }
        tracing::info!(target: "packer", "{line}");
        let mut tail = tail.lock().expect("no panics hold it");
        if tail.len() == TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line);
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// Writes a shell script that takes the place of Packer.
    fn fake_packer(dir: &Path, script: &str) -> String {
        // Not "packer", which is the folder for Packer's files.
        let bin = dir.join("fake-packer");
        let source = dir.join("script");
        std::fs::write(&source, format!("#!/bin/bash\n{script}\n")).unwrap();
        std::fs::set_permissions(&source, PermissionsExt::from_mode(0o755)).unwrap();
        // If this process wrote the file itself, a child that another test
        // starts at the same time could still have it open for writing. Then
        // running it fails with "Text file busy".
        let status = std::process::Command::new("cp")
            .args([&source, &bin])
            .status();
        assert!(status.unwrap().success());
        bin.to_str().unwrap().to_owned()
    }

    /// Runs a shell script in place of Packer.
    async fn run_script(
        dir: &Path,
        script: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<()> {
        Packer {
            bin: &fake_packer(dir, script),
            templates: dir,
            data_dir: dir,
            log: &dir.join("build.log"),
            deadline: Instant::now() + timeout,
            cancel,
        }
        .run(&["build", "."])
        .await
    }

    const LONG: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn packer_gets_its_own_folders() {
        let dir = tempfile::tempdir().unwrap();
        run_script(
            dir.path(),
            r#"[ "$1 $2" = "build ." ] && [ -d "$PACKER_PLUGIN_PATH" ] && [ -d "$PACKER_CACHE_DIR" ] \
               && [ "$PWD" = "$(dirname "$PACKER_LOG_PATH")" ]"#,
            LONG,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_failure_shows_the_last_output() {
        let dir = tempfile::tempdir().unwrap();
        let err = run_script(
            dir.path(),
            "for i in $(seq 40); do echo line $i; done; echo the reason >&2; exit 3",
            LONG,
            &CancellationToken::new(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("packer build failed"), "{err}");
        assert!(
            err.contains("the reason") && err.contains("line 40"),
            "{err}"
        );
        assert!(!err.contains("line 5\n"), "{err}");
    }

    /// Starts a child like Packer starts QEMU, and reports whether it still runs
    /// after `run` has returned.
    async fn child_survives(timeout: Duration, cancel_it: bool) -> (String, bool) {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let canceller = cancel.clone();
        let child = dir.path().join("child");
        if cancel_it {
            tokio::spawn(async move {
                // Once the child runs, and its process ID is written.
                while !std::fs::read_to_string(&child).is_ok_and(|pid| pid.ends_with('\n')) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                canceller.cancel();
            });
        }
        let err = run_script(
            dir.path(),
            // The child ignores the polite signal, as a hung QEMU would.
            "(trap '' INT; exec sleep 300) & echo $! > child; trap 'exit 1' INT; wait",
            timeout,
            &cancel,
        )
        .await
        .unwrap_err()
        .to_string();
        let child = std::fs::read_to_string(dir.path().join("child"))
            .unwrap_or_else(|e| panic!("the script didn't start its child ({e}): {err}"));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.trim()));
        // A zombie that nobody has reaped yet is dead too.
        (err, stat.is_ok_and(|stat| !stat.contains(") Z ")))
    }

    #[tokio::test]
    async fn a_timeout_stops_the_whole_group() {
        let (err, survives) = child_survives(Duration::from_secs(2), false).await;
        assert!(err.contains("ran past build.timeout"), "{err}");
        assert!(!survives);
    }

    #[tokio::test]
    async fn cancelling_stops_the_whole_group() {
        let (err, survives) = child_survives(LONG, true).await;
        assert!(err.contains("was cancelled"), "{err}");
        assert!(!survives);
    }

    #[tokio::test]
    async fn version_is_parsed() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_packer(dir.path(), "echo Packer v1.16.3; echo A new version is out");
        let version = Packer::version(&bin, dir.path()).await;
        assert_eq!(version.unwrap(), "1.16.3");
        assert!(Packer::version("no-such-packer", dir.path()).await.is_err());
        assert!(Packer::version("false", dir.path()).await.is_err());
    }
}
