//! The Accessibility API, as much of it as a window switcher needs.
//!
//! Every attribute is addressed by name. The names are `#define`s in
//! `AXAttributeConstants.h` that the generated bindings do not re-export, so
//! they are spelled out here next to the C name they stand for.

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_application_services::{
    AXCopyMultipleAttributeOptions, AXError, AXUIElement, AXValue, AXValueType,
};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFRetained, CFString, CFType, CFURL, CGPoint, CGSize,
};

use crate::private;

/// `kAXWindowsAttribute`
pub const WINDOWS: &str = "AXWindows";
/// `kAXFocusedWindowAttribute`
pub const FOCUSED_WINDOW: &str = "AXFocusedWindow";
/// `kAXTitleAttribute`
pub const TITLE: &str = "AXTitle";
/// `kAXRoleAttribute`
pub const ROLE: &str = "AXRole";
/// `kAXSubroleAttribute`
pub const SUBROLE: &str = "AXSubrole";
/// `kAXMinimizedAttribute`
pub const MINIMIZED: &str = "AXMinimized";
/// `kAXPositionAttribute`
pub const POSITION: &str = "AXPosition";
/// `kAXSizeAttribute`
pub const SIZE: &str = "AXSize";
/// `kAXCloseButtonAttribute`
pub const CLOSE_BUTTON: &str = "AXCloseButton";
pub const MINIMIZE_BUTTON: &str = "AXMinimizeButton";
/// `kAXChildrenAttribute`
pub const CHILDREN: &str = "AXChildren";
/// `kAXWindowAttribute`
pub const WINDOW: &str = "AXWindow";
/// `kAXParentAttribute`
pub const PARENT: &str = "AXParent";
/// `kAXURLAttribute`
pub const URL: &str = "AXURL";
/// `kAXIsApplicationRunningAttribute`
pub const IS_APPLICATION_RUNNING: &str = "AXIsApplicationRunning";
/// Not in the headers: the Dock's badge text on an application tile.
pub const STATUS_LABEL: &str = "AXStatusLabel";
/// Not in the headers, but every window that can go full screen answers it.
pub const FULLSCREEN: &str = "AXFullScreen";
/// `kAXPressAction`
pub const PRESS: &str = "AXPress";
/// `kAXRaiseAction`
pub const RAISE: &str = "AXRaise";
/// `kAXWindowRole`
pub const WINDOW_ROLE: &str = "AXWindow";
/// `kAXListRole`
pub const LIST_ROLE: &str = "AXList";
/// `kAXStandardWindowSubrole`
pub const STANDARD_WINDOW: &str = "AXStandardWindow";
/// `kAXDialogSubrole`
pub const DIALOG: &str = "AXDialog";
/// `kAXApplicationDockItemSubrole`
pub const APPLICATION_DOCK_ITEM: &str = "AXApplicationDockItem";

/// An accessibility element: an application, a window, or a Dock tile.
/// How long one accessibility call may wait on an application, in seconds.
/// Calls take a millisecond when the application is well; one that is busy
/// answers late and is asked again later rather than waited for.
const MESSAGING_TIMEOUT: f32 = 0.2;

/// Bounds every accessibility call this process makes, whatever element it
/// goes through, to [`MESSAGING_TIMEOUT`]: an application that has stopped
/// responding otherwise keeps each call waiting for the system's six seconds.
pub fn bound_waits() {
    let system = unsafe { AXUIElement::new_system_wide() };
    unsafe { AXUIElementSetMessagingTimeout(&system, MESSAGING_TIMEOUT) };
}

/// A string attribute's value.
pub(crate) fn string_of(value: &CFType) -> Option<String> {
    Some(value.downcast_ref::<CFString>()?.to_string())
}

pub(crate) fn bool_of(value: &CFType) -> Option<bool> {
    Some(value.downcast_ref::<CFBoolean>()?.as_bool())
}

pub(crate) fn point_of(value: &CFType) -> Option<(f64, f64)> {
    let mut point = CGPoint::new(0.0, 0.0);
    decode_value(value, AXValueType::CGPoint, &mut point)?;
    Some((point.x, point.y))
}

pub(crate) fn size_of(value: &CFType) -> Option<(f64, f64)> {
    let mut size = CGSize::new(0.0, 0.0);
    decode_value(value, AXValueType::CGSize, &mut size)?;
    Some((size.width, size.height))
}

pub(crate) fn url_path_of(value: &CFType) -> Option<String> {
    let url = value.downcast_ref::<CFURL>()?;
    Some(url.path()?.to_string())
}

/// An `AXValue` is a boxed C structure; this unwraps one of a known type.
fn decode_value<T>(value: &CFType, kind: AXValueType, out: &mut T) -> Option<()> {
    let value = value.downcast_ref::<AXValue>()?;
    let slot = NonNull::from(out).cast::<c_void>();
    unsafe { value.value(kind, slot) }.then_some(())
}

