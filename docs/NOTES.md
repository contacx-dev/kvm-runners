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
