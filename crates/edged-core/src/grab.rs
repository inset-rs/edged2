//! A window held by the modifier keys and moved, resized or arranged by the pointer,
//! with no click: hold the move chord, ⌥ unless set otherwise, and the window under the
//! pointer follows it; hold the resize chord, ⌥⌃, and a corner of it does; hold the
//! arrange chord, ⌃⌘, and the direction the pointer goes picks a zone of the screen the
//! window is put in when the keys are let go, which a ring at the pointer shows. Letting
//! go of the keys lets go of the window.
//!
//! The hold keeps where the pointer took it and where it is now, so what shows it reads
//! the same state the gesture does.

use std::time::{Duration, Instant};

use edged_macos::{
    Frame, Input, InputObserver, Modifiers, ReadWindowOutcome, Screen, Side, Window,
};
use waft_foundation::{App, Context, Entity, Listener, Subscription, Timer};

use crate::clearing::STRIP_WIDTH;
use crate::desktop::Desktop;
use crate::settings::{ResizeCorner, Settings};
use crate::zone::{Direction, RingZones, Zone};

/// Pointer travel before a hold moves anything: a tap of the keys alone does nothing.
const DEAD_ZONE: f64 = 4.0;
/// The smallest a window is resized to.
const MIN_SIZE: f64 = 100.0;
/// Delay before showing the Ring overlay so common system shortcuts that share the
/// arrange chord as a prefix (e.g. ⌃⌘F, ⌃⌘Space, ⌃⌘Q) never flash the Ring.
const RING_DELAY: Duration = Duration::from_millis(120);
/// Minimum interval between AX move/resize IPC writes while dragging, coalescing
/// 120–240 Hz pointer bursts to the latest position.
const MOVE_INTERVAL: Duration = Duration::from_millis(16);

/// What a hold does to its window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Move,
    Resize,
    /// Puts the window in the zone the pointer's direction picks, once the keys are
    /// let go.
    Arrange,
}

/// The corner a resize drags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Corner {
    pub left: bool,
    pub top: bool,
}

impl Corner {
    const BOTTOM_RIGHT: Corner = Corner {
        left: false,
        top: false,
    };

    fn nearest(frame: &Frame, (x, y): (f64, f64)) -> Corner {
        Corner {
            left: x - frame.x < frame.width / 2.0,
            top: y - frame.y < frame.height / 2.0,
        }
    }

    /// The corner a resize drags, by the setting: a fixed one, or the one nearest the
    /// pointer.
    fn for_setting(setting: ResizeCorner, frame: &Frame, pointer: (f64, f64)) -> Corner {
        match setting {
            ResizeCorner::BottomRight => Corner::BOTTOM_RIGHT,
            ResizeCorner::Nearest => Corner::nearest(frame, pointer),
        }
    }
}

/// A window held by the keys.
#[derive(Clone, Debug)]
pub struct Hold {
    pub window: Window,
    pub mode: Mode,
    /// Where the pointer was when the hold began, in screen space.
    pub origin: (f64, f64),
    /// Where the pointer is now.
    pub pointer: (f64, f64),
    /// The window's frame when the hold began; the move is measured from it.
    pub frame: Frame,
    pub corner: Corner,
    /// Whether the pointer has travelled past the dead zone.
    pub moving: bool,
    /// Whether the Ring overlay should be shown (delayed briefly so keyboard
    /// shortcuts sharing the chord prefix do not flash it).
    pub ring_visible: bool,
    /// The usable area of the screen the window was on when the hold began: what the
    /// ring's zones are cut from.
    pub usable: Frame,
    /// The zone each direction of the ring picks, as set when the hold began.
    pub zones: RingZones,
}

impl Hold {
    fn offset(&self) -> (f64, f64) {
        (
            self.pointer.0 - self.origin.0,
            self.pointer.1 - self.origin.1,
        )
    }

