//! One screen's panel: a window against one edge of the screen that shows a
//! strip and slides out to the screen's applications and windows when the
//! pointer reaches it.
//!
//! The window is the host's; the panel decides its frame. The content is laid
//! out at the panel's full width whatever the window shows and anchored to
//! the side its icons are on, so the strip is the content's own cell of
//! icons. With the icons at the screen's edge nothing moves as the window
//! widens and the titles unfold beside them; with the icons at the far side
//! the whole content slides out with the window, icons first. The window is
//! as tall as the content, centred on the screen's usable height.
//!
//! The pointer's arrival comes from the window; its leaving is watched for
//! while the panel is out, because a window's own enter and exit events go
//! astray while it is resizing under a still pointer.
//!
//! While a full-screen window owns the screen the panel is tucked: a hair
//! wide, invisible, inside the edge. A window that shows nothing hears no
//! pointer, so the edge is watched for it instead, and the panel comes out
//! from there as it does from the strip.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use edged_core::{Core, PanelReveal};
use edged_macos::{InputObserver, Screen, Side};
use waft::{
    AlignmentGeometry, App, BuildContext, Column, CrossAxisAlignment, Handle, InheritedWidget,
    IntoWidget, LayoutBuilder, LimitedBox, Listener, MainAxisSize, MediaQuery, MouseRegion,
    OverflowBox, Rect, SingleChildScrollView, Size, SizedBox, State, StateData, StatefulWidget,
    Timer, WidgetRef, WindowBackground, WindowConfig, WindowLevel, WindowRef, WindowScope,
};
use waft_winui::{SizeChangedCallback, SizeObserver};

use crate::menus;
use crate::permission::PermissionView;
use crate::rows;
use crate::sections;
use crate::theme::{Design, Motion};

/// The panel's width when slid out.
pub const PANEL_WIDTH: f64 = 250.0;
/// The strip left showing at the edge when the panel is slid in.
pub const STRIP_WIDTH: f64 = edged_core::STRIP_WIDTH;
/// The panel's corners on the side away from the screen's edge.
pub const PANEL_RADIUS: f64 = 8.0;
/// The height a panel opens with, until its content has been measured.
const INITIAL_HEIGHT: f64 = 400.0;
/// Room the panel leaves at the top and bottom of the screen's usable area.
const MARGIN: f64 = 8.0;
/// How often the pointer is looked for while the panel is out.
const POINTER_POLL: Duration = Duration::from_millis(110);
/// How many looks in a row may miss the pointer before the panel slides in:
/// the grace that lets it cross a corner.
const AWAY_LOOKS: u32 = 2;
/// Room around the window the pointer still counts as on it: the pointer
/// stops a point short of the screen's edge.
const POINTER_MARGIN: f64 = 1.0;
/// The panel's width while a full-screen window owns the screen: a hair
/// inside the edge, invisible, there only to be reached.
const TUCK_WIDTH: f64 = 1.0;
/// How far from the screen's edge the pointer counts as at it.
const EDGE_ZONE: f64 = 1.0;

/// How the panel is laid out, from the settings: the screen edge it sits at
/// and how it comes out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub side: Side,
    pub reveal: PanelReveal,
}

impl Layout {
    /// The side of a row its icon is on: the screen's edge while the titles
    /// unfold beside the icons, the far side while the panel slides out icons
    /// first.
    pub fn icon_side(self) -> Side {
        match self.reveal {
            PanelReveal::Unfold => self.side,
            PanelReveal::Slide => self.side.opposite(),
        }
    }

    /// Where the content is held in the window: at the icons' side, so the
    /// strip shows them whatever width the window is at.
    fn anchor(self) -> AlignmentGeometry {
        match self.icon_side() {
            Side::Right => AlignmentGeometry::TOP_RIGHT,
            Side::Left => AlignmentGeometry::TOP_LEFT,
        }
    }
}

/// The window a screen's panel lives in: bare, floating, on every Space, at
/// the strip's width until the pointer reaches it. See-through, with no
/// background of the host's: the panel puts its own glass behind it, shaped
/// as it wants, through the window's native handle. It keeps the system's
/// shadow, which is also where the hairline around a window comes from.
pub fn window_config(screen: &Screen, side: Side) -> WindowConfig {
    let frame = frame_for(screen, side, STRIP_WIDTH, INITIAL_HEIGHT);
    WindowConfig {
        title: "Edged".to_owned(),
        size: [frame.width(), frame.height()],
        position: Some([frame.left, frame.top]),
        decorations: false,
        resizable: false,
        level: WindowLevel::AlwaysOnTop,
        all_desktops: true,
        background: WindowBackground::Transparent,
        shadow: true,
        // Shown without activating once `dress_panel` has put glass behind it.
        visible: false,
        ..WindowConfig::default()
    }
}

