//! The windows an application has open, as the Accessibility API reports them.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use objc2::MainThreadMarker;
use objc2_app_kit::NSApplication;
use objc2_application_services::AXError;
use objc2_core_foundation::{CFBoolean, CFDictionary, CGPoint};
use objc2_core_graphics::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton,
    CGWindowListCopyWindowInfo, CGWindowListOption, kCGNullWindowID,
};

use crate::ax::{self, Element};
use crate::private::{self, SpaceId, WindowId};
use crate::screen::Frame;

/// Outcome of re-reading a window over Accessibility IPC.
/// Distinguishes a genuinely destroyed window from a busy or timed-out application
/// so a momentarily slow app never loses its windows from the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshOutcome {
    /// Attributes were read and updated in place.
    Fresh,
    /// The target element is invalid/destroyed and should be removed.
    Gone,
    /// The application timed out or failed transiently; keep the existing entry.
    NoAnswer,
}

/// Outcome of targeted Accessibility lookup of a window by id or screen point.
/// Distinguishes a timeout (`TimedOut`) from an element that is not a target window
/// (`NotAWindow`) so callers can fall back or stop instead of skipping past a busy app.
#[derive(Debug)]
pub enum ReadWindowOutcome {
    Found(Window),
    NotAWindow,
    TimedOut,
}

/// Result of one bounded remote-token walk chunk.
pub struct WalkStep {
    pub found: Vec<Window>,
    pub done: bool,
    pub timed_out: bool,
}

fn own_pid() -> i32 {
    std::process::id() as i32
}

/// One window of one application.
#[derive(Clone)]
pub struct Window {
    /// The window-server id, stable for the window's lifetime.
    pub id: WindowId,
    /// The process owning it.
    pub pid: i32,
    /// The title bar's text, empty for windows that have none.
    pub title: String,
    pub is_minimized: bool,
    pub is_fullscreen: bool,
    /// Top-left origin, in the same coordinates [`crate::Screen`] reports.
    pub frame: Frame,
    /// The Spaces it appears on; more than one when the user has pinned it.
    pub spaces: Vec<SpaceId>,
    element: Element,
}

impl std::fmt::Debug for Window {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Window")
            .field("id", &self.id)
            .field("pid", &self.pid)
            .field("title", &self.title)
            .field("is_minimized", &self.is_minimized)
            .field("is_fullscreen", &self.is_fullscreen)
            .field("spaces", &self.spaces)
            .finish()
    }
}

impl PartialEq for Window {
    fn eq(&self, other: &Window) -> bool {
        self.id == other.id
    }
}

impl Window {
    /// Brings this window to the front and gives it keyboard focus, leaving
    /// the application's other windows where they are: what clicking the
    /// window would do.
    pub fn focus(&self) {
        private::focus_window(self.pid, self.id);
        self.element.perform(ax::RAISE);
    }

    /// Presses the window's close button, as clicking it would. A full-screen
    /// window leaves full screen first, since its close button is hidden.
    pub fn close(&self) {
        if self.is_fullscreen {
            self.element.set_boolean(ax::FULLSCREEN, false);
        }
        let Some(button) = self.element.element(ax::CLOSE_BUTTON) else {
            return;
        };
        button.perform(ax::PRESS);
    }

    pub fn minimize(&self) {
        self.element.set_boolean(ax::MINIMIZED, true);
    }

    pub fn unminimize(&self) {
        self.element.set_boolean(ax::MINIMIZED, false);
    }

    pub fn leave_fullscreen(&self) {
        self.element.set_boolean(ax::FULLSCREEN, false);
    }

    /// Resizes the window, keeping its origin.
    pub fn set_size(&self, width: f64, height: f64) {
        self.element.set_size(ax::SIZE, width, height);
    }

    /// Reads the window's live size from Accessibility, for checking whether the
    /// target application clamped a resize to its minimum dimensions.
    pub fn size(&self) -> Option<(f64, f64)> {
        self.element.size(ax::SIZE)
    }

    /// Moves the window's top-left corner to a point in screen space, keeping its size.
    pub fn set_position(&self, x: f64, y: f64) {
        self.element.set_point(ax::POSITION, x, y);
    }

