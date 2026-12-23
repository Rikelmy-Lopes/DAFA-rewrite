# UI Design

Interface principles for the egui front end. Every screen in the app crate follows this document. When a screen needs to break a rule, record the reason in a comment on that screen.

## Principles

1. **The browser is part of the window.** Browse, capture and queue without losing context.
2. **One primary action per screen.** Competing click targets are a bug.
3. **Progress is always visible in the Downloads tab.** Queue state is reachable from every screen through the tab bar.
4. **Fast feedback.** Any network action shows a pending state before the result arrives.

## Screens

The UI has exactly three tabs: Downloads, Browser and Settings. The tab bar is persistent and one tab is active at a time. The active tab shows its screen and no other screen's content.

- **Downloads** — the queue, each download's state and the actions available on it: pause, resume, retry, cancel and remove. Cancel keeps the partial `.part` and segment state for resume; remove deletes them but keeps completed files. Remove is destructive and requires confirmation. Each row has a selection checkbox; selecting downloads shows a Delete button left of Add download. Its confirmation lists every selected destination path and offers Remove from list and Delete files. Remove from list keeps completed destination files and deletes temporary data of incomplete downloads; Delete files also deletes destination files in any state. A `Pausing` download disables its pause, resume, cancel and remove actions until it becomes `Paused` or `Completed`.
- **Browser** — navigation controls, URL input and link capture for the download queue.
- **Settings** — user preferences, with save as the only primary action.

Each screen owns one purpose. Tabs are top-level navigation; no screen embeds another screen.

## Download progress

Every download in the Downloads screen shows a progress bar with a percentage.

- For direct-file downloads, the percentage is completed bytes divided by total size, shown as a whole number beside the bar. A completed download shows `100%`; its total size is the destination file size on disk.
- For video downloads, the percentage is completed parts divided by total parts, where parts are the manifest's init and media segments across tracks. The list omits the estimated total size and shows the downloaded byte amount. The confirmation dialog shows the estimated file size.
- A newly queued download shows `0%` until it starts. A resumed download keeps its last progress and percentage while queued. An added download shows `0%` and stays in the `Added` state until started. Pausing, paused, failed and cancelled downloads keep their last progress and percentage. A `Pausing` download shows the `Pausing` label while the active transfer stops. Remove deletes the download and its partial data. Remove is an action, not a displayed state.
- While running, when the server does not report a total size, the bar is indeterminate and the percentage shows `?`.
- The bar updates from coalesced progress events, not every transport chunk.
- Progress is monotonic within a run. Retry resumes from the last checkpoint and keeps the recorded progress.

## Download metrics

Each download in the Downloads screen shows its elapsed time and current download speed beside the progress bar.

- Elapsed time is the time since the download started, excluding time while paused. It stops while the download is paused and resumes from the same value. A newly queued download shows `--` until it starts; a resumed download keeps its elapsed time while queued. An added download shows `--` until it starts. It does not reset on retry, which resumes from the last checkpoint.
- Speed is the current transfer rate, shown with the same size formatter as the downloaded amount, followed by `/s`. It shows `--` while no data is transferred, such as when queued, paused or between chunks.
- Segment activity shows `running/max`, the number of segment tasks downloading now over the download's configured maximum segments. The maximum stays at the configured value when HTTP 429 responses lower the active concurrency limit.
- Values update from the same coalesced progress events as the bar. They are GUI views of core data; build them when the GUI is created, not before.

## Update cadence and formatting

The progress bar, percentage, downloaded amount, total size and speed refresh every one second while a transfer is active or pausing, using the latest coalesced snapshot. Values in one refresh stay consistent. The UI uses the latest coalesced core snapshot and does not redraw from every transport chunk. Paused, failed, cancelled and completed downloads show their final snapshot without a one-second refresh loop. Queued downloads show their last snapshot until they start.

Downloaded amount is the transfer's completed byte count. Segmented downloads preallocate the `.part` to full size; unknown-total single-stream downloads grow as data arrives.

Format sizes and speeds with binary units: `B`, `KB`, `MB`, `GB`, `TB`, `PB`. `1 KB = 1024 B`, `1 MB = 1024 KB`, and so on. Bytes are integers with no decimal; KB and above use one decimal place, trimming a trailing `.0`. Examples: `512 B`, `1.5 KB`, `12 MB`, `1.5 GB/s`. Use the same formatter for total size, downloaded amount and speed; speed appends `/s`.

When the total size is unknown before completion, the bar is indeterminate, the percentage shows `?`, and the total size shows `?`. A completed download uses the destination file size as its total. The downloaded amount still shows its formatted value. Speed shows `--` when no data is transferred.

Rounding is to the nearest displayed precision. If rounding reaches 1024 in a unit, render the value in the next unit.

## Settings

The Settings screen holds user preferences. Its only primary action is save.

- **Log level:** choose `error`, `warn`, `info`, `debug` or `trace`. The choice saves to config and applies to the logger immediately.
- **Show library logs:** an unchecked-by-default checkbox includes dependency logs at the selected level when saved.
- **Theme and browser:** choose the theme and whether the embedded browser is shown.
- **Concurrency and segments:** edit the running-download limit and the segment count. The concurrency limit applies immediately. The segment count applies to new downloads; existing downloads keep the count assigned when they were enqueued.
- **Download speed:** drag the speed range control between `Unlimited` and `100 MB/s`, with fixed steps from `128 KB/s` to `100 MB/s`. The selected value is shown in the control, saves to config and applies to running downloads immediately.

## Embedded browser

