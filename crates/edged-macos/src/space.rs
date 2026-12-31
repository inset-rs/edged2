//! Mission Control's Spaces, per display.

use objc2_core_foundation::{CFArray, CFDictionary, CFString};
use objc2_core_graphics::{CGEvent, CGEventFlags, CGEventTapLocation};

use crate::private::{self, SpaceId};

/// What a Space holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpaceKind {
    /// A desktop the user can put windows on.
    Desktop,
    /// A Space owned by one full-screen window.
    Fullscreen,
}

/// One Space on one display.
#[derive(Clone, Debug, PartialEq)]
pub struct Space {
    pub id: SpaceId,
    /// The display this Space belongs to, as [`crate::Screen::uuid`] spells it.
    pub display_uuid: String,
    /// Its place in Mission Control, counting desktops only; a full-screen
    /// Space has no number there and so has none here.
    pub index: Option<usize>,
    pub kind: SpaceKind,
}

/// Mission Control's "Switch to Desktop 1" shortcut id; the next fifteen follow it.
const FIRST_DESKTOP_HOTKEY: i32 = 118;
const DESKTOP_HOTKEYS: usize = 16;
/// Mission Control's "Move left a space" / "Move right a space" shortcuts, enabled by default.
const LEFT_SPACE_HOTKEY: i32 = 79;
const RIGHT_SPACE_HOTKEY: i32 = 81;

/// A verified keyboard path to switch to a target Space without permanently
/// altering the user's symbolic hotkey preferences.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchMethod {
    /// Press the direct "Switch to Desktop N" symbolic hotkey; if `restore_disabled`
    /// is true, re-disable the hotkey once the switch has been posted.
    Direct { hotkey: i32, restore_disabled: bool },
    /// Step left or right along the display's Spaces using the enabled Mission
    /// Control left/right Space hotkey.
    Step { hotkey: i32, count: usize },
}

impl Space {
    /// Whether this Space is the one its display shows now.
    pub fn is_current(&self) -> bool {
        private::current_space(&self.display_uuid) == self.id
    }

    /// The direct Mission Control desktop shortcut id for this Space, if it is one
    /// of the first sixteen desktops and has a bound keycode.
    fn direct_hotkey(&self) -> Option<i32> {
        match (self.kind, self.index) {
            (SpaceKind::Desktop, Some(index)) if index < DESKTOP_HOTKEYS => {
                let hotkey = FIRST_DESKTOP_HOTKEY + index as i32;
                private::symbolic_hotkey(hotkey).map(|_| hotkey)
            }
            _ => None,
        }
    }

    /// Read-only check whether a keyboard switch path exists for this Space
    /// (either it has a direct desktop shortcut that is enabled or can be
    /// transiently enabled, or left/right Space stepping is enabled on its display).
    pub fn can_switch(&self, display_spaces: &[Space]) -> bool {
        self.direct_hotkey().is_some() || step_plan(self, display_spaces).is_some()
    }

    /// Selects and prepares a verified switch method for this Space.
    ///
    /// Preference order:
    /// 1. Direct "Switch to Desktop N" shortcut if already enabled.
    /// 2. Direct shortcut transiently enabled (restored afterwards via
    ///    [`finish_switch`]) if WindowServer permits toggling it.
    /// 3. Enabled "Move left/right a space" hotkey stepped across `display_spaces`.
    pub fn prepare_switch(&self, display_spaces: &[Space]) -> Option<SwitchMethod> {
        if let Some(hotkey) = self.direct_hotkey() {
            if private::is_symbolic_hotkey_enabled(hotkey) {
                return Some(SwitchMethod::Direct {
                    hotkey,
                    restore_disabled: false,
                });
            }
            if private::set_symbolic_hotkey_enabled(hotkey, true) {
                return Some(SwitchMethod::Direct {
                    hotkey,
                    restore_disabled: true,
                });
            }
        }
        self.step_method(display_spaces)
    }

    /// The left/right stepping plan for this Space on `display_spaces`, used as
    /// a fallback when a direct shortcut is unavailable or fails to switch.
    pub fn step_method(&self, display_spaces: &[Space]) -> Option<SwitchMethod> {
        let (hotkey, count) = step_plan(self, display_spaces)?;
        Some(SwitchMethod::Step { hotkey, count })
    }
}

