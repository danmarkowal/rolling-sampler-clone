//! macOS: AppKit drag sessions, the general pasteboard, `NSCursor`, and routing keyboard and mouse
//! events between the editor and the host.
//!
//! # Why not the `drag` crate
//!
//! `drag::start_drag` takes the window from the handle's `ns_window` field. A plugin host only
//! gives the editor an `NSView`, so that field is null, the drag is sent to `nil`, and nothing
//! happens. It also starts the session from the window's content view (which belongs to the
//! host), never gives the plugin's view its mouse-up back, and registers fixed Objective-C class
//! names that collide when two copies of a plugin binary are loaded into one host.
//!
//! This module starts the session from baseview's own view instead. AppKit swallows the mouse-up
//! that ends a drag, so when the session finishes a synthetic mouse-up is sent to that view on the
//! next run loop pass. That keeps egui from thinking the button is still held down, and never
//! re-enters baseview while it's inside a frame callback.
//!
//! # Keyboard and mouse routing
//!
//! egui-baseview reports every event as handled, so baseview never passes a key on to the host:
//! with the editor focused, the space bar couldn't start the transport. And the click that
//! focuses the window never reached the editor at all: baseview renders into an `NSOpenGLView`
//! that covers its own view, AppKit asks the view under the pointer whether it takes the first
//! click, and `NSOpenGLView` says no. (Fixed upstream in baseview PR #228, which is newer than the
//! revision egui-baseview pins.) [`hook_editor_view`] wraps a few of baseview's methods to fix
//! these:
//!
//! * Hits on the OpenGL view resolve to baseview's view, which takes the first click.
//! * Keys the editor uses (see [`is_editor_shortcut`]), and every key while one of its text fields
//!   has focus, go to baseview as before. Everything else goes up the responder chain to the
//!   host, as if the editor didn't handle it.
//! * The editor's Command shortcuts are claimed in `performKeyEquivalent:`, before the host's menu
//!   bar can take them (Cmd+A and Cmd+C are also in the host's Edit menu).
//! * Mouse-downs report the pointer position first (egui-baseview drops a press at an unknown
//!   position) and give the view keyboard focus, so the editor's shortcuts work after a click.
//!   Mouse-entered events report the position too, so hovering works straight away.
//!
//! # The title bar
//!
//! The editor's top bar takes over from the title bar of the host's window, when that window holds
//! nothing but the editor (see [`remove_title_bar`]). The window stays a titled one, since AppKit
//! doesn't give a borderless panel the keyboard; its content just extends over the title bar,
//! which is hidden. Live works out the window's size from its style every time, so it keeps
//! fitting the editor. Changing, moving or closing the window can call back into baseview, so all
//! of that is put off until the frame callback is over.
//!
//! # The mouse cursor
//!
//! egui-baseview leaves the cursor alone on macOS, so the editor tells [`set_cursor`] which one it
//! wants every frame. Setting it once isn't enough: AppKit resets it when the pointer enters the
//! view (`cursorUpdate:`), and Live sets its own from its main window's mouse handling even while
//! the pointer is over the plugin. So the wanted cursor is put back whenever the pointer moves over
//! the view, on `cursorUpdate:`, and on any frame where something else has replaced it. When the
//! pointer leaves, the arrow is put back for the host to take over from.

