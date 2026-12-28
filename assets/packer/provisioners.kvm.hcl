
  # Added by kvm-runners: the runner agent and the unit that starts it.
  provisioner "shell" {
    inline = ["mkdir -p /tmp/kvm-runners"]
  }

  provisioner "file" {
    source      = var.kvm_runner_tarball
    destination = "/tmp/kvm-runners/actions-runner.tar.gz"
  }

  provisioner "file" {
    sources = [
      "${path.root}/kvm/runner-bootstrap.sh",
      "${path.root}/kvm/runner-bootstrap.service",
      "${path.root}/kvm/finalize.sh",
    ]
    destination = "/tmp/kvm-runners/"
  }

  provisioner "shell" {
    inline = ["sudo bash /tmp/kvm-runners/finalize.sh"]
  }
