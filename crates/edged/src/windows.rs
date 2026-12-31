//! One panel window per screen: opened as screens appear, closed as they go,
//! each with its own subtree. The set of screens is the widget's
//! configuration; the windows follow it in `did_update_widget`, so a build
//! here only lists them. What a panel does while its screen shows a
//! full-screen window is the panel's own affair.
//!
//! And one preview window, made once and kept off screen, that moves to
//! wherever the window the pointer rests on would be and comes forward
//! without taking the keyboard.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use edged_core::{Core, SettingsRequested};
use edged_macos::{Screen, Side};
use waft::{
    App, Brightness, BuildContext, Handle, IntoWidget, MediaQuery, Offset, PageRouteBuilder, Rect,
    RequestId, RouteSettingsRef, State, StateData, StatefulWidget, StatelessWidget, Subscription,
    ValueKey, View, ViewCollection, ViewError, ViewId, ViewRef, WidgetRef, WidgetsApp,
    WidgetsBinding, WidgetsBindingObserverObject, WidgetsBindingObserverRef, WindowBackground,
    WindowConfig, WindowLevel, WindowRef,
};
use waft_embedder_winit::WinitPlatform;
use waft_winui::{AccentPalette, Theme, ThemeScope};

use crate::panel::{self, EdgePanel, Layout};
use crate::preview::{self, PreviewContent};
use crate::ring::{self, RingContent};
use crate::settings::{self, SettingsHost};
use crate::target::{self, TargetContent};

#[derive(Debug)]
pub struct PanelWindows {
    pub core: Core,
    pub screens: Vec<Screen>,
    /// The screen edge the panels sit at.
    pub side: Side,
}

/// A window the host has made for Edged: its view and native window handle.
struct ManagedWindow {
    view: ViewRef,
    window: WindowRef,
}

/// One screen's panel window, at one edge of it.
struct Panel {
    display_id: u32,
    side: Side,
    managed: ManagedWindow,
}

/// A window request waiting on the host to deliver its view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowKind {
    Panel { display_id: u32, side: Side },
    Preview,
    Ring,
    Target,
    Settings,
}

impl WindowKind {
    fn label(self) -> &'static str {
        match self {
            WindowKind::Panel { .. } => "panel",
            WindowKind::Preview => "preview",
            WindowKind::Ring | WindowKind::Target => "overlay",
            WindowKind::Settings => "settings",
        }
    }

    fn initial_data(self) -> String {
        match self {
            WindowKind::Panel { display_id, side } => {
                let side = match side {
                    Side::Left => "left",
                    Side::Right => "right",
                };
                format!("panel:{display_id}:{side}")
            }
            WindowKind::Preview => "preview".to_owned(),
            WindowKind::Ring => "ring".to_owned(),
            WindowKind::Target => "target".to_owned(),
            WindowKind::Settings => "settings".to_owned(),
        }
    }

    fn parse(data: &str) -> Option<WindowKind> {
        match data {
            "preview" => Some(WindowKind::Preview),
            "ring" => Some(WindowKind::Ring),
            "target" => Some(WindowKind::Target),
            "settings" => Some(WindowKind::Settings),
            _ => {
                let rest = data.strip_prefix("panel:")?;
                let (id, side) = rest.split_once(':')?;
                let display_id = id.parse().ok()?;
                let side = match side {
                    "left" => Side::Left,
                    "right" => Side::Right,
                    _ => return None,
                };
                Some(WindowKind::Panel { display_id, side })
            }
        }
    }
}

/// Tracks requested and arrived views across screens, overlays, and settings.
pub struct PanelWindowsState {
    state: StateData<PanelWindows>,
    observer: Option<WidgetsBindingObserverRef>,
    pending: HashMap<RequestId, WindowKind>,
    panels: Vec<Panel>,
    preview: Option<ManagedWindow>,
    /// Where the preview window is, while it is on screen.
    previewing: Option<Rect>,
    following_previews: Option<Subscription>,
    /// The ring's window, made once and kept off screen.
    ring: Option<ManagedWindow>,
    /// Whether the ring is on screen.
    ringing: bool,
    /// The window that shows where the ring would put the held window.
    target: Option<ManagedWindow>,
    /// Where the target window is, while it is on screen.
    targeting: Option<Rect>,
    following_holds: Option<Subscription>,
    /// The settings window, while it is open.
    settings: Option<ManagedWindow>,
    settings_requests: Option<Subscription>,
}