/// The screen bounds the panel aligns against: full physical screen bounds while
/// tucked under a full-screen window (where macOS hides the Dock), otherwise the
/// desktop's `visible_frame`.
fn panel_bounds(screen: &Screen, tucked: bool) -> &edged_macos::Frame {
    if tucked {
        &screen.frame
    } else {
        &screen.visible_frame
    }
}

/// Where a panel of this width and height sits: against one edge of the
/// desktop's usable area, centred on its height, never taller than that area
/// less a margin.
pub fn frame_for(screen: &Screen, side: Side, width: f64, height: f64) -> Rect {
    frame_for_panel(screen, side, false, width, height)
}

fn frame_for_panel(screen: &Screen, side: Side, tucked: bool, width: f64, height: f64) -> Rect {
    let bounds = panel_bounds(screen, tucked);
    let height = height.min(bounds.height - 2.0 * MARGIN).max(1.0);
    let left = match side {
        Side::Right => bounds.right() - width,
        Side::Left => bounds.x,
    };
    Rect::from_ltwh(
        left,
        bounds.y + (bounds.height - height) / 2.0,
        width,
        height,
    )
}

/// Whether a point is on the frame, or within the margin of it.
fn is_on(frame: &Rect, x: f64, y: f64) -> bool {
    x >= frame.left - POINTER_MARGIN
        && x <= frame.right + POINTER_MARGIN
        && y >= frame.top - POINTER_MARGIN
        && y <= frame.bottom + POINTER_MARGIN
}

/// Screen-space rectangle where a tucked panel wakes up when the pointer reaches
/// the physical screen's edge, cached in a `Cell` so the global mouse-move
/// callback can discard out-of-zone moves without posting to the UI loop.
#[derive(Clone, Copy, Debug)]
struct EdgeHotZone {
    min_x: f64,
    max_x: f64,
    min_y: f64,
    max_y: f64,
}

impl EdgeHotZone {
    /// A crisp strip along the physical screen edge (`screen.frame`), matching
    /// full-screen geometry where the Dock is hidden so full-screen scrollbars
    /// are never stolen and adjacent side-by-side displays cannot trigger it.
    fn for_panel(screen: &Screen, side: Side, frame: &Rect) -> Self {
        let (min_x, max_x) = match side {
            Side::Right => (
                screen.frame.right() - EDGE_ZONE,
                screen.frame.right() + EDGE_ZONE,
            ),
            Side::Left => (screen.frame.x - EDGE_ZONE, screen.frame.x + EDGE_ZONE),
        };
        Self {
            min_x,
            max_x,
            min_y: frame.top - POINTER_MARGIN,
            max_y: frame.bottom + POINTER_MARGIN,
        }
    }

    fn contains(self, x: f64, y: f64) -> bool {
        x >= self.min_x && x <= self.max_x && y >= self.min_y && y <= self.max_y
    }
}

/// Whether a point is at the screen's edge the panel sits at, level with the frame.
fn is_at_edge(screen: &Screen, side: Side, frame: &Rect, x: f64, y: f64) -> bool {
    EdgeHotZone::for_panel(screen, side, frame).contains(x, y)
}

/// The width the panel rests at: the strip, or a hair while tucked.
fn resting_width(tucked: bool) -> f64 {
    if tucked { TUCK_WIDTH } else { STRIP_WIDTH }
}

/// The single geometric invariant of a panel window: derived purely from screen
/// geometry, edge, expansion/tuck state, permission state, and content height.
fn desired_frame(
    screen: &Screen,
    side: Side,
    expanded: bool,
    tucked: bool,
    trusted: bool,
    content_height: f64,
) -> Rect {
    let width = if expanded || !trusted {
        PANEL_WIDTH
    } else {
        resting_width(tucked)
    };
    frame_for_panel(screen, side, tucked, width, content_height)
}

/// A slide the host animates, or none when there is no motion to show.
fn slide(duration: Duration) -> Option<Duration> {
    (!duration.is_zero()).then_some(duration)
}

/// The width of the panel the window shows now and the side the icons are
/// on, for the rows to set their pill by.
pub struct PanelGeometry {
    pub visible_width: f64,
    pub icon_side: Side,
    pub child: WidgetRef,
}