use std::cell::{Cell, RefCell};
use std::ffi::CString;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use nih_plug_egui::egui::{CursorIcon, Modifiers};
use objc2::rc::Retained;
use objc2::runtime::{
    AnyClass, AnyObject, AnyProtocol, Bool, ClassBuilder, Imp, NSObject, ProtocolObject, Sel,
};
use objc2::{AllocAnyThread, ClassType, MainThreadMarker, Message, ffi, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationWillBecomeActiveNotification, NSBitmapImageRep, NSCursor,
    NSCursorFrameResizeDirections, NSCursorFrameResizePosition, NSDeviceRGBColorSpace,
    NSDraggingItem, NSEvent, NSEventModifierFlags, NSEventType, NSImage,
    NSPasteboard, NSPasteboardWriting, NSView, NSWindow, NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{
    NSArray, NSBundle, NSInteger, NSNotificationCenter, NSPoint, NSProcessInfo, NSRect, NSSize,
    NSString, NSUInteger, NSURL,
};

use super::{DragOutcome, DragTracker, ParentWindow, PlatformError};
use crate::clip::DragPreview;

struct ActiveDrag {
    view: Retained<NSView>,
    tracker: DragTracker,
}

thread_local! {
    // AppKit runs drag sessions on the main thread, one at a time.
    static ACTIVE_DRAG: RefCell<Option<ActiveDrag>> = const { RefCell::new(None) };
}

/// Starts dragging the file at `path` out of the editor. Must be called on the main thread while
/// the mouse button is down, i.e. from the editor's update in response to a drag gesture.
///
/// Returns as soon as the session has started; `tracker` reports how it ended.
pub(crate) fn start_file_drag(
    parent: &ParentWindow,
    path: &Path,
    preview: Option<&DragPreview>,
    tracker: &DragTracker,
) -> Result<(), PlatformError> {
    MainThreadMarker::new().ok_or(PlatformError::Failed("not called on the main thread"))?;
    // egui runs on a frame timer, not on mouse events, so after a quick flick the button can be
    // up already. AppKit would then leave the drag image stuck to the pointer until the next
    // click.
    if NSEvent::pressedMouseButtons() & 1 == 0 {
        return Err(PlatformError::ButtonReleased);
    }
    let raw = parent.raw().ok_or(PlatformError::NoWindow)?;
    // SAFETY: `raw` is the `NSView` the host gave the editor. It stays alive while the editor is
    // open, and this runs on the main thread from within the editor's frame callback.
    let parent_view: &NSView = unsafe { &*(raw as *const NSView) };
    let view = editor_view(parent_view);
    let window = view.window().ok_or(PlatformError::NoWindow)?;

    let path = path
        .to_str()
        .ok_or(PlatformError::Failed("the clip path isn't valid UTF-8"))?;
    let path = NSString::from_str(path);
    let url = NSURL::fileURLWithPath(&path);

    let item = NSDraggingItem::initWithPasteboardWriter(
        NSDraggingItem::alloc(),
        ProtocolObject::from_ref(&*url),
    );
    let image = preview
        .and_then(preview_image)
        .unwrap_or_else(|| NSWorkspace::sharedWorkspace().iconForFile(&path));
    let size = image.size();
    let location_in_window = window.mouseLocationOutsideOfEventStream();
    let location = view.convertPoint_fromView(location_in_window, None);
    let frame = NSRect::new(
        NSPoint::new(location.x - size.width * 0.5, location.y - size.height * 0.5),
        size,
    );
    let contents: &AnyObject = (*image).as_ref();
    // SAFETY: an `NSImage` is a valid dragging image.
    unsafe { item.setDraggingFrame_contents(frame, Some(contents)) };
    let items = NSArray::from_retained_slice(&[item]);

    let event = mouse_event(NSEventType::LeftMouseDragged, location_in_window, &window)
        .ok_or(PlatformError::Failed("couldn't create the drag event"))?;

    ACTIVE_DRAG.with(|active| {
        *active.borrow_mut() = Some(ActiveDrag {
            view: view.clone(),
            tracker: tracker.clone(),
        })
    });
    tracker.begin();

    // SAFETY: `items` holds `NSDraggingItem`s, `event` is a mouse-dragged event for this window
    // and the source implements the required `NSDraggingSource` method.
    let session: Option<Retained<AnyObject>> = unsafe {
        msg_send![&*view, beginDraggingSessionWithItems: &*items, event: &*event, source: helper()]
    };
    if session.is_none() {
        ACTIVE_DRAG.with(|active| active.borrow_mut().take());
        tracker.abort();
        return Err(PlatformError::Failed("AppKit refused to start the drag"));
    }
    Ok(())
}

/// Puts the file at `path` on the general pasteboard, the same way Finder's Copy does.
pub(crate) fn copy_file_to_clipboard(path: &Path) -> Result<(), PlatformError> {
    MainThreadMarker::new().ok_or(PlatformError::Failed("not called on the main thread"))?;
    let path = path
        .to_str()
        .ok_or(PlatformError::Failed("the clip path isn't valid UTF-8"))?;
    let url = NSURL::fileURLWithPath(&NSString::from_str(path));
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    let objects = NSArray::from_retained_slice(&[ProtocolObject::<dyn NSPasteboardWriting>::from_retained(url)]);
    if !pasteboard.writeObjects(&objects) {
        return Err(PlatformError::Failed("the pasteboard rejected the clip"));
    }

    // Live keeps its own clipboard, and only takes files from the system pasteboard when its app
    // delegate's `applicationWillBecomeActive:` runs (and the pasteboard's change count moved
    // since it last looked). The plugin runs inside Live, so Live is active all along, and the
    // clip would only paste after switching to another app and back, which is why a file copied
    // in Finder pastes and this one wouldn't. Send Live that notification instead, on the next
    // run loop pass so that whatever it does in response can't re-enter the editor mid-frame.
    if host_is_live() {
        // SAFETY: the selector was registered on the helper's class with a matching signature.
        unsafe {
            let _: () = msg_send![
                helper(),
                performSelector: sel!(rscAnnouncePasteboard:),
                withObject: Option::<&AnyObject>::None,
                afterDelay: 0.0f64
            ];
        }
    }
    Ok(())
}

fn host_is_live() -> bool {
    NSBundle::mainBundle()
        .bundleIdentifier()
        .is_some_and(|id| id.to_string().starts_with("com.ableton.live"))
}

/// Tells the editor's view which cursor to show while the pointer is over it: `None` leaves the
/// cursor to the host (or to AppKit during a drag). Call every frame; see the module docs.
pub(crate) fn set_cursor(parent: &ParentWindow, icon: Option<CursorIcon>) {
    if MainThreadMarker::new().is_none() {
        return;
    }
    let code = icon.map_or(0, cursor_code);
    parent.cursor_slot().store(code, Ordering::Relaxed);
    let (Some(icon), Some(view)) = (icon, parent.hooked_view()) else {
        return;
    };
    let cursor = ns_cursor(icon);
    // Cheap check first: only look for the pointer when something else changed the cursor.
    if std::ptr::eq(Retained::as_ptr(&NSCursor::currentCursor()), Retained::as_ptr(&cursor)) {
        return;
    }
    // SAFETY: the hooked view is baseview's `NSView`, alive while the editor is open (it's
    // unhooked before the editor closes).
    let view: &NSView = unsafe { &*(view as *const NSView) };
    if pointer_is_over(view) {
        cursor.set();
    }
}

/// `CursorIcon::ALL` index + 1, or 0 for none.
fn cursor_code(icon: CursorIcon) -> u8 {
    CursorIcon::ALL.iter().position(|&i| i == icon).map_or(0, |index| index as u8 + 1)
}

fn cursor_from_code(code: u8) -> Option<CursorIcon> {
    code.checked_sub(1).and_then(|index| CursorIcon::ALL.get(index as usize).copied())
}

// The left/right and up/down resize cursors are deprecated in favour of ones that need macOS 15.
#[allow(deprecated)]
fn ns_cursor(icon: CursorIcon) -> Retained<NSCursor> {
    match icon {
        CursorIcon::Grab => NSCursor::openHandCursor(),
        CursorIcon::Grabbing | CursorIcon::Move | CursorIcon::AllScroll => NSCursor::closedHandCursor(),
        CursorIcon::ResizeHorizontal | CursorIcon::ResizeColumn | CursorIcon::ResizeEast | CursorIcon::ResizeWest => {
            NSCursor::resizeLeftRightCursor()
        }
        CursorIcon::ResizeVertical | CursorIcon::ResizeRow | CursorIcon::ResizeNorth | CursorIcon::ResizeSouth => {
            NSCursor::resizeUpDownCursor()
        }
        CursorIcon::ResizeNwSe | CursorIcon::ResizeSouthEast | CursorIcon::ResizeNorthWest => {
            frame_resize_cursor(NSCursorFrameResizePosition::BottomRight)
        }
        CursorIcon::ResizeNeSw | CursorIcon::ResizeSouthWest | CursorIcon::ResizeNorthEast => {
            frame_resize_cursor(NSCursorFrameResizePosition::BottomLeft)
        }
        CursorIcon::PointingHand => NSCursor::pointingHandCursor(),
        CursorIcon::Text | CursorIcon::VerticalText => NSCursor::IBeamCursor(),
        CursorIcon::Crosshair => NSCursor::crosshairCursor(),
        CursorIcon::NotAllowed | CursorIcon::NoDrop => NSCursor::operationNotAllowedCursor(),
        CursorIcon::Copy => NSCursor::dragCopyCursor(),
        CursorIcon::Alias => NSCursor::dragLinkCursor(),
        CursorIcon::ContextMenu => NSCursor::contextualMenuCursor(),
        _ => NSCursor::arrowCursor(),
    }
}

/// The diagonal window-resize cursor, which AppKit only offers from macOS 15.
fn frame_resize_cursor(position: NSCursorFrameResizePosition) -> Retained<NSCursor> {
    // A class method, so it's the metaclass that responds to it.
    if NSCursor::class().metaclass().responds_to(sel!(frameResizeCursorFromPosition:inDirections:)) {
        NSCursor::frameResizeCursorFromPosition_inDirections(position, NSCursorFrameResizeDirections::All)
    } else {
        NSCursor::arrowCursor()
    }
}

/// Whether the pointer is over `view` and no other window covers it there.
fn pointer_is_over(view: &NSView) -> bool {
    let (Some(window), Some(mtm)) = (view.window(), MainThreadMarker::new()) else {
        return false;
    };
    let location = NSEvent::mouseLocation();
    if NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(location, 0, mtm) != window.windowNumber() {
        return false;
    }
    let local = view.convertPoint_fromView(window.convertPointFromScreen(location), None);
    let bounds = view.bounds();
    local.x >= bounds.origin.x
        && local.y >= bounds.origin.y
        && local.x < bounds.origin.x + bounds.size.width
        && local.y < bounds.origin.y + bounds.size.height
}

/// baseview's view inside the host's parent view. baseview names its view class
/// `BaseviewNSView_<uuid>`; the most recently added one is this editor's.
fn editor_view(parent: &NSView) -> Retained<NSView> {
    parent
        .subviews()
        .to_vec()
        .into_iter()
        .rev()
        .find(|view| {
            let object: &AnyObject = (**view).as_ref();
            object.class().name().to_bytes().starts_with(b"BaseviewNSView")
        })
        .unwrap_or_else(|| parent.retain())
}

fn mouse_event(kind: NSEventType, location: NSPoint, window: &NSWindow) -> Option<Retained<NSEvent>> {
    NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        kind,
        location,
        NSEventModifierFlags::empty(),
        NSProcessInfo::processInfo().systemUptime(),
        window.windowNumber(),
        None,
        0,
        1,
        if kind == NSEventType::LeftMouseUp { 0.0 } else { 1.0 },
    )
}

