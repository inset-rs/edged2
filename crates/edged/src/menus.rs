//! What a right-click offers, as the system's own menus, through the host.
//!
//! A menu is described first and shown after, so the choice comes back to
//! whoever asked with the app still in hand. Every choice is a method of an
//! entity; the menu itself decides nothing.

use std::cell::Cell;

use edged_core::{Core, Desktop, Permission};
use edged_macos::{Application, Window};
use waft::ui::{CheckState, MenuItemCheck, ViewId};
use waft::{App, Entity, MenuEntry, MenuItem, Offset};

thread_local! {
    /// How many asynchronous native context menus are currently open.
    /// While one is open, the panel stays expanded instead of sliding in under it.
    static OPEN_MENUS: Cell<usize> = const { Cell::new(0) };
}

/// Whether any native popup menu opened from Edged is currently shown.
pub fn any_open() -> bool {
    OPEN_MENUS.with(|count| count.get() > 0)
}

struct OpenMenuGuard;

impl OpenMenuGuard {
    fn enter() -> Self {
        OPEN_MENUS.with(|count| count.set(count.get() + 1));
        Self
    }
}

impl Drop for OpenMenuGuard {
    fn drop(&mut self) {
        OPEN_MENUS.with(|count| count.set(count.get().saturating_sub(1)));
    }
}

type Action = Box<dyn FnOnce(&mut App)>;

/// Where a menu opens: a point in a view, in logical pixels from its top-left corner.
#[derive(Clone, Copy, Debug)]
pub struct MenuAnchor {
    pub view: ViewId,
    pub at: Offset,
}

/// A menu under construction: entries and what choosing each one does. An
/// item's id is its action's index.
#[derive(Default)]
pub struct Menu {
    entries: Vec<MenuEntry>,
    actions: Vec<Action>,
}

impl Menu {
    pub fn new() -> Menu {
        Menu::default()
    }

    pub fn item(&mut self, title: impl Into<String>, action: impl FnOnce(&mut App) + 'static) {
        self.push(MenuItem::new(title), action);
    }

    pub fn checked(
        &mut self,
        title: impl Into<String>,
        checked: bool,
        action: impl FnOnce(&mut App) + 'static,
    ) {
        let check = if checked {
            CheckState::On
        } else {
            CheckState::Off
        };
        self.push(
            MenuItem::new(title).check(MenuItemCheck::Checkbox(check)),
            action,
        );
    }

    pub fn separator(&mut self) {
        self.entries.push(MenuEntry::Separator);
    }

    fn push(&mut self, item: MenuItem, action: impl FnOnce(&mut App) + 'static) {
        let id = self.actions.len() as u32;
        self.entries.push(MenuEntry::Item { id, item });
        self.actions.push(Box::new(action));
    }

    /// Shows the menu at `anchor` and, once it closes, runs the chosen action.
    pub fn show(self, app: &mut App, anchor: MenuAnchor) {
        let Some(chosen) = app
            .platform()
            .popup_menus()
            .map(|menus| menus.show(anchor.view, anchor.at, &self.entries))
        else {
            return;
        };
        let mut actions = self.actions;
        let guard = OpenMenuGuard::enter();
        drop(app.spawn(async move |cx| {
            let _guard = guard;
            let Some(id) = chosen.await else {
                return;
            };
            if (id as usize) < actions.len() {
                let action = actions.swap_remove(id as usize);
                cx.update(action);
            }
        }));
    }
}

/// Close, minimize or restore, quit, and a move to any other desktop of the
/// window's screen; leaving full screen when that applies.
pub fn window_menu(
    app: &mut App,
    anchor: MenuAnchor,
    desktop: &Entity<Desktop>,
    window: &Window,
    application: &Application,
) {
    let mut menu = Menu::new();
    menu.item("Close", {
        let (desktop, window) = (desktop.clone(), window.clone());
        move |app| desktop.read(app).close(&window)
    });
    if window.is_fullscreen {
        menu.item("Leave Full Screen", {
            let (desktop, window) = (desktop.clone(), window.clone());
            move |app| desktop.read(app).leave_fullscreen(&window)
        });
    } else if window.is_minimized {
        menu.item("Restore", {
            let (desktop, window) = (desktop.clone(), window.clone());
            move |app| desktop.read(app).unminimize(&window)
        });
    } else {
        menu.item("Minimize", {
            let (desktop, window) = (desktop.clone(), window.clone());
            move |app| desktop.read(app).minimize(&window)
        });
    }
    menu.separator();
    quit_item(&mut menu, desktop, application);

    let destinations = desktop.read(app).movable_destinations(window);
    if !destinations.is_empty() {
        menu.separator();
    }
    for space in destinations {
        let label = match space.index {
            Some(index) => format!("Move to Desktop {}", index + 1),
            None => "Move to Desktop".to_owned(),
        };
        let (desktop, window) = (desktop.clone(), window.clone());
        menu.item(label, move |app| {
            desktop.update(app, |desktop, cx| desktop.move_to_space(cx, window, space))
        });
    }
    menu.show(app, anchor);
}

/// An application with no windows can only be quit from here.
pub fn application_menu(
    app: &mut App,
    anchor: MenuAnchor,
    desktop: &Entity<Desktop>,
    application: &Application,
) {
    let mut menu = Menu::new();
    quit_item(&mut menu, desktop, application);
    menu.show(app, anchor);
}

/// Edged's own: launch at login, a fresh look at the desktop, and quit.
pub fn edged_menu(app: &mut App, anchor: MenuAnchor, core: &Core) {
    let launches = core.settings.read(app).launches_at_login;
    let mut menu = Menu::new();
    menu.checked("Launch at Login", launches, {
        let settings = core.settings.clone();
        move |app| {
            settings.update(app, |settings, cx| {
                if let Err(error) = settings.set_launches_at_login(cx, !launches) {
                    eprintln!("launch at login: {error}");
                }
            });
        }
    });
    menu.item("Refresh", {
        let desktop = core.desktop.clone();
        move |app| desktop.update(app, |desktop, cx| desktop.refresh(cx))
    });
    if !core.permissions.read(app).screen_recording {
        menu.separator();
        // A picture of a window needs screen recording access; the item asks for it.
        menu.item("Show Window Previews…", {
            let permissions = core.permissions.clone();
            move |app| {
                permissions.update(app, |permissions, cx| {
                    permissions.request(cx, Permission::ScreenRecording)
                })
            }
        });
    }
    menu.separator();
    if let Some(version) = core.updates.read(app).latest.clone() {
        let updates = core.updates.clone();
        menu.item(format!("Download Edged 2 {version}…"), move |app| {
            updates.update(app, |updates, cx| updates.download(cx));
        });
    }
    menu.item("Settings…", {
        let settings = core.settings.clone();
        move |app| settings.update(app, |settings, cx| settings.request_window(cx))
    });
    menu.separator();
    menu.item("Quit Edged", |_app| std::process::exit(0));
    menu.show(app, anchor);
}

fn quit_item(menu: &mut Menu, desktop: &Entity<Desktop>, application: &Application) {
    let (desktop, target) = (desktop.clone(), application.clone());
    menu.item(format!("Quit {}", application.name), move |app| {
        desktop.read(app).quit(&target)
    });
}
