# ADR-040 — Operator approvals

Withdrawn on 2026-12-05. The approval hooks caused too many refusals of ordinary work, and the operator decided to remove the feature. The uninstall procedure is in the [README](../README.md#remove-installed-adr-040-hooks).

2026-12-09 (ADR-052, ninth round): its §6, the dashboard operator confirmation (a one-time code or a passkey that unlocked a browser), which stayed after the withdrawal under `[operator_auth]` and `nucleus operator-auth`, was removed with the dashboard's operator access page. `[operator_auth]` is a retired settings section.
