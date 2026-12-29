use super::*;

const EXAMPLE: &str = include_str!("../../packaging/config.example.toml");

/// Only the settings that have no default.
const MINIMAL: &str = r#"
host_id = "bm01"
[github]
org = "my-org"
app_id = 1
installation_id = 2
private_key_path = "/etc/kvm-runners/github-app.pem"
[egress]
uplink = "eno1"
[[pools]]
name = "ubuntu24"
image = "ubuntu24"
size = 4
labels = ["kvm"]
"#;

/// The report for `MINIMAL` after `change`, on an x64 host.
fn check(change: impl FnOnce(&mut Config)) -> Report {
    let mut config = Config::parse(MINIMAL).unwrap();
    change(&mut config);
    config.validate(HostArch::X64)
}

/// Asserts that `change` gives exactly one error, and that it holds each of
/// `parts`.
#[track_caller]
fn assert_error(change: impl FnOnce(&mut Config), parts: &[&str]) {
    let report = check(change);
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    for part in parts {
        assert!(
            report.errors[0].contains(part),
            "no {part:?} in {:?}",
            report.errors[0]
        );
    }
}

#[track_caller]
fn assert_clean(change: impl FnOnce(&mut Config)) {
    let report = check(change);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
}

fn use_repo(c: &mut Config) {
    c.github.org = None;
    c.github.repo = Some("my-user/my-repo".into());
}

fn canary(repo: &str) -> Option<CanaryWorkflow> {
    Some(CanaryWorkflow {
        repo: repo.into(),
        workflow: "canary.yml".into(),
        git_ref: "main".into(),
    })
}

#[test]
fn example_config_is_valid() {
    let report = Config::parse(EXAMPLE).unwrap().validate(HostArch::X64);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
}

/// The example shows the defaults, so the two must not drift apart.
#[test]
fn example_config_shows_the_defaults() {
    let example = Config::parse(EXAMPLE).unwrap();
    let minimal = Config::parse(MINIMAL).unwrap();
    assert_eq!(example.data_dir, minimal.data_dir);
    assert_eq!(example.upstream, minimal.upstream);
    assert_eq!(example.build, minimal.build);
    assert_eq!(example.libvirt, minimal.libvirt);
    assert_eq!(example.egress, minimal.egress);
    assert_eq!(example.vm, minimal.vm);
    assert_eq!(example.rollout, minimal.rollout);
    assert_eq!(example.control, minimal.control);
    assert_eq!(example.metrics, minimal.metrics);
    assert_eq!(example.notify, minimal.notify);
    let mut pool = example.pools[0].clone();
    assert_eq!(pool.runner_group_id, Some(1));
    pool.runner_group_id = None;
    assert_eq!(pool, minimal.pools[0]);
}

#[test]
fn minimal_config_is_valid() {
    assert_clean(|_| {});
    assert_clean(use_repo);
}

#[test]
fn durations_are_read() {
    let config = Config::parse(EXAMPLE).unwrap();
    assert_eq!(config.build.timeout, Duration::from_secs(6 * 60 * 60));
    assert_eq!(config.vm.register_timeout, Duration::from_secs(600));
}

#[test]
fn unknown_settings_are_refused() {
    let err = Config::parse(&MINIMAL.replace("size = 4", "size = 4\nsizes = 5")).unwrap_err();
    assert!(err.to_string().contains("sizes"), "{err}");
}

#[test]
fn all_problems_are_reported_together() {
    let report = check(|c| {
        c.host_id = "BM_01".into();
        c.pools[0].disk_gb = 10;
        c.libvirt.bridge = "way-too-long-for-a-bridge".into();
    });
    assert_eq!(report.errors.len(), 3, "{:?}", report.errors);
}

#[test]
fn host_id() {
    for bad in ["", "BM01", "bm_01", "bm-01", "ahostidover12"] {
        assert_error(|c| c.host_id = bad.into(), &["host_id", "1 to 12"]);
    }
    assert_clean(|c| c.host_id = "ahostidwith1".into());
}

#[test]
fn data_dir_is_absolute() {
    assert_error(|c| c.data_dir = "data".into(), &["data_dir", "absolute"]);
}

#[test]
fn exactly_one_scope() {
    assert_error(
        |c| c.github.repo = Some("my-user/my-repo".into()),
        &["github.org and github.repo are both set"],
    );
    assert_error(
        |c| c.github.org = None,
        &["neither github.org nor github.repo"],
    );
    assert_error(
        |c| c.github.org = Some("my-org/repo".into()),
        &["github.org", "my-org/repo"],
    );
}

