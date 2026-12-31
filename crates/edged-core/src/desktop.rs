//! The desktop as the panel shows it, kept current through event-driven
//! incremental updates from macOS, with blocking cross-process Accessibility
//! and WindowServer IPC serialized off the UI main thread.
//!
//! `NSWorkspace` notifications carry the exact application PID and `AXObserver`
//! callbacks carry the exact window element or id, so normal app switches,
//! launches, quits, focus changes, and window updates avoid enumerating every
//! running application or blocking the UI thread. A lightweight periodic
//! reconciliation runs on the background worker as a safety net and pauses
//! while the screen or session is asleep.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use edged_macos::{
    Application, BackgroundWorker, Change, RefreshOutcome, Screen, Space, SpaceId, SpaceKind,
    SwitchMethod, WalkStep, Watcher, Window, WindowId,
};
use waft_foundation::{App, AsyncApp, Context, Entity, Listener, Subscription, Timer, WeakEntity};

use crate::permissions::{Granted, Permission, Permissions};

/// The size an application icon is rasterised at, in pixels: twice the points
/// it is drawn at, so it stays crisp on a Retina display.
const ICON_PIXELS: usize = 48;
/// Safety-net reconciliation cadence for anything notifications missed.
const RECONCILE: Duration = Duration::from_secs(15);
/// How often Dock badges are read off the main thread; macOS publishes no
/// notification for badge changes.
const BADGE_POLL: Duration = Duration::from_secs(5);
/// How long one main-thread turn may spend rasterising application icons.
const ICON_SLICE: Duration = Duration::from_millis(6);
/// Time budget per background token-walk step before checking if all expected
/// window ids have been found.
const WALK_BUDGET: Duration = Duration::from_millis(40);
/// A process whose listing took longer than this is busy or stuck; it is left
/// alone for a backoff doubling from [`SLOW_FIRST_REST`] to [`SLOW_REST`] and
/// retried automatically off-thread.
const SLOW: Duration = Duration::from_millis(150);
const SLOW_FIRST_REST: Duration = Duration::from_millis(250);
const SLOW_REST: Duration = Duration::from_secs(30);
/// How long changes are gathered before they are applied together: a
/// window being dragged reports a move for every frame.
const GATHER: Duration = Duration::from_millis(50);
/// How long the window server takes to register a hold before a Space
/// switch carries the held window along.
const HOLD: Duration = Duration::from_millis(50);
/// Poll interval while confirming each Space switch step reached its destination.
const STEP_POLL: Duration = Duration::from_millis(50);
/// Maximum time to wait for a single Space switch step before aborting or falling
/// back (high-refresh external displays can take ~1.1 s per step).
const STEP_TIMEOUT: Duration = Duration::from_millis(1600);
/// Brief settle after the target Space becomes current before releasing a held window.
const SWITCH_SETTLE: Duration = Duration::from_millis(250);
/// How long after wake or display reconfiguration to re-check `NSScreen` bounds,
/// in case AppKit finishes settling display geometry a moment after the notification.
const SCREEN_SETTLE: Duration = Duration::from_millis(350);
/// The display identifier SkyLight reports when displays share Spaces (or on some
/// single-display configurations) instead of a per-display UUID.
const MAIN_DISPLAY: &str = "Main";
/// How long the window server may take to enable a shortcut before it is pressed,
/// which is also long enough for the click that asked to be over.
const SHORTCUT_SETTLE: Duration = Duration::from_millis(30);

/// One application with the windows it has open.
pub struct AppEntry {
    pub application: Application,
    pub windows: Vec<Window>,
    /// The window this application would type into, read only for the active
    /// application: for any other it names a window nobody is looking at.
    pub focused: Option<WindowId>,
    /// The icon as PNG bytes, kept across scans because rasterising an
    /// `NSImage` is far dearer than listing windows.
    pub icon: Option<Arc<[u8]>>,
    /// The Dock tile's badge, such as an unread count.
    pub badge: Option<String>,
}

impl AppEntry {
    fn window_ids(&self) -> HashSet<WindowId> {
        self.windows.iter().map(|window| window.id).collect()
    }

    /// What the icon cache is keyed by: the bundle, so a relaunch finds it.
    fn icon_key(&self) -> String {
        icon_key(&self.application)
    }
}

/// Coalesced desktop notifications gathered during one [`GATHER`] window.
///
/// Storing changes by category instead of an unordered `HashSet<Change>` preserves
/// arrival order for focus hints (latest wins) and lets notifications name *what*
/// to reconcile from live AppKit state at batch end.
#[derive(Default)]
struct PendingChanges {
    full_reconcile: bool,
    sync_active: bool,
    spaces: bool,
    screens: bool,
    launched: HashSet<i32>,
    terminated: HashSet<i32>,
    activated: HashSet<i32>,
    hidden_pids: HashSet<i32>,
    list_pids: HashSet<i32>,
    refresh_windows: HashSet<(i32, WindowId)>,
    closed_windows: HashSet<(i32, WindowId)>,
    /// Latest focus hint received per process in arrival order.
    focus_hints: HashMap<i32, Option<WindowId>>,
}

impl PendingChanges {
    fn record(&mut self, change: Change) {
        match change {
            Change::Applications => {
                self.sync_active = true;
                self.full_reconcile = true;
            }
            Change::AppLaunched(pid) => {
                self.terminated.remove(&pid);
                self.launched.insert(pid);
            }
            Change::AppTerminated(pid) => {
                self.launched.remove(&pid);
                self.activated.remove(&pid);
                self.list_pids.remove(&pid);
                self.focus_hints.remove(&pid);
                self.terminated.insert(pid);
            }
            Change::AppActivated(pid) => {
                self.activated.insert(pid);
                self.hidden_pids.insert(pid);
                self.sync_active = true;
            }
            Change::AppHidden(pid, _) => {
                self.hidden_pids.insert(pid);
            }
            Change::Windows(pid) => {
                self.list_pids.insert(pid);
            }
            Change::Window(pid, id) => {
                self.refresh_windows.insert((pid, id));
            }
            Change::Closed(pid, id) => {
                self.refresh_windows.remove(&(pid, id));
                self.closed_windows.insert((pid, id));
            }
            Change::Focus(pid, focused_id) => {
                self.sync_active = true;
                // Arrival order preserved: the most recent focus event always wins.
                self.focus_hints.insert(pid, focused_id);
            }
            Change::Spaces => {
                self.spaces = true;
            }
            Change::Screens => {
                self.screens = true;
            }
            // Handled immediately by `Desktop::apply`.
            Change::Wake | Change::Sleep => {}
        }
    }
}

/// Everything the panel draws, as of the last change macOS reported.
///
/// Owns the watcher that hears those changes, the serial background worker for
/// blocking AX/CG IPC, and the timers that read what macOS does not announce.
pub struct Desktop {
    pub screens: Vec<Screen>,
    /// Incremented on every screen reconfiguration or wake so panels re-assert
    /// their edge frame even when `visible_frame` returns to the same numbers.
    pub screen_revision: u64,
    /// Whether the display or session is asleep/inactive; background polls pause.
    pub sleeping: bool,
    pub spaces: Vec<Space>,
    pub applications: Vec<AppEntry>,
    /// The Space each display shows, by display uuid.
    showing: HashMap<String, SpaceId>,
    icons: HashMap<String, Arc<[u8]>>,
    /// The Dock's badges as last read, by bundle path.
    badges: HashMap<String, String>,
    dock_pid: Option<i32>,
    permissions: Entity<Permissions>,
    watcher: Rc<RefCell<Watcher>>,
    worker: BackgroundWorker,
    /// Main-thread queue for AppKit `NSImage` icon rasterisation.
    icon_jobs: VecDeque<i32>,
    icon_timer: Option<Timer>,
    /// Deduplication sets for in-flight off-thread AX/CG work.
    in_flight_lists: HashSet<i32>,
    /// Processes whose windows changed while a list of them was already under way,
    /// to be listed once more when it finishes.
    list_again: HashSet<i32>,
    in_flight_walks: HashSet<i32>,
    in_flight_refreshes: HashSet<(i32, WindowId)>,
    reconcile_in_flight: bool,
    badges_in_flight: bool,
    /// Windows the window server lists for a process that a whole walk did not
    /// find: windows accessibility never shows, not to be walked for again
    /// until the process's list changes.
    unresolved: HashMap<i32, HashSet<WindowId>>,
    /// Processes that answered late, and when they may be asked again.
    slow: HashMap<i32, Instant>,
    /// Consecutive slow/timed-out listings per process for exponential backoff.
    slow_streak: HashMap<i32, u32>,
    /// Scheduled backoff retries so busy newly-launched apps recover promptly.
    retry_timers: HashMap<i32, Timer>,
    gathered: PendingChanges,
    gathering: Option<Timer>,
    screen_settle: Option<Timer>,
    reconciling: Option<Timer>,
    badge_poll: Option<Timer>,
    _granted: Subscription,
}