fn preview_image(preview: &DragPreview) -> Option<Retained<NSImage>> {
    let width = preview.width as NSInteger;
    let height = preview.height as NSInteger;
    if width == 0 || height == 0 || preview.rgba.len() != preview.width * preview.height * 4 {
        return None;
    }
    // SAFETY: a null `planes` pointer makes the image rep allocate its own pixel buffer, which is
    // `height * bytes_per_row` bytes long. `NSDeviceRGBColorSpace` is an immutable constant.
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            width,
            height,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            width * 4,
            32,
        )
    }?;
    let pixels = rep.bitmapData();
    if pixels.is_null() {
        return None;
    }
    // SAFETY: the buffer was sized for exactly `width * height` RGBA pixels above, and
    // `NSBitmapImageRep` expects premultiplied alpha by default, which is what `rgba` holds.
    unsafe { std::ptr::copy_nonoverlapping(preview.rgba.as_ptr(), pixels, preview.rgba.len()) };

    let scale = preview.scale as f64;
    let image = NSImage::initWithSize(
        NSImage::alloc(),
        NSSize::new(preview.width as f64 / scale, preview.height as f64 / scale),
    );
    image.addRepresentation(&rep);
    Some(image)
}

/// The `NSDraggingSource` shared by every drag from this copy of the plugin binary. It also runs
/// the work deferred to the next run loop pass.
fn helper() -> &'static AnyObject {
    static SOURCE: OnceLock<usize> = OnceLock::new();
    let source = *SOURCE.get_or_init(|| {
        let class = register_source_class(&SOURCE as *const _ as usize);
        // SAFETY: `new` on an `NSObject` subclass returns a retained instance. It's never released,
        // so the `'static` reference below stays valid.
        let object: Retained<AnyObject> = unsafe { msg_send![class, new] };
        Retained::into_raw(object) as usize
    });
    // SAFETY: see above.
    unsafe { &*(source as *const AnyObject) }
}

fn register_source_class(salt: usize) -> &'static AnyClass {
    // The Objective-C runtime is shared by every plugin in the host process. Name the class after
    // this binary's own address so two loaded copies (e.g. two plugin formats) can't collide.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let name = CString::new(format!("RollingSamplerCloneHelper_{salt:x}_{nanos:x}"))
        .expect("class name has no interior NUL");
    let mut builder = ClassBuilder::new(&name, NSObject::class())
        .expect("helper class name is unique");

    // SAFETY: the signatures match the `NSDraggingSource` methods and the private methods, which
    // are only invoked through `performSelector:withObject:afterDelay:`.
    unsafe {
        builder.add_method(
            sel!(draggingSession:sourceOperationMaskForDraggingContext:),
            operation_mask as extern "C-unwind" fn(_, _, _, _) -> _,
        );
        builder.add_method(
            sel!(draggingSession:endedAtPoint:operation:),
            session_ended as extern "C-unwind" fn(_, _, _, _, _),
        );
        builder.add_method(
            sel!(rscDeliverMouseUp:),
            deliver_mouse_up as extern "C-unwind" fn(_, _, _),
        );
        builder.add_method(
            sel!(rscAnnouncePasteboard:),
            announce_pasteboard as extern "C-unwind" fn(_, _, _),
        );
        builder.add_method(
            sel!(rscCheckPointer:),
            check_pointer as extern "C-unwind" fn(_, _, _),
        );
        builder.add_method(
            sel!(rscRemoveTitleBar:),
            remove_title_bar_now as extern "C-unwind" fn(_, _, _),
        );
        builder.add_method(
            sel!(rscDragWindow:),
            drag_window_now as extern "C-unwind" fn(_, _, _),
        );
        builder.add_method(
            sel!(rscCloseWindow:),
            close_window_now as extern "C-unwind" fn(_, _, _),
        );
    }
    if let Some(protocol) = AnyProtocol::get(c"NSDraggingSource") {
        builder.add_protocol(protocol);
    }
    builder.register()
}