#[test]
fn repo_has_owner_and_name() {
    for bad in [
        "my-repo",
        "a/b/c",
        "/my-repo",
        "my-user/",
        "https://github.com/a/b",
    ] {
        assert_error(
            |c| {
                c.github.org = None;
                c.github.repo = Some(bad.into());
            },
            &["github.repo", "owner/name"],
        );
    }
}

#[test]
fn exactly_one_auth_method() {
    assert_error(
        |c| c.github.token_path = Some("/token".into()),
        &["both GitHub App fields and token_path"],
    );
    assert_error(
        |c| {
            c.github.app_id = None;
            c.github.installation_id = None;
            c.github.private_key_path = None;
        },
        &["no GitHub auth is set"],
    );
    assert_error(
        |c| c.github.installation_id = None,
        &["Missing: github.installation_id"],
    );
    assert_clean(|c| {
        c.github.app_id = None;
        c.github.installation_id = None;
        c.github.private_key_path = None;
        c.github.token_path = Some("/token".into());
    });
}

#[test]
fn scope_and_auth_are_resolved() {
    let mut config = Config::parse(MINIMAL).unwrap();
    assert_eq!(config.github.scope(), Ok(RunnerScope::Org("my-org".into())));
    assert_eq!(
        config.github.auth(),
        Ok(GithubAuth::App {
            app_id: 1,
            installation_id: 2,
            private_key_path: "/etc/kvm-runners/github-app.pem".into(),
        })
    );
    use_repo(&mut config);
    assert_eq!(
        config.github.scope(),
        Ok(RunnerScope::Repo {
            owner: "my-user".into(),
            name: "my-repo".into(),
        })
    );
}

#[test]
fn public_repo_patterns() {
    for bad in ["docs", "a/b/c", "/docs", "my-org/"] {
        assert_error(
            |c| c.github.allow_public_repos = vec![bad.into()],
            &["github.allow_public_repos", "owner/name"],
        );
    }
    assert_error(
        |c| c.github.allow_public_repos = vec!["my-org/[docs".into()],
        &["github.allow_public_repos", "not a valid pattern"],
    );
    assert_clean(|c| {
        c.github.allow_public_repos = vec!["my-org/docs-*".into(), "my-user/website".into()]
    });

    let docs = repo_pattern("my-org/docs*").unwrap();
    assert!(docs.is_match("My-Org/Docs-API"), "case doesn't matter");
    assert!(!docs.is_match("my-org/docs/api"), "`*` doesn't match `/`");
}

#[test]
fn repo_runners_have_no_runner_group() {
    assert_error(
        |c| {
            use_repo(c);
            c.pools[0].runner_group_id = Some(1);
        },
        &["runner_group_id", "ubuntu24"],
    );
    assert_clean(|c| c.pools[0].runner_group_id = Some(3));
}

#[test]
fn canary_workflow_repo_can_reach_the_runners() {
    assert_error(
        |c| {
            use_repo(c);
            c.rollout.canary_workflow = canary("my-user/other");
        },
        &["rollout.canary_workflow", "my-user/my-repo"],
    );
    assert_error(
        |c| c.rollout.canary_workflow = canary("other-org/canary"),
        &["rollout.canary_workflow", "my-org"],
    );
    assert_error(
        |c| c.rollout.canary_workflow = canary("canary"),
        &["rollout.canary_workflow", "owner/name"],
    );
    assert_clean(|c| c.rollout.canary_workflow = canary("My-Org/canary"));
    assert_clean(|c| {
        use_repo(c);
        c.rollout.canary_workflow = canary("my-user/My-Repo");
    });
}

#[test]
fn canary_workflow_ref_defaults_to_main() {
    let text = format!(
        "{MINIMAL}\n[rollout]\ncanary_workflow = {{ repo = \"my-org/canary\", workflow = \"canary.yml\" }}"
    );
    let config = Config::parse(&text).unwrap();
    assert_eq!(config.rollout.canary_workflow, canary("my-org/canary"));
}