impl PanelGeometry {
    /// The visible width and icon side above the `context`, or the full panel
    /// with its icons on the right outside one.
    pub fn of(app: &mut App, context: BuildContext) -> (f64, Side) {
        context
            .depend_on_inherited_widget_of_exact_type::<PanelGeometry>(app)
            .map(|geometry| (geometry.visible_width, geometry.icon_side))
            .unwrap_or((PANEL_WIDTH, Side::Right))
    }
}

impl std::fmt::Debug for PanelGeometry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PanelGeometry")
            .field("visible_width", &self.visible_width)
            .field("icon_side", &self.icon_side)
            .finish_non_exhaustive()
    }
}

impl InheritedWidget for PanelGeometry {
    fn child(&self) -> &WidgetRef {
        &self.child
    }

    fn update_should_notify(&self, old_widget: &PanelGeometry) -> bool {
        (self.visible_width - old_widget.visible_width).abs() > 0.01
            || self.icon_side != old_widget.icon_side
    }
}

/// One screen's panel, keyed by the screen so it survives the list being rebuilt.
pub struct EdgePanel {
    pub core: Core,
    pub display_id: u32,
    /// Current screen geometry; changes trigger frame reconciliation.
    pub screen: Screen,
    /// Monotonic revision bumped on display changes and wake so panels re-assert
    /// their edge position even if AppKit drifted them while `visible_frame` stayed equal.
    pub screen_revision: u64,
    /// Whether the screen shows a full-screen window, which owns it whole
    /// and has the panel keep out of sight.
    pub tucked: bool,
    pub layout: Layout,
}

impl std::fmt::Debug for EdgePanel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgePanel")
            .field("display_id", &self.display_id)
            .field("tucked", &self.tucked)
            .field("layout", &self.layout)
            .finish_non_exhaustive()
    }
}

pub struct EdgePanelState {
    state: StateData<EdgePanel>,
    core: Core,
    display_id: u32,
    layout: Layout,
    /// Whether the pointer is on the panel, which slides it out.
    expanded: bool,
    /// Whether the panel rests a hair wide and invisible, for a full-screen
    /// window; as the widget last said.
    tucked: bool,
    /// Whether the first build is done, after which the window can be reached.
    placed: bool,
    /// What the content last measured, which is the window's height.
    content_height: f64,
    /// The look for the pointer while the panel is out.
    watching: Option<Timer>,
    /// Event-driven pointer observer while the panel is tucked under a full-screen
    /// window: zero idle wakeups when the pointer is still.
    edge_watch: Option<InputObserver>,
    /// Cached edge trigger box checked synchronously inside `edge_watch` so
    /// ordinary mouse moves away from the edge never post to `App`.
    edge_zone: Rc<Cell<Option<EdgeHotZone>>>,
    /// The moment a tucked panel that slid back in goes invisible.
    hiding: Option<Timer>,
    /// How many looks in a row have missed the pointer.
    away: u32,
}

impl StatefulWidget for EdgePanel {
    type State = EdgePanelState;

    fn create_state(&self) -> EdgePanelState {
        EdgePanelState {
            state: StateData::new(),
            core: self.core.clone(),
            display_id: self.display_id,
            layout: self.layout,
            expanded: false,
            tucked: self.tucked,
            placed: false,
            content_height: INITIAL_HEIGHT,
            watching: None,
            edge_watch: None,
            edge_zone: Rc::new(Cell::new(None)),
            hiding: None,
            away: 0,
        }
    }
}

impl State for EdgePanelState {
    type Widget = EdgePanel;
    waft::state_accessors!();

    /// The window is reachable from here on; a panel born under a full-screen
    /// window tucks at once, otherwise aligns itself with its screen's edge.
    fn did_change_dependencies(self: Handle<Self>, app: &mut App) {
        if app.get(self).placed {
            return;
        }
        app.get_mut(self).placed = true;
        let Some((window, screen)) = window_and_screen(self, app) else {
            return;
        };
        if app.get(self).tucked {
            tuck(self, app, &window, &screen);
        } else {
            reconcile_frame(self, app, &window, &screen, Some(Duration::ZERO));
        }
    }