extern "C-unwind" fn operation_mask(
    _this: &AnyObject,
    _sel: Sel,
    _session: *mut AnyObject,
    context: NSInteger,
) -> NSUInteger {
    const COPY: NSUInteger = 1;
    const LINK: NSUInteger = 2;
    const GENERIC: NSUInteger = 4;
    // The plugin runs inside the DAW's process, so dropping onto the DAW counts as "within the
    // application" (context 1). Never offer a move: the clip file must stay where it is.
    if context == 0 { COPY } else { COPY | LINK | GENERIC }
}

extern "C-unwind" fn session_ended(
    this: &AnyObject,
    _sel: Sel,
    _session: *mut AnyObject,
    _point: NSPoint,
    operation: NSUInteger,
) {
    let Some(active) = ACTIVE_DRAG.with(|active| active.borrow_mut().take()) else {
        return;
    };
    active.tracker.finish(if operation == 0 {
        DragOutcome::Cancelled
    } else {
        DragOutcome::Dropped
    });

    // Hand the view its mouse-up on the next run loop pass rather than now, so it can never
    // re-enter baseview while it's handling another event or drawing a frame.
    // SAFETY: the selector was registered on this class with a matching signature.
    unsafe {
        let _: () = msg_send![
            this,
            performSelector: sel!(rscDeliverMouseUp:),
            withObject: &*active.view,
            afterDelay: 0.0f64
        ];
    }
}

extern "C-unwind" fn deliver_mouse_up(_this: &AnyObject, _sel: Sel, view: *mut AnyObject) {
    // SAFETY: only ever scheduled with an `NSView`, which `performSelector` keeps alive until now.
    let Some(view) = (unsafe { view.cast::<NSView>().as_ref() }) else {
        return;
    };
    // A view without a window has been closed; baseview's state behind it may be gone.
    let Some(window) = view.window() else {
        return;
    };
    let location = window.mouseLocationOutsideOfEventStream();
    let Some(event) = mouse_event(NSEventType::LeftMouseUp, location, &window) else {
        return;
    };
    // SAFETY: baseview's view implements `mouseUp:` and `mouseExited:` and ignores the event's
    // contents apart from its modifier flags.
    unsafe {
        let _: () = msg_send![view, mouseUp: &*event];
        let local = view.convertPoint_fromView(location, None);
        let bounds = view.bounds();
        let inside = local.x >= bounds.origin.x
            && local.y >= bounds.origin.y
            && local.x < bounds.origin.x + bounds.size.width
            && local.y < bounds.origin.y + bounds.size.height;
        if !inside {
            let _: () = msg_send![view, mouseExited: &*event];
        }
    }
}

extern "C-unwind" fn announce_pasteboard(_this: &AnyObject, _sel: Sel, _argument: *mut AnyObject) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let object: &AnyObject = (*app).as_ref();
    // SAFETY: AppKit posts this notification with the application as its object, as here.
    unsafe {
        NSNotificationCenter::defaultCenter()
            .postNotificationName_object(NSApplicationWillBecomeActiveNotification, Some(object));
    }
}

/// Calls `selector` on the helper with the editor's view, once the current callback is over.
fn defer_with_view(parent: &ParentWindow, selector: Sel) {
    if MainThreadMarker::new().is_none() {
        return;
    }
    let Some(view) = parent.hooked_view() else {
        return;
    };
    // SAFETY: the hooked view is alive until `unhook_editor_view`, and `performSelector` retains
    // it. The selectors are registered on the helper's class with matching signatures.
    unsafe {
        let _: () = msg_send![
            helper(),
            performSelector: selector,
            withObject: &*(view as *const AnyObject),
            afterDelay: 0.0f64
        ];
    }
}

/// Hides the title bar of the window the editor is in, if the editor is all there is in it. Call
/// every frame: the host may put the editor in its window some time after opening it.
pub(crate) fn remove_title_bar(parent: &ParentWindow) {
    const ATTEMPTS: usize = 120;
    if parent.is_title_bar_removed() || parent.title_bar_attempts.load(Ordering::Relaxed) >= ATTEMPTS {
        return;
    }
    // Not every frame: the last attempt may still be waiting for the run loop.
    if parent.title_bar_attempts.fetch_add(1, Ordering::Relaxed) % 10 == 0 {
        defer_with_view(parent, sel!(rscRemoveTitleBar:));
    }
}

/// Lets the user move the window for as long as the mouse button stays down.
pub(crate) fn drag_window(parent: &ParentWindow) {
    defer_with_view(parent, sel!(rscDragWindow:));
}

/// Closes the window like its close button would.
pub(crate) fn close_window(parent: &ParentWindow) {
    defer_with_view(parent, sel!(rscCloseWindow:));
}

/// The editor's view passed to a deferred method, and its window, if the editor is still open.
fn open_editor(view: *mut AnyObject) -> Option<(Retained<NSView>, Retained<NSWindow>)> {
    let pointer = view as usize;
    if !HOOKED_VIEWS.with(|views| views.borrow().iter().any(|hooked| hooked.view == pointer)) {
        return None;
    }
    // SAFETY: only ever scheduled with the hooked `NSView`, which `performSelector` keeps alive.
    let view = unsafe { Retained::retain(view.cast::<NSView>()) }?;
    let window = view.window()?;
    Some((view, window))
}

