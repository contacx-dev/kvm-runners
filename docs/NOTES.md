# Notes

What was checked against real systems while building kvm-runners, and what differs from the plan.

## Config

- `host_id` allows no hyphens. A host finds its own runners by the prefix `kvmr-<host_id>-`, so with hyphens, host `bm` would also match the runners of host `bm-1`.
- `config validate` checks the file for the architecture of the machine it runs on. `--arch` checks it for the other one. The example config is for an x64 host, so on arm64 it fails with an error that names the arm64 line to use.
- `config validate --host` also checks the host: programs, firmware, `/dev/kvm` and the uplink.
- `egress.uplink` has no default, because interface names differ from host to host. It's required while `egress.internet_only` is on.
- A canary workflow for organization runners must be in a repo of that organization, because no other repo can send jobs to them.

## GitHub API

Checked against github.com on 2026-12-29, with API version `2022-11-28`. Each check ran for an organization and for a repository, unless it says otherwise.

- **JIT runner labels.** A JIT runner gets exactly the labels in the request, on the organization endpoint too. GitHub doesn't add `self-hosted`, `Linux` or `X64`.
- **Permissions.** The permissions in decision D10 are enough to create, list, read and delete runners, with a GitHub App and with a fine-grained PAT. For organization runners, they also cover what the public repo guard reads: the runner group, its repos, and the organization's public repos.
- **Deleting a busy runner.** GitHub answers 422 with "Runner … is currently running a job and cannot be deleted". The client turns that into `RunnerBusy`.
- **After the job.** The runner removes itself. Reading it then gives a 404.
- **First time online.** A runner that finds a job waiting can already be `online` and `busy` the first time it's seen online. Don't expect to see it online and idle first.
- **Repos of a runner group.** For a group with the visibility `all`, the list of its repos is empty, even though every repo can use it. So the guard has to look at the visibility first.
- **Public repos of an organization.** A GitHub App or a PAT that's limited to selected repos still sees all public repos of the organization in `/orgs/{org}/repos?type=public`. So the guard doesn't miss a public repo that the credential can't use.
- **Workflow dispatch.** With `return_run_details`, the answer is a 200 that holds `workflow_run_id`.
- **Runner checksums.** Release assets of `actions/runner` have a `digest`. The release text lists the same SHA-256.
- **Release pages.** The `next` link of the releases list uses `/repositories/<id>/…` instead of `/repos/<owner>/<name>/…`, so follow the link as it is.

## Rate limits

The client waits out a rate limit of up to 60 seconds. A longer one makes every call fail at once until it ends, so the reconcile loop never hangs on it.

## Image builds

Checked on 2026-12-29 with Packer 1.16.3, the qemu plugin 1.1.8 and QEMU 10.2.1.

- **Bootstrap unit.** `cloud-final.service` starts after `multi-user.target` on Ubuntu 24.04 and 26.04. A unit that `multi-user.target` wants can't wait for it too, because that would be an ordering cycle. So `runner-bootstrap.service` is wanted by `cloud-init.target`. A booted VM logs no ordering cycle.
- **Power-off.** The unit has `SuccessAction=poweroff` and `FailureAction=poweroff`, so the VM also ends if the bootstrap script is killed.
- **Job environment.** The bootstrap reads `/etc/environment` before it starts the agent. On GitHub's hosted runners, jobs get those variables too. The agent's own `env.sh` saves only `PATH` and a few others.
- **The runner user.** On a hosted `ubuntu-24.04` runner, `id` prints uid 1001, gid 1001, and the groups `adm`, `users`, `docker` and `systemd-journal`. Our images match that. `runner` isn't in the `sudo` group; its passwordless sudo comes from a sudoers rule.
- **No `ubuntu` user.** The user-data of a runner VM needs `users: []`. Otherwise cloud-init creates its default user.
- **VNC.** The plugin starts a VNC server on localhost even with `disable_vnc = true`. The template passes `-vnc none`.
- **SSH port.** By default, the plugin forwards the build VM's SSH port from all of the host's addresses. The template forwards it from `127.0.0.1` only.
- **Packer's files.** Every Packer command, `packer version` included, writes to its config folder. The service sets that folder, the plugin folder and the cache to folders under `data_dir`.
- **arm64 interrupt controller.** QEMU needs no `gic-version` option for a build VM on a Raspberry Pi 5, which has a GICv2. Not checked on a host with a GICv3 yet.
- **Minimal profile.** It uses no upstream files, so it doesn't download the upstream source. It still records the release's tag and commit.

Minimal builds, including the download of the runner agent and, the first time, of the Ubuntu cloud image:

| Host | Image | Build time | Disk space |
|---|---|---|---|
| Core i5-6500T, 4 CPUs | `ubuntu24` | 2 min 29 s | 2.6 GiB |
| Raspberry Pi 5, 4 CPUs | `ubuntu24-arm64` | 2 min 34 s | 2.6 GiB |

A VM with 2 CPUs is online in GitHub about 20 seconds after it starts, on both hosts.

## VMs and libvirt

Checked on 2026-12-29 with libvirt 12.0.0 on Ubuntu 26.04, on x64 (Core i5-6500T) and arm64 (Raspberry Pi 5), unless it says otherwise.

- **`virt` crate.** We use 0.4.3. Version 0.5.0 needs exactly `libc` 0.2.183, which conflicts with tokio's. `Connect` in 0.4.3 doesn't close itself when dropped, so `libvirt.rs` wraps it in a type that does.
- **Console.** Starting the domain paused, opening the console, then resuming it loses no output: on arm64, `console.log` starts with the first line of the UEFI firmware. The console of a VM can be read by one process only, so `attach_console` forces its way in: the reader of a killed service may still be registered.
- **Console size.** `console.log` stops growing at 16 MiB. A job can print to the serial port without end, and would otherwise fill the host's disk.
- **Nested KVM.** On x64, the domain disables both `vmx` and `svm`, whatever the host's CPU is. An Intel host accepts that. Not checked on an AMD host. With `kvm_intel`'s `nested=Y`, a guest has neither flag in `/proc/cpuinfo` and no `/dev/kvm`, and can't load `kvm_intel`. A guest on arm64 has no `/dev/kvm` either.
- **NVRAM.** On arm64, the file is in the VM's folder and goes with it. Nothing is left in `/var/lib/libvirt/qemu/nvram`.
- **AppArmor.** No denials for VMs with their disks, seed ISO and NVRAM under `/var/lib/kvm-runners`. Ubuntu's profile for the `who` command logs denials of its own at logins.
- **DNS.** libvirt's dnsmasq config has `no-resolv`, `no-hosts` and one `server=` line for each forwarder.
- **Firewall rules.** `nft -c` accepts the rendered rules with the defaults, with `allow` and `block_extra` entries that overlap the built-in ones, and with `internet_only = false`.
- **File access.** A VM's folder has the mode 0711, so that QEMU's user can open the files in it. The overlay, the seed ISO (it holds the JIT config) and `console.log` have the mode 0600.
- **Swap.** cloud-init creates the swap file from the `swap` key. In the guest, `swapon` shows all of `swap_gb`.
- **Time.** `debug spawn` with a short job takes 42 s on x64 and 47 s on arm64, from the start of the command until the VM is gone.

To run the tests with real VMs on a host that has a built image, use `KVMR_TEST_CONFIG=<config file> cargo test -- --ignored`.
