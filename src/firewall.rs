//! Renders the host nftables ruleset from the config (PLAN §7.9).

use anyhow::{Context, Result};
use minijinja::context;

use crate::config::{Cidr, Config};
use crate::templates;

const RULES: &str = include_str!("../assets/firewall/kvm-runners.nft.j2");

/// The addresses that aren't on the internet.
const NO_GO_V4: [&str; 10] = [
    "0.0.0.0/8",
    "10.0.0.0/8",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.0.0.0/24",
    "192.168.0.0/16",
    "198.18.0.0/15",
    "224.0.0.0/3",
];
const NO_GO_V6: [&str; 5] = [
    "::1/128",
    "::ffff:0:0/96",
    "fc00::/7",
    "fe80::/10",
    "ff00::/8",
];

/// Expects a config that passed validation.
pub fn render(config: &Config) -> Result<String> {
    let egress = &config.egress;
    let (allow_v4, allow_v6) = by_family(&egress.allow)?;
    let (block_v4, block_v6) = by_family(&egress.block_extra)?;
    let no_go = |builtin: &[&str], extra: Vec<String>| -> Vec<String> {
        builtin
            .iter()
            .map(|net| net.to_string())
            .chain(extra)
            .collect()
    };
    let uplink = match (egress.internet_only, &egress.uplink) {
        (true, uplink) => uplink
            .as_deref()
            .context("egress.uplink is not set, so the rules can't limit VMs to the internet")?,
        (false, _) => "",
    };
    templates::render(
        "kvm-runners.nft",
        RULES,
        context! {
            internet_only => egress.internet_only,
            bridge => config.libvirt.bridge.as_str(),
            uplink,
            allow_v4,
            allow_v6,
            no_go_v4 => no_go(&NO_GO_V4, block_v4),
            no_go_v6 => no_go(&NO_GO_V6, block_v6),
        },
    )
}

fn by_family(networks: &[String]) -> Result<(Vec<String>, Vec<String>)> {
    let (mut v4, mut v6) = (Vec::new(), Vec::new());
    for network in networks {
        let cidr: Cidr = network.parse().map_err(anyhow::Error::msg)?;
        let family = if cidr.addr.is_ipv4() {
            &mut v4
        } else {
            &mut v6
        };
        family.push(format!("{}/{}", cidr.first(), cidr.prefix));
    }
    Ok((v4, v6))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Config {
        Config::parse(include_str!("../packaging/config.example.toml")).unwrap()
    }

    #[test]
    fn default_rules() {
        insta::assert_snapshot!(render(&example()).unwrap());
    }

    #[test]
    fn rules_with_exceptions() {
        let mut config = example();
        config.egress.allow = vec!["10.1.2.3/32".into(), "fd00:1::5/64".into()];
        // Written with host bits, which nft would refuse or round itself.
        config.egress.block_extra = vec!["203.0.113.9/24".into(), "2001:db8::/32".into()];
        insta::assert_snapshot!(render(&config).unwrap());
    }

    #[test]
    fn rules_without_the_internet_limit() {
        let mut config = example();
        config.egress.internet_only = false;
        config.egress.uplink = None;
        insta::assert_snapshot!(render(&config).unwrap());
    }

    #[test]
    fn the_limit_needs_an_uplink() {
        let mut config = example();
        config.egress.uplink = None;
        assert!(render(&config).is_err());
    }
}
