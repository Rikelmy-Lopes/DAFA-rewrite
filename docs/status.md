# Status

Last updated: 2026-12-14

## Summary

The headless `dafa-core` crate exists and passes all checks on Windows. Milestones M0-M10 in [plan.md](plan.md) are complete. The workspace has one member, `crates/core`; `crates/app` and the GUI are out of scope for this plan and are not created.

## Implemented

| Area | Location | Status |
|---|---|---|
| Workspace manifest, toolchain, lint and format config | `Cargo.toml`, `rust-toolchain.toml`, `clippy.toml`, `rustfmt.toml` | Done |
| `AppPaths` for Windows and Linux | `crates/core/src/paths.rs` | Done |
| `Clock` and `SystemClock`, `DownloadId`, `IdSource`, `UuidIdSource` | `crates/core/src/clock.rs`, `ids.rs` | Done |
| Embedded i18n catalog and locale-driven datetime formatting | `crates/core/src/i18n/`, `locales/en.json` | Done |
| Command trait, `CommandId`, `Dispatcher`, typed `CommandError` | `crates/core/src/dispatch/` | Done |
| Broadcast `EventBus`, lag handling, `ProgressCoalescer` | `crates/core/src/dispatch/event_bus.rs` | Done |
| Settings model, commands, events, JSON config store with atomic save, logging with rotation and retention | `crates/core/src/features/settings/` | Done |
| Downloads domain model: state machine, download, queue, progress, segments, filename rules | `crates/core/src/features/downloads/model/` | Done |
| Download state and segment state persistence, restore mapping, resume compatibility | `state_store.rs`, `segment_store.rs` | Done |
| Transfer engine: single stream, segmented ranges, retries, `416` handling, HTTP and storage ports with adapters | `transfer/`, `ports/`, `http_adapter.rs` | Done |
| Bandwidth budget and token bucket, scheduler | `bandwidth.rs`, `scheduler.rs` | Done |
| Download commands, service use cases, queries, handler registration | `commands.rs`, `service.rs` | Done |
| Headless browser capture: model, bridge port, commands, events, service | `crates/core/src/features/browser/` | Done |

## Not implemented

| Capability | Where described | Status |
|---|---|---|
| `crates/app`, `eframe`/`egui` rendering, view models | [architecture.md](architecture.md), [ui-design.md](ui-design.md) | Not present; excluded from this plan |
| Embedded webview host (`wry` adapter) | [architecture.md](architecture.md) | Not present; `core` only defines the `BrowserBridge` port |
| Theming | [ui-design.md](ui-design.md) | Not present; config fields exist in `core` |
| CI workflow | [plan.md](plan.md) | Not added; repository has no remote |
| Linux build and test run | [AGENTS.md](../AGENTS.md) | Not verified; checks ran on Windows only |

## Verification

Last run on 2026-12-14, Windows, Rust 1.100.1:

- `cargo fmt --all -- --check`: passed.
- `cargo clippy --all-targets --all-features -- -D warnings`: passed.
- `cargo test`: 151 passed, 0 failed; all tests are unit tests under `#[cfg(test)]`, headless, with in-memory fakes or `tempfile`.

## Documentation notes

- [README.md](../README.md) status line points here for the current state.