// The binding crate does not carry this call; the framework it lives in is linked.
unsafe extern "C-unwind" {
    fn AXUIElementSetMessagingTimeout(element: &AXUIElement, timeout_in_seconds: f32) -> AXError;
}

#[derive(Clone)]
pub struct Element(CFRetained<AXUIElement>);

// SAFETY: `AXUIElement` is an immutable CoreFoundation reference whose retain/release
// and cross-process Accessibility IPC calls are thread-safe. Callers in this crate
// never construct or send an `Element` targeting the current process (`std::process::id()`),
// so background AX calls never re-enter our own AppKit main thread.
unsafe impl Send for Element {}

impl Element {
    /// The system-wide accessibility element, used for global hit-testing.
    pub fn system_wide() -> Element {
        let element = unsafe { AXUIElement::new_system_wide() };
        unsafe { AXUIElementSetMessagingTimeout(&element, MESSAGING_TIMEOUT) };
        Element(element)
    }

    /// The element standing for a running process.
    ///
    /// Answers nothing useful until the user grants accessibility access. An
    /// application that has stopped responding keeps every call to it waiting
    /// for the system's six seconds; this one waits [`MESSAGING_TIMEOUT`].
    pub fn application(pid: i32) -> Element {
        let element = unsafe { AXUIElement::new_application(pid) };
        unsafe { AXUIElementSetMessagingTimeout(&element, MESSAGING_TIMEOUT) };
        Element(element)
    }

    pub(crate) fn from_retained(element: CFRetained<AXUIElement>) -> Element {
        Element(element)
    }

    pub(crate) fn from_ref(element: &AXUIElement) -> Element {
        Element(unsafe { CFRetained::retain(NonNull::from(element)) })
    }

    /// The raw element, for the private calls in [`crate::private`] and observers.
    pub(crate) fn raw(&self) -> &AXUIElement {
        &self.0
    }

    /// The process id owning this accessibility element.
    pub fn pid(&self) -> Option<i32> {
        let mut pid: i32 = 0;
        let status = unsafe { self.0.pid(NonNull::from(&mut pid)) };
        (status == AXError::Success).then_some(pid)
    }

    fn attribute_checked(&self, name: &str) -> Result<CFRetained<CFType>, AXError> {
        let name = CFString::from_str(name);
        let mut value: *const CFType = std::ptr::null();
        let status = unsafe {
            AXUIElement::copy_attribute_value(
                &self.0,
                &name,
                NonNull::from(&mut value).cast::<*const CFType>(),
            )
        };
        if status != AXError::Success {
            return Err(status);
        }
        NonNull::new(value.cast_mut())
            .map(|raw| unsafe { CFRetained::from_raw(raw) })
            .ok_or(AXError::Failure)
    }

    fn attribute(&self, name: &str) -> Option<CFRetained<CFType>> {
        self.attribute_checked(name).ok()
    }

    pub fn string(&self, name: &str) -> Option<String> {
        let value = self.attribute(name)?;
        Some(value.downcast_ref::<CFString>()?.to_string())
    }

    pub fn point(&self, name: &str) -> Option<(f64, f64)> {
        let mut point = CGPoint::new(0.0, 0.0);
        self.decode(name, AXValueType::CGPoint, &mut point)?;
        Some((point.x, point.y))
    }

    pub fn size(&self, name: &str) -> Option<(f64, f64)> {
        let mut size = CGSize::new(0.0, 0.0);
        self.decode(name, AXValueType::CGSize, &mut size)?;
        Some((size.width, size.height))
    }

    fn decode<T>(&self, name: &str, kind: AXValueType, out: &mut T) -> Option<()> {
        let value = self.attribute(name)?;
        decode_value(&value, kind, out)
    }

    /// Several attributes in one round trip, in the order asked; one the
    /// element lacks, or cannot answer, reads as `None`.
    pub fn values(&self, names: &[&str]) -> Vec<Option<CFRetained<CFType>>> {
        self.values_checked(names)
            .unwrap_or_else(|_| vec![None; names.len()])
    }

