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
- **arm64 interrupt controller.** QEMU needs no `gic-version` option for a build VM on a Raspberry Pi 5, which has a GICv2. Nor does it on an emulated host with a GICv3 only, where libvirt also picks the GICv3 for the runner VMs.
- **Minimal profile.** It uses no upstream files, so it doesn't download the upstream source. It still records the release's tag and commit.

### What the full profile changes in the upstream files

Each change is a function in `src/builder/patch.rs` or a step in `assets/guest/finalize.sh`. The tests run the patches on real upstream files in `tests/fixtures/runner-images`. If upstream changes a line that a patch looks for, the build stops at once with an error that names the file.

- **`use_qemu_source`** builds from our QEMU source instead of the Azure one. It also adds a first step that waits for cloud-init. Packer connects as soon as SSH is up, and cloud-init could otherwise rewrite the apt sources after upstream's scripts have changed them.
- **`skip_deprovision_without_agent`** runs `waagent` only if it's installed. The arm64 files call it without a check, and a KVM guest doesn't have it. The x64 files already check.
- **`append_provisioners`** adds the runner agent and its unit as the last step.
- **The build VM's disk is `sda`** (`disk_interface = "virtio-scsi"`), because `System.Tests.ps1` fails if there's no `sd*` or `nvme*` disk. The VMs of the pools use virtio-blk, so their disk is `vda`.
- **The build VM's disk has 85 GB** instead of 75, through upstream's own variable `os_disk_size_gb`. `System.Tests.ps1` needs 17 GB to be free, but `ubuntu24/20261129.29` left only 16: the tools have grown since that release. A larger disk takes no more space on the host. It's also the least that a pool's `disk_gb` can be.
- **The home folder** is filled from `/etc/skel` at the end of the build. Upstream installs cargo, rustup, nvm, the .NET tools and others there, because on Azure the user is created after the build. Upstream's own tests don't notice if they are missing from the home folder, because they look in `/etc/skel`.
- **`/etc/environment`** gets `/home/runner` in place of `$HOME`, and `XDG_RUNTIME_DIR`. The user's systemd starts at boot. Upstream has scripts for the first and the last in `/opt/post-generation`, but they pick the last user in `/etc/passwd`, which isn't always `runner`.