    /// Refreshes just the window's live frame and minimized/fullscreen flags in a
    /// single AX round trip.
    pub fn refresh_frame(&mut self) -> bool {
        let Ok(values) =
            self.element
                .values_checked(&[ax::POSITION, ax::SIZE, ax::MINIMIZED, ax::FULLSCREEN])
        else {
            return false;
        };
        let Ok([position, size, minimized, fullscreen]): Result<[Option<_>; 4], _> =
            values.try_into()
        else {
            return false;
        };
        if let Some((x, y)) = position.as_deref().and_then(ax::point_of) {
            self.frame.x = x;
            self.frame.y = y;
        }
        if let Some((width, height)) = size.as_deref().and_then(ax::size_of) {
            self.frame.width = width;
            self.frame.height = height;
        }
        if let Some(minimized) = minimized.as_deref().and_then(ax::bool_of) {
            self.is_minimized = minimized;
        }
        if let Some(fullscreen) = fullscreen.as_deref().and_then(ax::bool_of) {
            self.is_fullscreen = fullscreen;
        }
        true
    }

    /// Takes hold of the window by its title bar, as a user starting to drag
    /// it would: verifies this window is actually top-most and unobstructed at
    /// the grab point (including by higher-level overlays such as Edged's own
    /// expanded panel) before posting a mouse press.
    pub fn grab(&self) -> Option<(f64, f64)> {
        let button = self.element.element(ax::MINIMIZE_BUTTON)?;
        let (x, y) = button.point(ax::POSITION)?;
        let (width, height) = button.size(ax::SIZE)?;
        let point = (x + width + GRAB_OFFSET, y + height / 2.0);
        if !is_topmost_at(self.id, self.pid, point) {
            return None;
        }
        post_mouse(CGEventType::MouseMoved, point);
        post_mouse(CGEventType::LeftMouseDown, point);
        post_mouse(
            CGEventType::LeftMouseDragged,
            (point.0 + 1.0, point.1 + 1.0),
        );
        Some(point)
    }

    /// Lets go of a window `grab` took hold of.
    pub fn release(&self, point: (f64, f64)) {
        post_mouse(CGEventType::LeftMouseUp, point);
    }

    pub(crate) fn element(&self) -> &Element {
        &self.element
    }

    /// Re-reads what the window reports about itself, reusing its known window
    /// id so a timed-out `_AXUIElementGetWindow` never misclassifies a busy
    /// window as destroyed.
    pub fn refresh(&mut self) -> RefreshOutcome {
        match read_window_checked(self.element.clone(), self.pid, Some(self.id)) {
            Ok(Some(fresh)) => {
                *self = fresh;
                RefreshOutcome::Fresh
            }
            Ok(None) => RefreshOutcome::Gone,
            Err(AXError::InvalidUIElement) => RefreshOutcome::Gone,
            Err(_) => RefreshOutcome::NoAnswer,
        }
    }

    /// Re-reads which Spaces the window is on, after a Space switch or a move.
    pub fn refresh_spaces(&mut self) {
        self.spaces = private::spaces_for_windows(&[self.id]);
    }
}

/// The window of a process that has keyboard focus.
///
/// Only the active application's answer means anything: every application keeps
/// a focused window of its own, whether or not it is the one in front.
pub fn focused_window_of(pid: i32) -> Option<WindowId> {
    if pid == own_pid() {
        return None;
    }
    let focused = Element::application(pid).element(ax::FOCUSED_WINDOW)?;
    private::window_id(focused.raw())
}

/// How far right of the minimize button a drag takes hold: past the zoom
/// button, on the empty title bar.
const GRAB_OFFSET: f64 = 40.0;

/// How many element ids a walk tries; long-lived processes can outgrow it.
const WALK_IDS: u64 = 1000;

/// A window narrower or lower than this is a tool window or an indicator,
/// not a destination.
const MIN_WIDTH: f64 = 100.0;
const MIN_HEIGHT: f64 = 50.0;

/// Everything a window is read with, in one round trip.
const WINDOW_ATTRIBUTES: [&str; 7] = [
    ax::ROLE,
    ax::SUBROLE,
    ax::TITLE,
    ax::POSITION,
    ax::SIZE,
    ax::MINIMIZED,
    ax::FULLSCREEN,
];

