//! `Hypervisor` on libvirt.
//!
//! Every call opens a connection of its own. That takes milliseconds on the
//! local socket, and nothing has to notice when libvirt restarts.

use std::collections::HashSet;
use std::fs::{File, OpenOptions, Permissions};
use std::io::Write;
use std::ops::Deref;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, Once, PoisonError};

use anyhow::{Context, Result};
use async_trait::async_trait;
use tracing::{debug, info, warn};
use virt::connect::Connect;
use virt::domain::Domain;
use virt::error::ErrorNumber;
use virt::network::Network;
use virt::stream::Stream;
use virt::sys;

use super::network::NetworkSpec;
use super::{DomainInfo, DomainState, Hypervisor, VmSpec, seed, xml};
use crate::arch::HostArch;
use crate::config::Config;
use crate::files;
use crate::hostcheck::Capacity;

/// A job can print without end, and must not fill the host's disk that way.
const MAX_CONSOLE_BYTES: u64 = 16 * 1024 * 1024;

/// Cheap to clone.
#[derive(Clone)]
pub struct LibvirtHypervisor(Arc<Inner>);

struct Inner {
    uri: String,
    arch: HostArch,
    network: NetworkSpec,
    /// The VMs whose console this process reads.
    consoles: Arc<Mutex<HashSet<String>>>,
}

impl LibvirtHypervisor {
    pub fn new(config: &Config, arch: HostArch) -> Result<Self> {
        Ok(Self(Arc::new(Inner {
            uri: config.libvirt.uri.clone(),
            arch,
            network: NetworkSpec::new(config)?,
            consoles: Arc::default(),
        })))
    }

    /// libvirt's calls block, so they run on a thread for that.
    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Inner) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let inner = self.0.clone();
        tokio::task::spawn_blocking(move || work(&inner)).await?
    }
}

#[async_trait]
impl Hypervisor for LibvirtHypervisor {
    async fn ensure_network(&self) -> Result<()> {
        self.blocking(Inner::ensure_network).await
    }

    async fn list_domains(&self, prefix: &str) -> Result<Vec<DomainInfo>> {
        let prefix = prefix.to_owned();
        self.blocking(move |inner| inner.list_domains(&prefix))
            .await
    }

    async fn disks_in_use(&self) -> Result<HashSet<PathBuf>> {
        self.blocking(Inner::disks_in_use).await
    }

    async fn create_vm(&self, spec: VmSpec) -> Result<()> {
        self.blocking(move |inner| {
            inner
                .create_vm(&spec)
                .with_context(|| format!("can't start VM {}", spec.name))
        })
        .await
    }

    async fn attach_console(&self, name: &str, log: &Path) -> Result<()> {
        let (name, log) = (name.to_owned(), log.to_owned());
        self.blocking(move |inner| {
            inner
                .attach_console(&name, &log)
                .with_context(|| format!("can't read the console of {name}"))
        })
        .await
    }

    async fn destroy(&self, name: &str) -> Result<()> {
        let name = name.to_owned();
        self.blocking(move |inner| {
            inner
                .destroy(&name)
                .with_context(|| format!("can't destroy VM {name}"))
        })
        .await
    }
}

/// What libvirt says this host has.
pub fn capacity(uri: &str) -> Result<Capacity> {
    let node = Connection::open(uri)?.get_node_info()?;
    Ok(Capacity {
        cpus: node.cpus.into(),
        memory_mb: node.memory / 1024,
    })
}

impl Inner {
    fn connect(&self) -> Result<Connection> {
        Connection::open(&self.uri)
    }

    fn ensure_network(&self) -> Result<()> {
        let conn = self.connect()?;
        let name = &self.network.name;
        let network = match found(Network::lookup_by_name(&conn, name), ErrorNumber::NoNetwork)? {
            Some(network) => {
                self.network.check_existing(&network.get_xml_desc(0)?)?;
                network
            }
            None => {
                info!(network = name, "creating the network of the VMs");
                let network = Network::define_xml(&conn, &self.network.xml()?)
                    .with_context(|| format!("can't create the network {name}"))?;
                network.set_autostart(true)?;
                network
            }
        };
        if !network.is_active()? {
            network
                .create()
                .with_context(|| format!("can't start the network {name}"))?;
        }
        Ok(())
    }

