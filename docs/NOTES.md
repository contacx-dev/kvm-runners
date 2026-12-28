# Notes

What was checked against real systems while building kvm-runners, and what differs from the plan.

## Config

- `host_id` allows no hyphens. A host finds its own runners by the prefix `kvmr-<host_id>-`, so with hyphens, host `bm` would also match the runners of host `bm-1`.
- `config validate` checks the file for the architecture of the machine it runs on. `--arch` checks it for the other one. The example config is for an x64 host, so on arm64 it fails with an error that names the arm64 line to use.
- `config validate --host` also checks the host: programs, firmware, `/dev/kvm` and the uplink.
- `egress.uplink` has no default, because interface names differ from host to host. It's required while `egress.internet_only` is on.
- A canary workflow for organization runners must be in a repo of that organization, because no other repo can send jobs to them.