/// The windows a process lists itself: those on the current Space, and
/// whichever others it chooses to report. Two round trips per window and one
/// for the list. Nothing at all until the user grants accessibility access,
/// which is indistinguishable here from an application that has no windows.
pub fn listed_windows(pid: i32) -> Vec<Window> {
    if pid == own_pid() {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    Element::application(pid)
        .elements(ax::WINDOWS)
        .into_iter()
        .filter_map(|element| read_window(element, pid))
        .filter(|window| seen.insert(window.id))
        .collect()
}

/// One step of the walk over a process's element ids, which reaches the
/// windows on other Spaces the list leaves out. Goes on from `cursor` for at
/// most `budget`, leaves `cursor` where the next step starts, and aborts
/// immediately on the first `AXError::CannotComplete` timeout so an
/// unresponsive process cannot block the worker thread.
pub fn walk_step(pid: i32, cursor: &mut u64, budget: Duration) -> WalkStep {
    if pid == own_pid() {
        return WalkStep {
            found: Vec::new(),
            done: true,
            timed_out: false,
        };
    }
    let started = Instant::now();
    let mut found = Vec::new();
    while *cursor < WALK_IDS && started.elapsed() < budget {
        let id = *cursor;
        *cursor += 1;
        let Some(element) = private::element_with_token(pid, id) else {
            continue;
        };
        match read_window_checked(Element::from_retained(element), pid, None) {
            Ok(Some(window)) => found.push(window),
            Ok(None) => {}
            Err(AXError::CannotComplete) => {
                return WalkStep {
                    found,
                    done: true,
                    timed_out: true,
                };
            }
            Err(_) => {}
        }
    }
    WalkStep {
        found,
        done: *cursor >= WALK_IDS,
        timed_out: false,
    }
}

/// Every window the window server holds, on every Space, by the process
/// that owns it: those at the normal level, of a size a person could use,
/// and on screen, on some Space or minimized. Returns `None` if the window
/// server query itself fails so callers skip reconciliation instead of wiping
/// known windows.
///
/// A window that is none of those is one its application ordered out and
/// keeps for later, as a mail client keeps its closed main window; it stays
/// assigned to the Space it was last on, so the Space alone would not tell
/// it from a window on another desktop. The Dock leaves it out of the
/// application's menu, and so does this.
pub fn window_ids_by_process() -> Option<HashMap<i32, HashSet<WindowId>>> {
    let list = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionAll | CGWindowListOption::ExcludeDesktopElements,
        kCGNullWindowID,
    )?;
    let own = own_pid() as i64;
    let ordered_in = ordered_in_windows()?;
    let mut by_process: HashMap<i32, HashSet<WindowId>> = HashMap::new();
    for index in 0..list.count() {
        let Some(info) =
            private::value_at(&list, index).and_then(|v| v.downcast_ref::<CFDictionary>())
        else {
            continue;
        };
        let number = |key: &str| private::entry(info, key).and_then(private::as_number);
        if number("kCGWindowLayer") != Some(0) {
            continue;
        }
        let (Some(pid), Some(id)) = (number("kCGWindowOwnerPID"), number("kCGWindowNumber")) else {
            continue;
        };
        if pid == own {
            continue;
        }
        let on_screen = private::entry(info, "kCGWindowIsOnscreen")
            .and_then(|v| v.downcast_ref::<CFBoolean>())
            .is_some_and(CFBoolean::value);
        if !on_screen && !ordered_in.contains(&(id as WindowId)) {
            continue;
        }
        let Some(bounds) =
            private::entry(info, "kCGWindowBounds").and_then(|v| v.downcast_ref::<CFDictionary>())
        else {
            continue;
        };
        let side = |key: &str| {
            private::entry(bounds, key)
                .and_then(private::as_number)
                .unwrap_or(0)
        };
        if (side("Width") as f64) < MIN_WIDTH || (side("Height") as f64) < MIN_HEIGHT {
            continue;
        }
        by_process
            .entry(pid as i32)
            .or_default()
            .insert(id as WindowId);
    }
    Some(by_process)
}

/// The windows ordered in on any Space, minimized ones included. Returns `None`
/// if either the Space list or SkyLight window-in-Space query fails so callers
/// skip reconciliation rather than treating off-Space windows as gone.
fn ordered_in_windows() -> Option<HashSet<WindowId>> {
    let spaces = crate::space::spaces_checked()?;
    let ids: Vec<SpaceId> = spaces.iter().map(|space| space.id).collect();
    private::windows_in_spaces(&ids)
}