extern "C-unwind" fn remove_title_bar_now(_this: &AnyObject, _sel: Sel, view: *mut AnyObject) {
    let Some((view, window)) = open_editor(view) else {
        return;
    };
    let pointer = Retained::as_ptr(&view) as usize;
    let Some(removed) = HOOKED_VIEWS.with(|views| {
        let views = views.borrow();
        views.iter().find(|hooked| hooked.view == pointer).map(|hooked| hooked.title_bar_removed.clone())
    }) else {
        return;
    };
    let style = window.styleMask();
    if removed.load(Ordering::Relaxed)
        || !style.contains(NSWindowStyleMask::Titled)
        || style.contains(NSWindowStyleMask::FullScreen)
    {
        return;
    }
    // Hosts that show controls of their own around the editor need their window as it is.
    let content = window.contentRectForFrameRect(window.frame());
    let editor = view.bounds().size;
    let close_to = |a: f64, b: f64| (a - b).abs() <= 2.0;
    if !close_to(editor.width, content.size.width) || !close_to(editor.height, content.size.height) {
        return;
    }

    if !style.contains(NSWindowStyleMask::FullSizeContentView) {
        let frame = window.frame();
        let view_frame = view.frame();
        let responder = window.firstResponder();
        window.setStyleMask(style | NSWindowStyleMask::FullSizeContentView);
        // As large as the editor again, with the top edge where it was.
        let mut fitted = window.frameRectForContentRect(content);
        fitted.origin.x = frame.origin.x;
        fitted.origin.y = frame.origin.y + frame.size.height - fitted.size.height;
        window.setFrame_display(fitted, true);
        if view.frame() != view_frame {
            view.setFrame(view_frame);
        }
        if let Some(responder) = responder {
            window.makeFirstResponder(Some(&responder));
        }
    }
    window.setTitlebarAppearsTransparent(true);
    hide_title_bar_views(&window);
    removed.store(true, Ordering::Relaxed);
}

/// Hides the buttons and the title. Hiding what holds them also keeps the invisible title bar from
/// taking clicks meant for the editor underneath.
fn hide_title_bar_views(window: &NSWindow) {
    // SAFETY: these are `NSWindow`'s and `NSView`'s documented methods. 1 is
    // `NSWindowTitleHidden`, and 0 to 2 are the close, minimise and zoom buttons.
    unsafe {
        let _: () = msg_send![window, setTitleVisibility: 1 as NSInteger];
        for button in 0..3usize {
            let button: Option<Retained<NSView>> = msg_send![window, standardWindowButton: button];
            let Some(button) = button else {
                continue;
            };
            button.setHidden(true);
            let container = button.superview().and_then(|bar| bar.superview());
            if let Some(container) = container {
                let object: &AnyObject = (*container).as_ref();
                if object.class().name().to_bytes().windows(8).any(|part| part == b"Titlebar") {
                    container.setHidden(true);
                }
            }
        }
    }
}

extern "C-unwind" fn drag_window_now(this: &AnyObject, sel: Sel, view: *mut AnyObject) {
    let event = LAST_MOUSE_DOWN.with(|last| last.borrow_mut().take());
    let (Some((_, window)), Some(event)) = (open_editor(view), event) else {
        return;
    };
    if NSEvent::pressedMouseButtons() & 1 == 0 {
        return;
    }
    window.performWindowDragWithEvent(&event);
    // The window server swallows the mouse-up.
    deliver_mouse_up(this, sel, view);
}

extern "C-unwind" fn close_window_now(_this: &AnyObject, _sel: Sel, view: *mut AnyObject) {
    let Some((_view, window)) = open_editor(view) else {
        return;
    };
    // What `performClose:` does, which refuses without a visible close button.
    // SAFETY: `windowShouldClose:` is a window delegate method that takes the window.
    let should_close = unsafe {
        let delegate: Option<Retained<AnyObject>> = msg_send![&*window, delegate];
        match delegate {
            Some(delegate) => {
                let asks: Bool = msg_send![&*delegate, respondsToSelector: sel!(windowShouldClose:)];
                !asks.as_bool() || {
                    let should: Bool = msg_send![&*delegate, windowShouldClose: &*window];
                    should.as_bool()
                }
            }
            None => true,
        }
    };
    if should_close {
        window.close();
    }
}

/// The real modifier keys, straight from the hardware. egui-baseview's own idea of them goes stale:
/// it clears Command on every mouse move and misses releases while the window isn't key.
pub(crate) fn live_modifiers(mut modifiers: Modifiers) -> Modifiers {
    if cfg!(test) || MainThreadMarker::new().is_none() {
        return modifiers;
    }
    let flags = NSEvent::modifierFlags_class();
    modifiers.alt = flags.contains(NSEventModifierFlags::Option);
    modifiers.shift = flags.contains(NSEventModifierFlags::Shift);
    modifiers.ctrl = flags.contains(NSEventModifierFlags::Control);
    modifiers.mac_cmd = flags.contains(NSEventModifierFlags::Command);
    modifiers.command = modifiers.mac_cmd;
    modifiers
}

// Keyboard and mouse routing. See the module documentation.

/// Virtual key codes, from Carbon's `Events.h`.
const KEY_ESCAPE: u16 = 0x35;
/// Backspace.
const KEY_DELETE: u16 = 0x33;
const KEY_FORWARD_DELETE: u16 = 0x75;

thread_local! {
    /// The hooked editor views.
    static HOOKED_VIEWS: RefCell<Vec<HookedView>> = const { RefCell::new(Vec::new()) };
    /// Key codes whose key-down went to the editor, so that their key-up goes there too.
    static KEYS_TO_EDITOR: Cell<u128> = const { Cell::new(0) };
    /// The latest press in an editor, which is what moving its window starts from.
    static LAST_MOUSE_DOWN: RefCell<Option<Retained<NSEvent>>> = const { RefCell::new(None) };
}

struct HookedView {
    view: usize,
    /// Whether one of the editor's text fields has keyboard focus.
    typing: Arc<AtomicBool>,
    /// The cursor the editor wants, as from [`cursor_code`].
    cursor: Arc<AtomicU8>,
    title_bar_removed: Arc<AtomicBool>,
}

type EventHandler = extern "C-unwind" fn(&AnyObject, Sel, *mut NSEvent);
type EventQuery = extern "C-unwind" fn(&AnyObject, Sel, *mut NSEvent) -> Bool;
type HitTest = extern "C-unwind" fn(&AnyObject, Sel, NSPoint) -> *mut AnyObject;

