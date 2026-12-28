#!/bin/bash
# The last step of every image build. Installs the runner agent and removes what
# belongs to the build VM only. Runs as root in the build VM.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive

files=/tmp/kvm-runners
agent=/home/runner/actions-runner

# The runner agent
install -d -o runner -g runner "$agent"
runuser -u runner -- tar -xzf "$files/actions-runner.tar.gz" -C "$agent"
"$agent/bin/installdependencies.sh"
apt-get clean
usermod -aG docker runner

# env.sh saves PATH and a few other variables for the agent. They have to be the
# ones from /etc/environment, not those of this build step.
runuser -u runner -- env -i HOME=/home/runner bash -c '
  set -ea
  . /etc/environment
  cd ~/actions-runner
  ./env.sh
'

# The unit that starts the agent
install -m 0755 "$files/runner-bootstrap.sh" /usr/local/sbin/runner-bootstrap.sh
install -m 0644 "$files/runner-bootstrap.service" /etc/systemd/system/runner-bootstrap.service
systemctl daemon-reload
systemctl enable runner-bootstrap.service
systemd-analyze verify --recursive-errors=no /etc/systemd/system/runner-bootstrap.service

# A VM lives for one job, so updates in the background only cost time.
systemctl disable apt-daily.timer apt-daily-upgrade.timer unattended-upgrades.service

# The build's access to this VM. The SSH connection that runs this stays open.
rm -f /home/runner/.ssh/authorized_keys /etc/ssh/ssh_host_*
passwd -l runner

# The next boot is a new machine.
if ! cloud-init clean --logs --seed --machine-id; then
  cloud-init clean --logs --seed
  truncate -s 0 /etc/machine-id
fi

rm -rf "$files"
fstrim -av
