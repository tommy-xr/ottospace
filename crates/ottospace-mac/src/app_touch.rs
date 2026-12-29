//! A device's tap or scroll on a hosted app's window, parked or covered: the app never comes
//! forward, and the user's pointer and keyboard stay theirs. A tap presses the control at the point
//! (`AXPress`: SwiftUI's buttons ignore a click in a window behind), or is a click posted to the
//! app's process where there is none (`sneak_apps::tapped`). A Chromium app's page takes the scroll, never the click.

use std::ffi::{c_char, c_void};
use std::sync::OnceLock;

use objc2_core_foundation::CGPoint;
use objc2_core_graphics::{CGEvent, CGEventField, CGEventFlags, CGEventType, CGMouseButton, CGScrollEventUnit};
use ottospace_core::ax::{Frame, Limits, Truncated};
use ottospace_core::sneak_apps::{self, Tapped};

use crate::ax::Window;
use crate::ax_press::{self, Act};
use crate::ax_tree::{self, Fetch};

/// The longest the window's tree is read for a tap.
const READ_MS: u64 = 700;

/// A tap at `at`, points from the top left of the window `id` of `pid`, while `go` says it may, asked
/// last thing. Blocking AX IPC, as `scroll`: off the UI thread.
pub fn tap(pid: i32, id: u32, at: [f64; 2], go: impl Fn() -> bool) -> Result<(), &'static str> {
    let window = Window::find(pid, id).ok_or(ax_press::GONE)?;
    let f = window.frame().ok_or(ax_press::GONE)?;
    let limits = Limits { millis: Some(READ_MS), nodes: 10_000, ..Limits::default() };
    let tree = ax_tree::read(&window, limits, Fetch::Batched);
    // Cut short, what is there (a menu's button, a popover) may be unread.
    if tree.truncated != Truncated::default() {
        return Err(UNREAD);
    }
    match sneak_apps::tapped(&tree.root, [f.origin.x + at[0], f.origin.y + at[1]]) {
        Tapped::Nothing => return Err(REFUSED),
        Tapped::Press(path, node) => {
            let g = node.frame.ok_or(ax_press::GONE)?;
            let within = Frame { x: g.x - f.origin.x, y: g.y - f.origin.y, ..g };
            return ax_press::act(pid, id, &path, (&node.role, within), Act::Press, go);
        }
        Tapped::Click => {}
    }
    let to = To { pid, id, origin: f.origin, at };
    for (kind, clicks) in [(CGEventType::MouseMoved, 0), (CGEventType::LeftMouseDown, 1), (CGEventType::LeftMouseUp, 1)]
    {
        let event = CGEvent::new_mouse_event(None, kind, to.point(), CGMouseButton::Left).ok_or(UNSENT)?;
        CGEvent::set_integer_value_field(Some(&event), CGEventField::MouseEventClickState, clicks);
        // A press that went is let go of, whoever came meanwhile.
        if kind != CGEventType::LeftMouseUp && !go() {
            return Err(LATE);
        }
        to.post(&event)?;
    }
    Ok(())
}

/// The content at `at` moved by `dx, dy` points (positive down and right, as a finger pulls it), as `tap`.
pub fn scroll(pid: i32, id: u32, at: [f64; 2], [dx, dy]: [i32; 2], go: impl Fn() -> bool) -> Result<(), &'static str> {
    let origin = Window::find(pid, id).and_then(|window| window.frame()).ok_or(ax_press::GONE)?.origin;
    let event = CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Pixel, 2, dy, dx, 0).ok_or(UNSENT)?;
    if !go() {
        return Err(LATE);
    }
    To { pid, id, origin, at }.post(&event)
}

const UNREAD: &str = "the window has too much in it to read, or its app is busy: nothing was pressed";
const REFUSED: &str = "a menu, a window button, or behind a sheet or popover: nothing was pressed";
const LATE: &str = "the user came to the app, or it took too long: nothing was sent";
const UNSENT: &str = "the app could not be sent the tap or scroll";

type SetWindowLocation = unsafe extern "C" fn(*const CGEvent, CGPoint);

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
}

/// CoreGraphics' own `CGEventSetWindowLocation`: in no header, so looked up. Without it AppKit reads
/// the point in a window behind wrongly: nothing is sent then.
fn set_window_location() -> Option<SetWindowLocation> {
    static FOUND: OnceLock<Option<SetWindowLocation>> = OnceLock::new();
    *FOUND.get_or_init(|| {
        /// `RTLD_DEFAULT`: anything loaded.
        const ANY: *mut c_void = -2_isize as *mut c_void;
        let found = unsafe { dlsym(ANY, c"CGEventSetWindowLocation".as_ptr()) };
        // SAFETY: the function's signature, as WebKit declares it.
        (!found.is_null()).then(|| unsafe { std::mem::transmute::<*mut c_void, SetWindowLocation>(found) })
    })
}

/// Where an event goes: `at` in the window `id`, its top left at `origin`, and to the process `pid` alone.
struct To {
    pid: i32,
    id: u32,
    origin: CGPoint,
    at: [f64; 2],
}

impl To {
    fn point(&self) -> CGPoint {
        CGPoint::new(self.origin.x + self.at[0], self.origin.y + self.at[1])
    }

    fn post(&self, event: &CGEvent) -> Result<(), &'static str> {
        /// The window an event is for, as AppKit reads it (`NSEvent.windowNumber`): in no header.
        const WINDOW: CGEventField = CGEventField(51);
        let place = set_window_location().ok_or(UNSENT)?;
        CGEvent::set_location(Some(event), self.point());
        // Not with the keys the user holds at the Mac.
        CGEvent::set_flags(Some(event), CGEventFlags(0));
        for field in [
            WINDOW,
            CGEventField::MouseEventWindowUnderMousePointer,
            CGEventField::MouseEventWindowUnderMousePointerThatCanHandleThisEvent,
        ] {
            CGEvent::set_integer_value_field(Some(event), field, i64::from(self.id));
        }
        // SAFETY: a live event, and the function just found.
        unsafe { place(event, CGPoint::new(self.at[0], self.at[1])) };
        CGEvent::post_to_pid(self.pid, Some(event));
        Ok(())
    }
}