/// Wraps the event handlers of baseview's view inside `parent`. Call once the editor is open.
pub(crate) fn hook_editor_view(parent: &ParentWindow) {
    if MainThreadMarker::new().is_none() {
        return;
    }
    let Some(raw) = parent.raw() else {
        return;
    };
    // SAFETY: `raw` is the `NSView` the host gave the editor, which outlives the editor.
    let parent_view: &NSView = unsafe { &*(raw as *const NSView) };
    let view = editor_view(parent_view);
    let object: &AnyObject = (*view).as_ref();
    let class = object.class();
    // baseview creates a class for every view it opens, so the hooks only ever affect this one.
    if !class.name().to_bytes().starts_with(b"BaseviewNSView") {
        return;
    }

    let handler = |f: EventHandler| {
        // SAFETY: the runtime calls an `Imp` with the signature of the method it implements.
        unsafe { std::mem::transmute::<EventHandler, Imp>(f) }
    };
    let query = |f: EventQuery| {
        // SAFETY: as above.
        unsafe { std::mem::transmute::<EventQuery, Imp>(f) }
    };
    let hit_test_imp = {
        // SAFETY: as above.
        unsafe { std::mem::transmute::<HitTest, Imp>(hit_test) }
    };
    // SAFETY: each replacement takes and returns what the method it replaces does, and reaches the
    // original through the alias registered for it.
    unsafe {
        hook(class, sel!(hitTest:), sel!(rscOriginalHitTest:), hit_test_imp);
        // Presses in the area of the hidden title bar are the editor's; AppKit would move the
        // window instead.
        let class_pointer = class as *const AnyClass as *mut AnyClass;
        let can_move = std::mem::transmute::<extern "C-unwind" fn(&AnyObject, Sel) -> Bool, Imp>(can_move_window);
        ffi::class_replaceMethod(class_pointer, sel!(mouseDownCanMoveWindow), can_move, c"B@:".as_ptr());
        hook(class, sel!(keyDown:), sel!(rscOriginalKeyDown:), handler(key_down));
        hook(class, sel!(keyUp:), sel!(rscOriginalKeyUp:), handler(key_up));
        hook(
            class,
            sel!(performKeyEquivalent:),
            sel!(rscOriginalPerformKeyEquivalent:),
            query(key_equivalent),
        );
        hook(class, sel!(mouseDown:), sel!(rscOriginalMouseDown:), handler(mouse_down));
        hook(class, sel!(rightMouseDown:), sel!(rscOriginalRightMouseDown:), handler(right_mouse_down));
        hook(class, sel!(otherMouseDown:), sel!(rscOriginalOtherMouseDown:), handler(other_mouse_down));
        hook(class, sel!(mouseEntered:), sel!(rscOriginalMouseEntered:), handler(mouse_entered));
        hook(class, sel!(mouseExited:), sel!(rscOriginalMouseExited:), handler(mouse_exited));
        hook(class, sel!(mouseMoved:), sel!(rscOriginalMouseMoved:), handler(mouse_moved));
        hook(class, sel!(mouseDragged:), sel!(rscOriginalMouseDragged:), handler(mouse_dragged));
        hook(class, sel!(scrollWheel:), sel!(rscOriginalScrollWheel:), handler(scroll_wheel));
        hook(class, sel!(cursorUpdate:), sel!(rscOriginalCursorUpdate:), handler(cursor_update));
    }

    let pointer = Retained::as_ptr(&view) as usize;
    HOOKED_VIEWS.with(|views| {
        let mut views = views.borrow_mut();
        views.retain(|hooked| hooked.view != pointer);
        views.push(HookedView {
            view: pointer,
            typing: parent.typing_flag(),
            cursor: parent.cursor_slot(),
            title_bar_removed: parent.title_bar_removed.clone(),
        });
    });
    parent.set_hooked_view(pointer);
    // A new window, with a title bar of its own.
    parent.title_bar_removed.store(false, Ordering::Relaxed);
    parent.title_bar_attempts.store(0, Ordering::Relaxed);
}

/// Forgets the view hooked for `parent`. Call before the editor closes.
pub(crate) fn unhook_editor_view(parent: &ParentWindow) {
    if let Some(pointer) = parent.take_hooked_view() {
        HOOKED_VIEWS.with(|views| views.borrow_mut().retain(|hooked| hooked.view != pointer));
    }
}

/// Re-registers `class`'s implementation of `selector` as `alias`, and installs `imp` in its place.
/// Inherited implementations are copied onto `class` the same way, leaving the superclass alone.
///
/// # Safety
///
/// `imp` must have the signature of `selector`'s implementation.
unsafe fn hook(class: &AnyClass, selector: Sel, alias: Sel, imp: Imp) {
    let class = class as *const AnyClass as *mut AnyClass;
    // SAFETY: `class` is a registered class, and the types string is the original method's.
    unsafe {
        if !ffi::class_getInstanceMethod(class, alias).is_null() {
            return; // Hooked already.
        }
        let method = ffi::class_getInstanceMethod(class, selector);
        if method.is_null() {
            return;
        }
        let Some(original) = ffi::method_getImplementation(method) else {
            return;
        };
        let types = ffi::method_getTypeEncoding(method);
        if ffi::class_addMethod(class, alias, original, types).as_bool() {
            ffi::class_replaceMethod(class, selector, imp, types);
        }
    }
}

/// Keys the editor handles itself: Escape, Backspace and Delete, and Command (or Control) with A
/// or C. Everything else is the host's.
fn is_editor_shortcut(event: &NSEvent) -> bool {
    match event.keyCode() {
        KEY_ESCAPE | KEY_DELETE | KEY_FORWARD_DELETE => true,
        _ => has_command(event) && matches!(key_letter(event), Some('a' | 'c')),
    }
}

/// Command shortcuts a text field needs while it's being edited.
fn is_text_shortcut(event: &NSEvent) -> bool {
    has_command(event) && matches!(key_letter(event), Some('a' | 'c' | 'v' | 'x' | 'z'))
}

fn has_command(event: &NSEvent) -> bool {
    let flags = event.modifierFlags();
    flags.contains(NSEventModifierFlags::Command) || flags.contains(NSEventModifierFlags::Control)
}

fn key_letter(event: &NSEvent) -> Option<char> {
    let characters = event.charactersIgnoringModifiers()?.to_string();
    characters.chars().next().map(|c| c.to_ascii_lowercase())
}