impl StatefulWidget for PanelWindows {
    type State = PanelWindowsState;

    fn create_state(&self) -> PanelWindowsState {
        PanelWindowsState {
            state: StateData::new(),
            observer: None,
            pending: HashMap::new(),
            panels: Vec::new(),
            preview: None,
            previewing: None,
            following_previews: None,
            ring: None,
            ringing: false,
            target: None,
            targeting: None,
            following_holds: None,
            settings: None,
            settings_requests: None,
        }
    }
}

impl WidgetsBindingObserverObject for PanelWindowsState {
    fn did_add_view(self: Handle<Self>, app: &mut App, view: &ViewRef) {
        let kind = view
            .request_id()
            .and_then(|id| app.get_mut(self).pending.remove(&id))
            .or_else(|| view.initial_data().as_deref().and_then(WindowKind::parse));
        let Some(kind) = kind else {
            return;
        };
        let Some(window) = view.window() else {
            return;
        };
        let managed = ManagedWindow {
            view: Rc::clone(view),
            window: Rc::clone(&window),
        };
        match kind {
            WindowKind::Panel { display_id, side } => {
                let wanted = {
                    let widget = self.widget(app);
                    widget.side == side && widget.screens.iter().any(|s| s.display_id == display_id)
                };
                let exists = app
                    .get(self)
                    .panels
                    .iter()
                    .any(|p| p.display_id == display_id && p.side == side);
                if !wanted || exists {
                    window.close();
                    return;
                }
                dress_panel(&window, side);
                self.set_state(app, |state| {
                    state.panels.push(Panel {
                        display_id,
                        side,
                        managed,
                    });
                });
            }
            WindowKind::Preview => {
                if let Some(handle) = window.native_handle() {
                    edged_macos::pass_pointer_through(handle);
                    // The blur behind the picture, rounded as the picture's frame is,
                    // so the corners outside the frame show nothing of their own.
                    edged_macos::install_rounded_backdrop(handle, preview::FRAME_RADIUS);
                }
                self.set_state(app, |state| state.preview = Some(managed));
                follow_preview(self, app);
            }
            WindowKind::Ring => {
                configure_overlay(&window);
                self.set_state(app, |state| state.ring = Some(managed));
                follow_hold(self, app);
            }
            WindowKind::Target => {
                configure_overlay(&window);
                self.set_state(app, |state| state.target = Some(managed));
                follow_hold(self, app);
            }
            WindowKind::Settings => {
                activate_app(app);
                window.activate();
                self.set_state(app, |state| state.settings = Some(managed));
            }
        }
    }

    fn did_remove_view(self: Handle<Self>, app: &mut App, view: ViewId) {
        let mut changed = false;
        {
            let state = app.get_mut(self);
            let before = state.panels.len();
            state.panels.retain(|p| p.managed.view.id() != view);
            changed |= state.panels.len() != before;
            if state.preview.as_ref().is_some_and(|w| w.view.id() == view) {
                state.preview = None;
                state.previewing = None;
                changed = true;
            }
            if state.ring.as_ref().is_some_and(|w| w.view.id() == view) {
                state.ring = None;
                state.ringing = false;
                changed = true;
            }
            if state.target.as_ref().is_some_and(|w| w.view.id() == view) {
                state.target = None;
                state.targeting = None;
                changed = true;
            }
            if state.settings.as_ref().is_some_and(|w| w.view.id() == view) {
                state.settings = None;
                changed = true;
            }
        }
        if changed {
            self.set_state(app, |_| {});
        }
    }

    fn did_fail_view_request(
        self: Handle<Self>,
        app: &mut App,
        request: RequestId,
        error: &ViewError,
    ) {
        if let Some(kind) = app.get_mut(self).pending.remove(&request) {
            eprintln!("edged: {} window: {error}", kind.label());
        }
    }

    fn did_request_view_close(self: Handle<Self>, app: &mut App, view: ViewId) -> bool {
        // The close box closes the settings window for good; the next request makes a new one.
        let settings_window = app
            .get(self)
            .settings
            .as_ref()
            .filter(|w| w.view.id() == view)
            .map(|w| Rc::clone(&w.window));
        if let Some(window) = settings_window {
            self.set_state(app, |state| state.settings = None);
            window.close();
            return true;
        }
        // Edged's own windows other than settings ignore close requests such as ⌘W.
        let state = app.get(self);
        state.panels.iter().any(|p| p.managed.view.id() == view)
            || state.preview.as_ref().is_some_and(|w| w.view.id() == view)
            || state.ring.as_ref().is_some_and(|w| w.view.id() == view)
            || state.target.as_ref().is_some_and(|w| w.view.id() == view)
    }
}

