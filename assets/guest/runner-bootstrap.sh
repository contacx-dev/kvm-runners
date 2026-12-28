#!/bin/bash
# Starts the runner agent with the JIT config that cloud-init has put in place.
# The host reads the KVMR: lines from the first serial port. When this script
# ends, its systemd unit powers the VM off.
set -u

jit_file=/run/kvm-runner/jitconfig

case "$(uname -m)" in
  aarch64) console=/dev/ttyAMA0 ;;
  *) console=/dev/ttyS0 ;;
esac

say() {
  echo "KVMR: $*"
  echo "KVMR: $*" >"$console"
}

for ((i = 0; i < 180; i++)); do
  [ -s "$jit_file" ] && break
  sleep 1
done
if ! [ -s "$jit_file" ]; then
  say no-jitconfig
  exit 1
fi
jit=$(<"$jit_file")
rm -f "$jit_file"

say runner-starting
# Jobs get the variables from /etc/environment, as on GitHub's hosted runners.
runuser -u runner -- env -i HOME=/home/runner USER=runner LOGNAME=runner SHELL=/bin/bash LANG=C.UTF-8 \
  bash -c '
    set -a
    . /etc/environment
    set +a
    cd ~/actions-runner && exec ./run.sh --jitconfig "$1"
  ' runner-bootstrap "$jit"
code=$?
say "runner-exited $code"
exit "$code"
