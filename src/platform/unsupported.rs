//! Fallbacks for platforms without a native implementation yet.
//!
//! On Windows, `DoDragDrop` runs a modal message loop. Calling it from inside the editor's frame
//! callback would re-enter baseview's window procedure while its handler is borrowed and panic, so
//! a Windows implementation has to start the drag from its own message (e.g. a thread timer)
//! rather than from the egui update.

use std::path::Path;

use nih_plug_egui::egui::{CursorIcon, Modifiers};

use super::{DragTracker, ParentWindow, PlatformError};
use crate::clip::DragPreview;

pub(crate) fn start_file_drag(
    _parent: &ParentWindow,
    _path: &Path,
    _preview: Option<&DragPreview>,
    _tracker: &DragTracker,
) -> Result<(), PlatformError> {
    Err(PlatformError::Unsupported)
}

pub(crate) fn copy_file_to_clipboard(_path: &Path) -> Result<(), PlatformError> {
    Err(PlatformError::Unsupported)
}

/// egui-baseview already sets the cursor on these platforms.
pub(crate) fn set_cursor(_parent: &ParentWindow, _icon: Option<CursorIcon>) {}

/// Key events go wherever egui-baseview sends them.
pub(crate) fn hook_editor_view(_parent: &ParentWindow) {}

pub(crate) fn unhook_editor_view(_parent: &ParentWindow) {}

/// The host's title bar stays.
pub(crate) fn remove_title_bar(_parent: &ParentWindow) {}

pub(crate) fn drag_window(_parent: &ParentWindow) {}

pub(crate) fn close_window(_parent: &ParentWindow) {}

/// egui's own modifier state is accurate enough here.
pub(crate) fn live_modifiers(modifiers: Modifiers) -> Modifiers {
    modifiers
}
