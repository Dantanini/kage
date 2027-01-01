# kage

## v0.0.294 - Framework baseline

- Consolidate routing, scheduling, review and native activity tracking in the Rust service.

## v0.0.295 - 2026-12-20

First public source candidate. This snapshot consolidates earlier development.

- Route Telegram topics to separate assistants with per-role permissions and memory.
- Dispatch requests to multiple model providers with streaming output and recovery.
- Schedule reminders and chained reviews. Propose calendar changes for confirmation.
- Keep credentials, live configuration and user content in an external data directory.
- Use synthetic protocol examples and ephemeral signing keys for offline tests.

## v0.0.296 - Local setup

- Add a fixed local reply and a separate test-group pairing guide. Exit early for version queries and unknown command-line arguments.

## v0.0.297 - Preflight checks

- Check pairing isolation before installing Rust and stop fresh builds on very small volumes before fetching packages.

## v0.0.298 - Progress updates

- Keep progress on the latest reply and distinguish queued, interrupted and completed work.

## v0.0.299 - Streaming

- Preserve text and complete mentions when editing long replies across message boundaries.

## v0.0.300 - Local verification and dependencies

- Add a worklist recovery check and refresh dependencies. Use HTTP/1.1 for proxies connecting directly to the loopback voice gateway.

## v0.0.370 - Source preview

Preview build 0.0.370-rc2.
