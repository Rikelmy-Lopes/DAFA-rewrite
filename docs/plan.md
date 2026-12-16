# Implementation Plan

Roadmap for building the `dafa-core` crate. The GUI crate (`app`) is out of scope for this plan and is not created.

Rules live in [AGENTS.md](../AGENTS.md). Structure, data locations and feature boundaries live in [architecture.md](architecture.md). Interface behavior lives in [ui-design.md](ui-design.md). This file owns the implementation sequence, work packages and exit criteria.

## Scope

In scope:

- Root workspace manifest, toolchain lints and repository hygiene files.
- `crates/core` (`dafa-core`): headless feature logic, commands, events, use cases, ports and adapters.
- Locale catalog `locales/en.json`.
- Unit tests, all headless, all inside `src` next to the code they cover.
- `docs/status.md` kept truthful after each milestone.

Out of scope:

- `crates/app`, `eframe`/`egui` rendering, view models, `wry` webview, theming.
- Any GUI verification. See [AGENTS.md](../AGENTS.md) rule 13.
- Packaging, installers, release pipelines.

Consequence: during this plan the workspace has one member, `crates/core`. The two-crate target in [architecture.md](architecture.md) still describes the end state; `app` is added by a later plan. Do not add placeholders for it.

## Definition of done for every milestone

1. `cargo fmt --all -- --check` passes.
2. `cargo clippy --all-targets --all-features -- -D warnings` passes.
3. `cargo test` passes.
4. New behaviour has tests in the same file as the code, written Arrange / Act / Assert.
5. No `unwrap`, `expect`, `panic!`, `todo!` or `unimplemented!` outside `#[cfg(test)]`.
6. No path literals. All filesystem locations come from `AppPaths`.
7. No user-visible string literals. New text has a key in `locales/en.json` and a test that it resolves.
8. `docs/status.md` updated in the same change that lands the milestone.

A milestone is not "done" because the code compiles. It is done when its exit criteria are met and the four checks above pass.

## Target layout

```text
dafa-rewrite/
├── Cargo.toml                       # workspace manifest
├── rust-toolchain.toml              # stable, edition 2021
├── clippy.toml                      # test-aware lint exceptions
├── rustfmt.toml                     # formatting baseline
├── locales/
│   └── en.json                      # embedded English catalog
├── crates/
│   └── core/
│       ├── Cargo.toml               # dafa-core
│       └── src/
│           ├── lib.rs
│           ├── paths.rs             # AppPaths
│           ├── clock.rs             # Clock port + SystemClock
│           ├── ids.rs               # DownloadId and ID generation port
│           ├── i18n/
│           │   ├── mod.rs
│           │   └── catalog.rs
│           ├── dispatch/
│           │   ├── mod.rs           # Command trait, CommandId, Dispatcher
│           │   └── event_bus.rs     # Event trait, broadcast publication, coalescing
│           ├── ports/
│           │   ├── mod.rs
│           │   ├── net.rs           # HTTP port
│           │   └── fs.rs            # filesystem port
│           └── features/
│               ├── settings/
│               │   ├── mod.rs       # public API
│               │   ├── model.rs
│               │   ├── commands.rs
│               │   ├── events.rs
│               │   ├── service.rs   # use cases
│               │   ├── ports.rs
│               │   └── config_store.rs
│               ├── downloads/
│               │   ├── mod.rs       # public API
│               │   ├── model/
│               │   │   ├── mod.rs
│               │   │   ├── download.rs
│               │   │   ├── state.rs
│               │   │   ├── segment.rs
│               │   │   ├── queue.rs
│               │   │   ├── filename.rs
│               │   │   └── progress.rs
│               │   ├── commands.rs
│               │   ├── events.rs
│               │   ├── ports.rs
│               │   ├── filename_resolver.rs
│               │   ├── transfer/
│               │   │   ├── mod.rs
│               │   │   ├── engine.rs
│               │   │   ├── single_stream.rs
│               │   │   └── segmented.rs
│               │   ├── bandwidth.rs
│               │   ├── scheduler.rs
│               │   ├── service.rs   # use cases
│               │   ├── state_store.rs
│               │   ├── segment_store.rs
│               │   └── http_adapter.rs
│               └── browser/
│                   ├── mod.rs
│                   ├── model.rs
│                   ├── commands.rs
│                   ├── events.rs
│                   ├── ports.rs
│                   └── service.rs
└── docs/
```