#[test]
fn upstream_settings() {
    for bad in ["every week", "0 0 2 * * WED", "0 25 * * *"] {
        assert_error(
            |c| c.upstream.check_schedule = bad.into(),
            &["upstream.check_schedule", "5-field"],
        );
    }
    assert_error(
        |c| c.upstream.check_schedule = "0 0 30 2 *".into(),
        &["upstream.check_schedule", "doesn't exist"],
    );
    assert_error(
        |c| c.upstream.timezone = "Mars/Olympus".into(),
        &["upstream.timezone"],
    );
    assert_error(
        |c| c.upstream.repo = "runner-images".into(),
        &["upstream.repo"],
    );
    assert_clean(|c| c.upstream.timezone = "Europe/Berlin".into());
}

#[test]
fn runner_version() {
    for bad in ["v2.339.1", "2.339", "newest"] {
        assert_error(
            |c| c.build.runner_version = bad.into(),
            &["build.runner_version"],
        );
    }
    assert_clean(|c| c.build.runner_version = "2.339.1".into());
}

#[test]
fn bridge() {
    for bad in ["", "kvmr_0", "KVMR0", "sixteen-letters-"] {
        assert_error(|c| c.libvirt.bridge = bad.into(), &["libvirt.bridge"]);
    }
}

#[test]
fn network_cidr() {
    assert_error(
        |c| c.libvirt.network_cidr = "10.211.0.0".into(),
        &["libvirt.network_cidr", "10.211.0.0/32"],
    );
    assert_error(
        |c| c.libvirt.network_cidr = "fd00::/64".into(),
        &["libvirt.network_cidr", "IPv4 only"],
    );
}

#[test]
fn egress_networks_and_forwarders() {
    for bad in [
        "10.0.0.0/33",
        "fd00::/129",
        "mirror.lan",
        "10.0.0/8",
        "10.0.0.0/+8",
        "10.0.0.0/",
    ] {
        assert_error(
            |c| c.egress.allow = vec![bad.into()],
            &["egress.allow", bad],
        );
        assert_error(
            |c| c.egress.block_extra = vec![bad.into()],
            &["egress.block_extra", bad],
        );
    }
    assert_error(
        |c| c.egress.allow = vec!["10.0.0.5".into()],
        &["egress.allow", "10.0.0.5/32"],
    );
    assert_error(
        |c| c.egress.dns_forwarders = vec!["dns.example".into()],
        &["egress.dns_forwarders", "dns.example"],
    );
    assert_clean(|c| {
        c.egress.allow = vec!["10.0.0.5/32".into(), "fd00::/8".into()];
        c.egress.dns_forwarders = Vec::new();
    });
}

#[test]
fn uplink() {
    assert_error(
        |c| c.egress.uplink = None,
        &["egress.uplink is not set", "ip route show default"],
    );
    for bad in ["", "eno*", "eno1\" accept", "a-name-over-15-long"] {
        assert_error(|c| c.egress.uplink = Some(bad.into()), &["egress.uplink"]);
    }
}

#[test]
fn internet_only_off_gives_warnings() {
    let report = check(|c| {
        c.egress.internet_only = false;
        c.egress.uplink = None;
    });
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    assert!(report.warnings[0].contains("jobs can reach the LAN"));

    let report = check(|c| {
        c.egress.internet_only = false;
        c.egress.block_extra = vec!["203.0.113.0/24".into()];
    });
    assert_eq!(report.warnings.len(), 2, "{:?}", report.warnings);
    assert!(report.warnings[1].contains("ignored"));
}

#[test]
fn pools_exist_and_have_their_own_names() {
    assert_error(|c| c.pools.clear(), &["no pool is configured"]);
    assert_error(
        |c| c.pools.push(c.pools[0].clone()),
        &["ubuntu24", "configured twice"],
    );
    for bad in ["", "Ubuntu", "a-pool-name-that-is-over-32-chars"] {
        assert_error(|c| c.pools[0].name = bad.into(), &["1 to 32"]);
    }
}

/// The longest names still give a VM name that fits a hostname.
#[test]
fn longest_vm_name_fits_a_hostname() {
    let name = format!(
        "kvmr-{}-{}-{}",
        "h".repeat(12),
        "p".repeat(32),
        "0".repeat(8)
    );
    assert!(name.len() <= 63, "{}", name.len());
}