fn step_plan(target: &Space, display_spaces: &[Space]) -> Option<(i32, usize)> {
    let current_id = private::current_space(&target.display_uuid);
    let current_pos = display_spaces.iter().position(|s| s.id == current_id)?;
    let target_pos = display_spaces.iter().position(|s| s.id == target.id)?;
    if current_pos == target_pos {
        return None;
    }
    let (hotkey, count) = if target_pos > current_pos {
        (RIGHT_SPACE_HOTKEY, target_pos - current_pos)
    } else {
        (LEFT_SPACE_HOTKEY, current_pos - target_pos)
    };
    if !private::is_symbolic_hotkey_enabled(hotkey) || private::symbolic_hotkey(hotkey).is_none() {
        return None;
    }
    Some((hotkey, count))
}

/// Posts a single symbolic hotkey press (used both for direct Space switches
/// and for confirmed step-by-step Space stepping).
pub fn press_hotkey(hotkey: i32) -> bool {
    let Some((keycode, modifiers)) = private::symbolic_hotkey(hotkey) else {
        return false;
    };
    press_key(keycode, modifiers);
    true
}

/// Restores any symbolic hotkey state that [`Space::prepare_switch`] transiently
/// enabled.
pub fn finish_switch(method: SwitchMethod) {
    if let SwitchMethod::Direct {
        hotkey,
        restore_disabled: true,
    } = method
    {
        private::set_symbolic_hotkey_enabled(hotkey, false);
    }
}

/// Presses and releases a key with modifiers, as the keyboard would.
fn press_key(keycode: u16, modifiers: u32) {
    let Some(down) = CGEvent::new_keyboard_event(None, keycode, true) else {
        return;
    };
    CGEvent::set_flags(Some(&down), CGEventFlags(modifiers as u64));
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&down));
    let Some(up) = CGEvent::new_keyboard_event(None, keycode, false) else {
        return;
    };
    CGEvent::set_flags(Some(&up), CGEventFlags(0));
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&up));
}

/// Every Space the window server knows, returning `None` if SkyLight fails to
/// report managed display Spaces.
pub fn spaces_checked() -> Option<Vec<Space>> {
    let displays = private::managed_display_spaces()?;
    let mut spaces = Vec::new();
    let mut desktops = 0;
    for index in 0..displays.count() {
        let Some(display) = private::value_at(&displays, index) else {
            continue;
        };
        let Some(display) = display.downcast_ref::<CFDictionary>() else {
            continue;
        };
        spaces.extend(spaces_of_display(display, &mut desktops));
    }
    Some(spaces)
}

/// Every Space the window server knows, display by display, in Mission Control
/// order. Desktops are numbered across displays, as Mission Control numbers
/// them and as its shortcuts name them.
pub fn spaces() -> Vec<Space> {
    spaces_checked().unwrap_or_default()
}

/// The Space each display is currently showing.
pub fn current_space(display_uuid: &str) -> SpaceId {
    private::current_space(display_uuid)
}

fn spaces_of_display(display: &CFDictionary, desktops: &mut usize) -> Vec<Space> {
    let Some(uuid) = private::entry(display, "Display Identifier") else {
        return Vec::new();
    };
    let Some(uuid) = uuid.downcast_ref::<CFString>() else {
        return Vec::new();
    };
    let uuid = uuid.to_string();
    let Some(list) = private::entry(display, "Spaces") else {
        return Vec::new();
    };
    let Some(list) = list.downcast_ref::<CFArray>() else {
        return Vec::new();
    };
    let mut spaces = Vec::new();
    for index in 0..list.count() {
        let Some(space) = private::value_at(list, index) else {
            continue;
        };
        let Some(space) = space.downcast_ref::<CFDictionary>() else {
            continue;
        };
        let Some(id) = private::entry(space, "id64").and_then(private::as_number) else {
            continue;
        };
        // "type" is 0 for a desktop and 4 for the Space a full-screen window owns.
        let kind = match private::entry(space, "type").and_then(private::as_number) {
            Some(0) => SpaceKind::Desktop,
            _ => SpaceKind::Fullscreen,
        };
        let position = (kind == SpaceKind::Desktop).then(|| {
            *desktops += 1;
            *desktops - 1
        });
        spaces.push(Space {
            id: id as SpaceId,
            display_uuid: uuid.clone(),
            index: position,
            kind,
        });
    }
    spaces
}
