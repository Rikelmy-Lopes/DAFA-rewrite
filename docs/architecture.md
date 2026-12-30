# Architecture

Structure, boundaries and data locations. Mandatory rules are in [AGENTS.md](../AGENTS.md); interface behavior is in [UI Design](ui-design.md). This file owns structure and data.

## Goals

- Download manager with an embedded browser: browse, capture and queue without leaving the app.
- Feature logic free of egui, `wry`, the filesystem and the network.
- Every user action expressed as a command with a stable ID; results published as events.
- Configuration and logs discoverable by the user.

## Principles

- **Feature-first:** a feature owns its model, commands, events and adapters. Features do not import each other's internals; shared behavior goes in a shared module.
- **Command Pattern:** a UI intent becomes a `Command` value. A dispatcher executes it through a feature use case and publishes events. The UI polls results; it does not run work inline.
- **Single responsibility:** a module, file or type has one reason to change. Extract a helper rather than nest behavior.
- **Headless core:** `core` builds and tests on a machine with no display.

## Crate split

The workspace contains exactly two crates, and no others: `crates/core` (`dafa-core`) and `crates/app` (`dafa-app`). Each crate has its own `Cargo.toml`; the root `Cargo.toml` is the workspace manifest.

| Crate | Owns | Constraint |
|-------|-----|------------|
| `core` | Headless feature logic: models, commands, events, use cases, adapters and feature modules | No egui, `wry` or GUI types. |
| `app` | eframe/egui rendering, view models, the wry webview and the composition root | Depends on `core`'s public API only. |

Feature folders live inside `core` under `src/features/`. `app` contains no feature folders and no feature logic.

Inside `app`, `ui` holds screens and widgets, `viewmodel` holds screen state and command methods, and `webview` holds the embedded browser adapter.

## Project structure

```text
dafa/
├── crates/
│   ├── core/
│   │   └── src/
│   │       └── features/
│   │           ├── browser/
│   │           ├── downloads/
│   │           ├── file_finder/
│   │           ├── settings/
│   │           └── video_downloads/
│   └── app/
│       └── src/
├── locales/
├── docs/
└── Cargo.toml
```

Add a folder under `crates/core/src/features/` for a new concern. A feature owns its model, commands, events and adapters. A new feature gets its own folder inside `core` and is wired by the composition root.

## Execution flow

1. A widget raises an intent. The view model creates a `Command` value; the widget contains no business rules.
2. The dispatcher validates the command and dispatches it to the feature that owns it.
3. The feature use case loads or updates its model, enforces invariants and calls the interfaces it needs.
4. The feature's adapters perform network, filesystem, config, logging or i18n work.
5. The feature publishes committed command results through the dispatcher. Workers publish independent notifications directly to the event bus.
6. The view model applies events and repaints. During normal operation, the UI thread polls results without waiting for network or disk I/O.

Reads use queries; writes use commands. The webview is a GUI adapter: it reports links and messages to the composition root, and the app enqueues captures through a feature use case. `core` never sees `wry`.

## Commands, events and async

Use commands for user intents and writes. Use events to report results and state changes. Use queries for reads. Do not wrap every operation in a command or event: an internal flow with no user intent and no external reaction can call the use case directly.

Command execution runs on a tokio task. The dispatcher validates the command, calls the owning feature use case and publishes the emitted events to the GUI. The view model applies events and repaints; it never blocks on command completion. Event delivery uses tokio channels or messages, and event handlers must not block an async worker. Blocking work uses `spawn_blocking`.

## Core model

| Concept | Responsibility |
|---------|----------------|
| `Download` | Unique ID, source URL, destination, resolved filename, optional per-download bandwidth limit, state, progress, active elapsed time, current speed and last error |
| `DownloadState` | `Added`, `Queued`, `Running`, `Pausing`, `Paused`, `Completed`, `Failed`, `Cancelled` |
| `Segment` | Index, byte range and progress for a segmented transfer, used only when the server supports ranges and reports the total file size |
| `Queue` | Ordering, concurrency limits and membership operations |