impl Desktop {
    /// Reads the applications and starts following the desktop; their windows
    /// are scanned off the main thread and icons rasterised in bounded slices.
    pub fn start(cx: &mut Context<Desktop>, permissions: &Entity<Permissions>) -> Desktop {
        let watcher = watcher_for(cx.weak_entity(), cx.to_async());
        let granted = cx.subscribe(
            permissions,
            |desktop: &mut Desktop, _permissions, event: &Granted, cx| {
                if event.0 == Permission::Accessibility {
                    desktop.refresh(cx);
                }
            },
        );
        let mut desktop = Desktop {
            screens: edged_macos::screens(),
            screen_revision: 0,
            sleeping: false,
            spaces: Vec::new(),
            applications: Vec::new(),
            showing: HashMap::new(),
            icons: HashMap::new(),
            badges: HashMap::new(),
            dock_pid: edged_macos::dock_pid(),
            permissions: permissions.clone(),
            watcher,
            worker: BackgroundWorker::new(),
            icon_jobs: VecDeque::new(),
            icon_timer: None,
            in_flight_lists: HashSet::new(),
            list_again: HashSet::new(),
            in_flight_walks: HashSet::new(),
            in_flight_refreshes: HashSet::new(),
            reconcile_in_flight: false,
            badges_in_flight: false,
            unresolved: HashMap::new(),
            slow: HashMap::new(),
            slow_streak: HashMap::new(),
            retry_timers: HashMap::new(),
            gathered: PendingChanges::default(),
            gathering: None,
            screen_settle: None,
            reconciling: None,
            badge_poll: None,
            _granted: granted,
        };
        desktop.rescan_spaces();
        desktop.sync_applications_initial(cx);
        desktop.dispatch_reconcile(cx, true);
        desktop.schedule_reconcile(cx);
        desktop.schedule_badges(cx);
        desktop
    }

    /// Reads everything again: what the menu's Refresh asks for, and what the
    /// accessibility grant is answered with.
    pub fn refresh(&mut self, cx: &mut Context<Desktop>) {
        self.unresolved.clear();
        self.list_again.clear();
        self.slow.clear();
        self.slow_streak.clear();
        for (_, timer) in self.retry_timers.drain() {
            timer.cancel(cx);
        }
        self.watcher.borrow_mut().clear_backoff();
        self.rescan_screens();
        self.rescan_spaces();
        self.sync_applications_initial(cx);
        self.retain_watchers();
        self.dispatch_reconcile(cx, true);
        cx.notify();
    }

    /// Takes one change macOS reported.
    ///
    /// Ordered lifecycle transitions (`Sleep`, `Wake`) are applied immediately in
    /// arrival order; window and workspace notifications are gathered briefly and
    /// reconciled against live state in [`flush`](Self::flush).
    pub fn apply(&mut self, change: Change, cx: &mut Context<Desktop>) {
        match change {
            Change::Sleep => {
                if !self.sleeping {
                    self.sleeping = true;
                    cx.notify();
                }
                return;
            }
            Change::Wake => {
                self.sleeping = false;
                let permissions = self.permissions.clone();
                permissions.update(cx, |permissions, cx| permissions.refresh(cx));
                self.rescan_screens();
                self.rescan_spaces();
                self.schedule_screen_settle(cx);
                self.dispatch_reconcile(cx, false);
                cx.notify();
                return;
            }
            other => {
                self.gathered.record(other);
            }
        }
        if self.gathering.is_none() {
            self.gathering = Some(schedule(cx, GATHER, |desktop, cx| {
                desktop.gathering = None;
                desktop.flush(cx);
            }));
        }
    }

    /// Brings a window to the front, as clicking it would.
    pub fn focus(&self, window: &Window) {
        window.focus();
    }

    /// Brings an application forward with all its windows, as its Dock tile would.
    pub fn activate(&self, application: &Application) {
        application.activate();
    }

    pub fn close(&self, window: &Window) {
        window.close();
    }

    pub fn minimize(&self, window: &Window) {
        window.minimize();
    }

    pub fn unminimize(&self, window: &Window) {
        window.unminimize();
    }

    pub fn leave_fullscreen(&self, window: &Window) {
        window.leave_fullscreen();
    }

    pub fn quit(&self, application: &Application) {
        application.quit();
    }

    /// Switches a display to one of its Spaces:
    /// - Full-screen Spaces have no shortcut, so focus the window owning that Space.
    /// - Desktop Spaces use the direct Mission Control shortcut when enabled (or
    ///   transiently enabled and restored afterwards), falling back to enabled
    ///   left/right Space stepping when direct shortcuts are unavailable.
    pub fn switch_to(&self, cx: &mut Context<Desktop>, space: &Space) {
        let fresh_spaces = edged_macos::spaces();
        let Some(target) = fresh_spaces
            .iter()
            .find(|fresh| fresh.id == space.id)
            .cloned()
        else {
            eprintln!("edged: Space {} is gone", space.id);
            return;
        };
        if target.is_current() {
            return;
        }
        if target.kind == SpaceKind::Fullscreen {
            if let Some((_, window)) = self.windows_on(target.id).first() {
                window.focus();
            }
            return;
        }
        let display_spaces: Vec<Space> = fresh_spaces
            .into_iter()
            .filter(|s| s.display_uuid == target.display_uuid)
            .collect();
        let Some(method) = target.prepare_switch(&display_spaces) else {
            // Last resort when no Space shortcut is enabled: focusing a window on
            // the target desktop lets macOS switch to its Space.
            if let Some((_, window)) = self
                .windows_on(target.id)
                .into_iter()
                .find(|(_, w)| !w.is_minimized)
            {
                window.focus();
            } else {
                eprintln!("edged: no shortcut switches to Space {}", target.id);
            }
            return;
        };
        let _ = Timer::new(
            cx,
            SHORTCUT_SETTLE,
            Listener::new(move |app: &mut App| {
                run_space_switch(
                    app,
                    target.clone(),
                    method,
                    Duration::ZERO,
                    Box::new(|_| {}),
                );
            }),
        );
    }

    /// Moves a window on the current Space to another desktop by focusing it,
    /// verifying it is top-most at its title-bar grab point, dragging it across
    /// confirmed Space switch step(s), releasing, and restoring the pointer.
    pub fn move_to_space(&self, cx: &mut Context<Desktop>, window: Window, space: Space) {
        if window.is_minimized || window.is_fullscreen {
            return;
        }
        let fresh_spaces = edged_macos::spaces();
        let Some(target) = fresh_spaces
            .iter()
            .find(|fresh| fresh.id == space.id)
            .cloned()
        else {
            return;
        };
        if target.is_current() {
            return;
        }
        let display_spaces: Vec<Space> = fresh_spaces
            .into_iter()
            .filter(|s| s.display_uuid == target.display_uuid)
            .collect();
        let Some(method) = target.prepare_switch(&display_spaces) else {
            eprintln!("edged: no shortcut switches to Space {}", target.id);
            return;
        };
        let saved_pointer = edged_macos::pointer_location();
        window.focus();
        let this = cx.weak_entity();
        let _ = Timer::new(
            cx,
            HOLD,
            Listener::new(move |app: &mut App| {
                let Some(point) = window.grab() else {
                    edged_macos::finish_switch(method);
                    return;
                };
                let this = this.clone();
                let window = window.clone();
                let target = target.clone();
                let _ = Timer::new(
                    app,
                    HOLD,
                    Listener::new(move |app: &mut App| {
                        let this = this.clone();
                        let window = window.clone();
                        run_space_switch(
                            app,
                            target.clone(),
                            method,
                            SWITCH_SETTLE,
                            Box::new(move |app: &mut App| {
                                window.release(point);
                                if let Some(origin) = saved_pointer {
                                    edged_macos::move_pointer(origin);
                                }
                                if let Some(desktop) = this.upgrade() {
                                    desktop.update(app, |desktop, cx| {
                                        desktop.apply(Change::Spaces, cx)
                                    });
                                }
                            }),
                        );
                    }),
                );
            }),
        );
    }