Rules that shape this layout:

- One responsibility per file. Split files rather than nest behaviour.
- Features expose only their public API. `downloads` never imports `settings` internals; `settings` never imports `downloads`.
- Ports are traits owned by the feature that needs them. Adapters implement them. Tests inject fakes.
- No `core`-wide composition root. Each feature exposes a constructor that takes its ports, for example `DownloadsFeature::new(ports)`. The future `app` crate performs the wiring. Tests wire fakes directly.

## Dependencies

`crates/core/Cargo.toml`:

| Crate | Features | Purpose |
|-------|----------|---------|
| `tokio` | `rt-multi-thread`, `macros`, `sync`, `time`, `fs`, `io-util` | Runtime, channels, timer-driven scheduler and bandwidth budget |
| `reqwest` | `rustls-tls`, `stream`, `http2` (no default features) | HTTP adapter; rustls avoids a native TLS dependency on Linux |
| `serde` | `derive` | Models and configuration |
| `serde_json` | - | Config, download state, segment state |
| `thiserror` | - | Typed errors per module boundary |
| `tracing` | - | Logging macros |
| `tracing-subscriber` | `env-filter`, `fmt` | Logger construction |
| `tracing-appender` | - | Daily log files |
| `url` | - | URL parsing and filename derivation |
| `percent-encoding` | - | Percent-decoded filename derivation |
| `uuid` | `v4`, `serde` | Download IDs |
| `time` | `formatting`, `macros`, `local-offset` | Log timestamps and localized date formatting |
| `bytes` | - | Transfer buffers |

Dev dependencies, tests only:

| Crate | Purpose |
|-------|---------|
| `tempfile` | Filesystem adapter tests without touching the user profile |
| `tokio` (`test-util`, `macros`) | `#[tokio::test(start_paused = true)]` for timer-driven behaviour |

Not allowed in `core`: `egui`, `eframe`, `wry`, `tao`, any windowing, any GUI type, any `lazy_static`/`once_cell` global.

## Milestones

Dependencies: M0 -> M1 -> M2 -> M3 -> M4 -> M5 -> M6 -> M7 -> M8 -> M9 -> M10. M4 can start after M1 in parallel with M2/M3 because the domain model is pure Rust; do not parallelize anything that touches the dispatcher.

Effort key: S (about half a day), M (1-2 days), L (3-5 days).

### M0 - Workspace skeleton and paths (S) ✅

Deliverables:

- Root `Cargo.toml`: `[workspace]` with `members = ["crates/core"]`, `resolver = "2"`, shared `[workspace.package]` metadata and `[workspace.dependencies]`.
- `rust-toolchain.toml`, `rustfmt.toml`, `clippy.toml` (allow `unwrap`/`expect` in `cfg(test)` only through lint configuration, not code).
- `crates/core/Cargo.toml` and `src/lib.rs` with `#![deny(missing_docs)]` and crate-level doc comment.
- `src/paths.rs`: `AppPaths` resolving config, logs, download state, segment state and the Downloads directory for Windows and Linux.
- `AppPaths` takes injected environment values (platform, `LOCALAPPDATA`, `XDG_STATE_HOME`, home directory) so tests are headless and deterministic; `AppPaths::system()` is the only reader of process environment.

Tests:

- Windows path resolution from injected variables.
- Linux path resolution with and without `XDG_STATE_HOME`.
- Fallback to `~/.local/state/dafa` when `XDG_STATE_HOME` is unset.
- Every returned path sits under the resolved app-data root.

Exit criteria: workspace builds, `AppPaths` covers all rows of the data-location table in [architecture.md](architecture.md), and no other module contains a path literal.

### M1 - Foundations: clock, IDs, i18n (M) ✅

Deliverables:

- `src/clock.rs`: `Clock` trait returning `OffsetDateTime`; `SystemClock` implementation.
- `src/ids.rs`: `DownloadId` newtype (serde, display, ordering by creation); `IdSource` trait with `UuidIdSource`, so tests get deterministic IDs.
- `src/i18n/catalog.rs`: catalog loaded with `include_str!("../../../locales/en.json")`, lookup by dotted key, `translate("...")` accessor, English fallback, typed error for a missing key.
- `locales/en.json`: initial key namespaces and every key needed by later milestones. Add keys in the same change that uses them.
- Date/time formatting helper driven by the selected locale, not the OS locale.

