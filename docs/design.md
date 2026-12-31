# Edged 2 behavior

This document describes the app's intended interactions. Exact sizes and timing constants live with the implementation. The [original visual study](archive/design.md) is retained as historical research, not as the current specification.

## Panel

Each screen has a panel at its left or right edge. The collapsed panel leaves an icon strip visible. The panel opens when the pointer reaches it and closes after the pointer leaves, with a short grace period for crossing a corner and staying open while a native context menu is active. Full-screen windows cause the panel to tuck away and wake via an edge pointer hot zone. Whenever displays reconfigure or the Mac wakes from sleep, every panel re-derives its edge frame from its current screen geometry.

The Unfold setting keeps icons at the screen edge while revealing titles. Slide moves the whole panel. Screen-edge corners are square; corners facing the desktop are rounded. The native window provides the backdrop and frame animation.

## Applications and Spaces

Applications without windows appear first. Windows are grouped by Space and application, then ordered by title to keep the list stable. The current Space is highlighted. Hidden applications and minimized windows are dimmed; the focused window is marked on its icon.

Clicking a window brings it forward; clicking a windowless application activates it. Space headings switch Space using enabled direct desktop shortcuts (or transiently enabled shortcuts restored immediately afterwards) and fall back to confirmed step-by-step left/right Space switching when direct shortcuts are unavailable; full-screen Spaces focus their owning window. Context menus offer window actions and moving a visible current-Space window to another reachable desktop via a verified top-most title-bar drag across confirmed Space steps, restoring the pointer afterwards.

The desktop model reacts incrementally to macOS `NSWorkspace` and `AXObserver` notifications (carrying exact PIDs and window ids) and serializes blocking cross-process AX/CG/Dock IPC onto a background worker thread so slow applications cannot stall the UI. A lightweight periodic reconciliation runs off-thread as a safety net and pauses while the machine or displays are asleep. The clearing service narrows windows that cover a visible panel strip without fighting active drags or sleep.

## Window previews

Depending on the setting, resting on a row or holding Command while resting shows a picture at that window's frame. A frontmost visible window needs no preview. Minimized windows and windows on other Spaces can be pictured without bringing them forward.

The first row has a longer hover delay than subsequent rows. When the next picture is ready, it replaces the previous one and the preview frame follows it. Leaving the panel or activating a window dismisses the picture. Cached textures stay within a byte budget, prune closed windows, and release after an idle TTL. Screen Recording permission is required.

## Move, Resize, and Ring

Move and Resize have separate enable switches, shortcuts, and screen-edge constraints. Holding the Move shortcut resolves the frontmost controllable window under the pointer (falling back to live Accessibility lookup when a window is not yet cached) and moves it without a mouse click, coalescing high-rate pointer events while flushing the final frame on release. Resize follows either the bottom-right corner or the corner nearest the pointer, reading back actual clamped dimensions so the opposite corner stays fixed.

Ring uses its own enable switch and shortcut. Holding the shortcut opens the ring at the pointer after a brief prefix delay (or immediately on directional motion) so system shortcuts sharing the chord prefix do not flash it. Moving selects a direction and shows the proposed destination within the panel-strip-adjusted usable area; releasing the shortcut applies it, even if pointer motion is still arriving when the keys lift, while pressing an unrelated key, clicking, or sleeping cancels cleanly. Each direction can have a different destination or do nothing.

Defaults are Control–Shift for Move, Option–Shift for Resize, and Control–Command for Ring. When enabled shortcuts match, Move takes priority over Resize, then Ring. An empty shortcut disables that interaction.

## Settings and demonstrations

Settings are grouped into General, Panel, Previews, Move, Resize, Ring, and About. Disabled features retain their configured values. Ring assignment dropdowns open at the direction being edited and show destination diagrams.

The desktop demonstrations illustrate current settings without operating on real windows. Key-hold cues and pointer movement must match the real sequence, particularly Ring's release step and preview hover delays. Reduce Motion shows the result without replaying motion.

## Scope

Menu-bar item listing from the original app is intentionally omitted. Current work focuses on windows, Spaces, previews, and window placement. Platform limitations belong in [Waft gaps](waft-gaps.md).


## Updates

The `Updates` entity checks `https://edged2.app/api/version` shortly after startup when no check has been attempted that UTC day, and offers a download link in Edged's menu when a newer release is available.
