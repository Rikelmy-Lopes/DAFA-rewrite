# DAFA

**Download Anything From Anywhere.**

Desktop download manager with a built-in browser. Find downloads in the webview or paste a URL into the download queue.

Written in Rust with [eframe](https://github.com/emilk/egui) / [egui](https://github.com/emilk/egui) for the UI and wry for the embedded webview.

## Features

- Embedded browser (webview) to find and capture downloads.
- Download queue with pause, resume, retry, cancel and remove.
- Segmented (multi-connection) transfers with resume support.
- On-demand HLS and DASH video downloads.
- Command Pattern action layer.
- JSON configuration and rotating log files.

## Status

The workspace includes the headless download engine and the desktop app. See [docs/status.md](docs/status.md) for implementation and verification status.

## Requirements

- Stable Rust 1.96 or later.
- Embedded browser: WebView2 on Windows; GTK 3 and WebKitGTK on Linux.

## Build and run

Build, test and format commands are in [AGENTS.md](AGENTS.md).

## Data locations

Config, logs and the Downloads folder are documented in [docs/architecture.md](docs/architecture.md).

## Configuration

`config.json` is created on first run with defaults. See [docs/architecture.md](docs/architecture.md) for how the file is loaded and saved.

## Internationalization

Catalog keys, embedding and fallback behavior are documented in [docs/architecture.md](docs/architecture.md).

## Crates

Crate responsibilities and the feature boundaries are documented in [docs/architecture.md](docs/architecture.md).

## Contributing

Read [AGENTS.md](AGENTS.md). It holds the rules; other documents link to it instead of restating them. [docs/architecture.md](docs/architecture.md) and [docs/ui-design.md](docs/ui-design.md) describe structure and interface.
