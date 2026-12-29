//! The network of the VMs: its XML, and whether an existing one matches it.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};

use anyhow::{Context, Result, bail};
use minijinja::value::{Serde, Value};
use roxmltree::Document;
use serde::Serialize;

use crate::config::{Cidr, Config};
use crate::templates;

const NETWORK: &str = include_str!("../../assets/libvirt/network.xml.j2");
const DNSMASQ: &str = "http://libvirt.org/schemas/network/dnsmasq/1.0";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NetworkSpec {
    pub name: String,
    pub bridge: String,
    pub gateway: Ipv4Addr,
    netmask: Ipv4Addr,
    dhcp_start: Ipv4Addr,
    dhcp_end: Ipv4Addr,
    dns_forwarders: Vec<IpAddr>,
}

impl NetworkSpec {
    pub fn new(config: &Config) -> Result<Self> {
        let cidr: Cidr = config
            .libvirt
            .network_cidr
            .parse()
            .map_err(anyhow::Error::msg)?;
        let (IpAddr::V4(first), IpAddr::V4(last)) = (cidr.first(), cidr.last()) else {
            bail!("libvirt.network_cidr is not an IPv4 network");
        };
        let (first, last) = (first.to_bits(), last.to_bits());
        if last - first < 3 {
            bail!("libvirt.network_cidr has no room for VMs");
        }
        Ok(Self {
            name: config.libvirt.network.clone(),
            bridge: config.libvirt.bridge.clone(),
            gateway: (first + 1).into(),
            netmask: (!(last - first)).into(),
            dhcp_start: (first + 2).into(),
            dhcp_end: (last - 1).into(),
            dns_forwarders: config
                .egress
                .dns_forwarders
                .iter()
                .map(|addr| {
                    addr.parse()
                        .with_context(|| format!("{addr:?} is not an IP address"))
                })
                .collect::<Result<_>>()?,
        })
    }

    pub fn xml(&self) -> Result<String> {
        templates::render("network.xml", NETWORK, Value::from(Serde(self)))
    }

    /// Fails if a network with this XML differs from this one in a way that
    /// matters. Changing it could cut off VMs, so that's left to the user.
    pub fn check_existing(&self, xml: &str) -> Result<()> {
        let theirs = Settings::read(xml)?;
        let ours = Settings::read(&self.xml()?)?;
        let mut differences = Vec::new();
        let mut compare = |what: &str, theirs: String, ours: String| {
            if theirs != ours {
                differences.push(format!("its {what} is {theirs}, not {ours}"));
            }
        };
        compare("bridge", theirs.bridge, ours.bridge);
        compare("address", theirs.address, ours.address);
        let list = |set: BTreeSet<String>| match set.len() {
            0 => "empty".to_owned(),
            _ => Vec::from_iter(set).join(", "),
        };
        compare(
            "list of DNS forwarders",
            list(theirs.dns_forwarders),
            list(ours.dns_forwarders),
        );
        let switch = |on: bool| if on { "on" } else { "off" }.to_owned();
        compare(
            "dnsmasq option no-hosts",
            switch(theirs.no_hosts),
            switch(ours.no_hosts),
        );
        if differences.is_empty() {
            return Ok(());
        }
        let name = &self.name;
        bail!(
            "the libvirt network {name:?} exists, but doesn't match the config: {}. Change the \
             config, or have the network created again: when no VMs run, use `virsh net-destroy \
             {name}` and `virsh net-undefine {name}`, then start this again",
            differences.join("; ")
        )
    }
}

/// The parts of a network's XML that must match the config.
struct Settings {
    bridge: String,
    address: String,
    dns_forwarders: BTreeSet<String>,
    no_hosts: bool,
}

