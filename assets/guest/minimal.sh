#!/bin/bash
# Provisions the minimal profile. Runs as root in the build VM.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive

cloud-init status --wait || [ $? -eq 2 ] # 2: finished, with warnings

# Ubuntu's own updates would hold the apt lock.
systemctl stop apt-daily.timer apt-daily-upgrade.timer
systemctl stop apt-daily.service apt-daily-upgrade.service unattended-upgrades.service

apt-get update
apt-get install -y --no-install-recommends docker.io

# As in the full image, so a job can tell which image it runs on.
printf 'ImageOS=%s\nImageVersion=%s\n' "$IMAGE_OS" "$IMAGE_VERSION" >>/etc/environment