The queue owns ordering and concurrency. A download owns its state and progress. Adding a download keeps it in `Added` until the user starts it. Starting a new download moves it to `Queued`; acquiring a slot moves it to `Running`. Resuming a `Paused` download also moves it to `Queued`; the scheduler starts it when a slot is free or opens. `Queued` means it waits for a concurrency slot. A link captured from the webview becomes a download request; it is not a separate long-lived feature entity.

Pausing a `Queued` download moves it directly to `Paused`. Pausing a `Running` download moves it to `Pausing` and requests cooperative cancellation; it becomes `Paused` when the active transfer stops. A transfer that completes while `Pausing` becomes `Completed`. Resume, cancel and remove are rejected while `Pausing`; they become available again once the download is `Paused`. Each transfer run has a unique identity. Progress, final results and cleanup from a previous run are ignored, so a stale task cannot change the current state, cancel token or bandwidth registration.

```text
Added -> Queued -> Running -> Completed
Added -> Cancelled
Added -> Queued (user start)
Queued -> Paused (user pause)
Running -> Pausing (user pause)
Pausing -> Paused (active transfer stopped) or Completed
Pausing -> Paused (transfer error)
Paused -> Queued (resume)
Queued -> Running (slot available)
Running/Paused -> Failed
Failed -> Queued (user retry) or Cancelled
Added/Queued/Running/Paused/Failed -> Cancelled
```