Initial catalog namespaces:

```text
errors.download.*              invalid transition, transfer, storage, cancelled
errors.config.*                read, write, invalid value, unsupported version
downloads.state.*              added, queued, running, paused, completed, failed, cancelled
downloads.action.*             pause, resume, retry, cancel, remove
settings.*                     field labels, log levels, themes
browser.*                      capture result, unsupported link
```

Tests:

- Every key in `en.json` resolves and returns a non-empty string.
- Missing key returns the typed error and never panics.
- Duplicate dotted keys are rejected by a test that parses the raw catalog.
- `DownloadId` round-trips through serde; generated IDs are unique.
- Formatting uses the requested locale.

Exit criteria: no widget-facing text exists without a catalog key; catalog embedded, no runtime disk read.

### M2 - Command and event layer (M) ✅

Deliverables:

- `src/dispatch/mod.rs`: `Command` trait (`id()`, `execute()`), `CommandId`, typed `CommandError`, `Dispatcher` with a handler registry keyed by `CommandId`.
- Dispatch validates a command, routes it to exactly one handler and publishes returned events. Unknown command ID is a typed error, not a panic.
- `src/dispatch/event_bus.rs`: `Event` trait, `EventBus` over `tokio::sync::broadcast`, lag handling that logs a warning and continues.
- Progress coalescing helper: bounded interval (default 250 ms, injected clock) so `DownloadProgress` does not flood subscribers.
- Runtime ownership stays outside `core`: the future composition root owns one tokio runtime, as [architecture.md](architecture.md) requires. `core` only requires a runtime context to be present.

Tests:

- Command ID is stable and unique per command type.
- Registered command routes to its handler and publishes its events.
- Unknown command ID returns `CommandError::Unknown`, state unchanged.
- Handler error is returned to the caller and publishes no success event.
- Slow subscriber lag does not block the bus.
- Coalescer emits at most one progress event per interval and the last value wins.

Exit criteria: every command in later milestones has an ID and a dispatch test; no command is executed inline outside the dispatcher.

### M3 - Settings feature: config and logging (L) ✅

Deliverables:

- `model.rs`: `Config` with every field from the config schema in [architecture.md](architecture.md), `#[serde(default)]`, default functions, version field, validation.
- `ports.rs`: `ConfigStore` port (load/save), `FileStore` port for atomic writes, `LogLevelSink` port.
- `config_store.rs`: JSON adapter with atomic save (temporary file in the same directory, flush, rename), missing file creation with defaults, malformed file fallback with warning, per-field default for invalid known fields, unknown fields ignored, unsupported version fallback.
- `commands.rs`: `SetLocale`, `SetTheme`, `SetMaxConcurrentDownloads`, `SetMaxDownloadSpeed`, `SetSegmentCount`, `SetWebviewEnabled`, `SetLogLevel`. Each validates its value and exposes `id()`.
- `events.rs`: `SettingsChanged` carrying the new snapshot plus `ConfigWarning` for recoverable problems.
- `service.rs`: use cases applying a change, persisting atomically and publishing events. Invalid values are rejected before any save.
- Logging: `tracing-subscriber` with configurable level, daily rotation and bounded retention; startup and shutdown are explicit; a log write failure must not stop the application.
- `mod.rs`: public API the future `app` can use; `SettingsSnapshot` is a plain data struct, no internals.

Tests:

- Round trip through serde preserves every field.
- Missing file yields defaults and creates the file.
- Malformed JSON yields defaults, logs a warning and raises `ConfigWarning`.
- Invalid known field (for example `segment_count` = 0) falls back to that field's default only.
- Unknown field is ignored; unsupported version falls back to defaults.
- Atomic save writes via temporary file and rename (fake filesystem records the call order).
- Each settings command rejects invalid values without saving.
- Log level change applies to the running subscriber.
- Every settings catalog key resolves.

Exit criteria: config and log locations come from `AppPaths`; no user-visible string is hardcoded; settings events never leak feature internals.

### M4 - Downloads domain model (L) ✅

Deliverables:

