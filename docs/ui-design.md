# UI Design

Interface principles for the egui front end. Every screen in the app crate follows this document. When a screen needs to break a rule, record the reason in a comment on that screen.

## Principles

1. **The browser is part of the window.** Browse, capture and queue without losing context.
2. **One primary action per screen.** Competing click targets are a bug.
3. **Progress is always visible in the Downloads tab.** Queue state is reachable from every screen through the tab bar.
4. **Fast feedback.** Any network action shows a pending state before the result arrives.

## Screens

The UI has exactly three tabs: Downloads, Browser and Settings. The tab bar is persistent and one tab is active at a time. The active tab shows its screen and no other screen's content.

- **Downloads** — the queue, each download's state, and its available actions. **Add download** accepts an absolute HTTP or HTTPS URL and opens the same confirmation dialog as a browser capture. On a completed row, double-click opens the file; the row menu can also open its folder.
- **Browser** — navigation controls, URL input and link capture for the download queue.
- **Settings** — user preferences, with save as the only primary action.

Each screen owns one purpose. Tabs are top-level navigation; no screen embeds another screen.

Each removable row has a selection checkbox. Selecting rows shows a trash icon for **Delete** left of **Add download**. The batch confirmation lists every selected destination path. Both the row menu and the batch confirmation offer **Remove from list** and **Delete files**; see the [removal policies](architecture.md#download-identity-and-filenames). Both actions require confirmation. A `Pausing` download cannot be paused again, resumed, cancelled, or removed until its active transfer stops.

## Download progress

Every download in the Downloads screen shows a progress bar with a percentage.

- For direct-file downloads with a known, positive total size, the percentage is completed bytes divided by total size, shown as a whole number on the bar.
- For video downloads, the percentage is completed parts divided by total parts, where parts are the manifest's init and media segments across tracks. The list omits the estimated total size and shows the downloaded byte amount. The confirmation dialog shows the estimated file size.
- Newly added or queued downloads with a known, positive total start at `0%`. Resumed downloads display the latest saved progress while queued. A `Pausing` download shows the `Pausing` label while the active transfer stops.
- Without a positive total size or part count, the bar stays empty and shows **Unknown size** alongside the downloaded byte count.
- Progress is monotonic within a run. Retry resumes from the last usable checkpoint and can reset progress if the transfer must restart.

## Download metrics

Each download in the Downloads screen shows its elapsed time and current download speed beside the progress bar.

- Elapsed time records active transfer time and carries over through pause and retry. Queued downloads hide the elapsed-time column value. Added downloads show `00:00` before starting.
- Speed is the current transfer rate, shown with the same size formatter as the downloaded amount, followed by `/s`. The display shows `--` outside `Running` or when the recorded rate is zero.
- Segment activity shows `running/max`, the number of segment tasks downloading now over the download's configured maximum segments. The maximum stays at the configured value when HTTP 429 responses lower the active concurrency limit.

## Update cadence and formatting

While the Downloads tab is open and a transfer is `Running` or `Pausing`, the view model queries the current download snapshots once per second. Queue changes, failures, and completions trigger an immediate refresh.

Downloaded amount is the transfer's completed byte count. Segmented downloads preallocate the `.part` to full size; unknown-total single-stream downloads grow as data arrives.

Sizes and speeds use binary units: `B`, `KB`, `MB`, `GB`, `TB`, `PB`. `1 KB = 1024 B`, `1 MB = 1024 KB`, and so on. Bytes are integers. Larger units show up to two decimal places, with trailing zeros removed. Examples: `512 B`, `1.25 KB`, `12 MB`, `1.5 GB/s`.

Rounding is to the nearest displayed precision. If rounding reaches 1024 in a unit, render the value in the next unit.

## Settings

The Settings screen holds user preferences. **Save** applies the draft. **Cancel** resets the draft to the last saved settings.

- **Log level:** choose `error`, `warn`, `info`, `debug` or `trace`. The choice saves to config and applies to the logger immediately.
- **Show library logs:** an unchecked-by-default checkbox includes dependency logs at the selected level when saved.
- **Theme and browser:** choose the theme and whether the embedded browser is shown.
- **Concurrency and segments:** edit the download limit and the segment count. The [configuration](architecture.md#configuration) defines their ranges and when changes apply.
- **Download speed:** the control offers fixed steps from `128 KB/s` to `100 MB/s`, followed by `Unlimited`. Saving applies the selected limit immediately.

## Embedded browser

- **Address bar.** The address bar accepts HTTP and HTTPS URLs with a host. It prepends `https://` when the scheme is omitted.
- **Startup.** The app opens on Downloads. If the embedded browser is enabled, the webview loads its default page when the user first opens the Browser tab. The webview profile keeps cookies and cache across restarts, but the browser does not restore the previous navigation stack.
- **Linux display.** DAFA uses X11 for the embedded browser, including through XWayland on Wayland desktops. Without an X11 display, the embedded browser is unavailable.
- **History column.** The History toggle shows the visited pages vertically beside the webview, newest first. Each row shows the visit hour (`HH:MM`), the title and the domain. Selecting an entry navigates to it and closes the column. Core records web URLs only, ignores consecutive repeats, moves revisits to the front and keeps the newest 500 entries in `history.json`.
- **Find files.** The browser samples the current page and frames for images, links to downloadable files (including installers, archives and disk images) and links to video files while the Browser tab is open. **Find files** opens a native dialog window and leaves the web page visible. The toolbar button and window title show the number of results. Change image, file and video filters and frame depth in the dialog. Each result has its own full-width row with the URL in small text above the filename. Video results show `Duration: ` and their elapsed time below the filename, with an empty time when unavailable. Other file types keep two lines. Hover shows the full URL. Depth 1 scans the main page, depth 2 includes direct frames, and higher values include nested frames. Windows scans same-origin and cross-origin frames when the WebView2 runtime exposes them. Linux scans the main page and same-origin frames it can reach. The dialog marks results as incomplete when a frame is inaccessible or the scan reaches a work limit.
- **Clear results.** This empties the list and discards captured network results for the current page. New network requests can add results. Reopen the dialog, change a filter or frame depth, or navigate to scan the page again.
- **Stream manifests.** With Videos enabled, Find files lists direct HLS and DASH manifest links and manifests from network responses the browser can attribute to the current page. On Windows, network capture also follows cross-origin iframes when WebView2 exposes them. Results update as playback makes requests. Frame depth applies to the page scan; network coverage depends on the webview runtime. Turning Videos off hides captured results and pauses capture. Turning it back on restores those results for the current page. Replay or reload to capture requests made while Videos was off. Selecting a manifest opens confirmation for the video.
- **File-type icons.** Each Find files row shows an icon for its inferred type: text, document, archive, image, video, audio or unknown file. The tooltip names the type. File types are inferred from URL extensions and known stream roles; an icon does not guarantee the server's actual content.
- **HLS playlist labels.** Find files checks playlists in the background. A master shows its default audio name when known. A media playlist shows **may omit separate audio** in the theme's warning color. Results labeled **Audio only** or **Subtitles only** identify separate renditions.
  Find files lists subtitle tracks declared by inspected HLS masters or found in JSON responses the webview exposes. A track can appear even if playback never requests it. Selecting its row opens confirmation for the subtitle alone.
- **One link at a time.** Selecting a URL in Find files or starting a download on the page opens the download confirmation dialog.
- **Segments per download.** The confirmation slider starts at the configured segment count. Add and Start apply its value (1–32) only to the current download.
- **Confirmation shows resolved details.** The dialog shows the captured URL with a copy action, the resolved filename split from its extension, the file size when known, and the destination folder. Core uses a `HEAD` request for direct files. Estimated video sizes are prefixed with `~`. When the URL has no filename, the dialog uses the main page's title as the filename stem. Find files results still show URL-derived labels. The folder is read-only and changes only through the folder picker. Add keeps the entry in the `Added` state; Start queues it and lets the scheduler start it when a concurrency slot is free.
- **Video confirmation.** The MP4 extension is fixed. Add and Start wait for a background manifest check. Resolution lists each available height once and defaults to the highest. A single height is read-only; the control is hidden when none is declared. Video dialogs show a duration field, empty when unavailable; other files do not. Retry reopens the dialog if the selected resolution is gone. The Downloads tab shows Finalizing while it writes the MP4.
  If the selected HLS variant declares subtitle tracks, the dialog shows a **Subtitles** dropdown that defaults to **None**. When both fields are visible, **Subtitles** sits to the right of **Resolution**. Selecting a track creates a separate `.vtt` download in the video folder. Both files get the same stem, including any collision suffix. Actions on either download affect only that row and its file.

## Visual language

- **Semantic colours only.** Use named roles from the theme (`accent`, `success`, `warning`, `danger`, `surface`, `text`).
- **Light and dark palettes.** The theme module provides both and follows the system preference by default. Both themes carry the same roles, so a screen never branches on light or dark.
- **One source for design tokens.** Define colours, sizes, spacing, typography, corner radii and borders in the theme module. Widgets use named tokens so a change applies everywhere the token is used.
- **Modern appearance.** The interface looks current: flat surfaces, restrained depth and a clean type hierarchy. No widget falls back to default egui styling.
- **Aligned components.** Widgets align to the theme grid, share consistent edges and gaps, and line up along common rows and columns. No screen ships with misaligned or drifting controls.
- **Consistent icons.** Every icon has a tooltip built from the catalog.

Known deviations from theme-owned styling include a locally defined hover tint on download rows and a hardcoded width for the download row menu.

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
- Provide visible focus and keyboard access for all controls. The download row menu currently opens only on right-click.
- Animated progress respects the OS reduced-motion setting.

## Language and formatting

Language and catalog behavior is documented in [Architecture](architecture.md). Formatting lives in one place. Layout tolerates longer strings: no fixed-width labels around button text, no truncation of action names.