impl State for PanelWindowsState {
    type Widget = PanelWindows;
    waft::state_accessors!();

    fn init_state(self: Handle<Self>, app: &mut App) {
        let observer: WidgetsBindingObserverRef = Rc::new(self);
        WidgetsBinding::instance(app).add_observer(app, observer.clone());
        app.get_mut(self).observer = Some(observer);

        follow(self, app);
        request_window(self, app, preview_config(), WindowKind::Preview);
        let previews = self.widget(app).core.previews.clone();
        let following = app.observe(&previews, move |app| follow_preview(self, app));
        app.get_mut(self).following_previews = Some(following);

        request_window(self, app, target_config(), WindowKind::Target);
        request_window(self, app, ring_config(), WindowKind::Ring);
        let grab = self.widget(app).core.grab.clone();
        let following = app.observe(&grab, move |app| follow_hold(self, app));
        app.get_mut(self).following_holds = Some(following);

        let settings = self.widget(app).core.settings.clone();
        let requests = app.subscribe(&settings, move |app, _: &SettingsRequested| {
            open_settings(self, app)
        });
        app.get_mut(self).settings_requests = Some(requests);
    }

    fn did_update_widget(self: Handle<Self>, app: &mut App, old_widget: &PanelWindows) {
        let widget = self.widget(app);
        if widget.screens != old_widget.screens || widget.side != old_widget.side {
            follow(self, app);
        }
    }

    fn dispose(self: Handle<Self>, app: &mut App) {
        if let Some(observer) = app.get_mut(self).observer.take() {
            WidgetsBinding::instance(app).remove_observer(app, &observer);
        }
        let state = app.get_mut(self);
        state.following_previews.take();
        state.following_holds.take();
        state.settings_requests.take();
        state.pending.clear();
        let windows: Vec<WindowRef> = state
            .panels
            .drain(..)
            .map(|panel| panel.managed.window)
            .chain(state.preview.take().map(|w| w.window))
            .chain(state.ring.take().map(|w| w.window))
            .chain(state.target.take().map(|w| w.window))
            .chain(state.settings.take().map(|w| w.window))
            .collect();
        for window in windows {
            window.close();
        }
    }

    fn build(self: Handle<Self>, app: &mut App, _context: BuildContext) -> WidgetRef {
        let core = self.widget(app).core.clone();
        let mut views: Vec<WidgetRef> = app
            .get(self)
            .panels
            .iter()
            .map(|panel| {
                let host = PanelHost {
                    core: core.clone(),
                    display_id: panel.display_id,
                };
                View::new(Rc::clone(&panel.managed.view), per_window_app(host))
                    .key(ValueKey::new(panel.display_id).into())
                    .into_widget()
            })
            .collect();
        if let Some(preview) = &app.get(self).preview {
            views.push(
                View::new(
                    Rc::clone(&preview.view),
                    per_window_app(PreviewContent { core: core.clone() }),
                )
                .key(ValueKey::new("preview").into())
                .into_widget(),
            );
        }
        if let Some(target) = &app.get(self).target {
            views.push(
                View::new(
                    Rc::clone(&target.view),
                    per_window_app(TargetContent { core: core.clone() }),
                )
                .key(ValueKey::new("target").into())
                .into_widget(),
            );
        }
        if let Some(ring) = &app.get(self).ring {
            views.push(
                View::new(
                    Rc::clone(&ring.view),
                    per_window_app(RingContent { core: core.clone() }),
                )
                .key(ValueKey::new("ring").into())
                .into_widget(),
            );
        }
        if let Some(settings) = &app.get(self).settings {
            views.push(
                View::new(
                    Rc::clone(&settings.view),
                    per_window_app(SettingsHost { core }),
                )
                .key(ValueKey::new("settings").into())
                .into_widget(),
            );
        }
        ViewCollection::new(views).into_widget()
    }
}