impl Settings {
    fn read(xml: &str) -> Result<Self> {
        let document = Document::parse(xml).context("can't parse the network's XML")?;
        let attribute = |tag: &str, name: &str| {
            document
                .root_element()
                .children()
                .find(|node| node.has_tag_name(tag))
                .and_then(|node| node.attribute(name))
                .unwrap_or("missing")
        };
        Ok(Self {
            bridge: attribute("bridge", "name").to_owned(),
            address: format!(
                "{} with netmask {}",
                attribute("ip", "address"),
                attribute("ip", "netmask")
            ),
            dns_forwarders: document
                .descendants()
                .filter(|node| node.has_tag_name("forwarder"))
                .map(|node| {
                    // A forwarder with a domain only handles names in it.
                    let addr = node.attribute("addr").unwrap_or("none");
                    match node.attribute("domain") {
                        Some(domain) => format!("{addr} for {domain}"),
                        None => addr.to_owned(),
                    }
                })
                .collect(),
            no_hosts: document.descendants().any(|node| {
                node.has_tag_name((DNSMASQ, "option"))
                    && node.attribute("value") == Some("no-hosts")
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Config {
        Config::parse(include_str!("../../packaging/config.example.toml")).unwrap()
    }

    fn spec(change: impl FnOnce(&mut Config)) -> NetworkSpec {
        let mut config = example();
        change(&mut config);
        NetworkSpec::new(&config).unwrap()
    }

    /// What libvirt 12 prints for the example's network.
    const FROM_LIBVIRT: &str =
        "<network xmlns:dnsmasq='http://libvirt.org/schemas/network/dnsmasq/1.0'>
  <name>kvm-runners</name>
  <uuid>8a4b8bb1-6c43-4a4c-8b8e-0f2a4e9e2b11</uuid>
  <forward mode='nat'>
    <nat>
      <port start='1024' end='65535'/>
    </nat>
  </forward>
  <bridge name='kvmr0' stp='on' delay='0'/>
  <mac address='52:54:00:aa:bb:cc'/>
  <dns>
    <forwarder addr='1.1.1.1'/>
    <forwarder addr='8.8.8.8'/>
  </dns>
  <ip address='10.211.0.1' netmask='255.255.252.0'>
    <dhcp>
      <range start='10.211.0.2' end='10.211.3.254'/>
    </dhcp>
  </ip>
  <dnsmasq:options>
    <dnsmasq:option value='no-hosts'/>
  </dnsmasq:options>
</network>
";

    #[test]
    fn network_with_dns_forwarders() {
        insta::assert_snapshot!(spec(|_| {}).xml().unwrap());
    }

    #[test]
    fn network_with_the_hosts_resolver() {
        let spec = spec(|config| config.egress.dns_forwarders.clear());
        insta::assert_snapshot!(spec.xml().unwrap());
    }

    #[test]
    fn odd_values_are_escaped() {
        let spec = spec(|config| config.libvirt.network = "<a & 'b'>".into());
        let xml = spec.xml().unwrap();
        let document = Document::parse(&xml).unwrap();
        let name = document
            .descendants()
            .find(|node| node.has_tag_name("name"))
            .unwrap();
        assert_eq!(name.text(), Some("<a & 'b'>"));
    }

    #[test]
    fn addresses_come_from_the_cidr() {
        let spec = spec(|config| config.libvirt.network_cidr = "192.0.2.77/28".into());
        assert_eq!(spec.gateway.to_string(), "192.0.2.65");
        assert_eq!(spec.netmask.to_string(), "255.255.255.240");
        assert_eq!(spec.dhcp_start.to_string(), "192.0.2.66");
        assert_eq!(spec.dhcp_end.to_string(), "192.0.2.78");
    }

    #[test]
    fn a_matching_network_is_accepted() {
        spec(|_| {}).check_existing(FROM_LIBVIRT).unwrap();
    }

    #[test]
    fn every_difference_is_refused() {
        let refusal = |change: fn(&mut Config)| {
            let err = spec(change).check_existing(FROM_LIBVIRT).unwrap_err();
            err.to_string()
        };
        let bridge = refusal(|config| config.libvirt.bridge = "kvmr1".into());
        assert!(bridge.contains("bridge is kvmr0, not kvmr1"), "{bridge}");
        assert!(
            bridge.contains("virsh net-undefine kvm-runners"),
            "{bridge}"
        );

        let forwarders = refusal(|config| {
            config.egress.dns_forwarders.pop();
        });
        assert!(
            forwarders.contains("1.1.1.1, 8.8.8.8, not 1.1.1.1"),
            "{forwarders}"
        );
        assert!(!forwarders.contains("no-hosts"), "{forwarders}");

        // With the host's resolver, no-hosts isn't set either.
        let resolver = refusal(|config| config.egress.dns_forwarders.clear());
        assert!(resolver.contains("not empty"), "{resolver}");
        assert!(resolver.contains("no-hosts is on, not off"), "{resolver}");

        let cidr = refusal(|config| config.libvirt.network_cidr = "10.212.0.0/22".into());
        assert!(cidr.contains("10.212.0.1"), "{cidr}");
    }

    #[test]
    fn a_missing_no_hosts_option_is_refused() {
        let without = FROM_LIBVIRT.replace("<dnsmasq:option value='no-hosts'/>", "");
        let err = spec(|_| {}).check_existing(&without).unwrap_err();
        assert!(err.to_string().contains("no-hosts"), "{err}");
    }
}