See [Download state persistence](#download-state) for startup behavior.

`Completed` and `Cancelled` are terminal. Removal is a queue operation, not a state. Progress is monotonic within a run and bounded by the total size.

Feature events include `DownloadQueued`, `DownloadStarted`, `DownloadProgress`, `DownloadPaused`, `DownloadResumed`, `DownloadCompleted`, `DownloadFailed`, `DownloadCancelled` and `QueueChanged`. `DownloadProgress` carries progress, elapsed time and current speed. These values are coalesced before they reach the UI; the UI does not need every transport chunk.

## Download requirements

Downloads must support the following transfer modes and bandwidth control:

- **Single stream.** A download can complete over one HTTP connection. Segmentation is optional; a download does not need parts to finish.
- **Segments (parts).** A download can be split into segments. Each segment owns an index, byte range and progress. A download owns its segments and segment metadata. Segments run concurrently within the download. The storage adapter creates the `.part` file at full size before transfer and writes each segment at its byte offset. There are no per-segment files. Range requests, resume offsets and cancellation apply per segment. Segmentation requires a known size and either advertised range support or saved segments with a strong ETag. The download state persists the range-support flag and any strong ETag scoped to the final response URL. Range requests verify the returned range and use `If-Match` when a strong ETag is known. Without an ETag, a server that supports ranges can still resume, but DAFA cannot detect a same-size replacement.
- **Global bandwidth.** One global limit is shared by every running download that has no individual limit. Those downloads draw from a single token bucket, so their combined rate never exceeds `max_download_speed`. A download with its own limit uses a separate bucket and keeps that limit. More segments or more concurrent downloads do not raise total speed; every chunk is paced before it is written.

The global bandwidth budget is separate from [queue concurrency](#queue-scheduler).

### Per-download bandwidth

- The global `max_download_speed` is a combined cap for all running downloads and segments that have no individual limit. `0` means no cap.
- Each download can have an optional per-download bandwidth limit in bytes per second. A download without one uses the global limit.
- A per-download limit caps that download's aggregate rate across all its segments and replaces the global limit for that download.
- When `max_download_speed` is `0`, downloads without an individual limit are not paced. A download still obeys its per-download limit when set.
- Changing the global limit applies to running transfers at once, without a restart, pause or resume. A running transfer wakes on the change and refills at the new rate. Changing a per-download limit applies the same way to that download.
- Idle downloads consume no bandwidth; their per-download limit does not apply while idle.

### Download identity and filenames

- Every download has a unique ID. Core generates it, persists it in `downloads.json`, and it stays stable across restarts. IDs are never reused.
- The ID identifies the download in state, events, logs and segment state.
- Before transfer, resolve the destination filename.
- First send a `HEAD` request for the source URL. Use the filename from the response headers, normally `Content-Disposition`.
- If the headers provide no filename, derive it from the URL: last non-empty path segment, percent-decoded, excluding query and fragment.
- If the resolved filename exists in the destination directory, append `-1`, `-2`, ... before the final extension until the name is free. If the name has no extension, append the suffix after the full name.
- The app never overwrites an existing file. The first free suffix wins.
- The app resolves both the final filename and its `.part` path before queueing. Either name being present forces a suffix.
- A download that is not `Completed` writes to `<resolved filename>.part`. The final name appears only after a successful no-replace rename.
- Completion syncs the file, renames `.part` to the final name and only then marks the download `Completed`. A failed rename keeps the `.part` and marks the download `Failed`.
- The desktop app uses the same removal policies for individual rows and batches. **Remove from list** deletes temporary data and keeps destination files. **Delete files** also deletes destination files. The separate core `RemoveDownload` command deletes the destination for a completed download or the `.part` for an incomplete download.

### Direct-file segment implementation

- The storage adapter sets the `.part` file to its full length before transfer using `set_len`.
- Segment size is an equal split of the total across `segment_count`, with the last segment shorter. `segment_count` is a target, not a guarantee. Use fewer segments when `total / segment_count` is below the `1 MiB` (1,048,576-byte) minimum.
- Segments are owned by their download. A running download may use up to `segment_count` segments. There is no separate global segment-worker limit; total segments can exceed `max_concurrent_downloads`.
- The storage adapter writes at segment offsets and syncs segment data before marking the segment complete. It also syncs the `.part` before publishing the destination.
- If the server ignores a segment range and returns `200`, the segmented transfer treats it as `412`. A failed ETag precondition also returns `412`. These failures do not trigger an automatic single-stream restart.
- On `416`, an incomplete segment with a nonzero checkpoint restarts at its range start. A segment already at its full length is complete. A `416` at offset zero fails the segment.
- Chunked or unknown-total responses use a single sequential stream on the `.part`. They are not segmented and do not preallocate the `.part`.
- An interrupted response body can be retried from a usable checkpoint. Segments resume at their saved offsets. A single stream resumes at the `.part` length when the saved offset is usable; if it receives a full `200` response, it clears the partial file and writes from byte zero.
- Cancel stops workers at checkpoints and keeps the `.part` and segment state. A cancelled download cannot be resumed.

### Video downloads

`video_downloads` handles on-demand HLS with unencrypted fragmented MP4 or MPEG-TS, including MPEG-TS encrypted with HLS AES-128. Single-period static DASH uses SegmentTemplate or SegmentList with unencrypted fragmented MP4. The feature supports separate audio, byte ranges for clear media and relative URLs resolved after redirects. Live streams and unsupported codecs, encryption methods or layouts fail explicitly.

On Windows, File Finder can attach the browser's HTTP(S) origin to an observed manifest. Preview and transfer send it in `Origin` and `Referer` on manifest requests. Transfer also sends it on initialization, media and HLS key requests. Pasted URLs have no browser origin. Key bytes stay in memory for the transfer and are never written to staging.

One video takes one slot in the existing download scheduler. Its initialization, audio and video requests share the job's segment limit and use the same bandwidth governor as direct files. After transfer, an in-process muxer writes and syncs the MP4 at the destination's `.part` path before the queue publishes the final name. Manifest options carry a duration derived from complete media segments or the DASH presentation duration when available.

Standalone subtitle downloads use the same scheduler and transfer staging. They write WebVTT from a direct response or from an on-demand playlist of clear WebVTT segments. Each subtitle job persists its own URL, source mode, and browser origin.

## Feature boundaries

Each feature owns its models, commands, events, use cases and adapters. It exposes only its public API: commands, queries and events. The composition root builds and wires the feature's adapters and passes them to the use cases. Each feature defines the traits (ports) it needs from its adapters. Use cases depend on those traits, never on concrete adapters, so unit tests can inject in-memory fakes and run headless.

A feature may not import another feature's internals. Shared behavior goes in a shared module, or is duplicated when duplication is clearer. Add a new transport or storage backend inside the feature that needs it. Change a feature's model only when its concept, invariant or public API changes.

## Clean architecture rules for core

Apply the dependency rule; do not impose a fixed folder layout. Keep feature-first organization.

- Dependencies point inward. Entities and use cases depend only on inner abstractions and ports. `app`, frameworks, OS, network, UI and webview details depend on core. `core` never depends on `app`.
- Inner ring: entities hold enterprise/business rules; use cases hold application-specific rules and orchestrate entities. Entities do not depend on use cases or adapters. Use cases depend on entities and ports.
- Ports owned by core: define traits/ports at the use-case boundary for filesystem, network, config, clock, randomness, i18n, logging and webview messages. Use cases depend on those traits, never on concrete adapters.
- Adapters implement ports. Adapters sit outside use cases and may depend on concrete technology details. The composition root wires ports to adapters; it is the place that knows concrete adapter implementations.
- No layer skipping: `app` uses only `core` public API. For business operations it must not call concrete adapters or bypass commands/use cases. Features do not import another feature's internals.
- Boundary data: pass simple, stable data across boundaries. Do not expose framework, UI, webview, IO or service-locator types through core APIs.
- Isolate volatile details: egui, `wry`, filesystem, network, clock, randomness and locale live in adapters/ports. Core logic does not call them directly.
- Inject dependencies through the composition root. No global mutable state, service locators or hidden lookups.
- One reason to change: entities hold stable business rules, use cases hold workflow rules, adapters hold technology details. Extract helpers or split responsibilities when a member needs "and".
- Organize by feature and use case, not by technical layer folders. Enforce the dependency rule inside each feature.
- These rules govern dependency direction and separation of concerns; they are not a testing technique.

## Configuration

`AppPaths` resolves the per-user locations. Code contains no path literals.

| Data | Windows | Linux |
|------|---------|-------|
| Config | `%LOCALAPPDATA%\DAFA\config.json` | `$XDG_STATE_HOME/dafa/config.json` (default `~/.local/state/dafa/config.json`) |
| Logs | `%LOCALAPPDATA%\DAFA\logs\` | `$XDG_STATE_HOME/dafa/logs/` (default `~/.local/state/dafa/logs/`) |
| Download state | `%LOCALAPPDATA%\DAFA\downloads.json` | `$XDG_STATE_HOME/dafa/downloads.json` (default `~/.local/state/dafa/downloads.json`) |
| Segment state | `%LOCALAPPDATA%\DAFA\segments\` | `$XDG_STATE_HOME/dafa/segments/` |
| Video staging per download | `%LOCALAPPDATA%\DAFA\video-segments\<download-id>\` | `$XDG_STATE_HOME/dafa/video-segments/<download-id>/` |
| Browser history | `%LOCALAPPDATA%\DAFA\history.json` | `$XDG_STATE_HOME/dafa/history.json` |
| Browser profile | `%LOCALAPPDATA%\DAFA\webview\` | `$XDG_STATE_HOME/dafa/webview/` |
| Downloads | `%USERPROFILE%\Downloads` | `~/Downloads` |

Config fields:

| Field | Type | Default | Purpose |
|-------|------|---------|---------|
| `locale` | string | `en` | Stored interface language preference; see [i18n](#i18n) |
| `theme` | `system` \| `light` \| `dark` | `system` | Colour theme |
| `max_concurrent_downloads` | integer `1–32` | `2` | [Queue concurrency limit](#queue-scheduler) |
| `max_download_speed` | non-negative integer | `0` | Shared bandwidth cap in bytes per second for downloads without an individual limit; `0` means unlimited |
| `segment_count` | integer `1–32` | `4` | Target segments per new download when segmentation is available |
| `webview_enabled` | boolean | `true` | Embedded browser visibility |
| `log_level` | `error` \| `warn` \| `info` \| `debug` \| `trace` | `info` | Minimum log level, configurable in Settings |
| `file_finder` | Object with booleans `images`, `files` and `videos` and positive integer `depth` | `{"images":true,"files":true,"videos":true,"depth":2}` | File filters and frame depth, configurable in Find files |
| `show_library_logs` | boolean | `false` | Include dependency logs at the configured level |

The config adapter owns defaults and validation. A missing file is created with defaults. A malformed file falls back to defaults, logs a warning and informs the user. An invalid known field falls back to that field's default; unknown fields are ignored. Saves are atomic: write a temporary file in the same directory, flush it, then rename it into place. The logging settings, global download speed limit and concurrency limit apply changes made in Settings immediately. The segment count applies to downloads enqueued after the save; existing downloads keep the count assigned when they were enqueued.

## Persistence

Downloads survive restarts through JSON state files, written atomically (temporary file, flush, rename).

### Download state

`downloads.json` stores the queue and every download: id, source URL, destination, resolved filename, optional per-download bandwidth limit, state, progress, elapsed time, segment count, range-support flag, error, retry action and timestamps. For videos, it also stores the manifest format, selected resolution, and browser origin, when known. It is written on state changes and periodically, and flushed on shutdown. The app loads it before the scheduler starts.

- `Added` is saved before the add command succeeds and restores as `Added`. The download waits for the user to start it.
- `Queued` restores as `Paused`; the scheduler does not start it.
- `Running` and `Pausing` restore as `Paused`; they resume from the saved offset after the user resumes them.
- `Paused` restores as `Paused`; it resumes from its saved offset after the user resumes it.
- `Completed` stays completed.
- `Failed` stays failed for a user retry.
- `Cancelled` stays cancelled.

A missing `downloads.json` starts an empty queue with a warning. The same applies if the file cannot be decoded as the expected schema, including when a record lacks a required field. Older records receive no migration defaults. After decoding, the loader logs and skips individual records with an invalid source URL or timestamp and restores the remaining records. A filesystem read error aborts startup.

### Segment state

A segmented download writes one JSON state file per download, named by download ID. The file holds each segment's index, byte range, persisted offset and status. One writer flushes dirty checkpoints every two seconds by default and attempts a final flush when the transfer stops.

The storage validates saved ranges against the `.part` file before resuming. Missing or corrupt segment state cannot recover segment offsets. Single-stream downloads do not use segment files. With a known total and range support or a strong ETag, the resume offset comes from the `.part` file length if it is below the total size.

The video staging adapter saves the selected track layout and syncs each resource before publishing its checkpoint. Pause, cancellation and retry keep this staging. A retry reuses complete resources only when the selected layout still matches. Publishing the MP4 or removing the queue entry clears staging.

## Logging

Release builds create the logs directory if needed and write daily log files there. If directory creation fails, they log to the terminal. Debug builds always log to the terminal. The desktop app rotates release logs daily but does not run automatic retention.

The configured logging settings start the logger and apply immediately when changed in Settings. A reload layer updates the running subscriber; the logger is never reinitialized and no second subscriber is installed. The same filter applies to the release file and the debug terminal.

By default, the filter accepts only the `dafa` and `dafa_core` target namespaces at the configured level. When `show_library_logs` is enabled, all targets are accepted at that level.

Entries include timestamp, level, module target, file and line, action context and a message. Errors include their full source chain, the download ID where one exists, the destination path for filesystem failures, and the redacted endpoint for network failures. Record download queue, start, progress checkpoints, pause, resume, completion, failure and cancellation, plus config and webview lifecycle problems.

Never log secrets, credentials or a full URL with a query string. Log a redacted URL or the download ID instead. Log messages are for developers and are not translated.

## i18n

- English is the only shipped language and the fixed fallback. The catalog is `locales/en.json`, embedded at build time; no catalog is read from disk at runtime.
- The app loads the embedded English catalog regardless of the `locale` setting. Adding a language requires wiring its catalog into the app.
- Core uses a fixed English date and time format. The browser history uses a separate `HH:MM` display.
- All user-visible text comes from the catalog. See [AGENTS.md](../AGENTS.md) rule 8.

## Concurrency and lifecycle

The egui thread owns UI state. The webview owns its platform UI-thread lifecycle and communicates only by messages. During normal operation, download and filesystem work runs on background Tokio tasks; results cross back through channels or messages. Only the UI thread touches egui state.

Transfers follow the [download limits](#download-requirements) and [scheduler rules](#queue-scheduler). At shutdown, the app's exit callback prevents new transfers from starting, requests cancellation of active transfers, and waits for the workers. It then flushes the queue synchronously before returning.

There is no global mutable state. The composition root owns the object graph and injects it.

## Queue scheduler

A scheduler owns queue order and the running-download limit. It exists only while the process runs; it is not persisted. When a slot opens because a download completed, was cancelled, failed, was removed or reached `Paused` from `Pausing`, the scheduler starts the next download in queue order. It does not start downloads after a restart. Queue order is oldest add time first. The scheduler respects `max_concurrent_downloads`, the global bandwidth budget, per-download `segment_count` and each download's optional per-download bandwidth limit. `max_concurrent_downloads` counts `Running` and `Pausing` downloads; a `Pausing` download holds its slot until its active transfer stops. `Paused` and `Queued` consume no slot, and segments consume none. Resuming a `Paused` download moves it to `Queued`; the scheduler starts it when a slot is free or opens.

## Async runtime

The program uses [Tokio](https://tokio.rs) as its async runtime. All asynchronous application tasks run on Tokio, including command dispatch, use-case execution, event delivery, downloads, segment transfers, network requests, filesystem I/O and queue scheduling. During the frame loop, egui polls completed results and repaints. See [Concurrency and lifecycle](#concurrency-and-lifecycle) for shutdown.

Use one runtime per process, created and owned by the composition root. Run application tasks on that runtime. Offload blocking work, such as synchronous file writes, with `spawn_blocking` instead of blocking an async worker. Share state with tokio channels and synchronization primitives; do not add global mutable state. Do not run application tasks on a second async runtime.

## Errors

Errors are typed at module boundaries. The concrete ban on panics and unwraps outside tests is in [AGENTS.md](../AGENTS.md) rule 6. This section defines the categories:

| Category | Examples | Handling |
|----------|----------|----------|
| Feature | Invalid transition, invalid progress, invalid queue operation | Reject the command; no partial state change |
| Use case | Queue limit, unsupported transfer, retry exhausted | Return a typed use-case error; update state first |
| Adapter | Transport failure, filesystem failure, config read/write failure | Adapt to a typed error; preserve retry where safe |

Cancellation is not a failure. The feature maps adapter errors to user-facing categories; the mapping policy is here, and the presentation is in [UI Design](ui-design.md). Error logs include the download ID and actionable context, never secrets or full query strings.

## Extensibility

- **New protocol or transport:** add it inside the feature that owns downloads. Add a concept or variant only when the protocol introduces a new one.
- **New storage backend:** add it inside the feature that needs it.
- **New screen:** add a GUI screen, view model and commands. Add a feature use case only when a new rule or workflow needs it.
- **New language:** see [i18n](#i18n).
- **New platform:** add an adapter inside the feature. The UI crate should not change.
- **New feature:** add a folder under `crates/core/src/features/`, implement it and wire it in the composition root.

Feature logic stays inside its folder inside `core`. UI changes stay in `app` unless they expose a new command.

## Related documents

- Rules: [AGENTS.md](../AGENTS.md)
- Interface behavior: [UI Design](ui-design.md)
- Implementation status: [status.md](status.md)