    fn did_update_widget(self: Handle<Self>, app: &mut App, old_widget: &EdgePanel) {
        let (layout, tucked, screen_changed) = {
            let widget = self.widget(app);
            (
                widget.layout,
                widget.tucked,
                widget.screen.frame != old_widget.screen.frame
                    || widget.screen.visible_frame != old_widget.screen.visible_frame
                    || widget.screen_revision != old_widget.screen_revision
                    || widget.layout.side != old_widget.layout.side,
            )
        };
        app.get_mut(self).layout = layout;
        let tucked_changed = tucked != old_widget.tucked;
        if tucked_changed {
            app.get_mut(self).tucked = tucked;
        }
        let Some((window, screen)) = window_and_screen(self, app) else {
            return;
        };
        if tucked_changed {
            if tucked {
                tuck(self, app, &window, &screen);
            } else {
                untuck(self, app, &window, &screen);
            }
        } else if screen_changed {
            reconcile_frame(self, app, &window, &screen, Some(Duration::ZERO));
        }
    }

    fn dispose(self: Handle<Self>, app: &mut App) {
        cancel_watching(self, app);
        cancel_hiding(self, app);
    }

    fn build(self: Handle<Self>, app: &mut App, context: BuildContext) -> WidgetRef {
        let window = WindowScope::of(app, context);
        let (core, display_id) = {
            let state = app.get(self);
            (state.core.clone(), state.display_id)
        };
        let brightness = MediaQuery::platform_brightness_of(app, context);
        let design = Design::of(app, brightness, &core.appearance);
        let trusted = core.permissions.read(app).accessibility;
        let Some(screen) = core.desktop.read(app).screen(display_id).cloned() else {
            return SizedBox::new().into_widget();
        };
        let layout = app.get(self).layout;
        // The permission request needs the panel's full width to be read.
        let content = if trusted {
            content(app, &core, &screen, design, layout.icon_side())
        } else {
            PermissionView {
                design,
                permissions: core.permissions.clone(),
            }
            .into_widget()
        };

        let this = self;
        let enter = {
            let window = Rc::clone(&window);
            Rc::new(move |app: &mut App, _event| {
                if let Some(screen) = live_screen(this, app) {
                    slide_out(this, app, &window, &screen);
                }
            })
        };
        // Leaving does not collapse immediately: `look_for_pointer` provides the
        // corner-crossing grace period and keeps the panel open while a native
        // popup menu is active.
        let exit = {
            let window = Rc::clone(&window);
            Rc::new(move |app: &mut App, _event| {
                if app.get(this).expanded && app.get(this).watching.is_none() {
                    look_for_pointer(this, app, Rc::clone(&window));
                }
            })
        };
        let measured: SizeChangedCallback = {
            let window = Rc::clone(&window);
            Rc::new(move |app: &mut App, _was: Size, now: Size| {
                if let Some(screen) = live_screen(this, app) {
                    follow_height(this, app, &window, &screen, now.height());
                }
            })
        };
        let tucked = app.get(this).tucked;
        MouseRegion::new()
            .on_enter(enter)
            .on_exit(exit)
            .child(body(content, height_cap(&screen, tucked), measured, layout))
            .into_widget()
    }
}

/// The current `Screen` for this panel from the desktop model.
fn live_screen(this: Handle<EdgePanelState>, app: &App) -> Option<Screen> {
    let (core, display_id) = {
        let state = app.get(this);
        (state.core.clone(), state.display_id)
    };
    core.desktop.read(app).screen(display_id).cloned()
}

/// The panel's window and screen, once it is in a window and its screen is known.
fn window_and_screen(this: Handle<EdgePanelState>, app: &mut App) -> Option<(WindowRef, Screen)> {
    let context = this.context(app);
    let window = WindowScope::maybe_of(app, context)?;
    let screen = live_screen(this, app)?;
    Some((window, screen))
}

fn cancel_watching(this: Handle<EdgePanelState>, app: &mut App) {
    if let Some(timer) = app.get_mut(this).watching.take() {
        timer.cancel(app);
    }
    let state = app.get_mut(this);
    state.edge_zone.set(None);
    state.edge_watch = None;
}

fn cancel_hiding(this: Handle<EdgePanelState>, app: &mut App) {
    if let Some(timer) = app.get_mut(this).hiding.take() {
        timer.cancel(app);
    }
}

/// Applies the panel's single geometric invariant to its window.
fn reconcile_frame(
    this: Handle<EdgePanelState>,
    app: &App,
    window: &WindowRef,
    screen: &Screen,
    animation: Option<Duration>,
) {
    let (side, expanded, tucked, content_height, trusted, has_edge_watch, edge_zone) = {
        let state = app.get(this);
        let trusted = state.core.permissions.read(app).accessibility;
        (
            state.layout.side,
            state.expanded,
            state.tucked,
            state.content_height,
            trusted,
            state.edge_watch.is_some(),
            Rc::clone(&state.edge_zone),
        )
    };
    window.set_frame(
        desired_frame(screen, side, expanded, tucked, trusted, content_height),
        animation,
    );
    if has_edge_watch && tucked && !expanded {
        let frame = frame_for_panel(screen, side, true, PANEL_WIDTH, content_height);
        edge_zone.set(Some(EdgeHotZone::for_panel(screen, side, &frame)));
    }
}

