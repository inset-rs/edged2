//! The applications the user is running, as the Dock counts them.

use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSApplicationActivationOptions, NSApplicationActivationPolicy, NSBitmapImageFileType,
    NSBitmapImageRep, NSCompositingOperation, NSDeviceRGBColorSpace, NSGraphicsContext,
    NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration,
};
use objc2_foundation::{NSDictionary, NSPoint, NSRect, NSSize};

/// One running application.
///
/// The identity is the process id: `NSRunningApplication` objects for the same
/// process compare equal, but a fresh list hands out fresh objects each time.
#[derive(Clone)]
pub struct Application {
    /// The process this application runs as.
    pub pid: i32,
    /// `CFBundleIdentifier`, absent for processes that have no bundle.
    pub bundle_id: Option<String>,
    /// The bundle's path, which is how the Dock names the application.
    pub bundle_path: Option<String>,
    /// The name the Dock and the switcher show.
    pub name: String,
    /// Whether this application is the one currently receiving key events.
    pub is_active: bool,
    /// Whether the user hid it with Command-H.
    pub is_hidden: bool,
    handle: Retained<NSRunningApplication>,
}

impl std::fmt::Debug for Application {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Application")
            .field("pid", &self.pid)
            .field("name", &self.name)
            .field("bundle_id", &self.bundle_id)
            .field("is_active", &self.is_active)
            .finish()
    }
}

impl PartialEq for Application {
    fn eq(&self, other: &Application) -> bool {
        self.pid == other.pid
    }
}

impl Application {
    /// Brings this application to the front with all its windows, as clicking
    /// its Dock tile does: opening the bundle again is what makes an
    /// application with no window open one. Without a bundle, activation is
    /// all there is.
    pub fn activate(&self) {
        let Some(url) = self.handle.bundleURL() else {
            self.handle
                .activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
            return;
        };
        let configuration = NSWorkspaceOpenConfiguration::configuration();
        NSWorkspace::sharedWorkspace().openApplicationAtURL_configuration_completionHandler(
            &url,
            &configuration,
            None,
        );
    }

    /// Asks the application to quit, as choosing Quit from its menu would.
    pub fn quit(&self) {
        self.handle.terminate();
    }

    /// Whether the process has exited since this record was made.
    pub fn has_terminated(&self) -> bool {
        self.handle.isTerminated()
    }

    /// Whether the process still has a Dock presence (`Regular` activation policy).
    /// Some apps switch back to `Accessory` after closing their last window.
    pub fn is_regular(&self) -> bool {
        self.handle.activationPolicy() == NSApplicationActivationPolicy::Regular
    }

    /// Refreshes `is_hidden` from the live `NSRunningApplication` handle without
    /// enumerating all running applications. Returns `true` if the value changed.
    pub fn refresh_hidden(&mut self) -> bool {
        let hidden = self.handle.isHidden();
        if self.is_hidden != hidden {
            self.is_hidden = hidden;
            true
        } else {
            false
        }
    }

    /// The application's icon as PNG bytes, `pixels` square.
    ///
    /// An `NSImage` carries every size the icon was made in, up to a thousand
    /// pixels; the icon is drawn into a bitmap of the size asked for, so the
    /// pixels handed on are the ones that will be shown, and no more.
    pub fn icon_png(&self, pixels: usize) -> Option<Vec<u8>> {
        let icon = self.handle.icon()?;
        let bitmap = rgba_bitmap(pixels)?;
        let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&bitmap)?;
        let side = pixels as f64;
        NSGraphicsContext::saveGraphicsState_class();
        NSGraphicsContext::setCurrentContext(Some(&context));
        icon.drawInRect_fromRect_operation_fraction(
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(side, side)),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0)),
            NSCompositingOperation::Copy,
            1.0,
        );
        NSGraphicsContext::restoreGraphicsState_class();
        let png = unsafe {
            bitmap.representationUsingType_properties(
                NSBitmapImageFileType::PNG,
                &NSDictionary::new(),
            )
        }?;
        Some(png.to_vec())
    }

    fn from_handle(handle: Retained<NSRunningApplication>) -> Application {
        Application {
            pid: handle.processIdentifier(),
            bundle_id: handle.bundleIdentifier().map(|id| id.to_string()),
            bundle_path: handle
                .bundleURL()
                .and_then(|url| url.path())
                .map(|path| path.to_string()),
            name: handle
                .localizedName()
                .map(|name| name.to_string())
                .unwrap_or_default(),
            is_active: handle.isActive(),
            is_hidden: handle.isHidden(),
            handle,
        }
    }
}

/// An empty bitmap of `pixels` square, eight bits per channel with alpha, for AppKit to
/// draw into.
fn rgba_bitmap(pixels: usize) -> Option<Retained<NSBitmapImageRep>> {
    // SAFETY: no planes are passed, so AppKit allocates the storage itself; the other
    // arguments describe a plain 32-bit RGBA layout AppKit accepts.
    unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            pixels as isize,
            pixels as isize,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            0,
            0,
        )
    }
}

/// Returns the `Application` for a single regular process (excluding Edged itself),
/// without enumerating every running application on the system.
pub fn application_for_pid(pid: i32) -> Option<Application> {
    if pid == std::process::id() as i32 {
        return None;
    }
    let handle = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
    if handle.activationPolicy() != NSApplicationActivationPolicy::Regular {
        return None;
    }
    Some(Application::from_handle(handle))
}

/// The PID of the current frontmost application, without enumerating all apps.
pub fn frontmost_pid() -> Option<i32> {
    NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .map(|app| app.processIdentifier())
}

/// The PID of `com.apple.dock`, looked up on the main thread for off-thread badge reads.
pub fn dock_pid() -> Option<i32> {
    NSWorkspace::sharedWorkspace()
        .runningApplications()
        .iter()
        .find(|app| {
            app.bundleIdentifier()
                .is_some_and(|id| id.to_string() == "com.apple.dock")
        })
        .map(|app| app.processIdentifier())
}

/// Every application with a Dock presence, in no particular order.
///
/// Background and accessory processes are left out: they have no windows to
/// switch to and the Dock does not list them either.
pub fn running_applications() -> Vec<Application> {
    let own = std::process::id() as i32;
    let workspace = NSWorkspace::sharedWorkspace();
    workspace
        .runningApplications()
        .iter()
        .filter(|handle| {
            handle.processIdentifier() != own
                && handle.activationPolicy() == NSApplicationActivationPolicy::Regular
        })
        .map(Application::from_handle)
        .collect()
}
