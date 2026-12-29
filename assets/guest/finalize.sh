#!/bin/bash
# The last step of every image build. Installs the runner agent and removes what
# belongs to the build VM only. Runs as root in the build VM.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive

files=/tmp/kvm-runners
agent=/home/runner/actions-runner

# Upstream installs the user's own tools, such as cargo and nvm, into /etc/skel,
# because on Azure the user is created after the build. So start the home folder
# again from there. This also removes what the build left in it.
find /home/runner -mindepth 1 -delete
cp -a /etc/skel/. /home/runner/
chown -Rh runner:runner /home/runner
chmod 0750 /home/runner

# Upstream leaves these steps to whoever uses the image, in /opt/post-generation:
# put the home folder into /etc/environment, which can't expand variables, and
# start the user's systemd at boot.
sed -i 's|\$HOME|/home/runner|g' /etc/environment
grep -q '^XDG_RUNTIME_DIR=' /etc/environment ||
  echo "XDG_RUNTIME_DIR=/run/user/$(id -u runner)" >>/etc/environment
loginctl enable-linger runner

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
for unit in apt-daily.timer apt-daily-upgrade.timer unattended-upgrades.service; do
  # Upstream has removed the last one already.
  if systemctl cat "$unit" >/dev/null 2>&1; then systemctl disable "$unit"; fi
done

# Kernels since 6.17 read ahead by megabytes, which fills the page cache with
# unused data. Upstream goes back to 128 kB, but only for sd* and nvme* disks,
# and a runner VM has a virtio disk.
# https://github.com/actions/runner-images/issues/13770
echo 'ACTION=="add|change", SUBSYSTEM=="block", KERNEL=="vd[a-z]", ATTR{queue/read_ahead_kb}="128"' \
  >/etc/udev/rules.d/99-kvm-runners-readahead.rules

# The build's access to this VM. The SSH connection that runs this stays open.
# Its key went with the home folder.
rm -f /etc/ssh/ssh_host_*
passwd -l runner

# The next boot is a new machine.
if ! cloud-init clean --logs --seed --machine-id; then
  cloud-init clean --logs --seed
  truncate -s 0 /etc/machine-id
fi

rm -rf "$files"
fstrim -av