#[test]
fn image_line_matches_the_architecture() {
    for (arch, image, hint) in [
        (HostArch::X64, "ubuntu24-arm64", "Use ubuntu24 instead"),
        (HostArch::X64, "ubuntu26-arm64", "Use ubuntu26 instead"),
        (HostArch::Arm64, "ubuntu24", "Use ubuntu24-arm64 instead"),
        (HostArch::Arm64, "ubuntu26", "Use ubuntu26-arm64 instead"),
        (HostArch::X64, "ubuntu22", "use ubuntu24 or ubuntu26"),
        (
            HostArch::Arm64,
            "ubuntu22-arm64",
            "use ubuntu24-arm64 or ubuntu26-arm64",
        ),
    ] {
        let mut config = Config::parse(MINIMAL).unwrap();
        config.pools[0].image = image.into();
        let errors = config.validate(arch).errors;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains(hint), "{errors:?}");
    }
    for line in ImageLine::ALL {
        let mut config = Config::parse(MINIMAL).unwrap();
        config.pools[0].image = line.to_string();
        assert!(config.validate(line.arch()).errors.is_empty());
    }
}

#[test]
fn pool_sizes() {
    assert_error(
        |c| c.pools[0].disk_gb = 84,
        &["disk_gb is 84", "at least 85"],
    );
    assert_clean(|c| c.pools[0].disk_gb = 85);
    assert_error(|c| c.pools[0].vcpus = 0, &["vcpus"]);
    assert_error(|c| c.pools[0].memory_mb = 0, &["memory_mb"]);
}

#[test]
fn labels() {
    assert_error(|c| c.pools[0].labels.clear(), &["no labels"]);
    assert_error(|c| c.pools[0].labels = vec![" ".into()], &["empty label"]);
    for reserved in ["kvmr-canary-bm01", "KVMR-Canary-x"] {
        assert_error(
            |c| c.pools[0].labels.push(reserved.into()),
            &[reserved, "reserved"],
        );
    }
}

#[test]
fn hosted_labels_give_a_warning() {
    for label in [
        "ubuntu-latest",
        "Ubuntu-Latest",
        "ubuntu-26.04",
        "ubuntu-24.04",
        "ubuntu-26.04-arm",
        "ubuntu-24.04-arm",
        "ubuntu-slim",
        "windows-2025",
        "macos-15-intel",
    ] {
        let report = check(|c| c.pools[0].labels = vec![label.into()]);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.warnings.len(), 1, "{label}: {:?}", report.warnings);
        assert!(report.warnings[0].contains(label));
    }
    for label in [
        "kvm",
        "kvm-arm64",
        "ubuntu",
        "ubuntu-kvm",
        "my-ubuntu-24.04",
    ] {
        assert_clean(|c| c.pools[0].labels = vec![label.into()]);
    }
}

#[test]
fn service_addresses() {
    assert_error(|c| c.metrics.listen = "9466".into(), &["metrics.listen"]);
    assert_clean(|c| c.metrics.listen = String::new());
    assert_clean(|c| c.notify.webhook_url = "https://hooks.example/x".into());
    let report = check(|c| c.notify.webhook_url = "hooks.example/secret".into());
    assert_eq!(report.errors.len(), 1);
    assert!(!report.errors[0].contains("secret"), "{:?}", report.errors);
}

#[test]
fn counts_are_at_least_one() {
    assert_error(|c| c.build.cpus = 0, &["build.cpus"]);
    assert_error(|c| c.build.memory_mb = 0, &["build.memory_mb"]);
    assert_error(|c| c.build.keep_images = 0, &["build.keep_images"]);
    assert_error(
        |c| c.build.max_attempts_per_tag = 0,
        &["max_attempts_per_tag"],
    );
    assert_error(|c| c.vm.spawn_concurrency = 0, &["vm.spawn_concurrency"]);
    assert_error(
        |c| c.vm.crashloop_threshold = 0,
        &["vm.crashloop_threshold"],
    );
    assert_error(|c| c.rollout.batch_size = 0, &["rollout.batch_size"]);
}

#[test]
fn the_first_and_last_address_of_a_network() {
    let ends = |s: &str| {
        let cidr: Cidr = s.parse().unwrap();
        (cidr.first().to_string(), cidr.last().to_string())
    };
    let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    assert_eq!(ends("10.211.1.9/22"), pair("10.211.0.0", "10.211.3.255"));
    assert_eq!(ends("0.0.0.0/0"), pair("0.0.0.0", "255.255.255.255"));
    assert_eq!(ends("192.0.2.7/32"), pair("192.0.2.7", "192.0.2.7"));
    assert_eq!(ends("fd00::5/126"), pair("fd00::4", "fd00::7"));
    assert_eq!(ends("::1/128"), pair("::1", "::1"));
    assert_eq!(ends("fd00::/0").0, "::");
}