    /// Like [`values`](Self::values), preserving the `AXError` when the whole
    /// call fails so callers can distinguish a destroyed element from a timeout.
    pub fn values_checked(
        &self,
        names: &[&str],
    ) -> Result<Vec<Option<CFRetained<CFType>>>, AXError> {
        let keys: Vec<CFRetained<CFString>> = names.iter().map(|n| CFString::from_str(n)).collect();
        let Some(attributes) = private::array_of(&keys) else {
            return Err(AXError::Failure);
        };
        let mut values: *const CFArray = std::ptr::null();
        let status = unsafe {
            self.0.copy_multiple_attribute_values(
                &attributes,
                AXCopyMultipleAttributeOptions(0),
                NonNull::from(&mut values),
            )
        };
        if status != AXError::Success {
            return Err(status);
        }
        let Some(values) = NonNull::new(values.cast_mut()) else {
            return Err(AXError::Failure);
        };
        let values = unsafe { CFRetained::from_raw(values) };
        let result = (0..names.len() as isize)
            .map(|index| {
                let item = unsafe { values.value_at_index(index) };
                let item = NonNull::new(item.cast_mut())?;
                let item: &CFType = unsafe { item.cast().as_ref() };
                // An attribute that could not be read comes back as an error boxed in a value.
                let failed = item
                    .downcast_ref::<AXValue>()
                    .is_some_and(|value| unsafe { value.r#type() } == AXValueType::AXError);
                if failed {
                    return None;
                }
                Some(unsafe { CFRetained::retain(NonNull::from(item)) })
            })
            .collect();
        Ok(result)
    }

    /// Whether an attribute on this element can be written.
    pub fn is_settable(&self, name: &str) -> bool {
        let name = CFString::from_str(name);
        let mut settable: u8 = 0;
        let status = unsafe {
            self.0
                .is_attribute_settable(&name, NonNull::from(&mut settable))
        };
        status == AXError::Success && settable != 0
    }

    /// The accessibility element of this application (or system-wide) at global
    /// screen point `(x, y)`, preserving the `AXError` on failure.
    pub fn element_at_position_checked(&self, x: f64, y: f64) -> Result<Element, AXError> {
        let mut raw: *const AXUIElement = std::ptr::null();
        let status = unsafe {
            self.0
                .copy_element_at_position(x as f32, y as f32, NonNull::from(&mut raw))
        };
        if status != AXError::Success {
            return Err(status);
        }
        NonNull::new(raw.cast_mut())
            .map(|raw| Element::from_retained(unsafe { CFRetained::from_raw(raw) }))
            .ok_or(AXError::Failure)
    }

    /// The accessibility element of this application at global screen point `(x, y)`.
    pub fn element_at_position(&self, x: f64, y: f64) -> Option<Element> {
        self.element_at_position_checked(x, y).ok()
    }

    pub fn element(&self, name: &str) -> Option<Element> {
        let value = self.attribute(name)?;
        let element = value.downcast_ref::<AXUIElement>()?;
        Some(Element::from_ref(element))
    }

    pub fn elements_checked(&self, name: &str) -> Result<Vec<Element>, AXError> {
        let value = self.attribute_checked(name)?;
        let Some(array) = value.downcast_ref::<CFArray>() else {
            return Ok(Vec::new());
        };
        Ok((0..array.count())
            .filter_map(|index| {
                let item = unsafe { array.value_at_index(index) };
                let item = NonNull::new(item.cast_mut())?;
                let item: &CFType = unsafe { item.cast().as_ref() };
                let element = item.downcast_ref::<AXUIElement>()?;
                Some(Element::from_ref(element))
            })
            .collect())
    }

    pub fn elements(&self, name: &str) -> Vec<Element> {
        self.elements_checked(name).unwrap_or_default()
    }

    pub fn set_boolean(&self, name: &str, value: bool) {
        let name = CFString::from_str(name);
        let value = CFBoolean::new(value);
        let _ = unsafe { AXUIElement::set_attribute_value(&self.0, &name, value) };
    }

    /// Sets a `CGPoint` attribute, the way a move does.
    pub fn set_point(&self, name: &str, x: f64, y: f64) {
        let mut point = CGPoint::new(x, y);
        let slot = NonNull::from(&mut point).cast::<c_void>();
        let Some(value) = (unsafe { AXValue::new(AXValueType::CGPoint, slot) }) else {
            return;
        };
        let name = CFString::from_str(name);
        let _ = unsafe { AXUIElement::set_attribute_value(&self.0, &name, &value) };
    }

    /// Sets a `CGSize` attribute, the way a resize does.
    pub fn set_size(&self, name: &str, width: f64, height: f64) {
        let mut size = CGSize::new(width, height);
        let slot = NonNull::from(&mut size).cast::<c_void>();
        let Some(value) = (unsafe { AXValue::new(AXValueType::CGSize, slot) }) else {
            return;
        };
        let name = CFString::from_str(name);
        let _ = unsafe { AXUIElement::set_attribute_value(&self.0, &name, &value) };
    }

    pub fn perform(&self, action: &str) {
        let action = CFString::from_str(action);
        let _ = unsafe { AXUIElement::perform_action(&self.0, &action) };
    }
}

impl PartialEq for Element {
    fn eq(&self, other: &Element) -> bool {
        self.0 == other.0
    }
}
