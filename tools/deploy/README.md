# Nucleus deployment

Nucleus jobs run on the local machine. The launchd and systemd user
templates are generated from `tools/jobs.toml`. After editing the manifest,
run `nucleus deploy units write`. To inspect the result, use
`nucleus deploy units list --units` or `nucleus deploy units check`.

The platform installers in `tools/launchd/` and `tools/systemd/` support
`--dry-run`, `--jobs` and `--remove-job`. They use ownership markers to
avoid changing jobs installed for another prefix. Use the repository
README for initial setup and for the list of jobs retired by ADR-052.

The Syncthing setup in `tools/syncthing/setup.sh` calls
`nucleus vault-sync stignore` before sharing the vault. Use
`nucleus vault-sync stignore --print` to inspect the generated credential
exclusions.