- `model/state.rs`: `DownloadState` and the transition table from [architecture.md](architecture.md); every illegal transition returns a typed feature error and changes nothing.
- `model/download.rs`: `Download` with ID, source URL, destination, resolved filename, optional per-download limit, state, progress, segment count, elapsed, current speed, last error, timestamps.
- `model/segment.rs`: `Segment` index, byte range, persisted offset, status; equal-split rule with the 1,048,576-byte minimum and shorter last segment.
- `model/queue.rs`: `Queue` ordering and membership. Oldest add time first; remove is a queue operation, not a state.
- `model/progress.rs`: monotonic progress bounded by total size, elapsed tracking, speed and remaining-time estimates from injected clock samples.
- `model/filename.rs`: header filename extraction (`Content-Disposition`, including `filename*`), URL fallback (last non-empty path segment, percent-decoded, query and fragment excluded), collision suffixing `-1`, `-2`, ... before the extension, suffix after the full name when there is no extension.
- `ports.rs`: `FileProbe` (existence check), `Clock`, `IdSource`, and the transfer ports needed in M6.
- `commands.rs` / `events.rs`: command and event types declared here, executed in M8.

Tests:

- Every allowed transition succeeds; every forbidden transition is rejected with the model unchanged.
- `Added` is never persisted and is dropped on restore.
- `Queued`, `Running` and `Paused` restore as `Paused`; terminal states stay terminal.
- Progress never decreases within a run and never exceeds the total.
- Segment split: exact division, remainder in the last segment, fewer segments when the split is under 1 MiB, single segment for unknown total.
- Filename: `Content-Disposition` plain, encoded `filename*`, URL fallback, percent-decoded, query and fragment stripped, collision suffix sequence, no-extension suffix.
- Queue order is oldest first regardless of insertion position in storage.
- Per-download limit math: effective cap is the minimum of the limit and the global allocation; `max_download_speed = 0` removes the aggregate cap but keeps the per-download limit.

Exit criteria: the model is pure Rust with no I/O; invariant tests fail if a transition is added without a test.

### M5 - Persistence: download state and segment state (M) ✅

Deliverables:

- `state_store.rs`: `downloads.json` adapter. Atomic writes on state change and periodically (injected clock); flush on shutdown. Load before the scheduler starts. Missing or unreadable file starts an empty queue with a warning.
- `segment_store.rs`: one JSON state file per download, named by download ID in the segment state directory; index, range, offset and status per segment. Corrupt file restarts the download; incompatible entry restarts that segment.
- Resume compatibility check: destination file plus segment state must match saved ranges, otherwise restart from the beginning.

Tests (all with `tempfile`):

- State file round trip preserves every documented field.
- Restore mapping covers each state in the persistence table.
- Missing file and corrupt file both yield an empty queue and a warning.
- Atomic save uses a temporary file and rename.
- Segment state round trip; corrupt file triggers full restart; mismatched range restarts that segment only.
- Incompatible resume falls back to a full restart; no reused IDs after restart.

Exit criteria: a restart of the model reproduces exactly the documented post-restore states; no partial file is ever read as valid state.

### M6 - Transfer engine, single stream and segments (L) ✅

Deliverables:

- `ports.rs` additions: `HttpPort` (`HEAD`, ranged `GET`, streaming body chunks, response metadata) and `StoragePort` (create and preallocate at full size, `pwrite` at offset, `fsync`, truncate, delete, probe). Ports return typed adapter errors.
- `filename_resolver.rs`: `HEAD` request, header filename, URL fallback, collision resolution against `FileProbe`.
- `transfer/single_stream.rs`: sequential transfer for chunked or unknown-total responses; no preallocation; resumes from the download state offset.
- `transfer/segmented.rs`: preallocated destination, per-segment range requests, `pwrite` at segment offsets, `fsync` per segment and destination, `416` handling (advance when covered, otherwise fail or restart that segment), cancellation at checkpoints.
- `transfer/engine.rs`: chooses segmented or single-stream mode from server range support and reported total size; emits progress, completion, failure and cancellation through the event bus.
- `http_adapter.rs`: `reqwest` implementation of `HttpPort`. No network access in tests; all tests use fakes.
- Retry policy: bounded attempts, exponential backoff driven by `tokio::time`, retryable classification; cancellation is not a failure.

Tests (fake transport and storage):