    /// Other desktops on `window`'s screen that `window` can be moved to via
    /// keyboard Space switching (only for non-minimized, non-fullscreen windows
    /// currently visible on their screen's active Space).
    pub fn movable_destinations(&self, window: &Window) -> Vec<Space> {
        if window.is_fullscreen || window.is_minimized {
            return Vec::new();
        }
        let Some(screen) = self.screen_of(window) else {
            return Vec::new();
        };
        let on_current = self
            .showing_on(screen)
            .is_some_and(|current| window.spaces.contains(&current.id));
        if !on_current {
            return Vec::new();
        }
        let display_spaces: Vec<Space> = self.spaces_of(screen).into_iter().cloned().collect();
        self.desktops_of(screen)
            .into_iter()
            .filter(|space| !window.spaces.contains(&space.id) && space.can_switch(&display_spaces))
            .cloned()
            .collect()
    }

    /// Applications with nothing to switch to, alphabetically: they can only be
    /// activated, not focused window by window.
    pub fn windowless(&self) -> Vec<&AppEntry> {
        let mut entries: Vec<&AppEntry> = self
            .applications
            .iter()
            .filter(|entry| entry.windows.is_empty())
            .collect();
        entries.sort_by_key(|entry| entry.application.name.to_lowercase());
        entries
    }

    /// The screen with this display id, while it is attached.
    pub fn screen(&self, display_id: u32) -> Option<&Screen> {
        self.screens
            .iter()
            .find(|screen| screen.display_id == display_id)
    }

    /// The Spaces of one screen, in Mission Control order.
    ///
    /// When "Displays have separate Spaces" is off (or SkyLight labels the sole
    /// display `"Main"`), falls back to `"Main"` spaces instead of returning empty.
    pub fn spaces_of(&self, screen: &Screen) -> Vec<&Space> {
        let matched: Vec<&Space> = self
            .spaces
            .iter()
            .filter(|space| space.display_uuid == screen.uuid)
            .collect();
        if !matched.is_empty() {
            return matched;
        }
        self.spaces
            .iter()
            .filter(|space| space.display_uuid == MAIN_DISPLAY)
            .collect()
    }

    /// The desktops of one screen a window could move to: every Space of that
    /// screen except full-screen ones, which belong to one window.
    pub fn desktops_of(&self, screen: &Screen) -> Vec<&Space> {
        self.spaces_of(screen)
            .into_iter()
            .filter(|space| space.kind == SpaceKind::Desktop)
            .collect()
    }

    /// The windows on one Space, by title: a window keeps its place whatever
    /// the user does with it, so the hand learns where things are.
    pub fn windows_on(&self, space: SpaceId) -> Vec<(&AppEntry, &Window)> {
        let mut windows: Vec<(&AppEntry, &Window)> = self
            .applications
            .iter()
            .flat_map(|entry| entry.windows.iter().map(move |window| (entry, window)))
            .filter(|(_, window)| window.spaces.contains(&space))
            .collect();
        windows.sort_by(|(left_entry, left), (right_entry, right)| {
            window_order(
                (&left_entry.application.name, &left.title, left.id),
                (&right_entry.application.name, &right.title, right.id),
            )
        });
        windows
    }

    /// The windows on `space` shown by `screen`'s panel.
    ///
    /// When Spaces are unified under `"Main"` across multiple displays, each
    /// screen's panel lists only windows located on that display (with unplaced
    /// windows falling back to the main screen).
    pub fn windows_on_screen(&self, space: &Space, screen: &Screen) -> Vec<(&AppEntry, &Window)> {
        let windows = self.windows_on(space.id);
        if space.display_uuid != MAIN_DISPLAY || self.screens.len() <= 1 {
            return windows;
        }
        windows
            .into_iter()
            .filter(|(_, window)| match self.screen_of(window) {
                Some(owner) => owner.display_id == screen.display_id,
                None => screen.is_main,
            })
            .collect()
    }

    /// A window by its id, whichever application it belongs to.
    pub fn window(&self, id: WindowId) -> Option<&Window> {
        self.applications
            .iter()
            .flat_map(|entry| entry.windows.iter())
            .find(|window| window.id == id)
    }

    /// Whether a Space is the one its display is showing.
    pub fn is_showing(&self, space: &Space) -> bool {
        self.showing.get(&space.display_uuid) == Some(&space.id)
    }

    /// The Space a screen is showing.
    pub fn showing_on(&self, screen: &Screen) -> Option<&Space> {
        let id = self
            .showing
            .get(&screen.uuid)
            .or_else(|| self.showing.get(MAIN_DISPLAY))?;
        self.spaces.iter().find(|space| space.id == *id)
    }

    /// Whether a screen is showing a full-screen window, which is when the
    /// panel keeps out of the way.
    pub fn is_full_screen(&self, screen: &Screen) -> bool {
        self.showing_on(screen)
            .is_some_and(|space| space.kind == SpaceKind::Fullscreen)
    }

    /// The screen a point is on.
    pub fn screen_at(&self, (x, y): (f64, f64)) -> Option<&Screen> {
        self.screens
            .iter()
            .find(|screen| screen.frame.contains(x, y))
    }

    /// The screen a window's centre is on.
    pub fn screen_of(&self, window: &Window) -> Option<&Screen> {
        let x = window.frame.x + window.frame.width / 2.0;
        let y = window.frame.y + window.frame.height / 2.0;
        self.screens
            .iter()
            .find(|screen| screen.frame.contains(x, y))
    }

    /// Applies the gathered deltas incrementally; notifications name *what* to
    /// re-read rather than relying on hash iteration order, and any cross-process
    /// AX/CG work is dispatched to the background worker instead of blocking the
    /// UI thread.
    fn flush(&mut self, cx: &mut Context<Desktop>) {
        let pending = std::mem::take(&mut self.gathered);
        let mut notify = false;
        let mut retain_watchers = false;
        let mut list_pids = pending.list_pids;
        let mut closed_pids = HashSet::new();

        for pid in pending.terminated {
            let before = self.applications.len();
            self.applications
                .retain(|entry| entry.application.pid != pid);
            if self.applications.len() != before {
                self.unresolved.remove(&pid);
                self.list_again.remove(&pid);
                self.clear_slow(cx, pid);
                self.forget_gone_icons();
                retain_watchers = true;
                notify = true;
            }
        }

        for pid in pending.launched {
            if self.ensure_app_by_pid(pid, cx) {
                list_pids.insert(pid);
                notify = true;
            }
        }

        for pid in pending.activated {
            if self.ensure_app_by_pid(pid, cx) {
                list_pids.insert(pid);
                notify = true;
            }
        }

        for (pid, id) in pending.closed_windows {
            if self.remove_window(pid, id) {
                closed_pids.insert(pid);
                notify = true;
            }
        }

        for (pid, id) in pending.refresh_windows {
            self.dispatch_refresh_window(cx, pid, id);
        }

        if pending.spaces {
            self.rescan_spaces();
            self.dispatch_refresh_window_spaces(cx);
            notify = true;
        }

        if pending.screens {
            self.rescan_screens();
            self.schedule_screen_settle(cx);
            notify = true;
        }

        // Reconcile `is_active` and `is_hidden` from live AppKit state at batch end
        // so notification arrival or map order can never invert them.
        if pending.sync_active {
            let (front_pid, active_changed) = self.sync_active_from_frontmost();
            notify |= active_changed;
            if let Some(front_pid) = front_pid {
                match pending.focus_hints.get(&front_pid).copied().flatten() {
                    Some(id) => {
                        if let Some(entry) = self.entry_mut(front_pid)
                            && entry.focused != Some(id)
                        {
                            entry.focused = Some(id);
                            notify = true;
                        }
                    }
                    None if (active_changed || pending.focus_hints.contains_key(&front_pid))
                        && self.entry(front_pid).is_some() =>
                    {
                        self.dispatch_focused(cx, front_pid);
                    }
                    None => {}
                }
            }
        }
        for pid in pending.hidden_pids {
            if let Some(entry) = self.entry_mut(pid)
                && entry.application.refresh_hidden()
            {
                notify = true;
            }
        }

        for pid in closed_pids {
            self.follow_pid(pid);
        }
        if retain_watchers {
            self.retain_watchers();
        }
        for pid in list_pids {
            self.dispatch_list_windows(cx, pid);
        }
        if pending.full_reconcile {
            self.dispatch_reconcile(cx, false);
        }
        if notify {
            cx.notify();
        }
    }