/// On-screen ordinary windows under `(x, y)` in front-to-back z-order, skipping
/// invisible (`alpha <= 0.01`) overlays and stopping immediately if one of Edged's
/// own windows (such as Settings) sits on top.
pub fn windows_at((x, y): (f64, f64)) -> Vec<(i32, WindowId)> {
    let Some(list) = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        kCGNullWindowID,
    ) else {
        return Vec::new();
    };
    let own = std::process::id() as i64;
    let mut hits = Vec::new();
    for index in 0..list.count() {
        let Some(info) =
            private::value_at(&list, index).and_then(|v| v.downcast_ref::<CFDictionary>())
        else {
            continue;
        };
        let number = |key: &str| private::entry(info, key).and_then(private::as_number);
        if number("kCGWindowLayer") != Some(0) {
            continue;
        }
        let alpha = private::entry(info, "kCGWindowAlpha")
            .and_then(private::as_f64)
            .unwrap_or(1.0);
        if alpha <= 0.01 {
            continue;
        }
        let Some(bounds) =
            private::entry(info, "kCGWindowBounds").and_then(|v| v.downcast_ref::<CFDictionary>())
        else {
            continue;
        };
        let side = |key: &str| {
            private::entry(bounds, key)
                .and_then(private::as_number)
                .unwrap_or(0) as f64
        };
        let (left, top, width, height) = (side("X"), side("Y"), side("Width"), side("Height"));
        let inside = x >= left && x < left + width && y >= top && y < top + height;
        if !inside || width < MIN_WIDTH || height < MIN_HEIGHT {
            continue;
        }
        if number("kCGWindowOwnerPID") == Some(own) {
            // Stop at Edged's own visible window (e.g., Settings) rather than
            // reaching through it to grab a window underneath.
            break;
        }
        if let (Some(pid), Some(id)) = (number("kCGWindowOwnerPID"), number("kCGWindowNumber")) {
            hits.push((pid as i32, id as WindowId));
        }
    }
    hits
}

/// The frontmost ordinary window of another application whose bounds hold `(x, y)`.
/// `None` over the desktop, a menu, or a window of this process.
pub fn window_at(point: (f64, f64)) -> Option<WindowId> {
    windows_at(point).first().map(|&(_, id)| id)
}

/// Window numbers of Edged's own visible windows that actually accept mouse
/// events (such as panels and Settings), excluding click-through overlays
/// (`ignoresMouseEvents == true` like Preview, Ring, and Target).
fn own_clickable_windows() -> Option<HashSet<i64>> {
    let mtm = MainThreadMarker::new()?;
    let app = NSApplication::sharedApplication(mtm);
    let ids = app
        .windows()
        .iter()
        .filter(|window| {
            window.isVisible() && window.alphaValue() > 0.01 && !window.ignoresMouseEvents()
        })
        .map(|window| window.windowNumber() as i64)
        .collect();
    Some(ids)
}

/// Verifies that `(id, pid)` is the actual clickable window at `(x, y)` before
/// synthesizing a title-bar drag.
///
/// First checks `CGWindowListCopyWindowInfo` across all layers >= 0 so Edged's
/// own clickable windows (such as the level-101 expanded panel or Settings)
/// reject the grab immediately without self-reentrant AX IPC, while Edged's own
/// click-through overlays (`Preview`, `Ring`, `Target`) do not cause false
/// rejections. Then confirms via system-wide `AXUIElementCopyElementAtPosition`
/// that no third-party higher-level menu, popover, or floating panel occludes
/// the point.
fn is_topmost_at(id: WindowId, pid: i32, (x, y): (f64, f64)) -> bool {
    let Some(list) = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        kCGNullWindowID,
    ) else {
        return false;
    };
    let own = own_pid() as i64;
    let own_clickable = own_clickable_windows();
    let mut matched_normal = false;
    for index in 0..list.count() {
        let Some(info) =
            private::value_at(&list, index).and_then(|v| v.downcast_ref::<CFDictionary>())
        else {
            continue;
        };
        let number = |key: &str| private::entry(info, key).and_then(private::as_number);
        let Some(layer) = number("kCGWindowLayer") else {
            continue;
        };
        if layer < 0 {
            continue;
        }
        let alpha = private::entry(info, "kCGWindowAlpha")
            .and_then(private::as_f64)
            .unwrap_or(1.0);
        if alpha <= 0.01 {
            continue;
        }
        let Some(bounds) =
            private::entry(info, "kCGWindowBounds").and_then(|v| v.downcast_ref::<CFDictionary>())
        else {
            continue;
        };
        let side = |key: &str| {
            private::entry(bounds, key)
                .and_then(private::as_number)
                .unwrap_or(0) as f64
        };
        let (left, top, width, height) = (side("X"), side("Y"), side("Width"), side("Height"));
        if width < 2.0
            || height < 2.0
            || x < left
            || x >= left + width
            || y < top
            || y >= top + height
        {
            continue;
        }
        if number("kCGWindowOwnerPID") == Some(own) {
            let win_num = number("kCGWindowNumber");
            let blocks_clicks = match (&own_clickable, win_num) {
                (Some(clickable), Some(num)) => clickable.contains(&num),
                // Off the main thread, err on the safe side and treat own windows as blocking.
                _ => true,
            };
            if blocks_clicks {
                return false;
            }
            continue;
        }
        if layer == 0 {
            if width < MIN_WIDTH || height < MIN_HEIGHT {
                continue;
            }
            if number("kCGWindowNumber") == Some(id as i64) {
                matched_normal = true;
                break;
            }
            return false;
        }
    }
    if !matched_normal {
        return false;
    }
    let Some(hit) = Element::system_wide().element_at_position(x, y) else {
        return false;
    };
    if let Some(window) = find_ancestor_window(hit.clone()) {
        private::window_id(window.raw()) == Some(id)
    } else {
        hit.pid() == Some(pid)
    }
}

