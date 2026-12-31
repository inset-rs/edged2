//! The moments the desktop changes, delivered on the main thread.
//!
//! macOS reports them three ways: accessibility notifications from each
//! application and its windows, workspace notifications for launches, quits
//! and Space switches, and an application notification for display changes.
//! All three arrive on the main run loop, which is the thread the app's own
//! loop runs on, so the callback may reach the app directly.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2_app_kit::{
    NSApplicationDidChangeScreenParametersNotification, NSRunningApplication, NSWorkspace,
    NSWorkspaceActiveSpaceDidChangeNotification, NSWorkspaceApplicationKey,
    NSWorkspaceDidActivateApplicationNotification, NSWorkspaceDidHideApplicationNotification,
    NSWorkspaceDidLaunchApplicationNotification, NSWorkspaceDidTerminateApplicationNotification,
    NSWorkspaceDidUnhideApplicationNotification, NSWorkspaceDidWakeNotification,
    NSWorkspaceScreensDidSleepNotification, NSWorkspaceScreensDidWakeNotification,
    NSWorkspaceSessionDidBecomeActiveNotification, NSWorkspaceSessionDidResignActiveNotification,
    NSWorkspaceWillSleepNotification,
};
use objc2_application_services::{AXError, AXObserver, AXUIElement};
use objc2_core_foundation::{CFRetained, CFRunLoop, CFString, kCFRunLoopCommonModes};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSNotificationName};

use crate::application::Application;
use crate::ax::Element;
use crate::private::WindowId;
use crate::window::Window;

/// What changed, as finely as the source reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Change {
    /// Fallback when an application notification carried no specific PID.
    Applications,
    /// A specific process launched.
    AppLaunched(i32),
    /// A specific process terminated.
    AppTerminated(i32),
    /// A specific process became active.
    AppActivated(i32),
    /// A specific process was hidden (`true`) or unhidden (`false`).
    AppHidden(i32, bool),
    /// A window of this process opened or closed: its window list is stale.
    Windows(i32),
    /// One window of this process was renamed, minimized, restored, moved or resized.
    Window(i32, WindowId),
    /// One window of this process was destroyed.
    Closed(i32, WindowId),
    /// Keyboard focus moved to a window of this process (carrying its id when
    /// already known locally, else resolved off-thread).
    Focus(i32, Option<WindowId>),
    /// A display started showing a different Space.
    Spaces,
    /// A display was added, removed or rearranged.
    Screens,
    /// The machine or displays woke, or this user session became active again.
    Wake,
    /// The machine or displays went to sleep, or this user session became inactive.
    Sleep,
}

/// `kAXApplicationActivatedNotification` and its siblings, as strings; the
/// generated bindings do not export the constants.
const APPLICATION_NOTIFICATIONS: [&str; 7] = [
    "AXApplicationActivated",
    "AXApplicationDeactivated",
    "AXApplicationHidden",
    "AXApplicationShown",
    "AXFocusedWindowChanged",
    "AXMainWindowChanged",
    "AXWindowCreated",
];
const WINDOW_NOTIFICATIONS: [&str; 6] = [
    "AXUIElementDestroyed",
    "AXTitleChanged",
    "AXWindowMiniaturized",
    "AXWindowDeminiaturized",
    "AXWindowMoved",
    "AXWindowResized",
];

/// How long to back off registering AX notifications for a process after a
/// timeout (`AXError::CannotComplete`) so an unresponsive app never repeatedly
/// stalls the main thread.
const OBSERVER_BACKOFF: Duration = Duration::from_secs(10);

type OnChange = Rc<dyn Fn(Change)>;
/// A notification-center subscription and the center that hands it back.
type Subscription = (
    Retained<NSNotificationCenter>,
    Retained<ProtocolObject<dyn NSObjectProtocol>>,
);

/// Listens to the desktop and reports each change to one callback.
///
/// Lives on the main thread. Dropping it stops every subscription.
pub struct Watcher {
    on_change: OnChange,
    applications: HashMap<i32, ApplicationObserver>,
    tokens: Vec<Subscription>,
}