    /// Reads the initial application list on startup or explicit Refresh.
    fn sync_applications_initial(&mut self, cx: &mut Context<Desktop>) {
        let mut previous: HashMap<i32, AppEntry> = self
            .applications
            .drain(..)
            .map(|entry| (entry.application.pid, entry))
            .collect();
        let mut arrived = Vec::new();
        self.applications = edged_macos::running_applications()
            .into_iter()
            .map(|application| match previous.remove(&application.pid) {
                Some(mut entry) => {
                    entry.application = application;
                    entry
                }
                None => {
                    arrived.push(application.pid);
                    self.entry_for(application)
                }
            })
            .collect();
        let living = self.pids();
        self.unresolved.retain(|pid, _| living.contains(pid));
        self.retain_slow(cx, &living);
        for pid in arrived {
            self.queue_icon(cx, pid);
        }
        self.forget_gone_icons();
    }

    /// Inserts a single regular application by PID if not already tracked.
    fn ensure_app_by_pid(&mut self, pid: i32, cx: &mut Context<Desktop>) -> bool {
        if self.entry(pid).is_some() {
            return false;
        }
        let Some(application) = edged_macos::application_for_pid(pid) else {
            return false;
        };
        self.applications.push(self.entry_for(application));
        self.queue_icon(cx, pid);
        true
    }

    /// Updates `is_active` across tracked apps using a single O(1) `frontmostApplication`
    /// call rather than enumerating every running application. Returns `(frontmost_pid, changed)`.
    fn sync_active_from_frontmost(&mut self) -> (Option<i32>, bool) {
        let front = edged_macos::frontmost_pid();
        let mut changed = false;
        for entry in &mut self.applications {
            let active = front == Some(entry.application.pid);
            if entry.application.is_active != active {
                entry.application.is_active = active;
                if !active {
                    entry.focused = None;
                }
                changed = true;
            }
        }
        (front, changed)
    }

    /// Dispatches an off-thread `AXWindows` listing for `pid`, reading the
    /// WindowServer snapshot *after* the application answers so a window that
    /// appeared mid-list is never filtered out as unknown.
    fn dispatch_list_windows(&mut self, cx: &mut Context<Desktop>, pid: i32) {
        let Some(entry) = self.entry(pid) else {
            return;
        };
        if self.in_flight_lists.contains(&pid) {
            self.list_again.insert(pid);
            return;
        }
        if self
            .slow
            .get(&pid)
            .is_some_and(|until| Instant::now() < *until)
        {
            return;
        }
        let hidden = entry.application.is_hidden;
        let queried_focused = entry.application.is_active;
        self.in_flight_lists.insert(pid);
        let this = cx.weak_entity();
        let fut = self.worker.run(move || {
            let started = Instant::now();
            let listed = edged_macos::listed_windows(pid);
            let focused = queried_focused
                .then(|| edged_macos::focused_window_of(pid))
                .flatten();
            let elapsed = started.elapsed();
            let expected = edged_macos::window_ids_by_process()
                .map(|mut all| all.remove(&pid).unwrap_or_default());
            let trusted = edged_macos::is_trusted();
            (expected, listed, focused, elapsed, trusted)
        });
        cx.spawn(async move |cx| {
            let result = fut.await;
            let Some(desktop) = this.upgrade() else {
                return;
            };
            cx.update(|app| {
                desktop.update(app, |desktop, cx| match result {
                    Some((expected, listed, focused, elapsed, trusted)) => {
                        desktop.finish_list_windows(
                            cx,
                            pid,
                            expected,
                            hidden,
                            listed,
                            queried_focused,
                            focused,
                            elapsed,
                            trusted,
                        );
                    }
                    None => {
                        desktop.in_flight_lists.remove(&pid);
                        desktop.list_again.remove(&pid);
                    }
                });
            });
        });
    }

    /// Leaves a process that answered late alone for an exponential backoff
    /// starting at [`SLOW_FIRST_REST`], then retries it automatically off-thread
    /// so newly launched apps and busy window openings appear promptly.
    fn ask_again_later(&mut self, cx: &mut Context<Desktop>, pid: i32) {
        if self.entry(pid).is_none() {
            return;
        }
        let streak = self.slow_streak.entry(pid).or_insert(0);
        let rest = slow_backoff_delay(*streak);
        *streak = streak.saturating_add(1);
        self.slow.insert(pid, Instant::now() + rest);
        if let Some(old) = self.retry_timers.remove(&pid) {
            old.cancel(cx);
        }
        let timer = schedule(cx, rest, move |desktop, cx| {
            desktop.retry_timers.remove(&pid);
            desktop.slow.remove(&pid);
            if !desktop.sleeping {
                desktop.dispatch_list_windows(cx, pid);
            }
        });
        self.retry_timers.insert(pid, timer);
    }

    fn clear_slow(&mut self, cx: &mut Context<Desktop>, pid: i32) {
        self.slow.remove(&pid);
        self.slow_streak.remove(&pid);
        if let Some(timer) = self.retry_timers.remove(&pid) {
            timer.cancel(cx);
        }
    }