    /// The frame the window is given for where the pointer is now; an arranging hold
    /// leaves the frame as it is until the keys are let go.
    pub fn frame_now(&self) -> Frame {
        let (dx, dy) = self.offset();
        match self.mode {
            Mode::Move => Frame {
                x: self.frame.x + dx,
                y: self.frame.y + dy,
                ..self.frame
            },
            Mode::Resize => resized(&self.frame, self.corner, dx, dy),
            Mode::Arrange => self.frame,
        }
    }

    /// The zone the pointer's direction picks, for an arranging hold; `None` while the
    /// pointer has not left the ring's dead zone, or in a direction set to nothing.
    pub fn zone(&self) -> Option<Zone> {
        if self.mode != Mode::Arrange {
            return None;
        }
        let direction = Direction::of(self.offset())?;
        self.zones[direction.index()]
    }

    /// Where the window would go if the keys were let go now.
    pub fn target(&self) -> Option<Frame> {
        self.zone().map(|zone| zone.frame(&self.usable))
    }
}

/// `frame` moved the least that keeps it within `usable`: a window wider or taller than
/// the area sits at its top-left.
fn kept_on(frame: &Frame, usable: &Frame) -> Frame {
    let x = frame
        .x
        .min(usable.x + usable.width - frame.width)
        .max(usable.x);
    let y = frame
        .y
        .min(usable.y + usable.height - frame.height)
        .max(usable.y);
    Frame { x, y, ..*frame }
}

/// `frame` cut down to what lies within `usable`: a resize stops at the screen's edge.
fn kept_within(frame: &Frame, usable: &Frame) -> Frame {
    let left = frame.x.max(usable.x);
    let top = frame.y.max(usable.y);
    let right = (frame.x + frame.width).min(usable.x + usable.width);
    let bottom = (frame.y + frame.height).min(usable.y + usable.height);
    Frame {
        x: left,
        y: top,
        width: (right - left).max(MIN_SIZE.min(usable.width)),
        height: (bottom - top).max(MIN_SIZE.min(usable.height)),
    }
}

/// `frame` with its `corner` dragged by `(dx, dy)`, never below the smallest size.
fn resized(frame: &Frame, corner: Corner, dx: f64, dy: f64) -> Frame {
    let (mut x, mut width) = (frame.x, frame.width);
    if corner.left {
        let new_width = (width - dx).max(MIN_SIZE);
        x += width - new_width;
        width = new_width;
    } else {
        width = (width + dx).max(MIN_SIZE);
    }
    let (mut y, mut height) = (frame.y, frame.height);
    if corner.top {
        let new_height = (height - dy).max(MIN_SIZE);
        y += height - new_height;
        height = new_height;
    } else {
        height = (height + dy).max(MIN_SIZE);
    }
    Frame {
        x,
        y,
        width,
        height,
    }
}

/// The mode the keys held ask for, by the chords set; the first of move, resize and
/// arrange when two are the same. Anything else holds nothing.
fn mode_for(modifiers: Modifiers, settings: &Settings) -> Option<Mode> {
    if settings.move_enabled && settings.move_chord.matches(modifiers) {
        Some(Mode::Move)
    } else if settings.resize_enabled && settings.resize_chord.matches(modifiers) {
        Some(Mode::Resize)
    } else if settings.ring_enabled && settings.arrange_chord.matches(modifiers) {
        Some(Mode::Arrange)
    } else {
        None
    }
}

/// Subtracts the collapsed panel strip on `side` from a screen's usable area so
/// Ring placements never collide with `Clearing`.
fn ring_usable_area(usable: Frame, side: Side) -> Frame {
    let width = (usable.width - STRIP_WIDTH).max(MIN_SIZE.min(usable.width));
    let x = match side {
        Side::Left => usable.x + (usable.width - width),
        Side::Right => usable.x,
    };
    Frame { x, width, ..usable }
}