impl Watcher {
    /// Starts listening for launches, quits, Space switches and display
    /// changes. Applications and their windows are added with [`watch`](Self::watch).
    pub fn new(on_change: impl Fn(Change) + 'static) -> Watcher {
        let on_change: OnChange = Rc::new(on_change);
        let mut watcher = Watcher {
            on_change,
            applications: HashMap::new(),
            tokens: Vec::new(),
        };
        let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
        watcher.subscribe_app(
            &workspace,
            unsafe { NSWorkspaceDidLaunchApplicationNotification },
            Change::AppLaunched,
        );
        watcher.subscribe_app(
            &workspace,
            unsafe { NSWorkspaceDidTerminateApplicationNotification },
            Change::AppTerminated,
        );
        watcher.subscribe_app(
            &workspace,
            unsafe { NSWorkspaceDidActivateApplicationNotification },
            Change::AppActivated,
        );
        watcher.subscribe_app(
            &workspace,
            unsafe { NSWorkspaceDidHideApplicationNotification },
            |pid| Change::AppHidden(pid, true),
        );
        watcher.subscribe_app(
            &workspace,
            unsafe { NSWorkspaceDidUnhideApplicationNotification },
            |pid| Change::AppHidden(pid, false),
        );
        watcher.subscribe(
            &workspace,
            unsafe { NSWorkspaceActiveSpaceDidChangeNotification },
            Change::Spaces,
        );
        for name in unsafe {
            [
                NSWorkspaceDidWakeNotification,
                NSWorkspaceScreensDidWakeNotification,
                NSWorkspaceSessionDidBecomeActiveNotification,
            ]
        } {
            watcher.subscribe(&workspace, name, Change::Wake);
        }
        for name in unsafe {
            [
                NSWorkspaceWillSleepNotification,
                NSWorkspaceScreensDidSleepNotification,
                NSWorkspaceSessionDidResignActiveNotification,
            ]
        } {
            watcher.subscribe(&workspace, name, Change::Sleep);
        }
        let application = NSNotificationCenter::defaultCenter();
        watcher.subscribe(
            &application,
            unsafe { NSApplicationDidChangeScreenParametersNotification },
            Change::Screens,
        );
        watcher
    }

    fn subscribe_app(
        &mut self,
        center: &Retained<NSNotificationCenter>,
        name: &NSNotificationName,
        make: impl Fn(i32) -> Change + 'static,
    ) {
        let on_change = Rc::clone(&self.on_change);
        let block = block2::RcBlock::new(move |notification: NonNull<NSNotification>| {
            // SAFETY: macOS hands over a valid notification for the block's duration.
            let change = notification_pid(unsafe { notification.as_ref() })
                .map(&make)
                .unwrap_or(Change::Applications);
            on_change(change);
        });
        let token = unsafe {
            center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block)
        };
        self.tokens.push((center.clone(), token));
    }

    fn subscribe(
        &mut self,
        center: &Retained<NSNotificationCenter>,
        name: &NSNotificationName,
        change: Change,
    ) {
        let on_change = Rc::clone(&self.on_change);
        let block = block2::RcBlock::new(move |_: NonNull<NSNotification>| on_change(change));
        // Posted on the main thread, which is the only thread this watcher
        // ever runs on; no queue means the block runs where it is posted.
        let token = unsafe {
            center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block)
        };
        self.tokens.push((center.clone(), token));
    }

    /// Observes an application and the windows it has now. Calling it again
    /// after the window list changes picks up the new windows.
    pub fn watch(&mut self, application: &Application, windows: &[Window]) {
        let pid = application.pid;
        if pid == std::process::id() as i32 {
            return;
        }
        if !self.applications.contains_key(&pid)
            && let Some(observer) = ApplicationObserver::new(pid, Rc::clone(&self.on_change))
        {
            self.applications.insert(pid, observer);
        }
        if let Some(observer) = self.applications.get_mut(&pid) {
            observer.ensure_application_notifications();
            observer.observe_windows(windows);
        }
    }

    /// Whether `pid` is fully followed: all application-level notifications are
    /// registered and no registration (including per-window notifications) was
    /// cut short by a timeout that has not yet been retried to completion.
    pub fn is_complete(&self, pid: i32) -> bool {
        self.applications.get(&pid).is_some_and(|observer| {
            observer.registered_app.len() == APPLICATION_NOTIFICATIONS.len()
                && observer.backoff_until.is_none()
        })
    }

    /// Clears timeout backoff on all observers (for explicit Refresh or after
    /// Accessibility permission is newly granted).
    pub fn clear_backoff(&mut self) {
        for observer in self.applications.values_mut() {
            observer.backoff_until = None;
        }
    }

    /// Stops observing every application not in `pids`.
    pub fn retain(&mut self, pids: &HashSet<i32>) {
        self.applications.retain(|pid, _| pids.contains(pid));
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        for (center, token) in self.tokens.drain(..) {
            let observer: &AnyObject = (*token).as_ref();
            unsafe { center.removeObserver(observer) };
        }
    }
}