- **Read-ahead.** On Ubuntu 26.04 (kernel 7.0), the disk of a runner VM had `read_ahead_kb` at 8192, and on 24.04 (kernel 6.8) at 128. Upstream sets it to 128 because higher values made jobs run out of memory ([issue 13770](https://github.com/actions/runner-images/issues/13770)), but only for `sd*` and `nvme*` disks. `finalize.sh` adds a rule for `vd*`.
- **`backport_fixes`** applies fixes that upstream made after the latest release of a line. Upstream's scripts install the newest version of many tools, so a release that worked when it came out can stop building later. This happened to `ubuntu24/20261129.29`: Kotlin 2.5.0 came out two days after it was published, with a second file that `install-kotlin.sh` matched. Unlike the other patches, a backport does nothing if it finds nothing to fix. Remove it once no line needs it.

**Compared with a hosted runner.** The same job ran on a hosted `ubuntu-24.04` runner and on our `ubuntu24` image of the same release (checked on 2026-12-29). The user, its groups and home folder, `PATH`, the variables of the image, and the limit on open files match. What differs: newer versions of some tools, the services for Azure, the work folder (`~/actions-runner/_work` instead of `~/work`), and a few variables such as `RUNNER_ENVIRONMENT`.

**GitHub's API limit.** Upstream's scripts call `api.github.com` about 30 times per build without a token. GitHub allows 60 such calls per hour for one public IP address. Several hosts behind one address that all build at the same time could run into that.

Minimal builds, including the download of the runner agent and, the first time, of the Ubuntu cloud image:

| Host | Image | Build time | Disk space |
|---|---|---|---|
| Core i5-6500T, 4 CPUs | `ubuntu24` | 2 min 29 s | 2.6 GiB |
| Raspberry Pi 5, 4 CPUs | `ubuntu24-arm64` | 2 min 34 s | 2.6 GiB |

A VM with 2 CPUs is online in GitHub about 20 seconds after it starts, on both hosts.

Full builds. The peak is the most that the build's work folder held at one time. The default of 100 for `build.min_free_disk_gb` (counted in GiB) leaves almost 40 GiB on top of the largest one, for what running VMs write in the meantime.

| Host | Image | Build VM | Build time | Image | Peak |
|---|---|---|---|---|---|
| Core i5-6500T | `ubuntu24/20261129.29` | 4 CPUs, 12 GB | 1 h 22 min | 55.7 GiB | 61.0 GiB |
| Core i5-6500T | `ubuntu26/20261214.36` | 4 CPUs, 12 GB | 1 h 14 min | 54.1 GiB | 55.5 GiB |
| Raspberry Pi 5 | `ubuntu24-arm64/20261213.212` | 4 CPUs, 6 GB | 1 h 12 min | 34.2 GiB | 37.9 GiB |
| Raspberry Pi 5 | `ubuntu26-arm64/20261213.214` | 4 CPUs, 6 GB | 1 h 17 min | 34.8 GiB | 36.1 GiB |

## VMs and libvirt

Checked on 2026-12-29 with libvirt 12.0.0 on Ubuntu 26.04, on x64 (Core i5-6500T) and arm64 (Raspberry Pi 5), unless it says otherwise.

- **`virt` crate.** We use 0.4.3. Version 0.5.0 needs exactly `libc` 0.2.183, which conflicts with tokio's. `Connect` in 0.4.3 doesn't close itself when dropped, so `libvirt.rs` wraps it in a type that does.
- **Console.** Starting the domain paused, opening the console, then resuming it loses no output: on arm64, `console.log` starts with the first line of the UEFI firmware. The console of a VM can be read by one process only, so `attach_console` forces its way in: the reader of a killed service may still be registered.
- **Console size.** `console.log` stops growing at 16 MiB. A job can print to the serial port without end, and would otherwise fill the host's disk.
- **Nested KVM.** On x64, the domain disables both `vmx` and `svm`, whatever the host's CPU is. An Intel host accepts that. Not checked on an AMD host. With `kvm_intel`'s `nested=Y`, a guest has neither flag in `/proc/cpuinfo` and no `/dev/kvm`, and can't load `kvm_intel`. A guest on arm64 has no `/dev/kvm` either.
- **NVRAM.** On arm64, the file is in the VM's folder and goes with it. Nothing is left in `/var/lib/libvirt/qemu/nvram`.
- **AppArmor.** No denials for VMs with their disks, seed ISO and NVRAM under `/var/lib/kvm-runners`. Ubuntu's profile for the `who` command logs denials of its own at logins.
- **Limits of the systemd unit.** Image builds work under all limits of the hardened unit, including `ProtectSystem=strict`, `DevicePolicy=closed` and the filter for system calls (checked on both hosts). `systemd-analyze security` gives it 1.8.
- **DNS.** libvirt's dnsmasq config has `no-resolv`, `no-hosts` and one `server=` line for each forwarder.
- **Firewall rules.** `nft -c` accepts the rendered rules with the defaults, with `allow` and `block_extra` entries that overlap the built-in ones, and with `internet_only = false`.
- **File access.** A VM's folder has the mode 0711, so that QEMU's user can open the files in it. The overlay, the seed ISO (it holds the JIT config) and `console.log` have the mode 0600.
- **Swap.** cloud-init creates the swap file from the `swap` key. In the guest, `swapon` shows all of `swap_gb`.
- **Time.** `debug spawn` with a short job takes 42 s on x64 and 47 s on arm64, from the start of the command until the VM is gone.

To run the tests with real VMs on a host that has a built image, use `KVMR_TEST_CONFIG=<config file> cargo test -- --ignored`.

## Pools and the service

Checked on 2026-12-29 with the minimal images and pools of 2 VMs, on both hosts.

- **The runner agent's exit code** is 0 even if it refuses its JIT config, so it doesn't tell a failed start from a finished job. GitHub does: it deletes a runner after its job, while one that never connected stays in the list as offline. The reconciler counts a VM as failed if it ended, its runner was never seen online, and GitHub still has the runner.
- **What counts as a failure.** Only VMs that this process has seen running. Otherwise a restart of the host, which ends all VMs at once, could set off the crash loop breaker and roll back a good image.
- **After a restart or an outage of GitHub**, nothing is killed for `vm.register_timeout`. Idle VMs can still be drained, because GitHub refuses to delete a runner that has a job.
- **The public repo guard on a real org.** After a repo that could reach the runners became public, the idle VMs were gone within 10 minutes and one notification was sent. After it became private again, the running service refilled the pool at its next check. If the service restarts in between, it refuses to start until the repo is private or listed, and no `public_repo_block_ended` is sent.
- **Batches.** `rollout.batch_size` limits how many VMs of a pool are out of service in a rollout: those that are missing or not online yet count too. Without that, a pass every 10 seconds would drain the whole pool before the first replacement is online.
- **Two more reasons to act** that the plan doesn't list: a runner that was online but hasn't been for `vm.register_timeout` (for example because the guest hangs while it shuts down), and more VMs than `size` after the pool was made smaller.
- **A VM that hangs during a job** takes up its place in the pool for about 20 minutes. After a kernel panic, GitHub gave up on the job and deleted the runner after 10 minutes. The service destroyed the VM `vm.register_timeout` later (10 minutes by default). A shorter wait could end running jobs if GitHub's list of runners is wrong for a moment. If the VM is gone, as after a crash of QEMU, the pool starts a new one at once.
- **A job that uses up the memory.** The kernel kills one of the job's processes. With systemd's default `OOMPolicy=stop`, that stopped `runner-bootstrap.service` with the runner, and the job ended with "The runner has received a shutdown signal". With `OOMPolicy=continue`, only the step fails, or not even that if the script handles it (checked with new images on both hosts).
- **A job that floods the console.** Every character written to `/dev/console` makes the VM leave the CPU at least once, so 54 MB took about 27 minutes on x64 and 13 on arm64. On x64, this can block a CPU of the VM for so long that the guest kernel reports a soft lockup. Two of three VMs with a lockup got through it, but the network of the third stopped, and GitHub gave up on the job. The host is safe: the VM uses no more than its own CPUs, and `console.log` stops growing at its limit. Normal jobs write to GitHub's log, not to the console, which needs root.
- **An outage of GitHub.** With the service's traffic to GitHub dropped for 15 minutes, running jobs went on and no VM was destroyed. VMs that ended weren't replaced. Both hosts had started new VMs 10 seconds after the outage. To test this, use a firewall rule: a changed name in `/etc/hosts` has no effect while the service keeps its connection open.
- **A reboot of the host without draining the pools.** The running jobs fail at once, and their VMs are cleaned up after the start. New runners were online less than a minute after the service started. If a VM hangs, Ubuntu's `libvirt-guests` waits 2 minutes for it before the host goes down.
- **Failed starts.** If a VM can't be started at all, the pool waits 10 seconds before the next try, then twice as long each time, up to 5 minutes. Every try creates a runner on GitHub, so trying in every pass would use up the rate limit.
- **Time to online.** 33 to 37 seconds on x64 and 35 to 46 seconds on arm64, with two VMs starting at once. The longest times are right after the host boots.
- **Delays on GitHub's side.** A dispatched run once waited 8 minutes until GitHub created its job, while two runners were idle. Another time, two jobs started 80 to 110 seconds after they were created, also with idle runners. Compare the times of the run and the job (`created_at`, `started_at`) before looking for the cause on the host.

## Installation

INSTALL.md was followed step by step on a fresh Ubuntu 26.04 host of each architecture on 2026-12-31, with the `.deb` of the test release `v0.1.0-rc.1`, up to the sample job. Both hosts were VMs, and everything passed after one fix to the guide.

| | x64 | arm64 |
|---|---|---|
| The host | A VM on the Core i5-6500T, 4 CPUs, 13 GB, installed from the ISO of Ubuntu Server with its default disk layout | A machine emulated by QEMU (`neoverse-n1`, GICv3) on a PC, from Ubuntu's cloud image |
| Runners | Organization, GitHub App | Repository, token |
| Image | `ubuntu24`, full | `ubuntu24-arm64`, minimal |
| Build time | 1 h 38 min, 511 of upstream's tests passed | 39 min |
| Time to online | 63 s, two VMs at once | 10 min |

- **What it found.** By default, the installer of Ubuntu Server gives `/` only 100 GB of a larger disk. The first build needs 100 GB free, so it didn't start, and the next try was a day away. INSTALL.md now says how to check and enlarge the disk, and `config validate --host` warns about it.
- **More checks.** On x64, the check of all tools in the full image and the egress check passed too. On arm64, the steps to remove kvm-runners left nothing behind.
- **An emulated arm64 host.** A Raspberry Pi 5 can't run nested VMs (`KVM_CAP_ARM_EL2` is 0). QEMU can emulate a CPU that does: `-machine virt,virtualization=on,gic-version=3 -cpu neoverse-n1`. It's about 15 times slower than the Pi, so `vm.register_timeout` and `rollout.canary_timeout` were 30 minutes there.
- **What VMs don't show.** Firmware settings and real hardware. Both test hosts have run the service since 2026-12-29, though they were set up while it was being written.
- **An earlier rehearsal** on 2026-12-29, in an x64 VM, also covered the sections on another `data_dir`, on changing the VMs' network and on removing kvm-runners.
- **Builds in nested VMs can fail at random.** The VM of the earlier rehearsal ran in WSL2, so the build VM was the third level. One build failed because `dpkg` got wrong data from a package that `apt` had just checked. The same build worked the next time. It has never happened on the hosts, or in the full build one level down.

## Updates and rollouts

Checked on 2026-12-29 with the minimal images and pools of 2 VMs, on both hosts.

- **A real rollout.** With an older image active and a stream of test jobs running, `update --now` built the newest release, tested it, made it the active image and replaced every VM. No job failed. On x64, the test included a canary workflow.

| Host | Jobs that ran | Until every VM had the new image |
|---|---|---|
| Core i5-6500T | 11, all passed | 5 min 8 s |
| Raspberry Pi 5 | 10, all passed | 4 min 28 s |

- **A broken image.** An image whose bootstrap script exits with 1 was made active. Each VM ended about 35 seconds after its start. The pool was back on the image before it after 2 minutes, with one `rollback` notification. Six VMs failed instead of five, because a pool of 2 starts them in pairs.
- **Approval.** On x64 with `auto_promote = false`, a new image was built, passed the sample workflow from INSTALL.md and waited as `ready`. No VM was replaced, and a second check only sent a reminder. After `image activate`, both VMs had the new image within 40 seconds.
- **Images in use.** Before an old image is deleted, libvirt is asked which files the disks of running VMs are based on. `qemu-img info` can't tell: libvirt gives the disk of a running VM to QEMU's user with the mode 0600, so the service can't read it.
- **Late jobs.** Three more runs that were dispatched during that test stayed `queued`, with an empty list of jobs, so no runner could take them. GitHub created the jobs 43 to 44 minutes later, and all of them passed. A run can wait that long without anything being wrong on the host.
- **Switching the image as jobs arrive.** 12 times on each host, two jobs were dispatched and the active image was switched 0 to 4 seconds later. All 48 jobs passed. Five idle VMs were drained in that time. GitHub never had to refuse the removal of a runner that had just got a job, so that case is only covered by the check of its API above and by the unit tests.

## Soak test

Run on 2026-12-29 and 2026-12-30 for 24 hours, with a pool of 2 VMs on each host. Of the 240 jobs per host, 48 were meant to cause trouble: jobs that fail, power off the VM, kill the runner, panic the kernel, use up the memory or flood the console.

| | Core i5-6500T | Raspberry Pi 5 |
|---|---|---|
| Jobs that ran, each on its own VM | 240 | 240 |
| Ordinary jobs that passed | 191 of 192 | 190 of 192 |
| Folders, domains, overlays and runners left over | 0 | 0 |
| Memory of the service, start and end | 32 and 35 MB | 46 and 48 MB |
| Open files of the service, start and end | 18 and 19 | 19 and 19 |

- **The three ordinary jobs that failed** ran while the hosts rebooted.
- **What was done to the hosts in that time:** a restart and a `SIGKILL` of the service, a restart of libvirtd, a change of the active image and back, 15 minutes without GitHub, a reboot, a drain of 30 minutes and a restart of the firewall unit. The weekly check ran too and found nothing new.
- **What it found:** `debug audit` reported VMs that were only waiting for GitHub, and a job that used up the memory lost its runner. Both are fixed.

## Firewall

- libvirt writes its rules through iptables-nft on Ubuntu 26.04 (`firewall_backend` isn't set, and it picks iptables). They are in `table ip filter` and `table ip nat`, next to our `table inet kvm_runners`.
- A blocked connection fails within 50 ms with "Couldn't connect to server".
- A name in the host's `/etc/hosts` and in the LAN's DNS isn't found by a job. The public DNS forwarders don't know it.
- The same addresses are blocked after libvirtd restarts and after the host reboots, on both hosts. `kvm-runners-firewall` loads the rules before `kvm-runners` starts.
- With `egress.internet_only = false`, a job reaches the LAN gateway and other LAN machines, but still not the host's LAN address or its bridge address.
- If the rules can't be rendered, `kvm-runners-firewall` fails, `kvm-runners` doesn't start, and the old rules stay loaded.
