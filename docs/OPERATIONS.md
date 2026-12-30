# Operating kvm-runners

All commands need membership in the group `kvm-runners`, or `sudo`.

- [Daily commands](#daily-commands)
- [Images and updates](#images-and-updates)
- [Pools](#pools)
- [Changing the config](#changing-the-config)
- [New credentials](#new-credentials)
- [Notifications](#notifications)
- [Metrics](#metrics)
- [When something is wrong](#when-something-is-wrong)
- [Maintenance of the host](#maintenance-of-the-host)

## Daily commands

| Command | What it does |
|---|---|
| `kvm-runners status` | Shows the pools, the VMs, the next check for new images, and problems |
| `kvm-runners image list` | Shows all images on this host |
| `kvm-runners update --now` | Checks for new images now |
| `kvm-runners image activate <pool> <version>` | Approves an image, or goes back to an older one |
| `kvm-runners pool drain <pool>` | Stops the pool. Running jobs finish first |
| `kvm-runners pool resume <pool>` | Starts it again |
| `journalctl -fu kvm-runners` | Follows the log |

The states of a VM:

| State | Meaning |
|---|---|
| `starting` | Its runner isn't online yet. That usually takes less than a minute. |
| `idle` | It waits for a job. |
| `busy` | It runs a job. |
| `stopping` | Its job is done, and it shuts down. |
| `ended` | It's gone, and is about to be cleaned up. |

## Images and updates

The service checks for new images at the times in `upstream.check_schedule`, on Wednesdays at 02:00 UTC by default. If it wasn't running then, it checks when it starts. For a new release, it:

1. builds the image, which takes one to three hours,
2. starts a test VM with it, and waits until its runner is online,
3. runs your test workflow in that VM, if you have one,
4. makes the image the active one, and replaces the idle VMs a few at a time. Busy VMs finish their job first.

If a build or a test fails, the pools keep their image. The service tries again after `build.retry_after`, up to `build.max_attempts_per_tag` times.

The statuses in `kvm-runners image list`:

| Status | Meaning |
|---|---|
| `built` | Built, but not tested yet |
| `canary` | Being tested |
| `ready` | Passed its test, and waits for your approval |
| `active` | In use |
| `retired` | Was in use before. You can go back to it |
| `failed` | Didn't pass its test, or its VMs didn't come online |

The service keeps the active image and the one before it (`build.keep_images = 2`), and deletes older ones.

### Approving an image

With `rollout.auto_promote = false`, an image that passed its test waits. You get a notification, and a reminder at every later check. `kvm-runners status` also shows the command that approves it:

```
WAITING: ubuntu24/20261206.31 passed its test. To roll it out:
  kvm-runners image activate ubuntu24 20261206.31
```

If a newer image passes its test in the meantime, it takes the place of the one that waits.

### Going back to an older image

The service goes back by itself if several VMs in a row don't come online with a new image. It can't tell if your jobs fail because of a new version of a tool. In that case, go back yourself:

```sh
kvm-runners image list
kvm-runners image activate ubuntu24 20261129.29
```

The service then keeps the older image until a release comes out that's newer than the one you left.

### Building an image by hand

```sh
kvm-runners build ubuntu24                     # builds the latest release, and does nothing else with it
kvm-runners build ubuntu24 --promote           # also tests it and rolls it out
kvm-runners build ubuntu24 20261129.29         # builds a certain release
```

Upstream installs the newest versions of many tools, so an old release can stop building at some point.

## Pools

### Adding a pool

Add a `[[pools]]` section to the config, and [apply it](#changing-the-config). If no image of its line exists yet, the service builds one first.

### Removing a pool

Delete its section and apply the change. Its idle VMs are removed at once, and busy ones after their job. The images of its line stay. To free their space, see [The disk is full](#the-disk-is-full).

### Moving a pool to a newer Ubuntu

Build the new image first, so the pool doesn't have to wait for it:

1. Run `kvm-runners build ubuntu26`, and wait until `kvm-runners image list` shows it as `built`.
2. Change `image` in the pool's section to `ubuntu26`, and apply the change.

The service tests the image and then fills the pool with it. In these few minutes, the pool takes no new jobs. They wait on GitHub. No workflow has to change, unless the pool's labels name a version.

## Changing the config

1. Edit it: `sudoedit /etc/kvm-runners/config.toml`
2. Check it: `sudo -u kvm-runners kvm-runners config validate --host`
3. Apply it: `sudo systemctl restart kvm-runners-firewall`

The last command also restarts `kvm-runners`. VMs keep running, and so do their jobs. Changes to labels, CPUs or memory apply to new VMs. Idle VMs are replaced after `vm.idle_recycle_after` at the latest. To replace them now, drain the pool and resume it.

A restart stops an image build that is running. It starts again from the beginning.

### Letting jobs reach an internal address

Add it to `allow` in `[egress]`, and apply the change as above. It works at once, also for running VMs:

```toml
[egress]
allow = ["10.0.0.5/32"]
```

### Changing the VMs' network

A change to `network_cidr`, `bridge` or `dns_forwarders` needs a new libvirt network, and that needs all VMs to be gone:

1. Drain every pool with `kvm-runners pool drain <pool>`, and wait until `kvm-runners status` shows no VMs.
2. Change the config.
3. Remove the old network. The service creates the new one:

   ```sh
   sudo systemctl stop kvm-runners
   sudo virsh net-destroy kvm-runners
   sudo virsh net-undefine kvm-runners
   sudo systemctl restart kvm-runners-firewall
   sudo systemctl start kvm-runners
   ```

4. Resume every pool with `kvm-runners pool resume <pool>`.

## New credentials

**GitHub App.** An App can have two keys at the same time, so nothing stops in between:

1. On the App's page on GitHub, under *Private keys*, generate a new key.
2. Put it in place of the old one:

   ```sh
   sudo install -m 0600 -o kvm-runners -g kvm-runners new-key.pem /etc/kvm-runners/github-app.pem
   rm new-key.pem
   sudo systemctl restart kvm-runners
   ```

3. Check that `kvm-runners status` shows no problem after a minute. Then delete the old key on GitHub.

**Fine-grained token.** Generate a new one before the old one expires. Write it to the file from `token_path` the way [INSTALL.md](INSTALL.md#with-a-fine-grained-token) shows, and restart `kvm-runners`.

Without valid credentials, running jobs finish, but no new VMs start. `kvm-runners status` then starts with `PROBLEM:`.

## Notifications

With `notify.webhook_url` set, the service sends a JSON message for each of these events. Slack shows its `text`, and Teams a card with the same text. The other fields are `event`, `host_id`, `pool`, `image`, `version` and `message`.

| Event | Meaning | What to do |
|---|---|---|
| `promoted` | A new image is in use | Nothing |
| `awaiting_approval` | An image waits for you | [Approve it](#approving-an-image) |
| `build_failed` | An image couldn't be built | Nothing at first. If the last try fails, see [A build fails](#a-build-fails-or-hangs) |
| `canary_failed` | A new image didn't pass its test | Look at your test workflow's run on GitHub, if you have one |
| `missed_check` | The service couldn't check for new images for half an hour | Check the credentials and the network |
| `rollback` | VMs with a new image didn't come online, so the pool uses the previous one again | See [VMs don't come online](#vms-dont-come-online) |
| `crash_loop` | The same, but without an image to go back to. The pool has stopped | See [VMs don't come online](#vms-dont-come-online) |
| `disk_almost_full` | The disk is 85% full | See [The disk is full](#the-disk-is-full) |
| `public_repo_block` | A public repository can use the runners, so no VMs start | Make it private, take it out of the runner group, or [allow it](INSTALL.md#public-repositories) |
| `public_repo_block_ended` | That's resolved | Nothing |

## Metrics

Prometheus can read metrics at `http://127.0.0.1:9466/metrics`. To let another machine read them, change `metrics.listen` to an address of this host. There's no password, so limit access with your firewall.

| Metric | Meaning |
|---|---|
| `kvmr_pool_desired`, `kvmr_pool_vms` | The size of a pool, and its VMs by `state` |
| `kvmr_runner_busy` | Runners with a job |
| `kvmr_pool_paused`, `kvmr_pool_crash_loop` | 1 if a pool was drained, or has stopped after too many failures |
| `kvmr_vm_boot_to_online_seconds` | How long VMs take until they can run jobs |
| `kvmr_vm_failures_total` | VMs that never ran a job, by `reason` |
| `kvmr_build_duration_seconds`, `kvmr_build_failures_total` | Image builds |
| `kvmr_active_image_info`, `kvmr_ready_image_info` | The images in use, and those that wait for approval |
| `kvmr_last_update_check_timestamp` | The last check for new images |
| `kvmr_last_look_timestamp` | When the service last compared its VMs with GitHub, normally every 10 seconds |
| `kvmr_public_repo_block`, `kvmr_public_repo_check_timestamp` | The check for public repositories |
| `kvmr_disk_size_bytes`, `kvmr_disk_available_bytes` | The disk with `data_dir` |
| `kvmr_info` | The version of kvm-runners |

Useful alerts:

| Expression | Meaning |
|---|---|
| `up{job="kvm-runners"} == 0` | The service doesn't run |
| `time() - kvmr_last_look_timestamp > 600` | It can't reach GitHub or libvirt |
| `kvmr_pool_crash_loop == 1` | A pool has stopped |
| `kvmr_disk_available_bytes / kvmr_disk_size_bytes < 0.15` | The disk fills up |
| `time() - kvmr_last_update_check_timestamp > 9 * 86400` | It hasn't checked for new images for more than a week |

## When something is wrong

Start with `kvm-runners status` and the log:

```sh
journalctl -u kvm-runners --since -1h
```

### Jobs stay queued

1. Does `kvm-runners status` show `idle` VMs? If all are `busy`, the job waits its turn.
2. Does the job's `runs-on` name exactly a label of the pool? `self-hosted` isn't one of them.
3. For organization runners: may the repository use the runner group? Look in the organization's settings under *Actions* > *Runner groups*.
4. GitHub itself sometimes takes minutes to hand out a job. See [githubstatus.com](https://www.githubstatus.com).

### VMs don't come online

A VM counts as failed if it ends before its runner is online, or if that takes longer than `vm.register_timeout`. After five in a row, the pool goes back to its previous image, or stops.

The console logs of the last 20 failed VMs are in `/var/lib/kvm-runners/failed-vms`. Lines that start with `KVMR:` come from the script that starts the runner:

```sh
grep -a KVMR: /var/lib/kvm-runners/failed-vms/*/console.log
```

Once the cause is fixed, start the pool again with `kvm-runners pool resume <pool>`.

### A build fails or hangs

The logs of failed builds are in `/var/lib/kvm-runners/images/<image line>/_failed`. Common causes are a download that didn't work, too little disk space, or a tool that released a version with which upstream's scripts don't work. The last one gets fixed upstream, or in a new version of kvm-runners.

To try again at once:

```sh
kvm-runners build ubuntu24 --promote
```

A build that hangs ends after `build.timeout`. To end it now, restart the service with `sudo systemctl restart kvm-runners`. It then starts the build again.

### The disk is full

When no space is left, VMs stop in the middle of their jobs. See what takes the space:

```sh
kvm-runners image list
sudo du -sh /var/lib/kvm-runners/*
```

- **Images that no pool uses.** You can delete the folder of an image that has the status `built` or `failed`, or whose line no pool uses any more:

  ```sh
  sudo rm -r /var/lib/kvm-runners/images/ubuntu24/20261129.29
  ```

- **The image to go back to.** Set `build.keep_images = 1` to keep only the active one.
- **Packer's downloads.** While no build runs, you can delete `/var/lib/kvm-runners/packer/cache`.
- **VMs.** Jobs can write up to `disk_gb` in each VM. Make `disk_gb` or `size` smaller. The space is free again when the VM ends.

### Something was left behind

This compares the VM folders, libvirt's VMs and the runners on GitHub. It takes up to 2 minutes, because it looks several times:

```sh
sudo -u kvm-runners kvm-runners debug audit
```

The service cleans up after itself, so normally nothing is left behind. If a VM breaks down during a job, GitHub takes about 10 minutes to give up on the job. Until then, the VM's folder and runner stay, and the command says so without counting them as left behind. A VM that hangs, for example after a kernel panic, shows up as a VM without a runner. The service removes it after about 20 minutes. To remove a VM with everything that belongs to it:

```sh
sudo -u kvm-runners kvm-runners debug destroy <name>
```

### The service doesn't start

`journalctl -u kvm-runners -n 50` shows the reason. The most common ones:

- **The config or the host has errors.** The log lists all of them.
- **A public repository can use the runners.** See [Public repositories](INSTALL.md#public-repositories).
- **`kvm-runners-firewall` has failed.** Without its rules, no VMs start. See `journalctl -u kvm-runners-firewall`.
- **The network doesn't match the config.** See [Changing the VMs' network](#changing-the-vms-network).

## Maintenance of the host

### Restarting the host

Let running jobs finish first:

```sh
kvm-runners pool drain <pool>
```

Wait until `kvm-runners status` shows no VMs, and restart the host. Then start the pool again with `kvm-runners pool resume <pool>`.

If the host restarts without that, running jobs fail, and the service replaces all VMs.

### Updating kvm-runners

Install the new `.deb` as in [INSTALL.md](INSTALL.md#2-install-the-packages). The service restarts, and running VMs keep running. A build that is running starts again from the beginning.

What runs inside the VMs is part of the image. If a new version of kvm-runners changes that, only images built after the update have the change, so your pools get it with the next upstream release.

### Removing kvm-runners

1. Drain every pool, and wait until `kvm-runners status` shows no VMs.
2. Remove the package, the network, the firewall rules and the data:

   ```sh
   sudo apt-get purge -y kvm-runners
   sudo virsh net-destroy kvm-runners
   sudo virsh net-undefine kvm-runners
   sudo nft delete table inet kvm_runners
   sudo rm -r /var/lib/kvm-runners /etc/kvm-runners
   sudo userdel kvm-runners
   sudo groupdel kvm-runners
   ```

   With another `data_dir`, delete that folder and `/etc/systemd/system/kvm-runners.service.d` too. Packer, QEMU and libvirt stay installed.

3. Delete the GitHub App or the token.
