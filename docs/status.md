# Status

Last updated: 2026-12-14

## Summary

This repository contains documentation only. There is no Rust implementation yet: no workspace manifest, crate source, test suite, locale catalog, or build output. The README, `../AGENTS.md` and the other documents here describe the intended design.

## Implemented in this repository

- [README.md](../README.md): project overview, feature list, status, build pointers and documentation links.
- [AGENTS.md](../AGENTS.md): commands, hard rules, conventions, workflow checklists and documentation ownership.
- [architecture.md](architecture.md): goals, principles, crate and feature split, execution flow, core model, feature boundaries, configuration, storage, logging, i18n, concurrency, errors and extensibility.
- [ui-design.md](ui-design.md): principles, screens, visual language, states, interaction, accessibility and formatting.

These are documentation deliverables. None of the described runtime behaviour exists yet.

## Documented but not implemented

| Capability | Where described | Status |
|---|---|---|
| Embedded webview browser | [architecture.md](architecture.md), [ui-design.md](ui-design.md) | Not present |
| Download queue with pause, resume, retry, cancel and remove | [README.md](../README.md), [ui-design.md](ui-design.md) | Not present |
| Segmented transfers and resume | [README.md](../README.md) | Not present |
| Command dispatcher and event publication | [architecture.md](architecture.md) | Not present |
| Config load, defaults, atomic writes and fallback | [architecture.md](architecture.md) | Not present; schema documented in architecture.md |
| Logging with daily rotation and bounded retention | [architecture.md](architecture.md) | Not present |
| i18n catalogs, embedding and English fallback | [architecture.md](architecture.md) | Not present; no `locales/en.json` |
| eframe/egui UI with Browser, Downloads and Settings | [ui-design.md](ui-design.md) | Not present |
| Light/dark theme and theme-owned scales | [ui-design.md](ui-design.md) | Not present |
| Headless core unit tests | [AGENTS.md](../AGENTS.md) | None |
| Windows and Linux builds | [AGENTS.md](../AGENTS.md) | Not verified |

## Verification

No build, test, lint or platform check has been run. There is no `Cargo.toml` or source tree to build.

## Documentation notes

- [README.md](../README.md) says the code follows the documents, but no code exists yet.