/// Whether the pointer is on the panel at its full width.
fn pointer_on_panel(this: Handle<EdgePanelState>, app: &App, screen: &Screen) -> bool {
    let state = app.get(this);
    let frame = frame_for_panel(
        screen,
        state.layout.side,
        state.tucked,
        PANEL_WIDTH,
        state.content_height,
    );
    edged_macos::pointer_location().is_some_and(|(x, y)| is_on(&frame, x, y))
}

/// The content laid out at full width and its own height whatever the window
/// shows, held at the icons' side, so the strip is the content's own cell of
/// icons; measured, so the window can follow the content's height; and told
/// the width the window shows, so the rows can set their pill by it.
fn body(content: WidgetRef, cap: f64, measured: SizeChangedCallback, layout: Layout) -> WidgetRef {
    LayoutBuilder::new(move |_app, _context, constraints| {
        PanelGeometry {
            visible_width: constraints.max_width,
            icon_side: layout.icon_side(),
            child: OverflowBox::new()
                .alignment(layout.anchor())
                .min_width(PANEL_WIDTH)
                .max_width(PANEL_WIDTH)
                .min_height(0.0)
                .max_height(f64::INFINITY)
                .child(SizeObserver::new(
                    // The height the screen allows, applied only where the
                    // parent leaves it unbounded, which the overflow box does.
                    LimitedBox::new()
                        .max_height(cap)
                        .child(SingleChildScrollView::new().child(content.clone())),
                    measured.clone(),
                ))
                .into_widget(),
        }
        .into_widget()
    })
    .into_widget()
}

/// The tallest the panel may be on this screen.
fn height_cap(screen: &Screen, tucked: bool) -> f64 {
    panel_bounds(screen, tucked).height - 2.0 * MARGIN
}

/// Sizes the window to the content, at whatever width the panel is at.
/// Uses a zero-duration animator update so an active slide animation does not
/// overwrite the new height with its old end frame.
fn follow_height(
    this: Handle<EdgePanelState>,
    app: &mut App,
    window: &WindowRef,
    screen: &Screen,
    height: f64,
) {
    if (app.get(this).content_height - height).abs() < 0.5 {
        return;
    }
    app.get_mut(this).content_height = height;
    reconcile_frame(this, app, window, screen, Some(Duration::ZERO));
}

/// Slides the panel out and starts looking for the pointer to leave.
fn slide_out(this: Handle<EdgePanelState>, app: &mut App, window: &WindowRef, screen: &Screen) {
    if app.get(this).expanded {
        return;
    }
    cancel_hiding(this, app);
    cancel_watching(this, app);
    this.set_state(app, |state| {
        state.expanded = true;
        state.away = 0;
    });
    if app.get(this).tucked {
        set_visible(window, true);
    }
    let duration = motion_of(this, app).slide_out;
    reconcile_frame(this, app, window, screen, slide(duration));
    look_for_pointer(this, app, Rc::clone(window));
}

/// Looks once for the pointer after the poll interval, and again while it is
/// found; slides the panel in once it has been missed enough times in a row.
fn look_for_pointer(this: Handle<EdgePanelState>, app: &mut App, window: WindowRef) {
    cancel_watching(this, app);
    let timer = Timer::new(
        app,
        POINTER_POLL,
        Listener::new(move |app: &mut App| {
            app.get_mut(this).watching = None;
            if !app.get(this).expanded {
                return;
            }
            if menus::any_open() {
                app.get_mut(this).away = 0;
                look_for_pointer(this, app, Rc::clone(&window));
                return;
            }
            let Some(screen) = live_screen(this, app) else {
                return;
            };
            let found = pointer_on_panel(this, app, &screen);
            let away = if found { 0 } else { app.get(this).away + 1 };
            app.get_mut(this).away = away;
            if away >= AWAY_LOOKS {
                slide_in(this, app, &window, &screen);
            } else {
                look_for_pointer(this, app, Rc::clone(&window));
            }
        }),
    );
    app.get_mut(this).watching = Some(timer);
}