/// What the accessibility callback is handed back: whose process it watches,
/// where to report, and the windows observed by id, so that a destroyed
/// window, whose element answers nothing any more, is still known by name.
struct Refcon {
    pid: i32,
    on_change: OnChange,
    observed: RefCell<HashMap<WindowId, Element>>,
}

struct ApplicationObserver {
    observer: CFRetained<AXObserver>,
    /// Boxed so its address stays fixed for the life of the observer.
    refcon: Box<Refcon>,
    element: Element,
    /// Application-level notifications that succeeded; missing ones are retried
    /// once Accessibility permission is granted or the process finishes launching.
    registered_app: HashSet<&'static str>,
    /// Per-window notifications that succeeded, keyed by window id.
    registered_windows: HashMap<WindowId, HashSet<&'static str>>,
    /// When `AXError::CannotComplete` occurs, further registration attempts for
    /// this process are suppressed until this instant; kept after expiry until a
    /// subsequent registration reaches every window cleanly.
    backoff_until: Option<Instant>,
}

impl ApplicationObserver {
    fn new(pid: i32, on_change: OnChange) -> Option<ApplicationObserver> {
        let mut raw: *mut AXObserver = std::ptr::null_mut();
        let status = unsafe { AXObserver::create(pid, Some(callback), NonNull::from(&mut raw)) };
        if status != AXError::Success {
            return None;
        }
        let observer = unsafe { CFRetained::from_raw(NonNull::new(raw)?) };
        let refcon = Box::new(Refcon {
            pid,
            on_change,
            observed: RefCell::new(HashMap::new()),
        });
        let element = Element::application(pid);
        let source = unsafe { observer.run_loop_source() };
        if let Some(main) = CFRunLoop::main() {
            main.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
        }
        Some(ApplicationObserver {
            observer,
            refcon,
            element,
            registered_app: HashSet::new(),
            registered_windows: HashMap::new(),
            backoff_until: None,
        })
    }

    fn is_backed_off(&self) -> bool {
        self.backoff_until
            .is_some_and(|until| Instant::now() < until)
    }

    fn note_timeout(&mut self) {
        self.backoff_until = Some(Instant::now() + OBSERVER_BACKOFF);
    }

    fn ensure_application_notifications(&mut self) {
        if self.registered_app.len() == APPLICATION_NOTIFICATIONS.len() || self.is_backed_off() {
            return;
        }
        for name in APPLICATION_NOTIFICATIONS {
            if self.registered_app.contains(name) {
                continue;
            }
            match add_notification(&self.observer, &self.refcon, self.element.raw(), name) {
                AXError::Success | AXError::NotificationAlreadyRegistered => {
                    self.registered_app.insert(name);
                }
                AXError::CannotComplete => {
                    self.note_timeout();
                    return;
                }
                _ => {}
            }
        }
    }

    fn observe_windows(&mut self, windows: &[Window]) {
        let current: HashSet<WindowId> = windows.iter().map(|window| window.id).collect();
        // A destroyed window's element is gone with it; prune first without IPC
        // so a reused id is observed again even while backed off.
        self.refcon
            .observed
            .borrow_mut()
            .retain(|id, _| current.contains(id));
        self.registered_windows.retain(|id, _| current.contains(id));

        for window in windows {
            if !self.refcon.observed.borrow().contains_key(&window.id) {
                self.refcon
                    .observed
                    .borrow_mut()
                    .insert(window.id, window.element().clone());
            }
        }

        if self.is_backed_off() {
            return;
        }

        for window in windows {
            let registered = self.registered_windows.entry(window.id).or_default();
            if registered.len() == WINDOW_NOTIFICATIONS.len() {
                continue;
            }
            for name in WINDOW_NOTIFICATIONS {
                if registered.contains(name) {
                    continue;
                }
                match add_notification(&self.observer, &self.refcon, window.element().raw(), name) {
                    AXError::Success | AXError::NotificationAlreadyRegistered => {
                        registered.insert(name);
                    }
                    AXError::CannotComplete => {
                        self.note_timeout();
                        return;
                    }
                    _ => {}
                }
            }
        }
        // Every window was reached without timing out, so any earlier partial
        // registration caused by a timeout has now been made up for.
        self.backoff_until = None;
    }
}

