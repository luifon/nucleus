# ADR-051 — Operator attention ledger

## Decision

A task for the operator is a concrete action the operator owns and will not
do immediately. Agents ask when ownership or the need to track it is unclear.
Completion and cancellation preserve the record. Categories are controlled by
the operator and can be added by an agent after approval.

The `nucleus needs-me` command owns writes to `memory/attention.db`. Clients
use the same interface to list, file, reschedule, snooze and resolve tasks.
A planned date, a deadline, and a snooze are independent. The dashboard shows
global urgent and overdue counts across category filters. A deadline within
24 hours or an explicit flag makes an open item urgent. A date with no time
expires at the end of that local day.

Callers can pass a stable source and source key for retry-safe filing.
An update includes the last observed version so two clients cannot silently
overwrite each other. Each write and its history entry commit together.
Normal listings contain operator-owned unresolved records. History also
contains resolved and non-operator records carried over from external ledgers.

The import command accepts a snapshot of source items and their events in one
transaction. It keeps every original field and uses source record IDs as
stable keys. Repeat imports of the same snapshot are harmless. A conflicting
snapshot fails without applying changes. The source owner verifies the import
before retiring its old writable store.

## First rollout

The local vault home calls the CLI on the same Mac. It reads calendar events
at their source and retains the latest result in memory if a refresh fails.
Calendar events and operator tasks remain separate. Existing service
sessions retain their current behavior during the first source cutover.
Cross-device delivery, outbound notifications and message-derived intake
are subsequent work.
