# Installing kvm-runners

These steps set up one host with one pool of runners. You need `sudo` on the host, and admin rights on the GitHub organization or the repository.

1. [Prepare the host](#1-prepare-the-host)
2. [Install the packages](#2-install-the-packages)
3. [Give the service access to GitHub](#3-give-the-service-access-to-github)
4. [Write the config](#4-write-the-config)
5. [Start the service](#5-start-the-service)
6. [Run a job](#6-run-a-job)

After that, see [Options](#options) for a test workflow, public repositories, internal networks, notifications and more.

## 1. Prepare the host

You need a server with **Ubuntu 26.04 LTS**, on x64 or arm64. Check that it can run virtual machines:

```sh
ls -l /dev/kvm
```

If the file doesn't exist, turn on VT-x, AMD-V or SVM in the firmware settings. On a rented virtual server, ask the provider for nested virtualization.

The image lines that a host can run depend on its architecture:

| Host | Image lines |
|---|---|
| x64 | `ubuntu24`, `ubuntu26` |
| arm64 | `ubuntu24-arm64`, `ubuntu26-arm64` |

**Disk space.** Everything is kept in `/var/lib/kvm-runners`. Plan for:

- two images of up to 56 GB on x64, or 35 GB on arm64, for each image line
- 100 GB that are free when a build starts
- what your jobs write, up to `disk_gb` for each VM

Check how much is free:

```sh
df -h /var/lib
```

By default, the installer of Ubuntu Server gives `/` only part of the disk, such as 100 GB of 250 GB. The first build then doesn't start. This command gives `/` the rest:

```sh
sudo lvextend --resizefs --extents +100%FREE /dev/ubuntu-vg/ubuntu-lv
```

## 2. Install the packages

Packer builds the images. It comes from HashiCorp's own package repository:

```sh
sudo apt-get update
sudo apt-get install -y curl gpg
curl -fsSL https://apt.releases.hashicorp.com/gpg | sudo gpg --dearmor -o /usr/share/keyrings/hashicorp-archive-keyring.gpg
echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/hashicorp-archive-keyring.gpg] https://apt.releases.hashicorp.com $(. /etc/os-release && echo "$VERSION_CODENAME") main" | sudo tee /etc/apt/sources.list.d/hashicorp.list
sudo apt-get update
sudo apt-get install -y packer
```

Download the `.deb` for your architecture from the [releases](https://github.com/contacx-dev/kvm-runners/releases), and install it. This also installs QEMU, libvirt and the other tools it needs:

```sh
sudo apt-get install -y ./kvm-runners_*_$(dpkg --print-architecture).deb
```

The package creates the user `kvm-runners` and the folder `/etc/kvm-runners`. It doesn't start anything yet.

To use the command line without `sudo`, join the group. Then log out and in again:

```sh
sudo usermod -aG kvm-runners "$USER"
```

To build the program yourself instead, see [Building from source](#building-from-source).

## 3. Give the service access to GitHub

First decide where the runners register:

- **Organization runners** can serve many repositories of an organization. A runner group decides which ones.
- **Repository runners** serve one repository. Use them for a repository on a personal account.

Then choose how the service signs in. A **GitHub App** is the better choice for most: its tokens are valid for an hour, and it doesn't depend on one person's account. A **fine-grained token** is quicker to set up, but it expires, and you have to replace it by then.

| | Organization runners | Repository runners |
|---|---|---|
| Permission | Organization: *Self-hosted runners*, read and write | Repository: *Administration*, read and write |
| With a [test workflow](#test-each-new-image-with-your-own-workflow) | also Repository: *Actions*, read and write | also Repository: *Actions*, read and write |

*Administration* also controls the settings of a repository. Give it for the one repository with the runners, and for no other.

### With a GitHub App

1. Open the settings of the organization, or your own settings for a repository on your personal account. Go to *Developer settings* > *GitHub Apps* > *New GitHub App*.
2. Choose a name, and enter any URL as the homepage. Under *Webhook*, clear *Active*.
3. Choose the permissions from the table. Leave everything else at *No access*.
4. Choose *Only on this account*, and create the App. Note its **App ID**.
5. Under *Private keys*, choose *Generate a private key*. Your browser downloads a `.pem` file.
6. Choose *Install App* and install it on the account. For repository runners, choose *Only select repositories* and the one repository. For organization runners, choose the repository of your test workflow, or any one if you have none. The runners still serve every repository that the runner group allows.
7. The address of the page that opens ends in a number, such as `…/installations/7890123`. That's the **installation ID**.

Copy the key to the host, and put it where only the service can read it:

```sh
sudo install -m 0600 -o kvm-runners -g kvm-runners my-app.private-key.pem /etc/kvm-runners/github-app.pem
rm my-app.private-key.pem
```

### With a fine-grained token

1. Open your own settings and go to *Developer settings* > *Personal access tokens* > *Fine-grained tokens* > *Generate new token*.
2. As the *Resource owner*, choose the organization, or yourself for a repository on your personal account.
3. For repository runners, choose *Only select repositories* and the one repository.
4. Choose the permissions from the table, and generate the token. An organization can require that an owner approves it first.

Put the token in a file that only the service can read. This command waits for you to paste the token. Press Enter and then Ctrl-D after it:

```sh
sudo install -m 0600 -o kvm-runners -g kvm-runners /dev/stdin /etc/kvm-runners/github-token
```

### The runner group

This is for organization runners only. In the settings of the organization, go to *Actions* > *Runner groups*. The group *Default* has the ID 1. For another group, the ID is at the end of the address of its page.

Choose which repositories may use the group, and leave *Allow public repositories* off. See [Public repositories](#public-repositories) if you need it.

## 4. Write the config

Copy the example and open it:

```sh
sudo install -m 0640 -o root -g kvm-runners /usr/share/doc/kvm-runners/config.example.toml /etc/kvm-runners/config.toml
sudoedit /etc/kvm-runners/config.toml
```

The file explains every setting. You have to set these:

| Setting | Value |
|---|---|
| `host_id` | A short name for this host, from `a-z` and `0-9`. If several hosts share an organization or a repository, each needs its own. |
| `org` or `repo` in `[github]` | Where the runners register. Delete the other one. |
| `app_id`, `installation_id` and `private_key_path`, or `token_path` | From step 3. Delete the others. |
| `uplink` in `[egress]` | The network interface to the internet. `ip route show default` prints it after `dev`. |
| `[[pools]]` | See below. |

In the pool:

- **`image`** is one of the image lines for your host from step 1.
- **`size`** is how many VMs run at the same time, and so how many jobs. `size` × `memory_mb` has to fit into the host's memory, along with `memory_mb` from `[build]` while an image is built.
- **`labels`** are how workflows find the runners. The runners get these labels and no others, so `runs-on: self-hosted` doesn't reach them. Choose a label without an Ubuntu version, such as `kvm`. Then you can move the pool to a newer Ubuntu later without a change to any workflow. Pools that workflows need to tell apart need different labels, and so do hosts with different architectures, for example `kvm` and `kvm-arm64`.
- **`runner_group_id`** is the ID from step 3. Delete the line for repository runners.

A smaller host also needs smaller builds. With 4 CPUs and 16 GB of memory, a build with these settings took about 80 minutes, with no VMs running next to it:

```toml
[build]
cpus      = 4
memory_mb = 12288
```

Check the config and the host:

```sh
sudo -u kvm-runners kvm-runners config validate --host
```

## 5. Start the service

Two units belong together. `kvm-runners-firewall` loads the firewall rules for the VMs, and `kvm-runners` starts only if that worked.

```sh
sudo systemctl enable --now kvm-runners-firewall kvm-runners
```

Check the firewall rules:

```sh
sudo nft list table inet kvm_runners
```

> [!WARNING]
> Some firewall setups on the host delete all rules when they load their own, including these. Ubuntu's own `/etc/nftables.conf` does that: it starts with `flush ruleset`. Remove that line if you use the file, and run `sudo systemctl restart kvm-runners-firewall` after every change to the host's firewall.

There's no image yet, so the service starts to build one. That takes one to three hours. Follow it with:

```sh
kvm-runners status
journalctl -fu kvm-runners
```

If the build fails, the service tries again after 24 hours. See [A build fails or hangs](OPERATIONS.md#a-build-fails-or-hangs) for the log and for how to try again at once.

When the image is built, the service tests it in a VM and then fills the pool:

```
POOL      IMAGE                 SIZE  IDLE  BUSY  STARTING  STATE
ubuntu24  ubuntu24/20261129.29  4     4     0     0         ok
```

## 6. Run a job

Use your label in a workflow of a repository that may use the runners:

```yaml
name: Hello
on: workflow_dispatch
jobs:
  hello:
    runs-on: kvm
    steps:
      - run: echo "Hello from $(hostname)"
```

Now read [OPERATIONS.md](OPERATIONS.md) for the daily work.

---

# Options

Restart the service after a change to the config. Running VMs keep running:

```sh
sudo systemctl restart kvm-runners-firewall
```

This restarts `kvm-runners` too, and it also applies changes to `[egress]`.

## Test each new image with your own workflow

By default, a new image goes live once a test VM comes online with it. You can also have a workflow run in that VM first, for example to build one of your projects. If the workflow fails, the image isn't used.

This example checks that jobs reach the internet and Docker, but not your local network. Save it as `.github/workflows/canary.yml` in a repository that may use the runners. Put addresses in `BLOCKED` that answer on your network, such as your router's:

```yaml
name: Canary
on:
  workflow_dispatch:
    inputs:
      runner_label: { type: string, required: true }
jobs:
  canary:
    runs-on: ${{ inputs.runner_label }}
    timeout-minutes: 5
    env:
      BLOCKED: 192.168.1.1:443 10.211.0.1:22
    steps:
      - name: The internet is there
        run: curl -fsS --max-time 20 https://api.github.com/zen
      - name: Docker works
        run: docker run --rm hello-world
      - name: The local network is out of reach
        run: |
          for address in $BLOCKED; do
            if timeout 5 bash -c "</dev/tcp/${address%:*}/${address#*:}"; then
              echo "::error::$address can be reached"
              exit 1
            fi
          done
```

Then name it in the config. The App or token also needs the permission *Actions*, read and write, on that repository:

```toml
[rollout]
canary_workflow = { repo = "my-org/runner-canary", workflow = "canary.yml", ref = "main" }
```

For organization runners, the repository has to belong to that organization.

## Approve each new image yourself

```toml
[rollout]
auto_promote = false
```

The service still builds and tests new images, and then waits. See [Approving an image](OPERATIONS.md#approving-an-image).

## Notifications

`webhook_url` in `[notify]` takes the address of a webhook that accepts JSON. For Slack, use an *incoming webhook*. For Teams, use the *Workflows* app and its template that posts to a channel when a webhook request is received. The service reports new images, failed builds, rollbacks, pools that stopped, a disk that fills up, and public repositories that block the runners. [OPERATIONS.md](OPERATIONS.md#notifications) lists all of them.

## Public repositories

By default, the service refuses to run if a public repository can use its runners. Anyone can open a pull request on a public repository, and depending on its settings, that runs their code on your server.

To allow some public repositories:

1. List them in the config. `*` and `?` match within a name:

   ```toml
   [github]
   allow_public_repos = ["my-org/website", "my-org/docs-*"]
   ```

2. For organization runners, turn on *Allow public repositories* in the runner group.
3. In the settings of each of these repositories, under *Actions* > *General*, require approval for workflows from all external contributors.

If a repository that isn't listed becomes public, the service notices within 10 minutes, removes the idle VMs and starts no new ones until that's resolved. Jobs that start in those 10 minutes still run. That can't happen while *Allow public repositories* is off, which is why it should stay off unless you need it.

## Internal networks

By default, jobs reach the internet, but no private addresses. If a few internal addresses are enough, allow only those:

```toml
[egress]
allow = ["10.0.0.5/32", "10.20.0.0/24"]
```

If jobs need all of your network, for example to deploy to many internal systems, turn the limit off. Every job, and every package that a job installs, can then reach whatever this host can reach. Only the host itself stays out of reach:

```toml
[egress]
internet_only = false
```

Jobs ask public DNS servers for names. For names that only your own DNS servers know, use the host's DNS settings:

```toml
[egress]
dns_forwarders = []
```

If your company uses public addresses for internal systems, add them to `block_extra`.

## More pools

Add another `[[pools]]` section with its own `name` and its own labels. Pools can use different image lines and VM sizes. Every image line takes its own disk space and its own builds.

## Several hosts

Set up each host with these steps, and give each its own `host_id`. Hosts can share an App or a token, and labels: GitHub gives a job to any free runner with the label.

A build calls GitHub's API about 30 times without signing in, and GitHub allows 60 such calls per hour for one public IP address. If more than two hosts share an address, give them different times in `check_schedule`.

## Another data folder

If `data_dir` isn't `/var/lib/kvm-runners`, create it for the user `kvm-runners`, and let the service write there:

```sh
sudo install -d -o kvm-runners -g kvm-runners /srv/kvm-runners
sudo systemctl edit kvm-runners
```

In the editor, enter:

```ini
[Service]
ReadWritePaths=/srv/kvm-runners
```

QEMU runs as another user, so all folders above it need to be open to others (`chmod o+x`).

## Building from source

Install [Rust](https://rustup.rs) and these packages. On arm64, use `qemu-system-arm qemu-efi-aarch64` instead of `qemu-system-x86`:

```sh
sudo apt-get install -y build-essential pkg-config libvirt-dev \
  libvirt-daemon-system libvirt-clients nftables qemu-system-x86 qemu-utils xorriso
```

The easiest way is to build the package, and to install it as in step 2:

```sh
git clone https://github.com/contacx-dev/kvm-runners
cd kvm-runners
cargo install cargo-deb --locked
cargo deb --variant "$(dpkg --print-architecture)" --output .
```

Each release also has a `.tar.gz` with the program, the systemd units and the example config, for setups without the package. The units expect the program at `/usr/bin/kvm-runners`, and the user `kvm-runners` in the groups `kvm` and `libvirt`.
