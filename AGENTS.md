# Working on Edged 2

Edged 2 is a macOS window switcher and window manager built with published Waft and `waft-winui` crates. Setup is in [README.md](README.md).

## Engineering Standards

- **Start from macOS and Waft first principles.** Before changing a subsystem, state the exact capabilities macOS (AppKit, Accessibility, ScreenCaptureKit, SkyLight) and Waft expose alongside their hard constraints, derive the clean design under those constraints, and fix root causes instead of piling on retries, sleeps, or heuristics.
- **Essential complexity only.** Every state field, timer, IPC call, and UI widget must serve a demonstrated need. Express each state once, keep geometry and lifecycle invariants explicit (e.g., panel frame derived from screen/state rather than scattered imperative moves), and decline speculative compatibility layers.
- **Prefer event-driven incremental updates over periodic full scans.** Extract exact deltas from `NSWorkspace` notifications and `AXObserver` callbacks rather than re-enumerating all running applications or windows on every event. Keep blocking cross-process AX/CG IPC off the UI main thread; keep periodic reconciliation minimal and pause background polling while the screen is asleep or locked.
- **Reuse Waft and `waft-winui` where they already cover the need.** Use published Waft/WinUI controls and platform services instead of duplicating them in `edged-macos`. When a required framework capability is genuinely missing, record the gap and proposed API in [docs/waft-gaps.md](docs/waft-gaps.md) (using Flutter's mechanism where applicable) for upstream review rather than silently layering a workaround.
- **Design for fast, host-free offline testing.** Keep state machines, geometry, ordering, and lifecycle decisions behind pure functions or thin host abstractions (`AppCell`, `waft-test`) so deterministic tests cover edge cases locally without touching the user's real desktop or preferences. Verify macOS-facing changes empirically against real system behavior before closing a milestone.
- **Cross-model review on major milestones.** For significant architectural changes, lifecycle/safety boundaries, and multi-subsystem refactors, cross-check with an independent second model rather than relying solely on self-review.

## Ownership

Keep each concern with a single clear owner:

- `crates/edged-macos`: sole `unsafe` boundary — owns AppKit, Accessibility, ScreenCaptureKit, and SkyLight integration. Objective-C and CoreFoundation types must not cross its public boundary.
- `crates/edged-core`: owns application state, event-driven model updates, background IPC coordination, timers, and subscriptions through Waft entities (`Desktop`, `Permissions`, `Appearance`, `Settings`, `Clearing`, `Previews`, `Grab`, `Updates`). No widget or rendering dependencies.
- `crates/edged`: owns Waft widgets, `waft-winui` controls, presentation state, and app-owned window lifecycle (`windows.rs`, `panel.rs`). Read entities during build and mutate them only through entity methods. Calls to `edged-macos` here are limited to Edged's own windows and rendering integration; actions on other apps go through `edged-core`.

## Code Style, Documentation, and Verification

- Leave blank lines between functions and distinct parts of a function. Document non-obvious types, fields, and invariants. In design notes, name the concrete type or feature first, then explain the behavior and reason in ordinary language.
- Keep [README.md](README.md) short and practical. Put intended behavior in [docs/design.md](docs/design.md), ownership and data flow in [docs/architecture.md](docs/architecture.md), and framework gaps in [docs/waft-gaps.md](docs/waft-gaps.md).
- Run all checks before finishing a milestone:
  - `cargo fmt --all --check`
  - `cargo test --workspace --locked`
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`
  - `cargo waft build macos --debug -p edged` when packaging metadata or bundle config changes
- See [CONTRIBUTING.md](CONTRIBUTING.md) for platform and visual checks.
- Do not commit, push, package, sign, notarize, or publish unless the current task authorizes it.