/// Slides the panel in, unless access is still to be granted, when it stays
/// out. A tucked panel slides in to a hair and then goes invisible, and the
/// edge is watched for the pointer again.
fn slide_in(this: Handle<EdgePanelState>, app: &mut App, window: &WindowRef, screen: &Screen) {
    cancel_watching(this, app);
    let core = app.get(this).core.clone();
    let trusted = core.permissions.read(app).accessibility;
    core.previews
        .update(app, |previews, cx| previews.dismiss(cx));
    this.set_state(app, |state| {
        state.expanded = false;
    });
    if !trusted {
        return;
    }
    let tucked = app.get(this).tucked;
    let duration = motion_of(this, app).slide_in;
    reconcile_frame(this, app, window, screen, slide(duration));
    if tucked {
        hide_after(this, app, Rc::clone(window), duration);
    }
}

/// Tucks the panel for a full-screen window: in to a hair, then invisible,
/// with the edge watched for the pointer. A panel that is out re-aligns to the
/// full-screen bounds right away and tucks once it slides in; one waiting for
/// access stays out.
fn tuck(this: Handle<EdgePanelState>, app: &mut App, window: &WindowRef, screen: &Screen) {
    let trusted = app.get(this).core.permissions.read(app).accessibility;
    if app.get(this).expanded || !trusted {
        reconcile_frame(this, app, window, screen, Some(Duration::ZERO));
        return;
    }
    let duration = motion_of(this, app).slide_in;
    reconcile_frame(this, app, window, screen, slide(duration));
    hide_after(this, app, Rc::clone(window), duration);
}

/// Brings a tucked panel back to the strip, where the pointer reaches it on
/// its own.
fn untuck(this: Handle<EdgePanelState>, app: &mut App, window: &WindowRef, screen: &Screen) {
    cancel_hiding(this, app);
    if !app.get(this).expanded {
        cancel_watching(this, app);
    }
    set_visible(window, true);
    let trusted = app.get(this).core.permissions.read(app).accessibility;
    if app.get(this).expanded || !trusted {
        reconcile_frame(this, app, window, screen, Some(Duration::ZERO));
        return;
    }
    let duration = motion_of(this, app).slide_in;
    reconcile_frame(this, app, window, screen, slide(duration));
}

/// Once a slide in has ended, makes the tucked panel invisible and starts
/// watching the edge for the pointer.
fn hide_after(this: Handle<EdgePanelState>, app: &mut App, window: WindowRef, duration: Duration) {
    cancel_hiding(this, app);
    let timer = Timer::new(
        app,
        duration,
        Listener::new(move |app: &mut App| {
            app.get_mut(this).hiding = None;
            let state = app.get(this);
            if state.expanded || !state.tucked {
                return;
            }
            set_visible(&window, false);
            watch_edge(this, app, Rc::clone(&window));
        }),
    );
    app.get_mut(this).hiding = Some(timer);
}

/// Watches pointer movement events while the panel is tucked invisible under a
/// full-screen window, sliding out as soon as the pointer reaches this screen's edge.
///
/// Checks the cached [`EdgeHotZone`] synchronously inside the pointer callback so
/// regular mouse movement away from the edge never wakes the UI run loop.
fn watch_edge(this: Handle<EdgePanelState>, app: &mut App, window: WindowRef) {
    cancel_watching(this, app);
    let edge_zone = Rc::clone(&app.get(this).edge_zone);
    if let Some(screen) = live_screen(this, app) {
        let state = app.get(this);
        let frame = frame_for_panel(
            &screen,
            state.layout.side,
            true,
            PANEL_WIDTH,
            state.content_height,
        );
        edge_zone.set(Some(EdgeHotZone::for_panel(
            &screen,
            state.layout.side,
            &frame,
        )));
    }
    let async_app = app.to_async();
    let observer = InputObserver::pointer_moves(move |x, y| {
        if !edge_zone.get().is_some_and(|hot| hot.contains(x, y)) {
            return;
        }
        let window = Rc::clone(&window);
        async_app.post(move |app| {
            if !app.tear_off_receiver_is_live(this) {
                return;
            }
            let (expanded, tucked, side, content_height, sleeping) = {
                let state = app.get(this);
                let sleeping = state.core.desktop.read(app).sleeping;
                (
                    state.expanded,
                    state.tucked,
                    state.layout.side,
                    state.content_height,
                    sleeping,
                )
            };
            if expanded || !tucked || sleeping {
                return;
            }
            if let Some(screen) = live_screen(this, app) {
                let frame = frame_for_panel(&screen, side, true, PANEL_WIDTH, content_height);
                if is_at_edge(&screen, side, &frame, x, y) {
                    slide_out(this, app, &window, &screen);
                }
            }
        });
    });
    app.get_mut(this).edge_watch = Some(observer);
}