fn add_notification(
    observer: &AXObserver,
    refcon: &Refcon,
    element: &AXUIElement,
    notification: &str,
) -> AXError {
    let name = CFString::from_str(notification);
    let refcon = NonNull::from(refcon).as_ptr().cast::<c_void>();
    unsafe { observer.add_notification(element, &name, refcon) }
}

/// Looks up the window id of an already-observed element purely by local token
/// equality, performing zero cross-process AX IPC on the main thread.
fn observed_window(refcon: &Refcon, element: &AXUIElement) -> Option<WindowId> {
    let probe = Element::from_ref(element);
    refcon
        .observed
        .borrow()
        .iter()
        .find(|(_, known)| **known == probe)
        .map(|(id, _)| *id)
}

/// The window a destroyed element stood for, removed from `observed` locally
/// with zero cross-process IPC.
fn closed_window(refcon: &Refcon, element: &AXUIElement) -> Option<WindowId> {
    let id = observed_window(refcon, element)?;
    refcon.observed.borrow_mut().remove(&id);
    Some(id)
}

impl Drop for ApplicationObserver {
    fn drop(&mut self) {
        let source = unsafe { self.observer.run_loop_source() };
        if let Some(main) = CFRunLoop::main() {
            main.remove_source(Some(&source), unsafe { kCFRunLoopCommonModes });
        }
    }
}

unsafe extern "C-unwind" fn callback(
    _observer: NonNull<AXObserver>,
    element: NonNull<AXUIElement>,
    notification: NonNull<CFString>,
    refcon: *mut c_void,
) {
    if refcon.is_null() {
        return;
    }
    let refcon = unsafe { &*refcon.cast::<Refcon>() };
    let pid = refcon.pid;
    let name = unsafe { notification.as_ref() }.to_string();
    // Every branch below stays strictly local (zero cross-process AX IPC on
    // the main thread) so a slow or hung application can never stall Edged's
    // run loop during callback delivery.
    let change = match name.as_str() {
        "AXUIElementDestroyed" => match closed_window(refcon, unsafe { element.as_ref() }) {
            Some(id) => Change::Closed(pid, id),
            None => Change::Windows(pid),
        },
        "AXFocusedWindowChanged" | "AXMainWindowChanged" => {
            Change::Focus(pid, observed_window(refcon, unsafe { element.as_ref() }))
        }
        "AXApplicationActivated" => Change::AppActivated(pid),
        "AXApplicationDeactivated" => Change::Applications,
        "AXApplicationHidden" => Change::AppHidden(pid, true),
        "AXApplicationShown" => Change::AppHidden(pid, false),
        // The new window is on no Space yet, and may have taken a tab's place without a
        // word about the window it replaced, so the application is listed again a moment
        // later rather than the one element read now.
        "AXWindowCreated" => Change::Windows(pid),
        "AXTitleChanged"
        | "AXWindowMiniaturized"
        | "AXWindowDeminiaturized"
        | "AXWindowMoved"
        | "AXWindowResized" => match observed_window(refcon, unsafe { element.as_ref() }) {
            Some(id) => Change::Window(pid, id),
            None => Change::Windows(pid),
        },
        _ => Change::Windows(pid),
    };
    (refcon.on_change)(change);
}

fn notification_pid(notification: &NSNotification) -> Option<i32> {
    let info = notification.userInfo()?;
    let key = unsafe { NSWorkspaceApplicationKey };
    let app = info.objectForKey(key)?;
    let app = app.downcast_ref::<NSRunningApplication>()?;
    Some(app.processIdentifier())
}
