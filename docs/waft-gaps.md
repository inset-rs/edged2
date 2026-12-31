# Waft gaps for Edged 2

Edged 2 builds on published Waft and `waft-winui` crates. This document records platform capabilities that Edged 2 currently needs from macOS where Waft `0.18.3` does not yet expose a framework API, along with the proposed upstream shape.

## 1. Non-activating floating panel (`NSPanel`)

- **Need**: Clicking a row in Edged's edge panel must not activate Edged or steal keyboard focus from the user's current application.
- **Current state in Waft `0.18.3`**: `HostWindow::show` orders a window front without activating (`orderFront:`), and `WindowConfig` supports `level: WindowLevel::AlwaysOnTop`, `all_desktops: true`, and `background: WindowBackground::Transparent`. However, the underlying winit window is still a regular `NSWindow`, so clicking it activates the application. Winit already supports `with_panel` / `NSWindowStyleMask::NonactivatingPanel`, which Waft does not yet expose on `MacosWindowConfig`.
- **Proposed API**: Add an opt-in non-activating panel option on `MacosWindowConfig` (e.g., `pub non_activating_panel: bool`) so the winit macOS host creates an `NSPanel` with `NSWindowStyleMask::NonactivatingPanel`.

## 2. Single-edge rounded glass backdrop

- **Need**: The edge panel has rounded corners facing the desktop and square corners flush against the screen edge.
- **Current state in Waft `0.18.3`**: `WindowBackground::Glass` / `Blurred` and `set_window_backdrop` apply a uniform corner radius across the full window frame. Edged currently keeps `install_backdrop` in `crates/edged-macos/src/backdrop.rs` to extend the backdrop one corner radius past the screen edge so those two corners clip square.
- **Proposed API**: Support per-corner radii or edge-clipped backdrop geometry on macOS backdrop configuration, or keep this isolated in `edged-macos` if too macOS-panel-specific for Waft's general API.

## 3. Window level above pop-up / preview layers

- **Need**: Panels and the Ring/Target overlays must stay above the floating Preview window regardless of show order (`NSPopUpMenuWindowLevel` = 101), while Preview sits at `AlwaysOnTop` (`NSFloatingWindowLevel`).
- **Current state in Waft `0.18.3`**: `WindowLevel` provides `Normal`, `AlwaysOnTop`, and `AlwaysOnBottom`. Edged uses `edged_macos::raise_to_pop_up_level` for panels, Ring, and Target.
- **Proposed API**: Optional finer-grained macOS window level or explicit z-ordering relative to sibling app windows.

## 4. Click-through windows (`ignoresMouseEvents`)

- **Need**: Preview, Ring, and Target overlay windows must pass all pointer events through to underlying applications.
- **Current state in Waft `0.18.3`**: `WindowConfig` / `HostWindow` does not expose pointer pass-through (`setIgnoresMouseEvents(true)`). Edged configures this via `edged_macos::pass_pointer_through`.
- **Proposed API**: Add `pub ignores_pointer_events: bool` (or `HostWindow::set_ignores_pointer_events(bool)`), matching Flutter desktop window controller / Electron `setIgnoreMouseEvents`.

## 5. Accessibility tree on macOS host

- **Need**: VoiceOver and keyboard/assistive navigation for Edged's panel and Settings window.
- **Current state in Waft `0.18.3`**: Waft's macOS winit host does not yet publish an accessibility tree to AppKit (`NSAccessibility`).
- **Proposed API**: Expose Flutter's `SemanticsBinding` tree through AccessKit or native `NSAccessibilityElement` adapters in `waft-embedder-winit`.

## 6. Serialized background task queue

- **Need**: Cross-process Accessibility (`AXUIElement`) and WindowServer calls must run off the UI main thread without unbounded thread fan-out when 20+ apps are scanned at once, and with strict FIFO interleaving for bounded walk chunks.
- **Current state in Waft `0.18.3`**: `App::run_in_background` dispatches work concurrently onto a pool rather than offering a dedicated serial FIFO lane, so Edged keeps a minimal `BackgroundWorker` thread in `crates/edged-macos/src/worker.rs` (wrapping tasks with `catch_unwind` so a panic cannot terminate the lane).
- **Proposed API**: Provide a lightweight serial background executor / lane helper in `waft-foundation` (analogous to a serial `DispatchQueue`) so apps do not maintain custom worker threads.

## 7. Releasing retained scenes on hidden windows

- **Need**: When Edged evicts cached window preview `IOSurface` textures after idle TTL while the preview window is hidden, the GPU texture should drop immediately instead of remaining referenced by the hidden window's last painted scene.
- **Current state in Waft `0.18.3`**: Hidden windows do not schedule frames, so clearing a `RawImage` in widget state does not replace the hidden view's retained `last_scene` until the window is next shown.
- **Proposed API**: Drop or expose a way to clear a hidden `HostWindow`/`View`'s retained `last_scene` (and associated imported textures) upon `hide()` or explicit release.