/// Shows or hides the window where it is, without the host's `show`, which
/// would activate the application.
fn set_visible(window: &WindowRef, visible: bool) {
    if let Some(handle) = window.native_handle() {
        edged_macos::set_alpha(handle, if visible { 1.0 } else { 0.0 });
    }
}

/// The motion the system allows now.
fn motion_of(this: Handle<EdgePanelState>, app: &App) -> Motion {
    let appearance = app.get(this).core.appearance.clone();
    Motion::for_setting(appearance.read(app).reduces_motion)
}

/// Edged's menu, the applications with no windows, then each Space of the
/// screen with its windows, every line with its icon on `icon_side`.
fn content(
    app: &mut App,
    core: &Core,
    screen: &Screen,
    design: Design,
    icon_side: Side,
) -> WidgetRef {
    let menu: sections::MenuAction = {
        let core = core.clone();
        Rc::new(move |app: &mut App, anchor| menus::edged_menu(app, anchor, &core))
    };
    let desktop = &core.desktop;
    let rows = rows::Rows {
        desktop: desktop.clone(),
        previews: core.previews.clone(),
        scale: screen.scale,
        design,
        icon_side,
    };
    let mut children = vec![sections::header(design, menu, icon_side)];
    {
        let model = desktop.read(app);
        for entry in model.windowless() {
            children.push(rows.application(entry));
        }
        for space in model.spaces_of(screen) {
            let showing = model.is_showing(space);
            let lines: Vec<WidgetRef> = model
                .windows_on_screen(space, screen)
                .into_iter()
                .map(|(entry, window)| rows.window(entry, window, showing))
                .collect();
            children.push(sections::space_section(
                desktop, space, showing, lines, design, icon_side,
            ));
        }
    }
    // Nothing above the first line or below the last: a row's own gutters
    // are the panel's margin, as they are at its sides.
    Column::new()
        .main_axis_size(MainAxisSize::Min)
        .cross_axis_alignment(CrossAxisAlignment::Stretch)
        .children(children)
        .into_widget()
}

#[cfg(test)]
mod tests {
    use edged_macos::Frame;

    use super::*;

    #[test]
    fn a_point_a_hair_past_the_edge_still_counts_as_on_the_panel() {
        let frame = Rect::from_ltwh(1412.0, 100.0, 28.0, 400.0);
        assert!(is_on(&frame, 1440.5, 300.0));
        assert!(is_on(&frame, 1412.0, 99.5));
        assert!(!is_on(&frame, 1410.0, 300.0));
        assert!(!is_on(&frame, 1420.0, 502.0));
    }

    #[test]
    fn the_edge_is_reached_only_level_with_the_panel() {
        let screen = Screen {
            display_id: 1,
            uuid: String::new(),
            frame: Frame {
                x: 0.0,
                y: 0.0,
                width: 1440.0,
                height: 900.0,
            },
            visible_frame: Frame {
                x: 0.0,
                y: 25.0,
                width: 1440.0,
                height: 875.0,
            },
            scale: 2.0,
            is_main: true,
        };
        let frame = frame_for(&screen, Side::Right, PANEL_WIDTH, 400.0);
        assert_eq!(frame.right, 1440.0);
        assert!(is_at_edge(
            &screen,
            Side::Right,
            &frame,
            1439.5,
            frame.top + 10.0
        ));
        assert!(!is_at_edge(
            &screen,
            Side::Right,
            &frame,
            1430.0,
            frame.top + 10.0
        ));
        assert!(!is_at_edge(
            &screen,
            Side::Right,
            &frame,
            1439.5,
            frame.bottom + 20.0
        ));

        let frame = frame_for(&screen, Side::Left, PANEL_WIDTH, 400.0);
        assert_eq!(frame.left, 0.0);
        assert!(is_at_edge(
            &screen,
            Side::Left,
            &frame,
            0.5,
            frame.top + 10.0
        ));
        assert!(!is_at_edge(
            &screen,
            Side::Left,
            &frame,
            10.0,
            frame.top + 10.0
        ));
        // Side-by-side monitors: a pointer far past the screen's outer edge on an
        // adjacent display must not trigger this display's tucked panel.
        assert!(!is_at_edge(
            &screen,
            Side::Right,
            &frame_for(&screen, Side::Right, PANEL_WIDTH, 400.0),
            2000.0,
            frame.top + 10.0
        ));
        assert!(!is_at_edge(
            &screen,
            Side::Left,
            &frame,
            -500.0,
            frame.top + 10.0
        ));
    }

