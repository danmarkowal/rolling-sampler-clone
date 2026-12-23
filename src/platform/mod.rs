//! Native integration the GUI toolkit doesn't provide: dragging files out of the plugin window,
//! putting files on the clipboard, and on macOS the mouse cursor and keyboard routing.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

use nih_plug::prelude::ParentWindowHandle;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::{
    close_window, copy_file_to_clipboard, drag_window, hook_editor_view, live_modifiers,
    remove_title_bar, set_cursor, start_file_drag, unhook_editor_view,
};

#[cfg(not(target_os = "macos"))]
mod unsupported;
#[cfg(not(target_os = "macos"))]
pub(crate) use unsupported::{
    close_window, copy_file_to_clipboard, drag_window, hook_editor_view, live_modifiers,
    remove_title_bar, set_cursor, start_file_drag, unhook_editor_view,
};

#[derive(Debug)]
pub(crate) enum PlatformError {
    /// Not implemented on this operating system yet.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Unsupported,
    /// The editor isn't attached to a window.
    NoWindow,
    /// The mouse button was released before the drag could start.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    ButtonReleased,
    Failed(&'static str),
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlatformError::Unsupported => write!(f, "not supported on this platform yet"),
            PlatformError::NoWindow => write!(f, "the editor window isn't open"),
            PlatformError::ButtonReleased => write!(f, "the mouse button was released"),
            PlatformError::Failed(reason) => write!(f, "{reason}"),
        }
    }
}

/// The native handle of the host window the editor is embedded in, while the editor is open.
#[derive(Default)]
pub(crate) struct ParentWindow {
    raw: AtomicUsize,
    /// Whether one of the editor's text fields has keyboard focus. While it does, every key goes
    /// to the editor instead of the host.
    typing: Arc<AtomicBool>,
    /// The toolkit's view inside the parent, once its event handlers have been hooked (macOS).
    hooked_view: AtomicUsize,
    /// The mouse cursor the editor wants while the pointer is over it, encoded by the platform
    /// module (macOS).
    cursor: Arc<AtomicU8>,
    /// Whether the window's own title bar has been removed, so the editor's top bar has to do its
    /// job (macOS).
    title_bar_removed: Arc<AtomicBool>,
    /// How often removing it has been tried since the editor opened.
    title_bar_attempts: AtomicUsize,
}

impl ParentWindow {
    /// Whether the editor's top bar stands in for the window's title bar.
    pub fn is_title_bar_removed(&self) -> bool {
        self.title_bar_removed.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn set_title_bar_removed_for_tests(&self) {
        self.title_bar_removed.store(true, Ordering::Relaxed);
    }

    pub fn attach(&self, handle: ParentWindowHandle) {
        let raw = match handle {
            ParentWindowHandle::AppKitNsView(view) => view as usize,
            ParentWindowHandle::Win32Hwnd(hwnd) => hwnd as usize,
            ParentWindowHandle::X11Window(window) => window as usize,
        };
        self.raw.store(raw, Ordering::Release);
    }

    pub fn detach(&self) {
        self.raw.store(0, Ordering::Release);
    }

    /// The raw handle (an `NSView*` on macOS), if the editor is open.
    pub fn raw(&self) -> Option<usize> {
        match self.raw.load(Ordering::Acquire) {
            0 => None,
            raw => Some(raw),
        }
    }

    /// Called by the editor every frame.
    pub fn set_typing(&self, typing: bool) {
        self.typing.store(typing, Ordering::Relaxed);
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn typing_flag(&self) -> Arc<AtomicBool> {
        self.typing.clone()
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn cursor_slot(&self) -> Arc<AtomicU8> {
        self.cursor.clone()
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn hooked_view(&self) -> Option<usize> {
        match self.hooked_view.load(Ordering::Acquire) {
            0 => None,
            view => Some(view),
        }
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn set_hooked_view(&self, view: usize) {
        self.hooked_view.store(view, Ordering::Release);
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn take_hooked_view(&self) -> Option<usize> {
        match self.hooked_view.swap(0, Ordering::AcqRel) {
            0 => None,
            view => Some(view),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DragOutcome {
    Dropped,
    Cancelled,
}

/// Follows an OS drag session, which finishes asynchronously on the main thread's run loop.
#[derive(Clone, Default)]
pub(crate) struct DragTracker(Arc<AtomicU8>);

impl DragTracker {
    const IDLE: u8 = 0;
    const ACTIVE: u8 = 1;
    const DROPPED: u8 = 2;
    const CANCELLED: u8 = 3;

    pub fn begin(&self) {
        self.0.store(Self::ACTIVE, Ordering::Release);
    }

    pub fn abort(&self) {
        self.0.store(Self::IDLE, Ordering::Release);
    }

    pub fn finish(&self, outcome: DragOutcome) {
        let state = match outcome {
            DragOutcome::Dropped => Self::DROPPED,
            DragOutcome::Cancelled => Self::CANCELLED,
        };
        self.0.store(state, Ordering::Release);
    }

    pub fn is_active(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::ACTIVE
    }

    /// Returns how the last session ended, once.
    pub fn take_outcome(&self) -> Option<DragOutcome> {
        let state = self.0.load(Ordering::Acquire);
        let outcome = match state {
            Self::DROPPED => DragOutcome::Dropped,
            Self::CANCELLED => DragOutcome::Cancelled,
            _ => return None,
        };
        self.0
            .compare_exchange(state, Self::IDLE, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| outcome)
    }
}
