<!-- The website starts with the part between the anchors, see docs/index.md -->
<!-- ANCHOR: intro -->
# kvm-runners

Runs GitHub Actions jobs on your own server, each in a fresh virtual machine with the same tools as GitHub's hosted runners.

- **One job per VM.** A VM takes one job, powers off and is deleted. The next job gets a new one.
- **GitHub's own images.** The VMs are built from [`actions/runner-images`](https://github.com/actions/runner-images), the source of the `ubuntu-24.04` and `ubuntu-26.04` hosted runners.
- **Updates by themselves.** Once a week, the service looks for a new image release, builds it, tests it in a VM and replaces the idle VMs. Running jobs finish first. If VMs with the new image don't come online, it goes back to the previous one.
- **Limited network access.** By default, jobs reach the internet, but not your local network or the server itself.
- **One service, no cluster.** It's a single program that uses libvirt, KVM and Packer on one Ubuntu server.

It works for an organization or for a single repository, also one on a personal account, on x64 and arm64.

## Requirements

- A server with Ubuntu 26.04 LTS and hardware virtualization: x64 with VT-x or AMD-V, or arm64 with KVM.
- For each VM, the CPUs and memory that you want to give a job. The defaults are 4 CPUs and 16 GB.
- For image builds, 8 CPUs and 16 GB by default, next to the running VMs. Less works, but takes longer.
- About 250 GB of disk space for one image line. An image takes 35 to 56 GB, and a build needs 100 GB to be free.

| Host | Image lines |
|---|---|
| x64 | `ubuntu24`, `ubuntu26` |
| arm64 | `ubuntu24-arm64`, `ubuntu26-arm64` |

<!-- ANCHOR_END: intro -->

## Getting started

Follow [docs/INSTALL.md](docs/INSTALL.md). It takes about half an hour, plus one to three hours in which the server builds the first image.

After that, a workflow uses the runners through the label from your config:

```yaml
jobs:
  test:
    runs-on: kvm
```

[docs/OPERATIONS.md](docs/OPERATIONS.md) covers the daily work: updates and approvals, going back to an older image, full disks, new credentials, metrics and what to do when something breaks.

## Security

Self-hosted runners execute whatever a workflow says. What kvm-runners does about that:

- A VM lives for one job and holds only a credential that registers one runner once. The GitHub App key or token never leaves the host.
- Public repositories can't use the runners unless the config lists them, because a pull request from a fork can run code there. The service checks this when it starts and every 10 minutes.
- Firewall rules on the host keep VMs away from private networks and from the host.

It relies on KVM and QEMU to keep a job inside its VM, so install the host's security updates. Everyone who can use libvirt on the host, or the group `kvm-runners`, should be someone you trust with that host.

## Development

`cargo test` needs `libvirt-dev`, `pkg-config`, `qemu-utils` and `xorriso`, but neither KVM nor GitHub. [docs/NOTES.md](docs/NOTES.md) records what was checked on real systems. For quick test images without the upstream tools, use `profile = "minimal"` in `[build]`.

## License

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), whichever you prefer.