- Full single-stream download writes the expected bytes and completes.
- Segmented download writes each segment at its offset and never overlaps.
- Unknown total or no range support falls back to single stream.
- Preallocation sets the final file size before the first write.
- `416` with a covered range advances the segment; `416` with an uncovered range restarts or fails it.
- Cancel keeps the partial destination and segment state; remove deletes both.
- Resume continues from saved offsets without re-downloading completed bytes.
- Retry exhausts its bounded attempts and reports `DownloadFailed`; an unrecoverable status fails immediately.
- Progress events are coalesced and carry progress, elapsed and current speed.
- Storage failure surfaces as a typed adapter error and leaves resumable state.

Exit criteria: transfers are driven only through ports, so the engine runs with fakes and no network or disk.

### M7 - Bandwidth budget and scheduler (L) ✅

Deliverables:

- `bandwidth.rs`: one global budget shared by every running download and segment; per-download share allocated first, then split across that download's segments; token-bucket pacing driven by injected time; recompute on start, stop, pause, resume, per-download limit change and global budget change; idle downloads get no share.
- `scheduler.rs`: in-memory only, not persisted. Respects `max_concurrent_downloads` (running downloads only), queue order, `segment_count`, the global budget and per-download limits. Opens a slot when a download completes, fails, is cancelled, removed or paused. Does not start anything on startup. Resume moves `Paused` to `Queued`; the scheduler starts it when a slot is free or opens.
- Wiring between scheduler and transfer engine through the event bus, without blocking an async worker.

Tests (paused tokio time or fake clock, deterministic):

- Never more than `max_concurrent_downloads` running.
- Oldest queued download starts when a slot opens.
- Aggregate throughput never exceeds the global budget while several downloads run.
- Per-download cap holds across segments; a download below its allocation leaves headroom without raising the aggregate.
- Setting `max_download_speed = 0` removes the aggregate cap and keeps per-download caps.
- Changing a per-download limit recomputes shares without exceeding the budget.
- Paused and queued downloads consume no slot; segments do not consume slots.
- Restart does not auto-start downloads; resume queues and then runs.

Exit criteria: bandwidth and concurrency are asserted with numbers, not approximated; no test relies on wall-clock timing.

### M8 - Commands and use cases for downloads (L) ✅

Deliverables:

- `commands.rs`: `EnqueueDownload`, `PauseDownload`, `ResumeDownload`, `CancelDownload`, `RetryDownload`, `RemoveDownload`, `SetDownloadBandwidthLimit`. Each exposes a stable `id()`, validates input and returns typed errors.
- `service.rs`: use cases that load the model, enforce invariants, call ports and persist. State updates happen before errors are returned.
- Queries for reads: download list, single download, queue order. Plain data results, no internals.
- `mod.rs`: feature public API exposing commands, queries and events only, plus the constructor that accepts ports.
- Registration with the dispatcher.

Tests:

- Each command dispatches to its use case and emits the documented events.
- Enqueue resolves the filename, assigns an ID, moves `Added` to `Queued` and persists.
- Pause on a running download stops workers at a checkpoint and keeps state for resume.
- Resume on `Paused` moves to `Queued` and starts when a slot is free.
- Cancel is terminal and keeps partial data; retry on `Failed` queues again; remove deletes partial data and segment state.
- Invalid commands (unknown ID, wrong state) return typed errors with no state change.
- Commands never block the caller for the whole transfer; the returned handle resolves when the command is accepted.
- A headless end-to-end run with fakes covers enqueue, run, pause, resume, complete and remove.

Exit criteria: every user intent in the command table has a command, an ID and a test; the UI would only need to call commands and read queries.

### M9 - Browser feature, headless part (M) ✅

Deliverables:

- `model.rs`: captured link value (URL, capture time, title if provided by the webview).
- `ports.rs`: `BrowserBridge` port for messages from the webview, defined in `core`, implemented later by `app`.
- `commands.rs`: `CaptureLink`, validating scheme (`http`, `https`) and URL shape; rejected links yield a typed error and a catalog-backed message key.
- `events.rs`: `LinkCaptured`, `LinkRejected`.
- `service.rs`: a captured link becomes a download request through the downloads feature's public command. No long-lived browser entity.
- `mod.rs`: public API for the future webview adapter. No `wry`, no windowing.

Tests:

- Valid link emits `LinkCaptured` and enqueues exactly one download.
- Unsupported scheme and malformed URL are rejected with typed errors and no enqueue.
- Capture does not depend on a display or a real webview.
- `core` has no `wry` or `egui` dependency (asserted by a test that reads the manifest or by a build-time guard documented in the milestone change).