    fn list_domains(&self, prefix: &str) -> Result<Vec<DomainInfo>> {
        let conn = self.connect()?;
        let mut domains = Vec::new();
        for domain in conn.list_all_domains(0)? {
            let name = domain.get_name()?;
            if !name.starts_with(prefix) {
                continue;
            }
            // It may have ended since it was listed.
            if let Some((state, _)) = found(domain.get_state(), ErrorNumber::NoDomain)? {
                let state = match state {
                    sys::VIR_DOMAIN_RUNNING => DomainState::Running,
                    sys::VIR_DOMAIN_PAUSED => DomainState::Paused,
                    _ => DomainState::Other,
                };
                domains.push(DomainInfo { name, state });
            }
        }
        domains.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(domains)
    }

    /// `qemu-img info` can't tell: the disk of a running VM belongs to QEMU's
    /// user, and nobody else can read it.
    fn disks_in_use(&self) -> Result<HashSet<PathBuf>> {
        let conn = self.connect()?;
        let mut files = HashSet::new();
        for domain in conn.list_all_domains(0)? {
            // It may have ended since it was listed.
            if let Some(xml) = found(domain.get_xml_desc(0), ErrorNumber::NoDomain)? {
                files.extend(xml::disk_files(&xml)?);
            }
        }
        Ok(files)
    }

    fn create_vm(&self, spec: &VmSpec) -> Result<()> {
        create_overlay(&spec.base_disk, &spec.folder.overlay(), spec.disk_gb)?;
        let iso = spec.folder.seed();
        seed::write_iso(spec, &iso)?;
        // Both hold secrets of the job. libvirt gives them to QEMU's user.
        for file in [spec.folder.overlay(), iso] {
            std::fs::set_permissions(&file, Permissions::from_mode(0o600))?;
        }
        spec.folder.open_to_qemu()?;

        let xml = xml::domain(spec, self.arch, &self.network.name)?;
        let conn = self.connect()?;
        // It starts paused, so that the console misses nothing.
        let domain = Domain::create_xml(&conn, &xml, sys::VIR_DOMAIN_START_PAUSED)?;
        let console = spec.folder.console();
        if let Err(e) = self.attach_console(&spec.name, &console) {
            if let Err(e) = domain.destroy() {
                warn!(vm = spec.name, "can't destroy the VM either: {e}");
            }
            return Err(e.context("can't read the console"));
        }
        Ok(())
    }

    /// Also resumes the VM if it's paused: it's either new, or was left like
    /// that by a service that stopped in the middle of `create_vm`.
    fn attach_console(&self, name: &str, log: &Path) -> Result<()> {
        let Some(attached) = Attached::new(&self.consoles, name) else {
            return Ok(());
        };
        let conn = self.connect()?;
        let domain = Domain::lookup_by_name(&conn, name)?;
        let stream = Stream::new(&conn, 0)?;
        // Force, because the reader of a killed service may not be gone yet.
        domain.open_console(None, &stream, sys::VIR_DOMAIN_CONSOLE_FORCE)?;
        let log = ConsoleLog::open(log)?;
        if domain.get_state()?.0 == sys::VIR_DOMAIN_PAUSED {
            domain.resume()?;
        }
        std::thread::Builder::new()
            .name("console".into())
            .spawn(move || {
                copy_console(stream, log, &attached.name);
                drop(conn);
            })?;
        Ok(())
    }

    fn destroy(&self, name: &str) -> Result<()> {
        let conn = self.connect()?;
        let Some(domain) = found(Domain::lookup_by_name(&conn, name), ErrorNumber::NoDomain)?
        else {
            return Ok(());
        };
        match domain.destroy() {
            // It ended by itself just now.
            Err(e)
                if matches!(
                    e.code(),
                    ErrorNumber::NoDomain | ErrorNumber::OperationInvalid
                ) =>
            {
                Ok(())
            }
            result => Ok(result?),
        }
    }
}

/// Turns the error that says "not found" into `None`.
fn found<T>(result: Result<T, virt::error::Error>, missing: ErrorNumber) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.code() == missing => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn create_overlay(base: &Path, overlay: &Path, size_gb: u64) -> Result<()> {
    files::run(
        Command::new("qemu-img")
            .args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b"])
            .arg(base)
            .arg(overlay)
            .arg(format!("{size_gb}G")),
    )?;
    Ok(())
}

/// `Connect` doesn't close itself.
struct Connection(Connect);

impl Connection {
    fn open(uri: &str) -> Result<Self> {
        // Otherwise libvirt also prints every error to stderr.
        static QUIET: Once = Once::new();
        QUIET.call_once(virt::error::clear_error_callback);
        Connect::open(Some(uri))
            .map(Self)
            .with_context(|| format!("can't connect to libvirt at {uri}"))
    }
}