/// Adjusts a resized window's origin after reading back its actual `(actual_width,
/// actual_height)` so the opposite corner stays fixed at `target`'s opposite edge
/// even when the application clamps to a larger minimum size or the window started
/// partially off-screen.
fn anchor_resized_origin(
    target: &Frame,
    corner: Corner,
    actual_width: f64,
    actual_height: f64,
) -> (f64, f64) {
    let x = if corner.left {
        target.right() - actual_width
    } else {
        target.x
    };
    let y = if corner.top {
        target.bottom() - actual_height
    } else {
        target.y
    };
    (x, y)
}

/// Decision when a `Moved` event arrives while holding a window: if live
/// modifiers no longer match any active chord (for example because the user
/// released a flicked Ring gesture while a `Moved` was still queued), release
/// cleanly through `keys_changed` rather than cancelling the gesture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PointerStep {
    Continue,
    Release,
}

fn classify_pointer_step(live_modifiers: Modifiers, settings: &Settings) -> PointerStep {
    if mode_for(live_modifiers, settings).is_none() {
        PointerStep::Release
    } else {
        PointerStep::Continue
    }
}

fn needs_final_motion_flush(
    mode: Mode,
    moving: bool,
    last_applied_pointer: Option<(f64, f64)>,
    current_pointer: (f64, f64),
) -> bool {
    moving && mode != Mode::Arrange && last_applied_pointer != Some(current_pointer)
}

/// Whether transitioning from `previous` modifiers to `current` should switch
/// an active hold's mode rather than releasing it: only when modifiers are added,
/// so releasing one key from a superset chord never accidentally switches to a
/// subset chord's mode.
fn should_switch_mode(previous: Modifiers, current: Modifiers) -> bool {
    current.count() > previous.count()
}

pub struct Grab {
    desktop: Entity<Desktop>,
    settings: Entity<Settings>,
    /// The window held now, if any.
    pub hold: Option<Hold>,
    /// Where the pointer was last seen while a window is held.
    pointer: (f64, f64),
    /// Last modifier state seen, for distinguishing key additions from releases.
    held_modifiers: Modifiers,
    /// When the last AX move/resize write was sent during the current hold.
    last_apply: Option<Instant>,
    /// The pointer coordinate last written to the held window, so releasing
    /// flushes any unapplied final delta even when no coalescing timer is pending.
    last_applied_pointer: Option<(f64, f64)>,
    /// Coalesced flush timer when a pointer burst arrives within `MOVE_INTERVAL`.
    pending_apply: Option<Timer>,
    /// Delay timer before revealing the Ring overlay on an arrange hold.
    ring_timer: Option<Timer>,
    _keys: InputObserver,
    /// The watch on the pointer (and cancelling key/mouse presses), kept only while
    /// a window is held: every move of the mouse anywhere would otherwise wake the app.
    pointer_watch: Option<InputObserver>,
    _sleep_watch: Subscription,
}

impl Grab {
    /// Starts listening to the keys; nothing is held, and no pointer is watched, until
    /// a configured chord goes down.
    pub fn start(
        cx: &mut Context<Grab>,
        desktop: Entity<Desktop>,
        settings: Entity<Settings>,
    ) -> Grab {
        let keys = InputObserver::keys(Grab::relay(cx));
        let sleep_watch = cx.observe(&desktop, |grab: &mut Grab, desktop, cx| {
            if desktop.read(cx).sleeping && grab.hold.is_some() {
                grab.cancel(cx);
            }
        });
        Grab {
            desktop,
            settings,
            hold: None,
            pointer: (0.0, 0.0),
            held_modifiers: Modifiers::default(),
            last_apply: None,
            last_applied_pointer: None,
            pending_apply: None,
            ring_timer: None,
            _keys: keys,
            pointer_watch: None,
            _sleep_watch: sleep_watch,
        }
    }

    /// Whether a move, resize, or arrange hold is currently active.
    pub fn is_holding(&self) -> bool {
        self.hold.is_some()
    }