Exit criteria: the future `app` crate can push messages into this port and reuse the existing commands.

### M10 - Hardening and documentation (M) ✅

Deliverables:

- Fill gaps found by a self-review against [AGENTS.md](../AGENTS.md) hard rules 1-13 and the core isolation rules.
- Add missing invariant tests, especially transition, progress, resume and budget calculations.
- Update [status.md](status.md) to reflect exactly what exists.
- Update [architecture.md](architecture.md) only if the real layout drifted from the documented structure; keep [AGENTS.md](../AGENTS.md) as the single owner of rules.
- Optional CI workflow: Windows and Linux matrix running the three checks. Do not add it if the repository has no remote.

Exit criteria: full `cargo fmt`, `cargo clippy -D warnings` and `cargo test` run clean on Windows; Linux verified at least once in CI or in WSL. No open `todo!` outside tests.

## Work package checklist

| # | Work package | Milestone | Depends on | Effort |
|---|--------------|-----------|------------|--------|
| 1 | Workspace manifest, lints, `AppPaths` | M0 | - | S |
| 2 | Clock, IDs, i18n catalog | M1 | 1 | M |
| 3 | Command trait, dispatcher, event bus, coalescing | M2 | 2 | M |
| 4 | Config model, ports, atomic store | M3 | 2, 3 | L |
| 5 | Logger with rotation and retention | M3 | 4 | M |
| 6 | Download state machine | M4 | 2 | M |
| 7 | Download, segment, queue, progress models | M4 | 6 | L |
| 8 | Filename resolution and collisions | M4 | 2 | M |
| 9 | `downloads.json` persistence and restore | M5 | 7 | M |
| 10 | Segment state persistence and compatibility | M5 | 9 | M |
| 11 | HTTP and storage ports with fakes | M6 | 8 | M |
| 12 | Single-stream and segmented transfer | M6 | 11 | L |
| 13 | Bandwidth budget | M7 | 12 | L |
| 14 | Scheduler | M7 | 13 | M |
| 15 | Download commands and use cases | M8 | 10, 12, 14 | L |
| 16 | Browser capture feature | M9 | 15 | M |
| 17 | Documentation and hardening | M10 | all | M |

## Open decisions

Resolve before the milestone that needs them. Record the choice in the owning document, not here.

1. **ID strategy (M1).** `Uuid` v4 behind `IdSource` is the default. A monotonically increasing persisted counter is an alternative; it requires its own state file and migration story. Default: `Uuid` v4.
2. **Progress coalescing interval (M2).** Default 250 ms. It may become a config field later. If it does, it gets a config row, a default function, a round-trip test and a line in [architecture.md](architecture.md).
3. **Retry policy (M6).** Proposed default: 3 attempts, exponential backoff starting at 1 second, capped at 30 seconds, retry transport failures, interrupted bodies and `5xx`. A per-download retry count is not a config field unless requested.
4. **Duplicate captures (M9).** Proposed: no dedupe. Capturing the same URL twice enqueues two downloads, and filename collision suffixing keeps them apart. Add dedupe only on request.
5. **`Content-Length` conflict (M6).** When `HEAD` reports a total but ranged `GET` disagrees, treat the transfer as unsegmented and restart from zero with a warning. Alternative: fail the download.
6. **Segment count change while running (M7).** Proposed: a change applies to the next download; running downloads keep their current segmentation.

## Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| Filesystem divergence between preallocation, `pwrite` and `fsync` on Windows | Corrupt or short files | Storage port abstracts the operations; adapter tests on both targets; verify size after transfer before completion |
| Bandwidth pacing flakiness in tests | Non-deterministic failures | Injected clock and paused tokio time; assert bounds, never exact wall-clock timings |
| `Content-Disposition` parser gaps | Wrong filenames | Test plain, quoted, encoded `filename*`, absent header and malformed header |
| Restore semantics drift from documentation | Wrong user state after restart | A test per row of the persistence table, plus the resume compatibility check |
| Scope creep into `app` | Rule violation, wasted work | This plan excludes `app`; the `core` crate must build and test without it |
| Unbounded log growth | Disk pressure | Daily rotation plus bounded retention with a tested deletion rule |

## First action

Start M0: create the workspace manifest and `AppPaths`, then keep the three checks green before opening M1.