    #[test]
    fn tucked_fullscreen_panel_aligns_to_physical_edge_even_when_dock_shares_that_side() {
        let dock_right = Screen {
            display_id: 1,
            uuid: String::new(),
            frame: Frame {
                x: 0.0,
                y: 0.0,
                width: 1440.0,
                height: 900.0,
            },
            visible_frame: Frame {
                x: 0.0,
                y: 25.0,
                width: 1370.0,
                height: 875.0,
            },
            scale: 2.0,
            is_main: true,
        };
        let tucked_expanded = desired_frame(&dock_right, Side::Right, true, true, true, 400.0);
        // Expanded tucked panel sits flush at physical right edge (1440.0), so the
        // waking pointer stays on the panel and never bounces shut.
        assert_eq!(tucked_expanded.right, 1440.0);
        assert!(is_at_edge(
            &dock_right,
            Side::Right,
            &tucked_expanded,
            1439.5,
            tucked_expanded.top + 10.0
        ));
        assert!(is_on(&tucked_expanded, 1439.5, tucked_expanded.top + 10.0));
        // Must NOT trigger 70pt inward at the hidden Dock boundary (full-screen scrollbar).
        assert!(!is_at_edge(
            &dock_right,
            Side::Right,
            &tucked_expanded,
            1370.0,
            tucked_expanded.top + 10.0
        ));
        // Adjacent monitor to the right still must not trigger.
        assert!(!is_at_edge(
            &dock_right,
            Side::Right,
            &tucked_expanded,
            1500.0,
            tucked_expanded.top + 10.0
        ));

        let dock_left = Screen {
            visible_frame: Frame {
                x: 70.0,
                y: 25.0,
                width: 1370.0,
                height: 875.0,
            },
            ..dock_right
        };
        let left_expanded = desired_frame(&dock_left, Side::Left, true, true, true, 400.0);
        assert_eq!(left_expanded.left, 0.0);
        assert!(is_at_edge(
            &dock_left,
            Side::Left,
            &left_expanded,
            0.5,
            left_expanded.top + 10.0
        ));
        assert!(is_on(&left_expanded, 0.5, left_expanded.top + 10.0));
        assert!(!is_at_edge(
            &dock_left,
            Side::Left,
            &left_expanded,
            70.0,
            left_expanded.top + 10.0
        ));
        assert!(!is_at_edge(
            &dock_left,
            Side::Left,
            &left_expanded,
            -100.0,
            left_expanded.top + 10.0
        ));
    }

    #[test]
    fn desired_frame_follows_screen_resize_and_state() {
        let narrow = Screen {
            display_id: 1,
            uuid: String::new(),
            frame: Frame {
                x: 0.0,
                y: 0.0,
                width: 1440.0,
                height: 900.0,
            },
            visible_frame: Frame {
                x: 0.0,
                y: 25.0,
                width: 1440.0,
                height: 875.0,
            },
            scale: 2.0,
            is_main: true,
        };
        let wide = Screen {
            frame: Frame {
                width: 1920.0,
                height: 1080.0,
                ..narrow.frame
            },
            visible_frame: Frame {
                width: 1920.0,
                height: 1055.0,
                ..narrow.visible_frame
            },
            ..narrow.clone()
        };
        let collapsed_before = desired_frame(&narrow, Side::Right, false, false, true, 400.0);
        let collapsed_after = desired_frame(&wide, Side::Right, false, false, true, 400.0);
        assert_eq!(collapsed_before.right, 1440.0);
        assert_eq!(collapsed_after.right, 1920.0);
        assert_eq!(collapsed_after.width(), STRIP_WIDTH);
        let untrusted = desired_frame(&wide, Side::Right, false, false, false, 400.0);
        assert_eq!(untrusted.width(), PANEL_WIDTH);
    }

    #[test]
    fn the_icons_are_at_the_edge_while_unfolding_and_at_the_far_side_while_sliding() {
        let unfold = Layout {
            side: Side::Right,
            reveal: PanelReveal::Unfold,
        };
        assert_eq!(unfold.icon_side(), Side::Right);
        let slide = Layout {
            side: Side::Right,
            reveal: PanelReveal::Slide,
        };
        assert_eq!(slide.icon_side(), Side::Left);
        let left = Layout {
            side: Side::Left,
            reveal: PanelReveal::Slide,
        };
        assert_eq!(left.icon_side(), Side::Right);
    }
}
