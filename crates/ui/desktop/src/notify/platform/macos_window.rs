//! Toast placement on macOS. Units are points (`scale` 1), origin at the top left of the
//! primary screen, as GPUI places a popup without a display. AppKit flips y, with its origin at
//! the bottom left of the primary screen.

use gpui_kit::Window;
use objc2::{MainThreadMarker, rc::Retained};
use objc2_app_kit::{NSApplication, NSScreen, NSView, NSWindow};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use super::{NativeHandle, WorkArea};

/// The toast and pill windows' `NSWindow`. Only the notification center calls this: the call
/// windows expect `None` on macOS, their minimize and raise paths are not ported.
pub fn toast_handle(window: &Window) -> Option<NativeHandle> {
    let RawWindowHandle::AppKit(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
    else {
        return None;
    };
    // SAFETY: GPUI hands out the content view of a live window.
    let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
    Some(Retained::as_ptr(&view.window()?) as NativeHandle)
}

/// The window behind `handle`, if it is still open. A raw `NSWindow` pointer dangles once GPUI
/// drops the window, so it is only used after it was found among the app's windows.
fn live_window(handle: NativeHandle) -> Option<Retained<NSWindow>> {
    let app = NSApplication::sharedApplication(MainThreadMarker::new()?);
    app.windows()
        .iter()
        .find(|window| Retained::as_ptr(window) as NativeHandle == handle)
}

fn primary_height(mtm: MainThreadMarker) -> Option<f64> {
    Some(NSScreen::screens(mtm).firstObject()?.frame().size.height)
}

pub fn work_area(handle: NativeHandle) -> Option<WorkArea> {
    let mtm = MainThreadMarker::new()?;
    let visible = live_window(handle)?.screen()?.visibleFrame();
    Some(top_left_area(visible, primary_height(mtm)?))
}

pub fn place(handle: NativeHandle, x: i32, y: i32, width: i32, height: i32) {
    place_rect(handle, x, y, width, height);
}

pub fn place_rect(handle: NativeHandle, x: i32, y: i32, width: i32, height: i32) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let (Some(window), Some(primary)) = (live_window(handle), primary_height(mtm)) else {
        return;
    };
    window.setFrame_display(appkit_frame(x, y, width, height, primary), true);
}

fn appkit_frame(x: i32, y: i32, width: i32, height: i32, primary: f64) -> NSRect {
    NSRect::new(
        NSPoint::new(x as f64, primary - y as f64 - height as f64),
        NSSize::new(width as f64, height as f64),
    )
}

fn top_left_area(frame: NSRect, primary: f64) -> WorkArea {
    let left = frame.origin.x.round() as i32;
    let top = (primary - frame.origin.y - frame.size.height).round() as i32;
    WorkArea {
        left,
        top,
        right: left + frame.size.width.round() as i32,
        bottom: top + frame.size.height.round() as i32,
        scale: 1.,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_flips_y_against_the_primary_screen() {
        // A 360x112 card 12 pt above the bottom of a 900 pt high primary screen.
        let frame = appkit_frame(1064, 776, 360, 112, 900.);
        assert_eq!((frame.origin.x, frame.origin.y), (1064., 12.));
        assert_eq!((frame.size.width, frame.size.height), (360., 112.));
    }

    #[test]
    fn visible_frame_drops_menu_bar_and_dock() {
        // 1440x900 primary screen, 25 pt menu bar on top, 70 pt Dock at the bottom.
        let visible = NSRect::new(NSPoint::new(0., 70.), NSSize::new(1440., 805.));
        let area = top_left_area(visible, 900.);
        assert_eq!(
            (area.left, area.top, area.right, area.bottom),
            (0, 25, 1440, 830)
        );
        assert_eq!(area.scale, 1.);
    }

    #[test]
    fn screen_above_the_primary_gets_a_negative_top() {
        let visible = NSRect::new(NSPoint::new(-200., 900.), NSSize::new(1920., 1080.));
        let area = top_left_area(visible, 900.);
        assert_eq!((area.left, area.top), (-200, -1080));
    }

    #[test]
    fn work_area_and_frame_round_trip() {
        let area = top_left_area(appkit_frame(10, 40, 300, 200, 900.), 900.);
        assert_eq!(
            (area.left, area.top, area.right, area.bottom),
            (10, 40, 310, 240)
        );
    }
}
