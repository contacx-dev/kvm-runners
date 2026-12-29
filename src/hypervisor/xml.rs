//! Renders the domain XML.

use anyhow::Result;
use minijinja::context;
use minijinja::value::Serde;

use super::VmSpec;
use crate::arch::HostArch;
use crate::templates;

const DOMAIN: &str = include_str!("../../assets/libvirt/domain.xml.j2");

pub fn domain(spec: &VmSpec, arch: HostArch, network: &str) -> Result<String> {
    templates::render(
        "domain.xml",
        DOMAIN,
        context! {
            name => spec.name.as_str(),
            pool => spec.pool.as_str(),
            image => spec.image.to_string(),
            runner_id => spec.runner_id,
            memory_mb => spec.memory_mb,
            vcpus => spec.vcpus,
            arch => arch.machine(),
            machine => arch.machine_type(),
            uefi => Serde(arch.uefi()),
            nvram => Serde(spec.folder.nvram()),
            features => Serde(arch.domain_features()),
            hidden_cpu_features => Serde(arch.nested_kvm_features()),
            overlay => Serde(spec.folder.overlay()),
            seed => Serde(spec.folder.seed()),
            network,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x64_domain() {
        let spec = VmSpec::example("ubuntu24/20261129.29");
        insta::assert_snapshot!(domain(&spec, HostArch::X64, "kvm-runners").unwrap());
    }

    #[test]
    fn arm64_domain() {
        let spec = VmSpec::example("ubuntu24-arm64/20261213.212");
        insta::assert_snapshot!(domain(&spec, HostArch::Arm64, "kvm-runners").unwrap());
    }

    #[test]
    fn odd_values_are_escaped() {
        let mut spec = VmSpec::example("ubuntu24/20261129.29");
        spec.name = "a<b".into();
        spec.pool = "x' runner_id='7".into();
        let xml = domain(&spec, HostArch::X64, "n&n").unwrap();
        let document = roxmltree::Document::parse(&xml).unwrap();
        let find = |tag: &str| {
            document
                .descendants()
                .find(|node| node.tag_name().name() == tag)
                .unwrap()
        };
        assert_eq!(find("name").text(), Some("a<b"));
        assert_eq!(find("vm").attribute("pool"), Some("x' runner_id='7"));
        assert_eq!(find("vm").attribute("runner_id"), Some("42"));
        assert_eq!(
            find("interface")
                .children()
                .find_map(|node| node.attribute("network")),
            Some("n&n")
        );
    }

    #[test]
    fn the_jit_config_is_not_in_the_domain() {
        let spec = VmSpec::example("ubuntu24/20261129.29");
        let xml = domain(&spec, HostArch::X64, "n").unwrap();
        assert!(!xml.contains(spec.jit_config.expose()));
    }
}