/// Resolves a specific window on demand via Accessibility when it is not present in
/// the cached desktop model (e.g. accessory apps, newly opened windows, slow apps,
/// or non-standard subroles). Accepts any `AXWindow` whose position or size is
/// writable, and reports `TimedOut` if the owning process fails to answer so the
/// caller stops rather than grabbing a window behind it.
pub fn resolve_window_at(pid: i32, id: WindowId, point: (f64, f64)) -> ReadWindowOutcome {
    if pid == own_pid() {
        return ReadWindowOutcome::NotAWindow;
    }
    let app = Element::application(pid);
    match app.elements_checked(ax::WINDOWS) {
        Ok(elements) => {
            for element in elements {
                match private::window_id_checked(element.raw()) {
                    Ok(Some(wid)) if wid == id => {
                        return match read_controllable_window_checked(element, pid, Some(id)) {
                            Ok(Some(window)) => ReadWindowOutcome::Found(window),
                            Ok(None) => ReadWindowOutcome::NotAWindow,
                            Err(AXError::CannotComplete) => ReadWindowOutcome::TimedOut,
                            Err(_) => ReadWindowOutcome::NotAWindow,
                        };
                    }
                    Ok(_) => {}
                    Err(AXError::CannotComplete) => return ReadWindowOutcome::TimedOut,
                    Err(_) => {}
                }
            }
        }
        Err(AXError::CannotComplete) => return ReadWindowOutcome::TimedOut,
        Err(_) => {}
    }
    let hit = match app.element_at_position_checked(point.0, point.1) {
        Ok(hit) => hit,
        Err(AXError::CannotComplete) => return ReadWindowOutcome::TimedOut,
        Err(_) => return ReadWindowOutcome::NotAWindow,
    };
    let Some(candidate) = find_ancestor_window(hit) else {
        return ReadWindowOutcome::NotAWindow;
    };
    match private::window_id_checked(candidate.raw()) {
        Ok(Some(wid)) if wid == id => {}
        Err(AXError::CannotComplete) => return ReadWindowOutcome::TimedOut,
        _ => return ReadWindowOutcome::NotAWindow,
    }
    match read_controllable_window_checked(candidate, pid, Some(id)) {
        Ok(Some(window)) => ReadWindowOutcome::Found(window),
        Ok(None) => ReadWindowOutcome::NotAWindow,
        Err(AXError::CannotComplete) => ReadWindowOutcome::TimedOut,
        Err(_) => ReadWindowOutcome::NotAWindow,
    }
}

/// Walks from a hit AX element to its owning `AXWindow`.
fn find_ancestor_window(element: Element) -> Option<Element> {
    if element.string(ax::ROLE).as_deref() == Some(ax::WINDOW_ROLE) {
        return Some(element);
    }
    if let Some(window) = element.element(ax::WINDOW) {
        return Some(window);
    }
    let mut current = element;
    for _ in 0..8 {
        let parent = current.element(ax::PARENT)?;
        if parent.string(ax::ROLE).as_deref() == Some(ax::WINDOW_ROLE) {
            return Some(parent);
        }
        current = parent;
    }
    None
}