impl Deref for Connection {
    type Target = Connect;

    fn deref(&self) -> &Connect {
        &self.0
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Err(e) = self.0.close() {
            debug!("can't close the libvirt connection: {e}");
        }
    }
}

/// An entry in `Inner::consoles`, for as long as the console is read.
struct Attached {
    consoles: Arc<Mutex<HashSet<String>>>,
    name: String,
}

impl Attached {
    /// `None` if this process reads the console already.
    fn new(consoles: &Arc<Mutex<HashSet<String>>>, name: &str) -> Option<Self> {
        let new = consoles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_owned());
        new.then(|| Self {
            consoles: consoles.clone(),
            name: name.to_owned(),
        })
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        self.consoles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.name);
    }
}

/// Runs until the VM ends or libvirt closes the stream.
fn copy_console(stream: Stream, mut log: ConsoleLog, name: &str) {
    let mut buffer = [0; 4096];
    loop {
        match stream.recv(&mut buffer) {
            Ok(0) => {
                debug!(vm = name, "the console has ended");
                break;
            }
            Ok(n) => {
                // Even if this fails, keep reading, so the guest never waits.
                if let Err(e) = log.write(&buffer[..n]) {
                    warn!(vm = name, "can't write to {}: {e}", log.path.display());
                }
            }
            Err(e) => {
                debug!(vm = name, "the console has ended: {e}");
                break;
            }
        }
    }
}

struct ConsoleLog {
    path: PathBuf,
    file: File,
    /// How many more bytes it takes. 0 once it's full or broken.
    room: u64,
}

impl ConsoleLog {
    fn open(path: &Path) -> Result<Self> {
        let open = || {
            let file = OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(path)?;
            let room = MAX_CONSOLE_BYTES.saturating_sub(file.metadata()?.len());
            std::io::Result::Ok((file, room))
        };
        let (file, room) = open().with_context(|| format!("can't open {}", path.display()))?;
        Ok(Self {
            path: path.to_owned(),
            file,
            room,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if self.room == 0 {
            return Ok(());
        }
        let left = self.room.saturating_sub(bytes.len() as u64);
        // An error leaves it at 0, so there's one warning and not thousands.
        self.room = 0;
        self.file.write_all(bytes)?;
        if left == 0 {
            self.file
                .write_all(b"\n[kvm-runners: the log is full, the rest is left out]\n")?;
        }
        self.room = left;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_console_log_has_a_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.log");
        let mut log = ConsoleLog::open(&path).unwrap();
        log.write(b"hello\n").unwrap();
        log.room = 10;
        log.write(b"0123456789abc").unwrap();
        log.write(b"never written").unwrap();
        drop(log);

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("hello\n0123456789abc\n[kvm-runners: "),
            "{text}"
        );
        assert!(!text.contains("never"), "{text}");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);

        // After a restart it goes on at the end of the file.
        let mut log = ConsoleLog::open(&path).unwrap();
        assert_eq!(log.room, MAX_CONSOLE_BYTES - text.len() as u64);
        log.write(b"more").unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().ends_with("\nmore"));
    }

    #[test]
    fn a_console_is_attached_once() {
        let consoles = Arc::default();
        let first = Attached::new(&consoles, "a").unwrap();
        assert!(Attached::new(&consoles, "a").is_none());
        assert!(Attached::new(&consoles, "b").is_some());
        drop(first);
        assert!(Attached::new(&consoles, "a").is_some());
    }

    #[test]
    fn an_overlay_uses_the_base_and_has_its_own_size() {
        let dir = tempfile::tempdir().unwrap();
        let (base, overlay) = (dir.path().join("base"), dir.path().join("overlay"));
        files::run(
            Command::new("qemu-img")
                .args(["create", "-q", "-f", "qcow2"])
                .arg(&base)
                .arg("1G"),
        )
        .unwrap();
        create_overlay(&base, &overlay, 3).unwrap();
        let info = files::run(
            Command::new("qemu-img")
                .args(["info", "--output=json"])
                .arg(&overlay),
        )
        .unwrap();
        let info: serde_json::Value = serde_json::from_str(&info).unwrap();
        assert_eq!(info["virtual-size"], 3u64 << 30);
        assert_eq!(info["backing-filename"], base.to_str().unwrap());
        assert!(create_overlay(&dir.path().join("none"), &overlay, 3).is_err());
    }
}