/// Asks the host for a new window and records the request until its view arrives.
fn request_window(
    this: Handle<PanelWindowsState>,
    app: &mut App,
    config: WindowConfig,
    kind: WindowKind,
) {
    let platform = app.platform();
    match platform.request_view(config, Some(kind.initial_data())) {
        Ok(request) => {
            if !already_arrived(app.get(this), kind) {
                app.get_mut(this).pending.insert(request, kind);
            }
        }
        Err(error) => {
            eprintln!("edged: {} window: {error}", kind.label());
        }
    }
}

fn already_arrived(state: &PanelWindowsState, kind: WindowKind) -> bool {
    match kind {
        WindowKind::Panel { display_id, side } => state
            .panels
            .iter()
            .any(|p| p.display_id == display_id && p.side == side),
        WindowKind::Preview => state.preview.is_some(),
        WindowKind::Ring => state.ring.is_some(),
        WindowKind::Target => state.target.is_some(),
        WindowKind::Settings => state.settings.is_some(),
    }
}

fn configure_overlay(window: &WindowRef) {
    if let Some(handle) = window.native_handle() {
        edged_macos::pass_pointer_through(handle);
        edged_macos::raise_to_pop_up_level(handle);
    }
}

/// A window of the hold's: bare, see-through, above everything, on every Space.
fn overlay_config(title: &str, size: [f64; 2]) -> WindowConfig {
    WindowConfig {
        title: title.to_owned(),
        size,
        position: Some([0.0, 0.0]),
        decorations: false,
        resizable: false,
        level: WindowLevel::AlwaysOnTop,
        all_desktops: true,
        background: WindowBackground::Transparent,
        shadow: false,
        visible: false,
        ..WindowConfig::default()
    }
}

fn ring_config() -> WindowConfig {
    overlay_config("Edged Ring", [ring::WINDOW_SIZE, ring::WINDOW_SIZE])
}

fn target_config() -> WindowConfig {
    overlay_config("Edged Target", target::INITIAL_SIZE)
}

/// How long the target takes to glide from one zone to the next.
const TARGET_MOVE: Duration = Duration::from_millis(80);

/// Keeps the ring where the arrange chord went down and the target over the zone the
/// pointer picks, while a window is held that way, and takes both off screen otherwise.
fn follow_hold(this: Handle<PanelWindowsState>, app: &mut App) {
    let (origin, target) = {
        let grab = self_core(this, app).grab.clone();
        let grab = grab.read(app);
        match grab.hold.as_ref() {
            Some(hold) if hold.mode == edged_core::Mode::Arrange && hold.ring_visible => (
                Some(hold.origin),
                hold.target()
                    .map(|frame| Rect::from_ltwh(frame.x, frame.y, frame.width, frame.height)),
            ),
            _ => (None, None),
        }
    };
    follow_target(this, app, target);
    follow_ring(this, app, origin);
}

fn follow_ring(this: Handle<PanelWindowsState>, app: &mut App, origin: Option<(f64, f64)>) {
    let Some(window) = app.get(this).ring.as_ref().map(|w| Rc::clone(&w.window)) else {
        return;
    };
    let ringing = app.get(this).ringing;
    match origin {
        Some((x, y)) => {
            if !ringing {
                let half = ring::WINDOW_SIZE / 2.0;
                window.set_frame(
                    Rect::from_ltwh(x - half, y - half, ring::WINDOW_SIZE, ring::WINDOW_SIZE),
                    None,
                );
            }
            // Front again each time, so the ring stays above the target as it comes and goes.
            if let Some(handle) = window.native_handle() {
                edged_macos::order_front(handle);
            } else {
                window.show();
            }
            app.get_mut(this).ringing = true;
        }
        None => {
            if ringing {
                window.hide();
                app.get_mut(this).ringing = false;
            }
        }
    }
}

fn follow_target(this: Handle<PanelWindowsState>, app: &mut App, target: Option<Rect>) {
    let Some(window) = app.get(this).target.as_ref().map(|w| Rc::clone(&w.window)) else {
        return;
    };
    let targeting = app.get(this).targeting;
    let reduces_motion = self_core(this, app).appearance.read(app).reduces_motion;
    match target {
        Some(frame) => {
            if targeting == Some(frame) {
                return;
            }
            // Already on screen: glide to the next zone; else appear there.
            let animate = targeting.filter(|_| !reduces_motion).map(|_| TARGET_MOVE);
            window.set_frame(frame, animate);
            if targeting.is_none() {
                if let Some(handle) = window.native_handle() {
                    edged_macos::order_front(handle);
                } else {
                    window.show();
                }
            }
            app.get_mut(this).targeting = Some(frame);
        }
        None => {
            if targeting.is_some() {
                window.hide();
                app.get_mut(this).targeting = None;
            }
        }
    }
}

