# kvm-runners sets all of these in kvm.auto.pkrvars.json.

variable "kvm_base_image_url" {
  type = string
}
variable "kvm_base_image_checksum" {
  type = string
}
variable "kvm_cpus" {
  type = number
}
variable "kvm_memory_mb" {
  type = number
}
variable "kvm_ssh_private_key_file" {
  type = string
}
# The folder with the cloud-init user-data and meta-data of the build VM
variable "kvm_seed_dir" {
  type = string
}
variable "kvm_runner_tarball" {
  type = string
}
variable "kvm_output_dir" {
  type = string
}
variable "kvm_console_log" {
  type = string
}
