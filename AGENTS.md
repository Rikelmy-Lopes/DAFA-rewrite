# AGENTS.md

Instructions for AI agents and human contributors working in this repository. This file is the only home for project rules; other documents link here instead of restating them.

## What this project is

A desktop download manager written in Rust. The UI runs on `eframe` / `egui`. An embedded `wry` webview acts as the internal browser so the user can find a link and queue it. Architecture is Command Pattern + SOLID + feature-first organization.

Read [docs/architecture.md](docs/architecture.md) and [docs/ui-design.md](docs/ui-design.md) before changing structure or UI.

## Implementation order

1. Create `core` first. It must build and test headless, without the GUI.
2. Do not create the GUI unless the user asks.
3. When the GUI is requested, create it and join it to `core` through the public API.

## Commands

```bash
cargo build
cargo run
cargo test <filter>         # single test or module
cargo fmt --all
```

## Before finishing any task

These must pass:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

## Hard rules

1. **One responsibility per file, folder and method.** If a method needs "and" to describe it, split it.
2. **Every feature and every bug fix ships with tests.** A bug fix adds a test that fails before the fix and passes after.
3. **Tests are headless unit tests only.** Unit tests live in the same file as the code. Use `#[cfg(test)] mod tests`. There are no integration tests and no `tests/` directories. Feature rules and their tests belong in `core` and must run with `cargo test -p dafa-core`. The `app` crate may test presentation behavior, view-model wiring, and framework adapters in memory without a display, native window, or live webview.
4. **Two crates, nothing else.** `core` holds headless feature logic, including every feature module. `app` holds rendering, view models, the webview and the composition root. `app` depends on `core`; `core` never depends on `app`. `app` contains no feature folders or feature logic.
5. **Respect feature boundaries.** A feature owns its model, commands, events and adapters. A feature may not import another feature's internals. `app` uses only `core`'s public API.
6. **Every error is handled.** `unwrap`, `expect`, `panic!`, `todo!` and `unimplemented!` are forbidden outside tests. Return typed errors (one `thiserror` enum per module boundary) and let the UI render them.
7. **No path literals.** All filesystem locations come from `AppPaths` in `core`. The config, download state, segment state and logs live under the platform's app-data directory (`%LOCALAPPDATA%\DAFA` on Windows, `$XDG_STATE_HOME/dafa` on Linux).
8. **No user-visible string literals in widgets.** Every label, tooltip and error comes from the i18n catalog through `translate("dotted.key")`. Keys are dotted and lowercase.
9. **Every command has an ID.** Each `Command` exposes a stable `id()` used for dispatch, logging and tests.
10. **The UI never blocks.** Downloads, filesystem work, locale loading and webview work run in background tasks. The egui loop only polls results and repaints.
11. **Windows and Linux are both supported.** Use platform-neutral APIs; hide OS differences behind an adapter. Test both targets.
12. **Do not edit generated output, `target/`, or lockfile by hand.**
13. **GUI testing belongs to the user.** Never test the GUI manually: do not launch the executable, click through the window, or take screenshots. The user performs all GUI verification; agents verify only through the automated checks above.

## Design principles

1. **KISS.** Prefer straightforward code over clever one-liners or deep nesting. Use early returns and guard clauses to keep control flow flat.
2. **YAGNI.** Do not build speculative abstractions or features until there is a real requirement.
3. **DRY, with judgment.** Extract genuinely shared logic, but do not force a premature abstraction on code that only looks similar today.
4. **Clarity and correctness first.** Performance is less important; cleverness is to be avoided.
5. **Comment the why, not the what.** Explain trade-offs, invariants and edge cases. Keep the comment close enough to the code to stay true.
6. **Separate the layers.** Interface, business logic and data access stay apart.

## Core isolation rules

These are selected dependency-rule ideas from Clean Architecture. The project does not adopt Clean Architecture as a whole. Do not add layers, hexagons or folders only for this.

1. Core owns business rules and use cases. `core` must not import `app`, egui, `wry`, webview types or platform-specific adapters.
2. Dependencies point inward. `core` defines the traits or ports it needs. Adapters implement them. Use cases depend on traits, never concrete adapters.
3. Keep volatile I/O and platform details at the edge. Network, filesystem, clock, randomness and OS differences stay behind ports or adapters. Core business rules and use cases do not perform those operations directly.
4. Core APIs expose core types and simple values, not app, view-model, widget or framework types. `app` may use `core` public API; `core` never depends on `app`.
5. The composition root wires use cases to adapters. Core does not self-wire, discover implementations or hold global mutable state.
6. Inject volatile dependencies for tests. Core tests use in-memory fakes and run headless, without `app` or a display.

## Conventions

- Rust edition 2021. `snake_case` files and modules, `PascalCase` types, `SCREAMING_SNAKE_CASE` constants.
- Prefer small structs and enums over boolean flags.
- Public items get a doc comment that states the responsibility in one sentence.
- Keep functions short enough to read without scrolling. Extract helpers instead of nesting.
- Logging: `tracing` only. `info` for lifecycle, `debug` for flow, `warn` for recoverable problems, `error` for failures the user must see. Never log secrets, cookies or full URLs with query strings.
- Tests: names describe behaviour, one assertion focus, Arrange / Act / Assert. All feature dependencies are traits (ports); tests inject in-memory fakes instead of touching network or disk. Use `tempfile` for filesystem tests. Inject time and randomness. Never weaken or delete an existing test to make a change pass.

## Working on specific areas

### Adding an i18n string
1. Add the key to `locales/en.json` at the repository root.
2. Reference it as `t("your.key")` in the widget.
3. Add a test that the key resolves.

### Adding a config field
1. Add it to the config struct with `#[serde(default)]`.
2. Add the default value function.
3. Document the field in `docs/architecture.md`.
4. Add a round-trip test in the config adapter file.

### Adding a command
1. Define the struct in the feature that owns the command, e.g. `downloads::commands`.
2. Implement the `Command` trait: `id()` and `execute()`.
3. Register it in the dispatcher.
4. Add unit tests in the same file.
5. Expose it through a view-model method, not directly from a widget.

## Documentation rules

- Each rule and instruction has exactly one owner: rules -> this file, structure and data locations -> [docs/architecture.md](docs/architecture.md), interface behavior -> [docs/ui-design.md](docs/ui-design.md).
- Other documents link to the owner. At most a one-line orientation summary; never restate rules, commands, checklists, examples, file listings or schema details.
- Before writing or editing any document, check whether another document already owns the content. Update the owner and adjust links instead of repeating.
- Never copy a rule or instruction into another document as a reminder, even when it looks relevant.
- When a rule changes, edit only its owner. Change links elsewhere only if their wording became stale.
- Duplicated or drifting instructions are a defect: delete the duplicate and keep the owner.

## What not to do

- Do not bypass the command layer from the UI.
- Do not put business rules in widgets or in `main.rs`.
- Do not introduce global mutable state or `lazy_static` singletons.
- Do not mix formatting changes with behavioural changes.

## Token & Context Rules
- Never read entire files by default; inspect targeted line ranges (`offset`/`limit`) or search with `grep`/`glob` first.
- Ignore build artifacts, lockfiles, dependencies, and generated assets (`target/`, `dist/`, `.git/`, `Cargo.lock`).
- Do not read or explore unrelated modules unless explicitly required for the current task.
- Keep shell command outputs concise; pipe or filter verbose logs (`head`, `tail`, `grep`) instead of dumping full output.
- Do not summarize large files in responses unless asked; apply changes directly or report only the relevant lines.