fn is_typing(view: &AnyObject) -> bool {
    let pointer = view as *const AnyObject as usize;
    HOOKED_VIEWS.with(|views| {
        views
            .borrow()
            .iter()
            .any(|hooked| hooked.view == pointer && hooked.typing.load(Ordering::Relaxed))
    })
}

/// The cursor the editor in `view` wants, if any.
fn wanted_cursor(view: &AnyObject) -> Option<CursorIcon> {
    let pointer = view as *const AnyObject as usize;
    HOOKED_VIEWS.with(|views| {
        views
            .borrow()
            .iter()
            .find(|hooked| hooked.view == pointer)
            .and_then(|hooked| cursor_from_code(hooked.cursor.load(Ordering::Relaxed)))
    })
}

/// Shows the cursor the editor in `view` wants, if it wants one. Returns whether it did.
fn show_wanted_cursor(view: &AnyObject) -> bool {
    match wanted_cursor(view) {
        Some(icon) => {
            ns_cursor(icon).set();
            true
        }
        None => false,
    }
}

/// Whether `view` receives the key window's keyboard events.
fn has_keyboard_focus(view: &AnyObject) -> bool {
    // SAFETY: the hooks are only installed on baseview's `NSView` subclass.
    let view: &NSView = unsafe { &*(view as *const AnyObject).cast::<NSView>() };
    view.window().is_some_and(|window| {
        window.isKeyWindow()
            && window
                .firstResponder()
                .is_some_and(|responder| std::ptr::addr_eq(Retained::as_ptr(&responder), view as *const NSView))
    })
}

fn set_key_route(code: u16, to_editor: bool) {
    if let Some(bit) = 1u128.checked_shl(code as u32) {
        KEYS_TO_EDITOR.with(|keys| {
            keys.set(if to_editor { keys.get() | bit } else { keys.get() & !bit });
        });
    }
}

fn take_key_route(code: u16) -> bool {
    let Some(bit) = 1u128.checked_shl(code as u32) else {
        return false;
    };
    KEYS_TO_EDITOR.with(|keys| {
        let routed = keys.get() & bit != 0;
        keys.set(keys.get() & !bit);
        routed
    })
}

extern "C-unwind" fn key_down(this: &AnyObject, _sel: Sel, event: *mut NSEvent) {
    // SAFETY: AppKit passes a valid event or nil.
    let Some(event) = (unsafe { event.as_ref() }) else {
        return;
    };
    let to_editor = is_typing(this) || is_editor_shortcut(event);
    set_key_route(event.keyCode(), to_editor);
    // SAFETY: the alias holds baseview's `keyDown:`; `NSResponder`'s passes the event on to the
    // next responder, which is what baseview does with keys its handler ignores.
    unsafe {
        if to_editor {
            let _: () = msg_send![this, rscOriginalKeyDown: event];
        } else {
            let _: () = msg_send![super(this, NSView::class()), keyDown: event];
        }
    }
}

extern "C-unwind" fn key_up(this: &AnyObject, _sel: Sel, event: *mut NSEvent) {
    // SAFETY: AppKit passes a valid event or nil.
    let Some(event) = (unsafe { event.as_ref() }) else {
        return;
    };
    let to_editor = take_key_route(event.keyCode()) || is_typing(this);
    // SAFETY: see `key_down`.
    unsafe {
        if to_editor {
            let _: () = msg_send![this, rscOriginalKeyUp: event];
        } else {
            let _: () = msg_send![super(this, NSView::class()), keyUp: event];
        }
    }
}

extern "C-unwind" fn key_equivalent(this: &AnyObject, sel: Sel, event: *mut NSEvent) -> Bool {
    // SAFETY: AppKit passes a valid event or nil.
    if let Some(event_ref) = unsafe { event.as_ref() } {
        let claim = event_ref.r#type() == NSEventType::KeyDown
            && has_command(event_ref)
            && (is_editor_shortcut(event_ref) || (is_typing(this) && is_text_shortcut(event_ref)))
            && has_keyboard_focus(this);
        if claim {
            key_down(this, sel, event);
            return Bool::YES;
        }
    }
    // SAFETY: the alias holds the original (`NSView`'s) `performKeyEquivalent:`.
    unsafe { msg_send![this, rscOriginalPerformKeyEquivalent: event] }
}

/// Reports where the pointer is before baseview handles `event`.
fn report_pointer(this: &AnyObject, event: *mut NSEvent) {
    if !event.is_null() {
        // SAFETY: baseview's `mouseMoved:` only reads the event's location and modifier flags,
        // which every mouse event has.
        unsafe {
            let _: () = msg_send![this, mouseMoved: event];
        }
    }
}

/// Resolves hits on baseview's OpenGL view, which covers its whole view, to baseview's view. AppKit
/// sends a click to the view `hitTest:` returns, and only if the window is key or that view
/// accepts the first mouse; `NSOpenGLView` doesn't.
extern "C-unwind" fn hit_test(this: &AnyObject, _sel: Sel, point: NSPoint) -> *mut AnyObject {
    // SAFETY: the alias holds `NSView`'s `hitTest:`.
    let hit: *mut AnyObject = unsafe { msg_send![this, rscOriginalHitTest: point] };
    // SAFETY: `hitTest:` returns a view or nil.
    let Some(hit_view) = (unsafe { hit.as_ref() }) else {
        return hit;
    };
    if std::ptr::eq(hit_view, this) {
        return hit;
    }
    let is_render_view = AnyClass::get(c"NSOpenGLView").is_some_and(|class| {
        // SAFETY: `isKindOfClass:` is `NSObject`'s, and every view is one.
        let kind: Bool = unsafe { msg_send![hit_view, isKindOfClass: class] };
        kind.as_bool()
    });
    if is_render_view {
        this as *const AnyObject as *mut AnyObject
    } else {
        hit
    }
}

/// Makes `this` the first responder of its window, so that the editor's shortcuts reach it.
fn take_keyboard_focus(this: &AnyObject) {
    // SAFETY: the hooks are only installed on baseview's `NSView` subclass.
    let view: &NSView = unsafe { &*(this as *const AnyObject).cast::<NSView>() };
    let Some(window) = view.window() else {
        return;
    };
    let focused = window
        .firstResponder()
        .is_some_and(|responder| std::ptr::addr_eq(Retained::as_ptr(&responder), view as *const NSView));
    if !focused {
        window.makeFirstResponder(Some(view));
    }
}