/// Brings the settings window forward, making it first if there is none.
fn open_settings(this: Handle<PanelWindowsState>, app: &mut App) {
    if let Some(window) = app
        .get(this)
        .settings
        .as_ref()
        .map(|managed| Rc::clone(&managed.window))
    {
        activate_app(app);
        window.activate();
        return;
    }
    if app
        .get(this)
        .pending
        .values()
        .any(|kind| *kind == WindowKind::Settings)
    {
        return;
    }
    request_window(this, app, settings_config(), WindowKind::Settings);
}

fn activate_app(app: &App) {
    if let Some(macos) = app
        .platform()
        .downcast_ref::<WinitPlatform>()
        .and_then(WinitPlatform::macos)
    {
        macos.activate_application();
    }
}

/// The settings window: an ordinary one, since it takes typing and clicks.
fn settings_config() -> WindowConfig {
    WindowConfig {
        title: "Edged Settings".to_owned(),
        size: settings::WINDOW_SIZE,
        position: None,
        decorations: true,
        resizable: true,
        level: WindowLevel::Normal,
        all_desktops: false,
        background: WindowBackground::Solid,
        shadow: true,
        visible: true,
        ..WindowConfig::default()
    }
}

/// The preview's window: bare, see-through, above the panels, on every Space.
fn preview_config() -> WindowConfig {
    WindowConfig {
        title: "Edged Preview".to_owned(),
        size: preview::INITIAL_SIZE,
        position: Some([0.0, 0.0]),
        decorations: false,
        resizable: false,
        level: WindowLevel::AlwaysOnTop,
        all_desktops: true,
        // The blur behind the picture is the panel's own, put in with the window's
        // handle, so that it can be rounded to the picture's frame.
        background: WindowBackground::Transparent,
        shadow: false,
        visible: false,
        ..WindowConfig::default()
    }
}

/// How long the preview takes to fade in once its first picture is drawn.
const PREVIEW_FADE: Duration = Duration::from_millis(120);
/// How long the preview takes to glide from one window's frame to the next.
const PREVIEW_MOVE: Duration = Duration::from_millis(140);

/// Keeps the preview window with the window the pointer rests on: it comes
/// forward, fading in, once the first picture has been drawn; from then on it
/// glides to each next window's frame the moment that window's picture is
/// ready, showing the last picture until then, so hovering down the list reads
/// as one window following the pointer with nothing blank between; and it
/// goes off screen when the pointer has left.
fn follow_preview(this: Handle<PanelWindowsState>, app: &mut App) {
    let Some(window) = app.get(this).preview.as_ref().map(|w| Rc::clone(&w.window)) else {
        return;
    };
    let (showing, pictured) = {
        let previews = self_core(this, app).previews.clone();
        let previews = previews.read(app);
        let showing = previews.showing.clone();
        let pictured = showing
            .as_ref()
            .is_some_and(|rest| previews.picture_of(rest.window.id).is_some());
        (showing, pictured)
    };
    let previewing = app.get(this).previewing;
    let Some(rest) = showing else {
        if previewing.is_some() {
            window.hide();
            app.get_mut(this).previewing = None;
        }
        return;
    };
    let frame = rest.window.frame;
    let frame = Rect::from_ltwh(frame.x, frame.y, frame.width, frame.height);
    if previewing == Some(frame) {
        return;
    }
    if !pictured {
        // Nothing moves until the next window's picture is ready: what is on screen
        // stays as it is, so the change happens once, and whole.
        return;
    }
    let reduces_motion = self_core(this, app).appearance.read(app).reduces_motion;
    if previewing.is_some() {
        // Already on screen: glide to the next window as its picture takes over.
        window.set_frame(frame, (!reduces_motion).then_some(PREVIEW_MOVE));
        app.get_mut(this).previewing = Some(frame);
        return;
    }
    // Place and show at once: Waft 0.18.3 does not schedule frames for hidden windows
    // whose size did not change, so waiting on a post-frame callback would stall on
    // subsequent hovers of same-sized windows.
    window.set_frame(frame, None);
    app.get_mut(this).previewing = Some(frame);
    if reduces_motion {
        if let Some(handle) = window.native_handle() {
            edged_macos::order_front(handle);
        } else {
            window.show();
        }
    } else if let Some(macos) = app
        .platform()
        .downcast_ref::<WinitPlatform>()
        .and_then(WinitPlatform::macos)
    {
        macos.show_window_sliding_in(&window, Offset::ZERO, PREVIEW_FADE);
    } else {
        window.show();
    }
}