- **Any URL loads.** The embedded webview navigates to any URL the user enters. No allowlist blocks navigation.
- **History column.** The History toggle shows the visited pages vertically beside the webview, newest first. Each row shows the visit hour (`HH:MM`), the title and the domain. Selecting an entry navigates to it and closes the column. Core records web URLs only, ignores consecutive repeats, moves revisits to the front and keeps the newest 500 entries in `history.json`. The webview profile under the app-data directory keeps cookies, cache and session navigation across restarts.
- **Find files.** The browser samples the current page and frames for images, links to downloadable files (including installers, archives and disk images) and links to video files while the Browser tab is open. The toolbar button and modal title show the number of results. The modal lets users change image, file and video filters and frame depth. Each result has its own full-width row with the URL in small text above the filename. Video results show `Duration: ` and their elapsed time below the filename, with an empty time when unavailable. Other file types keep two lines. Hover shows the full URL. Depth 1 scans the main page, depth 2 includes direct frames, and higher values include nested frames. Windows scans same-origin and cross-origin frames when the WebView2 runtime exposes them. Linux scans the main page and same-origin frames it can reach. The modal marks results as incomplete when a frame is inaccessible or the scan reaches a work limit.
- **Stream manifests.** With Videos enabled, Find files lists direct HLS and DASH manifest links and manifests from network responses the browser can attribute to the current page. On Windows, network capture also follows cross-origin iframes when WebView2 exposes them. Results update as playback makes requests. Frame depth applies to the page scan; network coverage depends on the webview runtime. If Videos was off when playback began, replay or reload to capture earlier requests. Selecting a manifest opens confirmation for the video.
- **HLS playlist labels.** Find files checks playlists in the background. A master shows its default audio name when known. A media playlist warns that it may omit separate audio. Results labeled **Audio only** or **Subtitles only** identify separate renditions.
- **One link at a time.** Selecting a URL in Find files or starting a download on the page opens the download confirmation dialog.
- **Segments per download.** The confirmation slider starts at the configured segment count. Add and Start apply its value (1–32) only to the current download.
- **Confirmation shows resolved details.** The dialog shows the captured URL with a copy action, the resolved filename split from its extension, the file size when known, and the destination folder. Core uses a `HEAD` request for direct files. Estimated video sizes are prefixed with `~`. When the URL has no filename, the dialog uses the main page's title as the filename stem. Find files results still show URL-derived labels. The folder is read-only and changes only through the folder picker. Add keeps the entry in the `Added` state; Start queues it and lets the scheduler start it when a concurrency slot is free.
- **Video confirmation.** The MP4 extension is fixed. Add and Start wait for a background manifest check. Resolution lists each available height once and defaults to the highest. A single height is read-only; the control is hidden when none is declared. Video dialogs show a duration field, empty when unavailable; other files do not. Retry reopens the dialog if the selected resolution is gone. The Downloads tab shows Finalizing while it writes the MP4.

## Visual language

- **Semantic colours only.** Screens consume named roles from the theme (`accent`, `success`, `warning`, `danger`, `surface`, `text`). No screen defines a colour, and no palette value appears in widget code.
- **Light and dark palettes.** The theme module provides both and follows the system preference by default. Both themes carry the same roles, so a screen never branches on light or dark.
- **One source for design tokens.** The theme module is the only place that defines colours, sizes, spacing, typography, corner radii and borders. Every screen and widget consumes these named tokens; no literal visual value appears anywhere else.
- **Change once, apply everywhere.** Editing a token updates every screen that uses it. No screen keeps a private copy of a colour, size or spacing value.
- **Theme-owned scales.** Spacing, typography, corners and borders come from named theme scales. Widgets do not hardcode visual values.
- **Modern appearance.** The interface looks current: flat surfaces, restrained depth and a clean type hierarchy. No widget falls back to default egui styling.
- **Aligned components.** Widgets align to the theme grid, share consistent edges and gaps, and line up along common rows and columns. No screen ships with misaligned or drifting controls.
- **Consistent icons.** Every icon has a tooltip built from the catalog.

### Palettes

| Role | Light | Dark | Used for |
|------|-------|------|----------|
| `accent` | `#2563EB` | `#60A5FA` | Primary action, focus ring, selection |
| `success` | `#15803D` | `#4ADE80` | Completed downloads, positive status |
| `warning` | `#B45309` | `#FBBF24` | Paused, Pausing, degraded state |
| `danger` | `#B91C1C` | `#F87171` | Failed downloads, destructive actions |
| `surface` | `#FFFFFF` | `#1E1E22` | Panels, rows, inputs |
| `text` | `#111827` | `#F3F4F6` | Primary text |

The window background is `#F5F6F8` in light and `#141416` in dark; muted text is `#6B7280` in light and `#A1A1AA` in dark; borders and dividers are `#D1D5DB` in light and `#3F3F46` in dark. These values live in the theme module only.

Theme selection uses the configured `theme` value (`system`, `light` or `dark`), follows the system preference while set to `system`, and switches live without a restart.

## States

Every screen accounts for loading, empty, error, partial and success. Empty and error states offer a next action; loading never leaves a blank region. Success feedback is transient.

## Interaction

- Row selection and activation are separate actions.
- Destructive actions require confirmation; the confirm button names the action.
- Recoverable errors appear as a transient message plus a log entry. Blocking errors use a modal.

## Accessibility

- Text and controls meet contrast requirements in both themes.
- Every interactive element is reachable and usable without a mouse, with a visible focus state.
- Animated progress respects the OS reduced-motion setting.

## Language and formatting

Language and catalog behavior is documented in [Architecture](architecture.md). Formatting lives in one place. Layout tolerates longer strings: no fixed-width labels around button text, no truncation of action names.