extern "C-unwind" fn can_move_window(_this: &AnyObject, _sel: Sel) -> Bool {
    Bool::NO
}

extern "C-unwind" fn mouse_down(this: &AnyObject, _sel: Sel, event: *mut NSEvent) {
    // SAFETY: AppKit passes a valid event or nil.
    let press = unsafe { Retained::retain(event) };
    LAST_MOUSE_DOWN.with(|last| *last.borrow_mut() = press);
    report_pointer(this, event);
    take_keyboard_focus(this);
    // SAFETY: the alias holds baseview's `mouseDown:`.
    unsafe {
        let _: () = msg_send![this, rscOriginalMouseDown: event];
    }
}

extern "C-unwind" fn right_mouse_down(this: &AnyObject, _sel: Sel, event: *mut NSEvent) {
    report_pointer(this, event);
    // SAFETY: the alias holds baseview's `rightMouseDown:`.
    unsafe {
        let _: () = msg_send![this, rscOriginalRightMouseDown: event];
    }
}

extern "C-unwind" fn other_mouse_down(this: &AnyObject, _sel: Sel, event: *mut NSEvent) {
    report_pointer(this, event);
    // SAFETY: the alias holds baseview's `otherMouseDown:`.
    unsafe {
        let _: () = msg_send![this, rscOriginalOtherMouseDown: event];
    }
}

/// Scrolling reaches the view under the pointer even while another app is active, but pointer moves
/// don't, and egui ignores scrolling when it doesn't know where the pointer is.
extern "C-unwind" fn scroll_wheel(this: &AnyObject, _sel: Sel, event: *mut NSEvent) {
    report_pointer(this, event);
    // SAFETY: the alias holds baseview's `scrollWheel:`.
    unsafe {
        let _: () = msg_send![this, rscOriginalScrollWheel: event];
    }
    if !app_is_active() {
        watch_pointer(this);
    }
}

fn app_is_active() -> bool {
    MainThreadMarker::new().is_none_or(|mtm| NSApplication::sharedApplication(mtm).isActive())
}

/// Checks on the pointer shortly, since nothing says when it leaves while another app is active.
fn watch_pointer(view: &AnyObject) {
    const INTERVAL: f64 = 0.2;
    // SAFETY: `rscCheckPointer:` is registered on the helper's class, and `performSelector`
    // retains the view. Cancelling first keeps it to one check at a time per view.
    unsafe {
        let _: () = msg_send![
            NSObject::class(),
            cancelPreviousPerformRequestsWithTarget: helper(),
            selector: sel!(rscCheckPointer:),
            object: view
        ];
        let _: () = msg_send![
            helper(),
            performSelector: sel!(rscCheckPointer:),
            withObject: view,
            afterDelay: INTERVAL
        ];
    }
}

extern "C-unwind" fn check_pointer(_this: &AnyObject, _sel: Sel, view: *mut AnyObject) {
    let Some((view, window)) = open_editor(view) else {
        return;
    };
    let object: &AnyObject = (*view).as_ref();
    let pointer = view.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None);
    let size = view.bounds().size;
    let inside = (0.0..size.width).contains(&pointer.x) && (0.0..size.height).contains(&pointer.y);
    if !inside {
        // SAFETY: neither baseview's `mouseExited:` nor the hook reads the event.
        unsafe {
            let _: () = msg_send![object, mouseExited: std::ptr::null_mut::<NSEvent>()];
        }
    } else if !app_is_active() {
        watch_pointer(object);
    }
}

extern "C-unwind" fn mouse_entered(this: &AnyObject, _sel: Sel, event: *mut NSEvent) {
    // SAFETY: the alias holds baseview's `mouseEntered:`.
    unsafe {
        let _: () = msg_send![this, rscOriginalMouseEntered: event];
    }
    // Through `mouseMoved:`, which also puts the editor's cursor back.
    report_pointer(this, event);
}

extern "C-unwind" fn mouse_exited(this: &AnyObject, _sel: Sel, event: *mut NSEvent) {
    // SAFETY: the alias holds baseview's `mouseExited:`.
    unsafe {
        let _: () = msg_send![this, rscOriginalMouseExited: event];
    }
    // Leave the arrow behind rather than, say, an I-beam over the host's window, which wouldn't
    // replace it until it gets a mouse event of its own. Not while a button is held: the drag
    // carries on, and keeps the editor's cursor.
    if NSEvent::pressedMouseButtons() == 0
        && let Some(icon) = wanted_cursor(this)
        && std::ptr::eq(Retained::as_ptr(&NSCursor::currentCursor()), Retained::as_ptr(&ns_cursor(icon)))
    {
        NSCursor::arrowCursor().set();
    }
}

extern "C-unwind" fn mouse_moved(this: &AnyObject, _sel: Sel, event: *mut NSEvent) {
    // SAFETY: the alias holds baseview's `mouseMoved:`.
    unsafe {
        let _: () = msg_send![this, rscOriginalMouseMoved: event];
    }
    show_wanted_cursor(this);
}

extern "C-unwind" fn mouse_dragged(this: &AnyObject, _sel: Sel, event: *mut NSEvent) {
    // SAFETY: the alias holds baseview's `mouseDragged:`.
    unsafe {
        let _: () = msg_send![this, rscOriginalMouseDragged: event];
    }
    show_wanted_cursor(this);
}

/// AppKit asks for the cursor when the pointer enters the view (and at other moments it picks).
/// The inherited implementation passes the question up to the host's views, which answer with
/// their own cursor.
extern "C-unwind" fn cursor_update(this: &AnyObject, _sel: Sel, event: *mut NSEvent) {
    if !show_wanted_cursor(this) {
        // SAFETY: the alias holds the inherited `cursorUpdate:`.
        unsafe {
            let _: () = msg_send![this, rscOriginalCursorUpdate: event];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_codes_round_trip() {
        assert_eq!(cursor_from_code(0), None);
        for icon in CursorIcon::ALL {
            let code = cursor_code(icon);
            assert_ne!(code, 0, "{icon:?}");
            assert_eq!(cursor_from_code(code), Some(icon));
        }
        assert_eq!(cursor_from_code(u8::MAX), None);
    }
}