/// Reads an `AXWindow` for direct manipulation (move/resize/arrange) without
/// rejecting non-standard subroles, checking instead that its position or size
/// can actually be written.
fn read_controllable_window_checked(
    element: Element,
    pid: i32,
    known_id: Option<WindowId>,
) -> Result<Option<Window>, AXError> {
    let raw = element.values_checked(&WINDOW_ATTRIBUTES)?;
    let Ok(values): Result<[Option<_>; 7], _> = raw.try_into() else {
        return Ok(None);
    };
    let [role, _subrole, title, position, size, minimized, fullscreen] = values;
    if role.as_deref().and_then(ax::string_of).as_deref() != Some(ax::WINDOW_ROLE) {
        return Ok(None);
    }
    let (width, height) = size.as_deref().and_then(ax::size_of).unwrap_or((0.0, 0.0));
    if width < MIN_WIDTH || height < MIN_HEIGHT {
        return Ok(None);
    }
    if !element.is_settable(ax::POSITION) && !element.is_settable(ax::SIZE) {
        return Ok(None);
    }
    let id = match known_id {
        Some(id) => id,
        None => match private::window_id_checked(element.raw())? {
            Some(id) => id,
            None => return Ok(None),
        },
    };
    if private::window_level(id).is_some_and(|level| level != 0) {
        return Ok(None);
    }
    let (x, y) = position
        .as_deref()
        .and_then(ax::point_of)
        .unwrap_or((0.0, 0.0));
    Ok(Some(Window {
        id,
        pid,
        title: title.as_deref().and_then(ax::string_of).unwrap_or_default(),
        is_minimized: minimized.as_deref().and_then(ax::bool_of).unwrap_or(false),
        is_fullscreen: fullscreen.as_deref().and_then(ax::bool_of).unwrap_or(false),
        frame: Frame {
            x,
            y,
            width,
            height,
        },
        spaces: private::spaces_for_windows(&[id]),
        element,
    }))
}

/// Reads a window in one round trip, or nothing when the element is not a
/// window a switcher would list: panels, popovers, tool windows and the
/// caps-lock indicator are not destinations; standard windows and dialogs at
/// the normal level are.
fn read_window(element: Element, pid: i32) -> Option<Window> {
    read_window_checked(element, pid, None).ok().flatten()
}

fn read_window_checked(
    element: Element,
    pid: i32,
    known_id: Option<WindowId>,
) -> Result<Option<Window>, AXError> {
    let raw = element.values_checked(&WINDOW_ATTRIBUTES)?;
    let Ok(values): Result<[Option<_>; 7], _> = raw.try_into() else {
        return Ok(None);
    };
    let [role, subrole, title, position, size, minimized, fullscreen] = values;
    if role.as_deref().and_then(ax::string_of).as_deref() != Some(ax::WINDOW_ROLE) {
        return Ok(None);
    }
    match subrole.as_deref().and_then(ax::string_of).as_deref() {
        Some(ax::STANDARD_WINDOW) | Some(ax::DIALOG) => {}
        // A window with no subrole at all is still a window; every application
        // that sets one uses it to mark the windows that are not.
        None => {}
        Some(_) => return Ok(None),
    }
    let (width, height) = size.as_deref().and_then(ax::size_of).unwrap_or((0.0, 0.0));
    if width < MIN_WIDTH || height < MIN_HEIGHT {
        return Ok(None);
    }
    let id = match known_id {
        Some(id) => id,
        None => match private::window_id_checked(element.raw())? {
            Some(id) => id,
            None => return Ok(None),
        },
    };
    if private::window_level(id).is_some_and(|level| level != 0) {
        return Ok(None);
    }
    let (x, y) = position
        .as_deref()
        .and_then(ax::point_of)
        .unwrap_or((0.0, 0.0));
    Ok(Some(Window {
        id,
        pid,
        title: title.as_deref().and_then(ax::string_of).unwrap_or_default(),
        is_minimized: minimized.as_deref().and_then(ax::bool_of).unwrap_or(false),
        is_fullscreen: fullscreen.as_deref().and_then(ax::bool_of).unwrap_or(false),
        frame: Frame {
            x,
            y,
            width,
            height,
        },
        spaces: private::spaces_for_windows(&[id]),
        element,
    }))
}

/// Moves the pointer to `point` without pressing any buttons (used to restore
/// the pointer after a title-bar Space drag).
pub fn move_pointer(point: (f64, f64)) {
    post_mouse(CGEventType::MouseMoved, point);
}

fn post_mouse(kind: CGEventType, (x, y): (f64, f64)) {
    let Some(event) = CGEvent::new_mouse_event(None, kind, CGPoint { x, y }, CGMouseButton::Left)
    else {
        return;
    };
    CGEvent::set_flags(Some(&event), CGEventFlags(0));
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
}