    /// A callback that brings an input to this entity on the app's next turn.
    fn relay(cx: &mut Context<Grab>) -> impl Fn(Input) + 'static {
        let this = cx.weak_entity();
        let cx_async = cx.to_async();
        move |input| {
            let this = this.clone();
            cx_async.post(move |app| {
                if let Some(grab) = this.upgrade() {
                    grab.update(app, |grab, cx| grab.input(cx, input));
                }
            });
        }
    }

    fn input(&mut self, cx: &mut Context<Grab>, input: Input) {
        match input {
            Input::Moved { x, y } => self.moved(cx, (x, y)),
            Input::Modifiers(modifiers) => self.keys_changed(cx, modifiers),
            Input::Cancel => self.cancel(cx),
        }
    }

    fn keys_changed(&mut self, cx: &mut Context<Grab>, modifiers: Modifiers) {
        let previous = self.held_modifiers;
        self.held_modifiers = modifiers;
        let wanted = {
            let settings = self.settings.read(cx);
            mode_for(modifiers, settings)
        };
        match (&mut self.hold, wanted) {
            (None, Some(mode)) => self.take_hold(cx, mode),
            (Some(hold), Some(mode)) if hold.mode != mode => {
                if !should_switch_mode(previous, modifiers) {
                    self.let_go(cx);
                    return;
                }
                // Additional modifier pressed mid-hold: continue from the current frame.
                let corner = self.settings.read(cx).resize_corner;
                hold.frame = hold.frame_now();
                hold.origin = self.pointer;
                hold.corner = Corner::for_setting(corner, &hold.frame, self.pointer);
                hold.mode = mode;
                hold.ring_visible = false;
                if mode == Mode::Arrange {
                    self.schedule_ring_reveal(cx);
                } else {
                    self.cancel_ring_timer(cx);
                }
                cx.notify();
            }
            (Some(_), None) => self.let_go(cx),
            _ => {}
        }
    }

    fn take_hold(&mut self, cx: &mut Context<Grab>, mode: Mode) {
        if self.desktop.read(cx).sleeping {
            return;
        }
        let Some(pointer) = edged_macos::pointer_location() else {
            return;
        };
        let Some(window) = self.window_under(cx, pointer) else {
            return;
        };
        if window.is_fullscreen || window.is_minimized {
            return;
        }
        let frame = window.frame;
        let usable = self.usable_area_of(cx, &window).unwrap_or(frame);
        let (corner, zones) = {
            let settings = self.settings.read(cx);
            (
                Corner::for_setting(settings.resize_corner, &frame, pointer),
                settings.ring_zones,
            )
        };
        self.pointer = pointer;
        self.last_apply = None;
        self.last_applied_pointer = None;
        self.cancel_pending_apply(cx);
        self.cancel_ring_timer(cx);
        self.hold = Some(Hold {
            window,
            mode,
            origin: pointer,
            pointer,
            frame,
            corner,
            moving: false,
            ring_visible: false,
            usable,
            zones,
        });
        self.pointer_watch = Some(InputObserver::pointer(Grab::relay(cx)));
        if mode == Mode::Arrange {
            self.schedule_ring_reveal(cx);
        }
        cx.notify();
    }

    /// Resolves the frontmost controllable window under `pointer`: checks cached
    /// desktop windows first (refreshing live frame), and falls back to on-demand
    /// Accessibility resolution per z-order candidate so newly opened, accessory,
    /// slow, or non-standard windows are always found. Stops on `TimedOut` so an
    /// unresponsive frontmost window is never bypassed to grab a window behind it.
    fn window_under(&self, cx: &Context<Grab>, pointer: (f64, f64)) -> Option<Window> {
        let candidates = edged_macos::windows_at(pointer);
        for (pid, id) in candidates {
            if let Some(mut window) = self.desktop.read(cx).window(id).cloned() {
                if !window.refresh_frame() {
                    return None;
                }
                return Some(window);
            }
            match edged_macos::resolve_window_at(pid, id, pointer) {
                ReadWindowOutcome::Found(window) => return Some(window),
                ReadWindowOutcome::TimedOut => return None,
                ReadWindowOutcome::NotAWindow => {}
            }
        }
        None
    }

    fn moved(&mut self, cx: &mut Context<Grab>, pointer: (f64, f64)) {
        self.moved_with_modifiers(cx, pointer, edged_macos::modifiers_held());
    }

    fn moved_with_modifiers(
        &mut self,
        cx: &mut Context<Grab>,
        pointer: (f64, f64),
        live_modifiers: Modifiers,
    ) {
        self.pointer = pointer;
        // Reconcile against live modifier state in case a key-up already happened
        // ahead of this queued `Moved` event (or was missed during secure input):
        // route through `keys_changed` so releasing a flicked Ring gesture commits
        // its target instead of cancelling.
        if classify_pointer_step(live_modifiers, self.settings.read(cx)) == PointerStep::Release {
            if let Some(hold) = &mut self.hold {
                hold.pointer = pointer;
            }
            self.keys_changed(cx, live_modifiers);
            return;
        }
        let Some(hold) = &mut self.hold else {
            return;
        };
        hold.pointer = pointer;
        if hold.mode == Mode::Arrange {
            // Once the pointer leaves the ring's dead zone, show the ring immediately
            // even before `RING_DELAY` elapses.
            if !hold.ring_visible && Direction::of(hold.offset()).is_some() {
                hold.ring_visible = true;
                self.cancel_ring_timer(cx);
            }
            cx.notify();
            return;
        }
        if !hold.moving {
            let (dx, dy) = (pointer.0 - hold.origin.0, pointer.1 - hold.origin.1);
            if dx.abs().max(dy.abs()) < DEAD_ZONE {
                return;
            }
            hold.moving = true;
            // A window held is one the user is looking at: in front, as a click would put it.
            hold.window.focus();
        }
        let ready = self
            .last_apply
            .is_none_or(|last| last.elapsed() >= MOVE_INTERVAL);
        if ready {
            self.apply_motion(cx);
        } else if self.pending_apply.is_none() {
            let remaining = MOVE_INTERVAL
                .saturating_sub(self.last_apply.map_or(Duration::ZERO, |t| t.elapsed()));
            let this = cx.weak_entity();
            self.pending_apply = Some(Timer::new(
                cx,
                remaining,
                Listener::new(move |app: &mut App| {
                    if let Some(grab) = this.upgrade() {
                        grab.update(app, |grab, cx| {
                            grab.pending_apply = None;
                            grab.apply_motion(cx);
                        });
                    }
                }),
            ));
        }
    }

    /// Sends the latest coalesced move or resize frame to the held window.
    fn apply_motion(&mut self, cx: &mut Context<Grab>) {
        let pointer = self.pointer;
        let settings = self.settings.read(cx);
        let stays_on_screen = match self.hold.as_ref().map(|hold| hold.mode) {
            Some(Mode::Move) => settings.move_stays_on_screen,
            Some(Mode::Resize) => settings.resize_stays_on_screen,
            _ => false,
        };
        // The screen the pointer is on bounds the window; crossing to another display
        // takes the window along.
        let screen_under_pointer = self
            .desktop
            .read(cx)
            .screen_at(pointer)
            .map(|screen| screen.visible_frame);
        let Some(hold) = &self.hold else {
            return;
        };
        if !hold.moving {
            return;
        }
        let mut frame = hold.frame_now();
        if stays_on_screen {
            let usable = screen_under_pointer.unwrap_or(hold.usable);
            frame = match hold.mode {
                Mode::Move => kept_on(&frame, &usable),
                Mode::Resize => kept_within(&frame, &usable),
                Mode::Arrange => frame,
            };
        }
        match hold.mode {
            Mode::Move => hold.window.set_position(frame.x, frame.y),
            Mode::Resize => {
                hold.window.set_size(frame.width, frame.height);
                if hold.corner.left || hold.corner.top {
                    let (actual_w, actual_h) =
                        hold.window.size().unwrap_or((frame.width, frame.height));
                    let (x, y) = anchor_resized_origin(&frame, hold.corner, actual_w, actual_h);
                    hold.window.set_position(x, y);
                }
            }
            Mode::Arrange => {}
        }
        self.last_apply = Some(Instant::now());
        self.last_applied_pointer = Some(pointer);
        cx.notify();
    }

    /// Cancels an active hold without applying any Ring destination.
    fn cancel(&mut self, cx: &mut Context<Grab>) {
        self.pointer_watch = None;
        self.last_applied_pointer = None;
        self.cancel_pending_apply(cx);
        self.cancel_ring_timer(cx);
        if self.hold.take().is_some() {
            cx.notify();
        }
    }

    /// Lets go of the window, flushing any unapplied Move/Resize pointer delta
    /// (whether or not a coalescing timer was pending) and putting the window
    /// in the zone the pointer picked if the hold was an arranging one.
    fn let_go(&mut self, cx: &mut Context<Grab>) {
        self.pointer_watch = None;
        self.cancel_pending_apply(cx);
        let needs_final_apply = self.hold.as_ref().is_some_and(|hold| {
            needs_final_motion_flush(
                hold.mode,
                hold.moving,
                self.last_applied_pointer,
                hold.pointer,
            )
        });
        if needs_final_apply {
            self.apply_motion(cx);
        }
        self.last_applied_pointer = None;
        self.cancel_ring_timer(cx);
        let Some(hold) = self.hold.take() else {
            return;
        };
        if let Some(frame) = hold.target() {
            hold.window.set_position(frame.x, frame.y);
            hold.window.set_size(frame.width, frame.height);
            hold.window.focus();
        }
        cx.notify();
    }

    fn schedule_ring_reveal(&mut self, cx: &mut Context<Grab>) {
        self.cancel_ring_timer(cx);
        let this = cx.weak_entity();
        self.ring_timer = Some(Timer::new(
            cx,
            RING_DELAY,
            Listener::new(move |app: &mut App| {
                if let Some(grab) = this.upgrade() {
                    grab.update(app, |grab, cx| {
                        grab.ring_timer = None;
                        if let Some(hold) = &mut grab.hold
                            && hold.mode == Mode::Arrange
                            && !hold.ring_visible
                        {
                            hold.ring_visible = true;
                            cx.notify();
                        }
                    });
                }
            }),
        ));
    }

    fn cancel_ring_timer(&mut self, cx: &mut Context<Grab>) {
        if let Some(timer) = self.ring_timer.take() {
            timer.cancel(cx);
        }
    }

    fn cancel_pending_apply(&mut self, cx: &mut Context<Grab>) {
        if let Some(timer) = self.pending_apply.take() {
            timer.cancel(cx);
        }
    }

    /// The usable area of the screen a window is on, minus the collapsed panel strip
    /// so Ring destinations never fight `Clearing`.
    fn usable_area_of(&self, cx: &Context<Grab>, window: &Window) -> Option<Frame> {
        let side = self.settings.read(cx).panel_side;
        self.desktop
            .read(cx)
            .screen_of(window)
            .map(|screen: &Screen| ring_usable_area(screen.visible_frame, side))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> Frame {
        Frame {
            x: 100.0,
            y: 200.0,
            width: 400.0,
            height: 300.0,
        }
    }

    #[test]
    fn the_chords_set_pick_the_mode_and_the_move_chord_wins_a_tie() {
        let settings = Settings::for_test();
        let move_modifiers = Modifiers {
            control: true,
            shift: true,
            ..Modifiers::default()
        };
        let resize_modifiers = Modifiers {
            option: true,
            shift: true,
            ..Modifiers::default()
        };

        assert_eq!(mode_for(move_modifiers, &settings), Some(Mode::Move));
        assert_eq!(mode_for(resize_modifiers, &settings), Some(Mode::Resize));
        assert_eq!(
            mode_for(
                Modifiers {
                    option: true,
                    ..move_modifiers
                },
                &settings
            ),
            None
        );
        assert_eq!(mode_for(Modifiers::default(), &settings), None);

        let same = Settings {
            resize_chord: settings.move_chord,
            ..settings
        };
        assert_eq!(mode_for(move_modifiers, &same), Some(Mode::Move));
    }

    #[test]
    fn move_resize_and_ring_are_independently_enabled() {
        let mut settings = Settings::for_test();
        settings.resize_chord = settings.move_chord;
        let modifiers = Modifiers {
            control: true,
            shift: true,
            ..Modifiers::default()
        };
        settings.move_enabled = false;
        assert_eq!(mode_for(modifiers, &settings), Some(Mode::Resize));
        settings.resize_enabled = false;
        assert_eq!(mode_for(modifiers, &settings), None);
        let ring = Modifiers {
            control: true,
            command: true,
            ..Modifiers::default()
        };
        assert_eq!(mode_for(ring, &settings), Some(Mode::Arrange));
        settings.move_enabled = true;
        assert_eq!(mode_for(modifiers, &settings), Some(Mode::Move));
        settings.ring_enabled = false;
        assert_eq!(mode_for(ring, &settings), None);
    }

    #[test]
    fn the_ring_switched_off_leaves_its_chord_unanswered() {
        let settings = Settings {
            ring_enabled: false,
            ..Settings::for_test()
        };
        let arrange = Modifiers {
            control: true,
            command: true,
            ..Modifiers::default()
        };
        assert_eq!(mode_for(arrange, &settings), None);
        assert_eq!(
            mode_for(arrange, &Settings::for_test()),
            Some(Mode::Arrange)
        );
    }

    #[test]
    fn a_window_kept_on_screen_stops_at_its_edges_and_a_resize_within_them() {
        let usable = Frame {
            x: 0.0,
            y: 25.0,
            width: 1000.0,
            height: 600.0,
        };
        let past = Frame {
            x: 800.0,
            y: -50.0,
            ..frame()
        };
        let kept = kept_on(&past, &usable);
        assert_eq!((kept.x, kept.y), (600.0, 25.0));
        assert_eq!((kept.width, kept.height), (400.0, 300.0));
        let grown = Frame {
            x: 700.0,
            y: 400.0,
            width: 500.0,
            height: 400.0,
        };
        let within = kept_within(&grown, &usable);
        assert_eq!(
            (within.x + within.width, within.y + within.height),
            (1000.0, 625.0)
        );
    }

    #[test]
    fn the_corner_setting_picks_a_fixed_corner_or_the_nearest() {
        let pointer = (120.0, 220.0);
        assert_eq!(
            Corner::for_setting(ResizeCorner::BottomRight, &frame(), pointer),
            Corner::BOTTOM_RIGHT
        );
        let nearest = Corner::for_setting(ResizeCorner::Nearest, &frame(), pointer);
        assert!(nearest.left && nearest.top);
    }

    #[test]
    fn a_resize_drags_the_nearest_corner_and_keeps_the_opposite_one_still() {
        let corner = Corner::nearest(&frame(), (120.0, 220.0));
        assert!(corner.left && corner.top);
        let dragged = resized(&frame(), corner, -10.0, 20.0);
        assert_eq!((dragged.x, dragged.y), (90.0, 220.0));
        assert_eq!((dragged.width, dragged.height), (410.0, 280.0));
        assert_eq!(dragged.x + dragged.width, frame().x + frame().width);

        let corner = Corner::nearest(&frame(), (480.0, 480.0));
        assert!(!corner.left && !corner.top);
        let dragged = resized(&frame(), corner, -500.0, -500.0);
        assert_eq!(dragged.width, MIN_SIZE);
        assert_eq!(dragged.height, MIN_SIZE);
        assert_eq!((dragged.x, dragged.y), (100.0, 200.0));
    }

    #[test]
    fn releasing_one_key_of_a_superset_chord_does_not_switch_mode() {
        let single = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        let pair = Modifiers {
            control: true,
            command: true,
            ..Modifiers::default()
        };
        assert!(should_switch_mode(single, pair));
        assert!(!should_switch_mode(pair, single));
    }

    #[test]
    fn clamped_resize_keeps_opposite_corner_fixed_and_overflowing_window_does_not_jump() {
        let corner = Corner {
            left: true,
            top: true,
        };
        // Normal window: x=100, y=200, w=400, h=300 => right=500, bottom=500.
        // Shrinking from top-left to 150x150, app clamps minimum size to 250x220.
        let target = Frame {
            x: 350.0,
            y: 350.0,
            width: 150.0,
            height: 150.0,
        };
        let (x, y) = anchor_resized_origin(&target, corner, 250.0, 220.0);
        assert_eq!(x + 250.0, target.right());
        assert_eq!(y + 220.0, target.bottom());

        // Overflowing window (x=1000, w=600 on 1440-wide screen) clamped by
        // `kept_within` to x=1000, w=440: must not jump right when app accepts 440.
        let usable = Frame {
            x: 0.0,
            y: 25.0,
            width: 1440.0,
            height: 875.0,
        };
        let overflowing = Frame {
            x: 1000.0,
            y: 100.0,
            width: 600.0,
            height: 400.0,
        };
        let clamped = kept_within(&overflowing, &usable);
        let (x, y) = anchor_resized_origin(&clamped, corner, clamped.width, clamped.height);
        assert_eq!((x, y), (1000.0, 100.0));
    }

    #[test]
    fn ring_usable_area_subtracts_panel_strip() {
        let usable = Frame {
            x: 0.0,
            y: 25.0,
            width: 1440.0,
            height: 875.0,
        };
        let right = ring_usable_area(usable, Side::Right);
        assert_eq!((right.x, right.width), (0.0, 1440.0 - STRIP_WIDTH));
        let left = ring_usable_area(usable, Side::Left);
        assert_eq!((left.x, left.width), (STRIP_WIDTH, 1440.0 - STRIP_WIDTH));
    }

    #[test]
    fn queued_move_after_modifier_release_triggers_release_not_cancel() {
        let settings = Settings::for_test();
        let arrange = Modifiers {
            control: true,
            command: true,
            ..Modifiers::default()
        };
        assert_eq!(
            classify_pointer_step(arrange, &settings),
            PointerStep::Continue
        );
        assert_eq!(
            classify_pointer_step(Modifiers::default(), &settings),
            PointerStep::Release
        );
    }

    #[test]
    fn move_and_resize_flush_unapplied_final_pointer_even_without_pending_timer() {
        assert!(needs_final_motion_flush(
            Mode::Move,
            true,
            Some((100.0, 100.0)),
            (145.0, 100.0),
        ));
        assert!(needs_final_motion_flush(
            Mode::Resize,
            true,
            None,
            (145.0, 100.0),
        ));
        // Already applied at the same pointer -> no redundant IPC.
        assert!(!needs_final_motion_flush(
            Mode::Move,
            true,
            Some((145.0, 100.0)),
            (145.0, 100.0),
        ));
        // Arrange applies its zone on release, never motion frames.
        assert!(!needs_final_motion_flush(
            Mode::Arrange,
            true,
            Some((100.0, 100.0)),
            (145.0, 100.0),
        ));
        // Still inside dead zone -> never move.
        assert!(!needs_final_motion_flush(
            Mode::Move,
            false,
            None,
            (102.0, 100.0),
        ));
    }
}
