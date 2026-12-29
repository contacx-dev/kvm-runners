//! The host's architecture (D20) and every value that depends on it.
//!
//! Nothing else in the crate branches on the architecture.

use std::fmt;
use std::str::FromStr;

use anyhow::{Context, Result};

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
        [Self::X64, Self::Arm64]
            .into_iter()
            .find(|arch| arch.machine() == machine)
            .with_context(|| {
                format!(
                    "this host's architecture is {machine}, but kvm-runners supports only x86_64 \
                     and aarch64"
                )
            })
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

    pub fn machine_type(self) -> &'static str {
        match self {
            Self::X64 => "q35",
            Self::Arm64 => "virt",
        }
    }

    /// The name that the kernel, QEMU and libvirt use.
    pub fn machine(self) -> &'static str {
        match self {
            Self::X64 => "x86_64",
            Self::Arm64 => "aarch64",
        }
    }

    /// The `<features>` of a libvirt domain. Without `acpi`, a guest's poweroff
    /// doesn't end its domain.
    pub fn domain_features(self) -> &'static [&'static str] {
        match self {
            Self::X64 => &["acpi", "apic"],
            Self::Arm64 => &["acpi"],
        }
    }

    /// CPU features to hide from guests, so that they can't use KVM themselves.
    /// QEMU knows both names on every x64 CPU, so there's no need to find out
    /// which one the host has. arm64 guests only get KVM if asked for.
    pub fn nested_kvm_features(self) -> &'static [&'static str] {
        match self {
            Self::X64 => &["vmx", "svm"],
            Self::Arm64 => &[],
        }
    }

    /// The UEFI firmware that guests boot with. x64 guests boot with SeaBIOS,
    /// which QEMU brings along.
    pub fn uefi(self) -> Option<Uefi> {
        match self {
            Self::X64 => None,
            // From the package qemu-efi-aarch64. AAVMF_CODE.fd links to the
            // build without Secure Boot.
            Self::Arm64 => Some(Uefi {
                code: "/usr/share/AAVMF/AAVMF_CODE.fd",
                vars: "/usr/share/AAVMF/AAVMF_VARS.fd",
            }),
        }
    }

    /// The architecture in the names of Ubuntu's cloud images.
    fn cloud_image_arch(self) -> &'static str {
        match self {
            Self::X64 => "amd64",
            Self::Arm64 => "arm64",
        }
    }
}

/// Firmware files on the host.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct Uefi {
    pub code: &'static str,
    /// The template for a guest's own variables.
    pub vars: &'static str,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ImageLine {
    #[serde(rename = "ubuntu24")]
    Ubuntu24,
    #[serde(rename = "ubuntu26")]
    Ubuntu26,
    #[serde(rename = "ubuntu24-arm64")]
    Ubuntu24Arm64,
    #[serde(rename = "ubuntu26-arm64")]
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

    fn codename(self) -> &'static str {
        match self {
            Self::Ubuntu24 | Self::Ubuntu24Arm64 => "noble",
            Self::Ubuntu26 | Self::Ubuntu26Arm64 => "resolute",
        }
    }

    /// The folder with Ubuntu's current cloud images for this line (D3).
    pub fn cloud_image_folder(self) -> String {
        format!(
            "https://cloud-images.ubuntu.com/{}/current",
            self.codename()
        )
    }

    pub fn cloud_image_name(self) -> String {
        format!(
            "{}-server-cloudimg-{}.img",
            self.codename(),
            self.arch().cloud_image_arch()
        )
    }

    /// Upstream's build file for this line, in its `templates` folder.
    pub fn build_file(self) -> &'static str {
        match self {
            Self::Ubuntu24 => "build.ubuntu-24_04.pkr.hcl",
            Self::Ubuntu26 => "build.ubuntu-26_04.pkr.hcl",
            Self::Ubuntu24Arm64 => "build.ubuntu-24_04-arm64.pkr.hcl",
            Self::Ubuntu26Arm64 => "build.ubuntu-26_04-arm64.pkr.hcl",
        }
    }

    /// The list of installed software that a build writes, above the
    /// `templates` folder.
    pub fn software_report(self) -> &'static str {
        match self {
            Self::Ubuntu24 => "Ubuntu2404-Readme.md",
            Self::Ubuntu26 => "Ubuntu2604-Readme.md",
            Self::Ubuntu24Arm64 => "Ubuntu2404-Arm64-Readme.md",
            Self::Ubuntu26Arm64 => "Ubuntu2604-Arm64-Readme.md",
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
    fn cloud_images_have_ubuntus_names() {
        assert_eq!(
            ImageLine::Ubuntu24.cloud_image_name(),
            "noble-server-cloudimg-amd64.img"
        );
        assert_eq!(
            ImageLine::Ubuntu26Arm64.cloud_image_name(),
            "resolute-server-cloudimg-arm64.img"
        );
        assert!(
            ImageLine::Ubuntu26Arm64
                .cloud_image_folder()
                .ends_with("/resolute/current")
        );
    }

    #[test]
    fn this_machine_is_supported() {
        HostArch::detect().unwrap();
    }

    #[test]
    fn lines_round_trip_and_match_their_architecture() {
        for line in ImageLine::ALL {
            assert_eq!(line.as_str().parse::<ImageLine>().unwrap(), line);
            assert_eq!(serde_json::to_value(line).unwrap(), line.as_str());
            assert!(line.arch().lines().contains(&line));
            assert_ne!(line.counterpart().arch(), line.arch());
            assert_eq!(line.counterpart().counterpart(), line);
        }
        assert!("ubuntu22".parse::<ImageLine>().is_err());
    }
}
