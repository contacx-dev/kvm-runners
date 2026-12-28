//! The host's architecture (D20) and every value that depends on it.
//!
//! Nothing else in the crate branches on the architecture. Later phases add
//! the cloud image, the upstream build file, the machine
//! type and the serial console here.

use std::fmt;
use std::str::FromStr;

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum HostArch {
    X64,
    Arm64,
}

impl HostArch {
    /// Reads the architecture of the machine this runs on, as `uname -m` does.
    pub fn detect() -> Result<Self> {
        let uname = nix::sys::utsname::uname().context("uname failed")?;
        Self::from_machine(&uname.machine().to_string_lossy())
    }

    fn from_machine(machine: &str) -> Result<Self> {
        match machine {
            "x86_64" => Ok(Self::X64),
            "aarch64" => Ok(Self::Arm64),
            other => bail!(
                "this host's architecture is {other}, but kvm-runners supports only x86_64 and aarch64"
            ),
        }
    }

    /// The image lines a host of this architecture can build and run (D19).
    pub fn lines(self) -> [ImageLine; 2] {
        match self {
            Self::X64 => [ImageLine::Ubuntu24, ImageLine::Ubuntu26],
            Self::Arm64 => [ImageLine::Ubuntu24Arm64, ImageLine::Ubuntu26Arm64],
        }
    }

    /// The platform in the names of the runner agent's downloads.
    pub fn runner_platform(self) -> &'static str {
        match self {
            Self::X64 => "linux-x64",
            Self::Arm64 => "linux-arm64",
        }
    }

    pub fn qemu_binary(self) -> &'static str {
        match self {
            Self::X64 => "qemu-system-x86_64",
            Self::Arm64 => "qemu-system-aarch64",
        }
    }

    /// UEFI firmware files that have to exist on the host. x64 guests boot
    /// with SeaBIOS, which QEMU brings along.
    pub fn firmware_files(self) -> &'static [&'static str] {
        match self {
            Self::X64 => &[],
            Self::Arm64 => &[
                "/usr/share/AAVMF/AAVMF_CODE.fd",
                "/usr/share/AAVMF/AAVMF_VARS.fd",
            ],
        }
    }
}

impl fmt::Display for HostArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::X64 => "x64",
            Self::Arm64 => "arm64",
        })
    }
}

/// An upstream image line (D19), under upstream's own name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageLine {
    Ubuntu24,
    Ubuntu26,
    Ubuntu24Arm64,
    Ubuntu26Arm64,
}

impl ImageLine {
    pub const ALL: [Self; 4] = [
        Self::Ubuntu24,
        Self::Ubuntu26,
        Self::Ubuntu24Arm64,
        Self::Ubuntu26Arm64,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ubuntu24 => "ubuntu24",
            Self::Ubuntu26 => "ubuntu26",
            Self::Ubuntu24Arm64 => "ubuntu24-arm64",
            Self::Ubuntu26Arm64 => "ubuntu26-arm64",
        }
    }

    pub fn arch(self) -> HostArch {
        match self {
            Self::Ubuntu24 | Self::Ubuntu26 => HostArch::X64,
            Self::Ubuntu24Arm64 | Self::Ubuntu26Arm64 => HostArch::Arm64,
        }
    }

    /// The line for the same Ubuntu release on the other architecture.
    pub fn counterpart(self) -> Self {
        match self {
            Self::Ubuntu24 => Self::Ubuntu24Arm64,
            Self::Ubuntu26 => Self::Ubuntu26Arm64,
            Self::Ubuntu24Arm64 => Self::Ubuntu24,
            Self::Ubuntu26Arm64 => Self::Ubuntu26,
        }
    }
}

impl fmt::Display for ImageLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0:?} is not one of the image lines ubuntu24, ubuntu26, ubuntu24-arm64, ubuntu26-arm64")]
pub struct UnknownLine(String);

impl FromStr for ImageLine {
    type Err = UnknownLine;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|line| line.as_str() == s)
            .ok_or_else(|| UnknownLine(s.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_names_map_to_architectures() {
        assert_eq!(HostArch::from_machine("x86_64").unwrap(), HostArch::X64);
        assert_eq!(HostArch::from_machine("aarch64").unwrap(), HostArch::Arm64);
        let err = HostArch::from_machine("riscv64").unwrap_err().to_string();
        assert!(err.contains("riscv64"), "{err}");
    }

    #[test]
    fn this_machine_is_supported() {
        HostArch::detect().unwrap();
    }

    #[test]
    fn lines_round_trip_and_match_their_architecture() {
        for line in ImageLine::ALL {
            assert_eq!(line.as_str().parse::<ImageLine>().unwrap(), line);
            assert!(line.arch().lines().contains(&line));
            assert_ne!(line.counterpart().arch(), line.arch());
            assert_eq!(line.counterpart().counterpart(), line);
        }
        assert!("ubuntu22".parse::<ImageLine>().is_err());
    }
}