fn self_core(this: Handle<PanelWindowsState>, app: &App) -> Core {
    this.widget(app).core.clone()
}

/// Brings the windows in line with the screens and the edge: closes the panels
/// of screens that went and those at the other edge, opens one for each
/// screen without.
fn follow(this: Handle<PanelWindowsState>, app: &mut App) {
    let (screens, side) = {
        let widget = this.widget(app);
        (widget.screens.clone(), widget.side)
    };
    close_gone(this, app, &screens, side);
    open_new(this, app, &screens, side);
}

fn close_gone(this: Handle<PanelWindowsState>, app: &mut App, screens: &[Screen], side: Side) {
    let gone: Vec<usize> = app
        .get(this)
        .panels
        .iter()
        .enumerate()
        .filter(|(_, panel)| {
            panel.side != side || !screens.iter().any(|s| s.display_id == panel.display_id)
        })
        .map(|(index, _)| index)
        .collect();
    if gone.is_empty() {
        return;
    }
    let mut closing = Vec::new();
    this.set_state(app, |state| {
        for index in gone.into_iter().rev() {
            closing.push(state.panels.remove(index).managed.window);
        }
    });
    for window in closing {
        window.close();
    }
}

fn open_new(this: Handle<PanelWindowsState>, app: &mut App, screens: &[Screen], side: Side) {
    for screen in screens {
        let display_id = screen.display_id;
        let kind = WindowKind::Panel { display_id, side };
        let exists = {
            let state = app.get(this);
            state
                .panels
                .iter()
                .any(|p| p.display_id == display_id && p.side == side)
                || state.pending.values().any(|pending| *pending == kind)
        };
        if exists {
            continue;
        }
        request_window(this, app, panel::window_config(screen, side), kind);
    }
}

/// Puts the panel's glass behind a window the host just made and orders it front
/// without activating the app.
fn dress_panel(window: &WindowRef, side: Side) {
    let dressed = window.native_handle().is_some_and(|handle| {
        // Above the preview, whichever of the two was shown last.
        edged_macos::raise_to_pop_up_level(handle);
        edged_macos::install_backdrop(handle, panel::PANEL_RADIUS, side)
    });
    if !dressed {
        eprintln!("edged: the panel window has no native view to put glass behind");
    }
    window.show();
}

/// Every window gets its own navigator and overlay, which the tooltips need,
/// and the reading direction and media query every widget expects.
fn per_window_app<K>(home: impl IntoWidget<K>) -> WidgetRef {
    WidgetsApp::new(AccentPalette::default().base)
        .title("Edged")
        .debug_show_checked_mode_banner(false)
        .page_route_builder(|app, settings, builder| {
            PageRouteBuilder::new(
                app,
                Rc::new(move |app, context, _, _| builder(app, context)),
            )
            .settings(app, RouteSettingsRef::Settings(settings.clone()))
            .into_erased()
        })
        .home(home)
        .into_widget()
}

/// The panel under the theme scope the WinUI controls read.
#[derive(Debug)]
struct PanelHost {
    core: Core,
    display_id: u32,
}

impl StatelessWidget for PanelHost {
    fn build(&self, app: &mut App, context: BuildContext) -> WidgetRef {
        let theme = match MediaQuery::platform_brightness_of(app, context) {
            Brightness::Dark => Theme::Dark,
            Brightness::Light => Theme::Light,
        };
        let (screen, screen_revision, tucked) = {
            let desktop = self.core.desktop.read(app);
            let screen = desktop.screen(self.display_id).cloned();
            let tucked = screen
                .as_ref()
                .is_some_and(|screen| desktop.is_full_screen(screen));
            (screen, desktop.screen_revision, tucked)
        };
        let Some(screen) = screen else {
            return waft::SizedBox::new().into_widget();
        };
        let layout = {
            let settings = self.core.settings.read(app);
            Layout {
                side: settings.panel_side,
                reveal: settings.panel_reveal,
            }
        };
        ThemeScope::new(
            theme,
            EdgePanel {
                core: self.core.clone(),
                display_id: self.display_id,
                screen,
                screen_revision,
                tucked,
                layout,
            },
        )
        .into_widget()
    }
}
