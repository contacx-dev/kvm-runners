# The minimal profile: a small image for development and tests. It uses none of
# upstream's files, but declares what the shared files expect from them.

variable "image_os" {
  type = string
}
variable "image_version" {
  type = string
}
variable "os_disk_size_gb" {
  type = number
}

build {
  sources = ["source.qemu.image"]

  provisioner "shell" {
    environment_vars = ["IMAGE_OS=${var.image_os}", "IMAGE_VERSION=${var.image_version}"]
    execute_command  = "sudo sh -c '{{ .Vars }} {{ .Path }}'"
    script           = "${path.root}/kvm/minimal.sh"
  }
}