    fn retain_slow(&mut self, cx: &mut Context<Desktop>, living: &HashSet<i32>) {
        self.list_again.retain(|pid| living.contains(pid));
        self.slow.retain(|pid, _| living.contains(pid));
        self.slow_streak.retain(|pid, _| living.contains(pid));
        let gone: Vec<i32> = self
            .retry_timers
            .keys()
            .copied()
            .filter(|pid| !living.contains(pid))
            .collect();
        for pid in gone {
            if let Some(timer) = self.retry_timers.remove(&pid) {
                timer.cancel(cx);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_list_windows(
        &mut self,
        cx: &mut Context<Desktop>,
        pid: i32,
        expected: Option<HashSet<WindowId>>,
        hidden: bool,
        listed: Vec<Window>,
        queried_focused: bool,
        focused: Option<WindowId>,
        elapsed: Duration,
        trusted: bool,
    ) {
        self.in_flight_lists.remove(&pid);
        let is_slow = elapsed > SLOW;
        if is_slow {
            self.ask_again_later(cx, pid);
        }
        let Some(expected) = expected else {
            if self.list_again.remove(&pid) && !is_slow {
                self.ask_again_later(cx, pid);
            }
            return;
        };
        let Some(entry) = self.entry_mut(pid) else {
            return;
        };
        // The window server's list is the judge of what is a window: accessibility
        // also reports the ones an application keeps ordered out. Only a hidden
        // application's windows are taken on accessibility's word, since the server
        // has none of them while the application is hidden.
        let listed: Vec<Window> = listed
            .into_iter()
            .filter(|window| hidden || expected.contains(&window.id))
            .collect();
        let listed_ids: HashSet<WindowId> = listed.iter().map(|window| window.id).collect();
        let mut windows = listed;
        for mut window in entry.windows.drain(..) {
            if !listed_ids.contains(&window.id) && expected.contains(&window.id) {
                if window.spaces.is_empty() {
                    window.refresh_spaces();
                }
                windows.push(window);
            }
        }
        entry.windows = windows;
        if queried_focused && entry.application.is_active {
            entry.focused = focused;
        }
        // WindowServer assigns a new window to its Space tens of milliseconds after
        // the app reports it; until then its `spaces` is empty and no Space section
        // would draw it, so schedule a short backoff re-list.
        let unplaced = !hidden
            && entry
                .windows
                .iter()
                .any(|window| window.spaces.is_empty() && !window.is_minimized);
        let known = entry.window_ids();
        let missing: HashSet<WindowId> = expected.difference(&known).copied().collect();
        let worth_walking = self
            .unresolved
            .get(&pid)
            .is_none_or(|unresolved| !missing.is_subset(unresolved));
        let walking = trusted && !is_slow && !missing.is_empty() && worth_walking;
        if walking {
            self.dispatch_walk_step(cx, pid, expected, 0);
        }
        // Clear backoff only once nothing remains to place or walk: a quick list
        // followed by a walk timeout would otherwise reset the streak every time.
        if unplaced && !is_slow {
            self.ask_again_later(cx, pid);
        } else if !is_slow && !walking {
            self.clear_slow(cx, pid);
        }
        if self.list_again.remove(&pid) && !is_slow {
            self.dispatch_list_windows(cx, pid);
        }
        // Only register AX observers for a process that just answered promptly;
        // an unresponsive app stays out of main-thread `AXObserverAddNotification`.
        if !is_slow {
            self.follow_pid(pid);
        }
        cx.notify();
    }

    /// Dispatches one bounded off-thread element-id walk chunk (`WALK_BUDGET`)
    /// so other apps' refreshes and badges are interleaved between chunks and a
    /// timed-out process aborts immediately without stalling the worker.
    fn dispatch_walk_step(
        &mut self,
        cx: &mut Context<Desktop>,
        pid: i32,
        expected: HashSet<WindowId>,
        mut cursor: u64,
    ) {
        if self.in_flight_walks.contains(&pid) {
            return;
        }
        if self
            .slow
            .get(&pid)
            .is_some_and(|until| Instant::now() < *until)
        {
            return;
        }
        if self.entry(pid).is_none() {
            return;
        }
        self.in_flight_walks.insert(pid);
        let this = cx.weak_entity();
        let fut = self.worker.run(move || {
            let step = edged_macos::walk_step(pid, &mut cursor, WALK_BUDGET);
            (cursor, step)
        });
        cx.spawn(async move |cx| {
            let result = fut.await;
            let Some(desktop) = this.upgrade() else {
                return;
            };
            cx.update(|app| {
                desktop.update(app, |desktop, cx| match result {
                    Some((next_cursor, step)) => {
                        desktop.finish_walk_step(cx, pid, expected, next_cursor, step);
                    }
                    None => {
                        desktop.in_flight_walks.remove(&pid);
                    }
                });
            });
        });
    }

    fn finish_walk_step(
        &mut self,
        cx: &mut Context<Desktop>,
        pid: i32,
        expected: HashSet<WindowId>,
        next_cursor: u64,
        step: WalkStep,
    ) {
        self.in_flight_walks.remove(&pid);
        let relevant: Vec<Window> = step
            .found
            .into_iter()
            .filter(|window| expected.contains(&window.id))
            .collect();
        let changed = !relevant.is_empty();
        if changed {
            self.add_windows(pid, relevant);
        }
        if step.timed_out {
            self.ask_again_later(cx, pid);
            if changed {
                cx.notify();
            }
            return;
        }
        if changed {
            self.follow_pid(pid);
            cx.notify();
        }
        let Some(entry) = self.entry(pid) else {
            return;
        };
        let known = entry.window_ids();
        if expected.is_subset(&known) {
            self.unresolved.remove(&pid);
            if should_clear_slow_after_walk(self.retry_timers.contains_key(&pid)) {
                self.clear_slow(cx, pid);
            }
        } else if step.done {
            self.unresolved
                .insert(pid, expected.difference(&known).copied().collect());
            if should_clear_slow_after_walk(self.retry_timers.contains_key(&pid)) {
                self.clear_slow(cx, pid);
            }
        } else {
            self.dispatch_walk_step(cx, pid, expected, next_cursor);
        }
    }

    /// Refreshes one existing window off the main thread, removing it only when
    /// Accessibility confirms the element is genuinely gone (`RefreshOutcome::Gone`).
    fn dispatch_refresh_window(&mut self, cx: &mut Context<Desktop>, pid: i32, id: WindowId) {
        if self.in_flight_refreshes.contains(&(pid, id)) {
            return;
        }
        let Some(mut window) = self
            .entry(pid)
            .and_then(|entry| entry.windows.iter().find(|w| w.id == id))
            .cloned()
        else {
            return;
        };
        self.in_flight_refreshes.insert((pid, id));
        let this = cx.weak_entity();
        let fut = self.worker.run(move || {
            let outcome = window.refresh();
            (outcome, window)
        });
        cx.spawn(async move |cx| {
            let result = fut.await;
            let Some(desktop) = this.upgrade() else {
                return;
            };
            cx.update(|app| {
                desktop.update(app, |desktop, cx| {
                    desktop.in_flight_refreshes.remove(&(pid, id));
                    let Some((outcome, window)) = result else {
                        return;
                    };
                    match outcome {
                        RefreshOutcome::Fresh => {
                            if let Some(entry) = desktop.entry_mut(pid)
                                && let Some(slot) = entry.windows.iter_mut().find(|w| w.id == id)
                            {
                                *slot = window;
                                cx.notify();
                            }
                        }
                        RefreshOutcome::Gone => {
                            if desktop.remove_window(pid, id) {
                                desktop.follow_pid(pid);
                                cx.notify();
                            }
                        }
                        RefreshOutcome::NoAnswer => {}
                    }
                });
            });
        });
    }

    /// Queries the focused window of `pid` off the main thread.
    fn dispatch_focused(&mut self, cx: &mut Context<Desktop>, pid: i32) {
        let this = cx.weak_entity();
        let fut = self.worker.run(move || edged_macos::focused_window_of(pid));
        cx.spawn(async move |cx| {
            let Some(focused) = fut.await else {
                return;
            };
            let Some(desktop) = this.upgrade() else {
                return;
            };
            cx.update(|app| {
                desktop.update(app, |desktop, cx| {
                    if let Some(entry) = desktop.entry_mut(pid)
                        && entry.application.is_active
                        && entry.focused != focused
                    {
                        entry.focused = focused;
                        cx.notify();
                    }
                });
            });
        });
    }

    /// Refreshes Space membership for all tracked windows off the main thread.
    fn dispatch_refresh_window_spaces(&mut self, cx: &mut Context<Desktop>) {
        let mut windows: Vec<Window> = self
            .applications
            .iter()
            .flat_map(|entry| entry.windows.iter().cloned())
            .collect();
        if windows.is_empty() {
            return;
        }
        let this = cx.weak_entity();
        let fut = self.worker.run(move || {
            for window in &mut windows {
                window.refresh_spaces();
            }
            windows
                .into_iter()
                .map(|w| (w.id, w.spaces))
                .collect::<HashMap<WindowId, Vec<SpaceId>>>()
        });
        cx.spawn(async move |cx| {
            let Some(updated) = fut.await else {
                return;
            };
            let Some(desktop) = this.upgrade() else {
                return;
            };
            cx.update(|app| {
                desktop.update(app, |desktop, cx| {
                    let mut changed = false;
                    for entry in &mut desktop.applications {
                        for window in &mut entry.windows {
                            if let Some(spaces) = updated.get(&window.id)
                                && window.spaces != *spaces
                            {
                                window.spaces = spaces.clone();
                                changed = true;
                            }
                        }
                    }
                    if changed {
                        cx.notify();
                    }
                });
            });
        });
    }

    /// Lightweight safety-net reconciliation: checks permission state, syncs
    /// Mission Control Spaces, drops terminated processes locally, and compares
    /// window server state off the main thread without calling `running_applications()`.
    fn dispatch_reconcile(&mut self, cx: &mut Context<Desktop>, force_list_all: bool) {
        if self.reconcile_in_flight {
            return;
        }
        self.reconcile_in_flight = true;
        let this = cx.weak_entity();
        let fut = self.worker.run(edged_macos::window_ids_by_process);
        cx.spawn(async move |cx| {
            let result = fut.await;
            let Some(desktop) = this.upgrade() else {
                return;
            };
            cx.update(|app| {
                desktop.update(app, |desktop, cx| match result {
                    Some(expected) => desktop.finish_reconcile(cx, expected, force_list_all),
                    None => desktop.reconcile_in_flight = false,
                });
            });
        });
    }

    fn finish_reconcile(
        &mut self,
        cx: &mut Context<Desktop>,
        expected: Option<HashMap<i32, HashSet<WindowId>>>,
        force_list_all: bool,
    ) {
        self.reconcile_in_flight = false;
        let mut changed = false;

        // Drop terminated apps and apps that switched back to accessory/background
        // policy (O(1) properties on the retained `NSRunningApplication` handle).
        let before_apps = self.applications.len();
        self.applications
            .retain(|entry| !entry.application.has_terminated() && entry.application.is_regular());
        if self.applications.len() != before_apps {
            let living = self.pids();
            self.unresolved.retain(|pid, _| living.contains(pid));
            self.retain_slow(cx, &living);
            self.forget_gone_icons();
            changed = true;
        }
        self.retain_watchers();

        // If WindowServer failed to return a window list, skip window reconciliation
        // rather than clearing known windows.
        let Some(expected) = expected else {
            if changed {
                cx.notify();
            }
            return;
        };

        // Pick up any regular app with windows that somehow missed launch notification.
        let unknown_pids: Vec<i32> = expected
            .keys()
            .copied()
            .filter(|pid| self.entry(*pid).is_none())
            .collect();
        for pid in unknown_pids {
            if self.ensure_app_by_pid(pid, cx) {
                changed = true;
            }
        }

        let trusted = self.permissions.read(cx).accessibility;
        let watcher = self.watcher.borrow();
        let to_list: Vec<i32> = self
            .applications
            .iter()
            .filter_map(|entry| {
                let pid = entry.application.pid;
                let want = expected.get(&pid).cloned().unwrap_or_default();
                let known = entry.window_ids();
                should_list_on_reconcile(
                    &known,
                    &want,
                    self.unresolved.get(&pid),
                    entry.application.is_hidden,
                    force_list_all,
                    trusted,
                    watcher.is_complete(pid),
                )
                .then_some(pid)
            })
            .collect();
        drop(watcher);

        for pid in to_list {
            self.dispatch_list_windows(cx, pid);
        }

        if changed {
            cx.notify();
        }
    }

    fn reconcile(&mut self, cx: &mut Context<Desktop>) {
        if self.sleeping {
            return;
        }
        let permissions = self.permissions.clone();
        permissions.update(cx, |permissions, cx| permissions.refresh(cx));

        let spaces_before = self.spaces.clone();
        let showing_before = self.showing.clone();
        self.rescan_spaces();
        if self.spaces != spaces_before || self.showing != showing_before {
            self.dispatch_refresh_window_spaces(cx);
            cx.notify();
        }
        self.dispatch_reconcile(cx, false);
    }

    fn schedule_reconcile(&mut self, cx: &mut Context<Desktop>) {
        self.reconciling = Some(schedule(cx, RECONCILE, |desktop, cx| {
            desktop.reconcile(cx);
            desktop.schedule_reconcile(cx);
        }));
    }

    /// Reads Dock badges off the main thread, telling observers only when one changed.
    fn schedule_badges(&mut self, cx: &mut Context<Desktop>) {
        self.badge_poll = Some(schedule(cx, BADGE_POLL, |desktop, cx| {
            if !desktop.sleeping {
                desktop.dispatch_badges(cx);
            }
            desktop.schedule_badges(cx);
        }));
    }

    fn dispatch_badges(&mut self, cx: &mut Context<Desktop>) {
        if self.badges_in_flight {
            return;
        }
        let Some(dock_pid) = self.dock_pid.or_else(|| {
            self.dock_pid = edged_macos::dock_pid();
            self.dock_pid
        }) else {
            return;
        };
        self.badges_in_flight = true;
        let this = cx.weak_entity();
        let fut = self
            .worker
            .run(move || edged_macos::badges_for_pid(dock_pid));
        cx.spawn(async move |cx| {
            let result = fut.await;
            let Some(desktop) = this.upgrade() else {
                return;
            };
            cx.update(|app| {
                desktop.update(app, |desktop, cx| {
                    desktop.badges_in_flight = false;
                    let Some(badges) = result else {
                        return;
                    };
                    if badges.is_empty() {
                        // Re-check Dock PID next cycle in case Dock restarted.
                        desktop.dock_pid = None;
                    }
                    if desktop.apply_badges(badges) {
                        cx.notify();
                    }
                });
            });
        });
    }

    fn apply_badges(&mut self, badges: HashMap<String, String>) -> bool {
        self.badges = badges;
        let mut changed = false;
        for entry in &mut self.applications {
            let badge = badge_of(&entry.application, &self.badges);
            if entry.badge != badge {
                entry.badge = badge;
                changed = true;
            }
        }
        changed
    }

    fn queue_icon(&mut self, cx: &mut Context<Desktop>, pid: i32) {
        if !self.icon_jobs.contains(&pid) {
            self.icon_jobs.push_back(pid);
        }
        if self.icon_timer.is_none() {
            self.icon_timer = Some(schedule(cx, Duration::ZERO, |desktop, cx| {
                desktop.drain_icons(cx);
            }));
        }
    }

    fn drain_icons(&mut self, cx: &mut Context<Desktop>) {
        let started = Instant::now();
        let mut changed = false;
        while let Some(pid) = self.icon_jobs.pop_front() {
            changed |= self.load_icon(pid);
            if started.elapsed() >= ICON_SLICE {
                break;
            }
        }
        if changed {
            cx.notify();
        }
        if self.icon_jobs.is_empty() {
            self.icon_timer = None;
        } else {
            self.icon_timer = Some(schedule(cx, Duration::ZERO, |desktop, cx| {
                desktop.drain_icons(cx);
            }));
        }
    }

    fn add_windows(&mut self, pid: i32, found: Vec<Window>) {
        let Some(entry) = self.entry_mut(pid) else {
            return;
        };
        let known = entry.window_ids();
        entry.windows.extend(
            found
                .into_iter()
                .filter(|window| !known.contains(&window.id)),
        );
    }

    /// Drops a window macOS reported destroyed: the application is back among
    /// the windowless ones at once when it was the last.
    fn remove_window(&mut self, pid: i32, id: WindowId) -> bool {
        let Some(entry) = self.entry_mut(pid) else {
            return false;
        };
        let before = entry.windows.len();
        entry.windows.retain(|window| window.id != id);
        entry.windows.len() != before
    }

    fn load_icon(&mut self, pid: i32) -> bool {
        let Some(entry) = self.entry(pid) else {
            return false;
        };
        if entry.icon.is_some() {
            return false;
        }
        let key = entry.icon_key();
        let icon = match self.icons.get(&key) {
            Some(icon) => Arc::clone(icon),
            None => {
                let Some(png) = entry.application.icon_png(ICON_PIXELS) else {
                    return false;
                };
                let png: Arc<[u8]> = Arc::from(png);
                self.icons.insert(key, Arc::clone(&png));
                png
            }
        };
        if let Some(entry) = self.entry_mut(pid) {
            entry.icon = Some(icon);
        }
        true
    }

    fn rescan_screens(&mut self) {
        self.screens = edged_macos::screens();
        self.screen_revision = self.screen_revision.wrapping_add(1);
    }

    /// Re-reads screens shortly after a wake or display reconfiguration so panels
    /// converge even if `NSScreen::screens()` was still settling during the first event.
    fn schedule_screen_settle(&mut self, cx: &mut Context<Desktop>) {
        if let Some(timer) = self.screen_settle.take() {
            timer.cancel(cx);
        }
        self.screen_settle = Some(schedule(cx, SCREEN_SETTLE, |desktop, cx| {
            desktop.screen_settle = None;
            desktop.rescan_screens();
            desktop.rescan_spaces();
            cx.notify();
        }));
    }

    fn rescan_spaces(&mut self) {
        let Some(spaces) = edged_macos::spaces_checked() else {
            return;
        };
        self.spaces = spaces;
        self.showing = self
            .spaces
            .iter()
            .map(|space| space.display_uuid.clone())
            .collect::<HashSet<String>>()
            .into_iter()
            .map(|uuid| {
                let current = edged_macos::current_space(&uuid);
                (uuid, current)
            })
            .collect();
    }

    /// The processes the panel lists, for the watcher to follow.
    fn pids(&self) -> HashSet<i32> {
        self.applications
            .iter()
            .map(|entry| entry.application.pid)
            .collect()
    }

    /// Drops AX observers for processes that are no longer tracked.
    fn retain_watchers(&self) {
        self.watcher.borrow_mut().retain(&self.pids());
    }

    /// Registers AX observers for one specific application and its current
    /// windows without touching any other process.
    fn follow_pid(&self, pid: i32) {
        if let Some(entry) = self.entry(pid) {
            self.watcher
                .borrow_mut()
                .watch(&entry.application, &entry.windows);
        }
    }

    /// An application as first seen: no windows and no icon yet, both queued.
    fn entry_for(&self, application: Application) -> AppEntry {
        AppEntry {
            focused: None,
            badge: badge_of(&application, &self.badges),
            icon: self.icons.get(&icon_key(&application)).map(Arc::clone),
            windows: Vec::new(),
            application,
        }
    }

    fn entry(&self, pid: i32) -> Option<&AppEntry> {
        self.applications
            .iter()
            .find(|entry| entry.application.pid == pid)
    }

    fn entry_mut(&mut self, pid: i32) -> Option<&mut AppEntry> {
        self.applications
            .iter_mut()
            .find(|entry| entry.application.pid == pid)
    }

    fn forget_gone_icons(&mut self) {
        let keys: HashSet<String> = self
            .applications
            .iter()
            .map(|entry| entry.icon_key())
            .collect();
        self.icons.retain(|key, _| keys.contains(key));
    }
}

type SpaceCallback = Box<dyn FnOnce(&mut App)>;
type SpaceArrivedCallback = Box<dyn FnOnce(&mut App, bool)>;

/// Computes a fresh step-by-step Space plan at the moment a direct shortcut
/// fails to arrive, avoiding stale direction/count from an earlier click.
fn fresh_step_fallback(target: &Space) -> Option<(Space, SwitchMethod, i32, usize)> {
    let fresh_spaces = edged_macos::spaces_checked()?;
    let fresh_target = fresh_spaces.iter().find(|s| s.id == target.id)?.clone();
    if fresh_target.is_current() {
        return None;
    }
    let display_spaces: Vec<Space> = fresh_spaces
        .into_iter()
        .filter(|s| s.display_uuid == fresh_target.display_uuid)
        .collect();
    let method @ SwitchMethod::Step { hotkey, count } =
        fresh_target.step_method(&display_spaces)?
    else {
        return None;
    };
    Some((fresh_target, method, hotkey, count))
}

/// Drives a prepared Space switch to completion: direct shortcuts press once
/// and confirm arrival (recomputing a fresh left/right step plan if the direct
/// hotkey fails to switch); multi-step switches press one step at a time,
/// confirming `current_space` changed before sending the next step (with a
/// bounded per-step timeout so a held mouse button is always released).
fn run_space_switch(
    app: &mut App,
    target: Space,
    method: SwitchMethod,
    settle: Duration,
    on_done: SpaceCallback,
) {
    match method {
        SwitchMethod::Direct { hotkey, .. } => {
            let origin_space = edged_macos::current_space(&target.display_uuid);
            if !edged_macos::press_hotkey(hotkey) {
                edged_macos::finish_switch(method);
                if let Some((fresh_target, step_method, hotkey, count)) =
                    fresh_step_fallback(&target)
                {
                    step_space_switch(
                        app,
                        fresh_target,
                        step_method,
                        hotkey,
                        count,
                        settle,
                        on_done,
                    );
                } else {
                    eprintln!("edged: failed to post shortcut for Space {}", target.id);
                    on_done(app);
                }
                return;
            }
            let target_for_cb = target.clone();
            wait_for_space_change(
                app,
                target.display_uuid.clone(),
                None,
                Some(target.id),
                Instant::now() + STEP_TIMEOUT,
                Box::new(move |app, arrived| {
                    if arrived {
                        finish_after_settle(app, method, settle, on_done);
                        return;
                    }
                    edged_macos::finish_switch(method);
                    let current = edged_macos::current_space(&target_for_cb.display_uuid);
                    if current == target_for_cb.id {
                        finish_after_settle(app, method, settle, on_done);
                    } else if current == origin_space
                        && let Some((fresh_target, step_method, hotkey, count)) =
                            fresh_step_fallback(&target_for_cb)
                    {
                        step_space_switch(
                            app,
                            fresh_target,
                            step_method,
                            hotkey,
                            count,
                            settle,
                            on_done,
                        );
                    } else {
                        if current == origin_space {
                            eprintln!(
                                "edged: Space {} direct switch did not arrive",
                                target_for_cb.id
                            );
                        }
                        on_done(app);
                    }
                }),
            );
        }
        SwitchMethod::Step { hotkey, count } => {
            step_space_switch(app, target, method, hotkey, count, settle, on_done);
        }
    }
}

fn step_space_switch(
    app: &mut App,
    target: Space,
    method: SwitchMethod,
    hotkey: i32,
    remaining: usize,
    settle: Duration,
    on_done: SpaceCallback,
) {
    if target.is_current() {
        finish_after_settle(app, method, settle, on_done);
        return;
    }
    if remaining == 0 {
        eprintln!(
            "edged: Space {} step sequence ended without reaching target",
            target.id
        );
        finish_after_settle(app, method, Duration::ZERO, on_done);
        return;
    }
    let before = edged_macos::current_space(&target.display_uuid);
    if !edged_macos::press_hotkey(hotkey) {
        eprintln!(
            "edged: failed to post step shortcut for Space {}",
            target.id
        );
        finish_after_settle(app, method, Duration::ZERO, on_done);
        return;
    }
    let display = target.display_uuid.clone();
    wait_for_space_change(
        app,
        display,
        Some(before),
        None,
        Instant::now() + STEP_TIMEOUT,
        Box::new(move |app, changed| {
            if !changed {
                eprintln!("edged: Space {} step timed out", target.id);
                finish_after_settle(app, method, Duration::ZERO, on_done);
            } else {
                step_space_switch(app, target, method, hotkey, remaining - 1, settle, on_done);
            }
        }),
    );
}

fn wait_for_space_change(
    app: &mut App,
    display_uuid: String,
    from: Option<SpaceId>,
    until: Option<SpaceId>,
    deadline: Instant,
    done: SpaceArrivedCallback,
) {
    let current = edged_macos::current_space(&display_uuid);
    let arrived = match (from, until) {
        (_, Some(target)) => current == target,
        (Some(before), None) => current != before,
        (None, None) => true,
    };
    if arrived {
        done(app, true);
        return;
    }
    if Instant::now() >= deadline {
        done(app, false);
        return;
    }
    let done = RefCell::new(Some(done));
    let _ = Timer::new(
        app,
        STEP_POLL,
        Listener::new(move |app: &mut App| {
            if let Some(done) = done.borrow_mut().take() {
                wait_for_space_change(app, display_uuid.clone(), from, until, deadline, done);
            }
        }),
    );
}

fn finish_after_settle(
    app: &mut App,
    method: SwitchMethod,
    settle: Duration,
    on_done: SpaceCallback,
) {
    if settle.is_zero() {
        edged_macos::finish_switch(method);
        on_done(app);
        return;
    }
    let on_done = RefCell::new(Some(on_done));
    let _ = Timer::new(
        app,
        settle,
        Listener::new(move |app: &mut App| {
            edged_macos::finish_switch(method);
            if let Some(on_done) = on_done.borrow_mut().take() {
                on_done(app);
            }
        }),
    );
}

/// A timer that runs `run` on the desktop once, if the desktop is still there.
fn schedule(
    cx: &mut Context<Desktop>,
    delay: Duration,
    run: impl Fn(&mut Desktop, &mut Context<Desktop>) + 'static,
) -> Timer {
    let this = cx.weak_entity();
    Timer::new(
        cx,
        delay,
        Listener::new(move |app: &mut App| {
            if let Some(desktop) = this.upgrade() {
                desktop.update(app, |desktop, cx| run(desktop, cx));
            }
        }),
    )
}

/// A watcher whose every change reaches the desktop at the app's next
/// checkpoint: macOS delivers notifications outside any event the host
/// drives, sometimes while the app is busy, as during a menu.
fn watcher_for(this: WeakEntity<Desktop>, async_app: AsyncApp) -> Rc<RefCell<Watcher>> {
    Rc::new(RefCell::new(Watcher::new(move |change| {
        let this = this.clone();
        async_app.post(move |app| {
            if let Some(desktop) = this.upgrade() {
                desktop.update(app, |desktop, cx| desktop.apply(change, cx));
            }
        });
    })))
}

/// Windows by application, then by title within one, so an application's windows sit
/// together whatever they are called.
fn window_order(left: (&str, &str, WindowId), right: (&str, &str, WindowId)) -> Ordering {
    left.0
        .to_lowercase()
        .cmp(&right.0.to_lowercase())
        .then_with(|| title_order((left.1, left.2), (right.1, right.2)))
}

fn title_order(left: (&str, WindowId), right: (&str, WindowId)) -> Ordering {
    left.0
        .to_lowercase()
        .cmp(&right.0.to_lowercase())
        .then_with(|| left.1.cmp(&right.1))
}

fn icon_key(application: &Application) -> String {
    application
        .bundle_path
        .clone()
        .unwrap_or_else(|| application.pid.to_string())
}

fn badge_of(application: &Application, badges: &HashMap<String, String>) -> Option<String> {
    let path = application.bundle_path.as_deref()?;
    badges.get(path.trim_end_matches('/')).cloned()
}

/// Whether finishing a token walk should clear backoff state for a process:
/// keep any active retry timer (for example, scheduled for an unplaced new
/// window whose Space has not been assigned yet) so that retry clears it later.
fn should_clear_slow_after_walk(has_pending_retry: bool) -> bool {
    !has_pending_retry
}

/// Exponential backoff delay for a process that answered late (`streak` consecutive
/// timeouts): doubles from [`SLOW_FIRST_REST`] (250 ms) up to [`SLOW_REST`] (30 s).
fn slow_backoff_delay(streak: u32) -> Duration {
    (SLOW_FIRST_REST * 2u32.pow(streak.min(7))).min(SLOW_REST)
}

/// Pure reconciliation predicate deciding whether a process needs an off-thread
/// `AXWindows` re-list during safety-net reconciliation.
fn should_list_on_reconcile(
    known: &HashSet<WindowId>,
    want: &HashSet<WindowId>,
    unresolved: Option<&HashSet<WindowId>>,
    is_hidden: bool,
    force_list_all: bool,
    trusted: bool,
    observer_complete: bool,
) -> bool {
    if force_list_all || (trusted && !observer_complete) {
        return true;
    }
    let missing: HashSet<WindowId> = want.difference(known).copied().collect();
    let stale = !is_hidden && !known.is_subset(want);
    let settled = unresolved.is_some_and(|unresolved| missing.is_subset(unresolved));
    stale || (!missing.is_empty() && !settled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(slice: &[WindowId]) -> HashSet<WindowId> {
        slice.iter().copied().collect()
    }

    #[test]
    fn windows_order_by_application_before_title() {
        assert_eq!(
            window_order(("Safari", "Apple", 1), ("Finder", "Zebra", 2)),
            Ordering::Greater
        );
        assert_eq!(
            window_order(("finder", "b", 1), ("Finder", "a", 2)),
            Ordering::Greater
        );
    }

    #[test]
    fn windows_order_by_title_whatever_their_case_and_by_id_when_titled_alike() {
        assert_eq!(title_order(("alpha", 2), ("Beta", 1)), Ordering::Less);
        assert_eq!(title_order(("Beta", 1), ("alpha", 2)), Ordering::Greater);
        assert_eq!(title_order(("Same", 5), ("same", 3)), Ordering::Greater);
        assert_eq!(title_order(("Same", 3), ("same", 3)), Ordering::Equal);
    }

    #[test]
    fn reconcile_lists_stale_missing_and_incomplete_trusted_observers_only() {
        // Matching known and want, complete observer -> skip.
        assert!(!should_list_on_reconcile(
            &ids(&[1, 2]),
            &ids(&[1, 2]),
            None,
            false,
            false,
            true,
            true,
        ));
        // Incomplete observer with Accessibility granted -> list to recover observer.
        assert!(should_list_on_reconcile(
            &ids(&[1]),
            &ids(&[1]),
            None,
            false,
            false,
            true,
            false,
        ));
        // Incomplete observer WITHOUT Accessibility -> do not spam re-lists.
        assert!(!should_list_on_reconcile(
            &ids(&[1]),
            &ids(&[1]),
            None,
            false,
            false,
            false,
            false,
        ));
        // Missing window already settled in unresolved -> skip.
        assert!(!should_list_on_reconcile(
            &ids(&[1]),
            &ids(&[1, 2]),
            Some(&ids(&[2])),
            false,
            false,
            true,
            true,
        ));
        // Hidden app retains its windows even though WindowServer reports empty.
        assert!(!should_list_on_reconcile(
            &ids(&[1]),
            &ids(&[]),
            None,
            true,
            false,
            true,
            true,
        ));
        // Visible app with stale window no longer in WindowServer -> re-list.
        assert!(should_list_on_reconcile(
            &ids(&[1, 2]),
            &ids(&[1]),
            None,
            false,
            false,
            true,
            true,
        ));
    }

    #[test]
    fn slow_backoff_doubles_from_250ms_and_caps_at_30s() {
        assert_eq!(slow_backoff_delay(0), Duration::from_millis(250));
        assert_eq!(slow_backoff_delay(1), Duration::from_millis(500));
        assert_eq!(slow_backoff_delay(2), Duration::from_secs(1));
        assert_eq!(slow_backoff_delay(3), Duration::from_secs(2));
        assert_eq!(slow_backoff_delay(7), Duration::from_secs(30));
        assert_eq!(slow_backoff_delay(99), Duration::from_secs(30));
    }

    #[test]
    fn pending_changes_preserve_latest_focus_and_coalesce_lifecycle_deltas() {
        let mut pending = PendingChanges::default();
        pending.record(Change::Focus(10, Some(100)));
        pending.record(Change::Focus(10, Some(200)));
        assert_eq!(pending.focus_hints.get(&10), Some(&Some(200)));

        // A later unknown focus supersedes a stale known id so Desktop queries live focus.
        pending.record(Change::Focus(10, None));
        assert_eq!(pending.focus_hints.get(&10), Some(&None));

        // Closing a window drops any pending refresh for that same window.
        pending.record(Change::Window(10, 100));
        pending.record(Change::Closed(10, 100));
        assert!(!pending.refresh_windows.contains(&(10, 100)));
        assert!(pending.closed_windows.contains(&(10, 100)));

        // Terminating a process supersedes an earlier launch/list in the same batch.
        pending.record(Change::AppLaunched(20));
        pending.record(Change::Windows(20));
        pending.record(Change::AppTerminated(20));
        assert!(!pending.launched.contains(&20));
        assert!(!pending.list_pids.contains(&20));
        assert!(pending.terminated.contains(&20));
    }

    #[test]
    fn completing_walk_preserves_pending_retry_for_unplaced_windows() {
        assert!(!should_clear_slow_after_walk(true));
        assert!(should_clear_slow_after_walk(false));
    }
}
