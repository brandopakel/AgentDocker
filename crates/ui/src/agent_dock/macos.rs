//! Native macOS `NSPanel` renderer for AgentDocker's dock.
//!
//! Every AppKit call in this module runs strictly on the main thread
//! ([`MainThreadMarker`]), never from the daemon subscription. All `unsafe`
//! Objective-C interop is confined to this file with each invariant stated.
//!
//! The panel draws strictly from [`DockViewModel`] and repaints only when the
//! model changes (or while the user scrolls an overflowing session list).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ptr::NonNull;

use agentdocker_core::MessageId;
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityAnnouncementKey,
    NSAccessibilityAnnouncementRequestedNotification, NSAccessibilityButtonRole,
    NSAccessibilityElement, NSAccessibilityGroupRole, NSAccessibilityListRole,
    NSAccessibilityPostNotificationWithUserInfo, NSAccessibilityPriorityKey,
    NSAccessibilityPriorityLevel, NSAccessibilityRole, NSAccessibilityTextFieldRole,
    NSAccessibilityToolbarRole, NSApplication, NSApplicationDidBecomeActiveNotification,
    NSApplicationDidChangeScreenParametersNotification, NSApplicationDidHideNotification,
    NSApplicationDidResignActiveNotification, NSApplicationDidUnhideNotification,
    NSBackingStoreType, NSBezierPath, NSColor, NSEvent, NSEventMask, NSEventModifierFlags, NSFont,
    NSFontAttributeName, NSFontWeightMedium, NSForegroundColorAttributeName, NSImage, NSMenuItem,
    NSNormalWindowLevel, NSPanel, NSPasteboard, NSPasteboardTypeString, NSScreen,
    NSStatusWindowLevel, NSStringDrawing, NSTextField, NSTrackingArea, NSTrackingAreaOptions,
    NSView, NSWindowCollectionBehavior, NSWindowDidBecomeKeyNotification,
    NSWindowDidDeminiaturizeNotification, NSWindowDidMiniaturizeNotification,
    NSWindowDidResignKeyNotification, NSWindowStyleMask,
};
use objc2_foundation::{
    NSArray, NSData, NSDictionary, NSNotificationCenter, NSNumber, NSObject, NSObjectProtocol,
    NSPoint, NSRect, NSSize, NSString,
};

use super::model::{
    AccessibleRole, BadgeShape, CardTarget, DisplayChoice, DockAction, DockAgent, DockHoverRegion,
    DockHoverTracker, DockRect, DockSurface, DockTheme, DockViewModel, FIRST_MENTION, Rgba,
    WaitCard, clamped_card_x, pointer_offset_x,
};
use super::push_action;
use crate::app::logos::Logo;
use crate::theme::DockScreen;

const PILL_RESTING_H: f64 = 40.0;
const PILL_OPEN_H: f64 = 46.0;
const OVERLAY_GAP: f64 = 6.0;
const POINTER_H: f64 = 8.0;
const POINTER_HALF_W: f64 = 8.0;
const CARD_RADIUS: f64 = 12.0;
const SCREEN_MARGIN: f64 = 12.0;
const CARD_WIDTH: f64 = 356.0;
const LIST_WIDTH: f64 = 412.0;
const LIST_ROW_H: f64 = 62.0;
const SHADOW_PAD: f64 = 16.0;
const RETURN_KEYCODE: u16 = 36;
const TAB_KEYCODE: u16 = 48;
const SPACE_KEYCODE: u16 = 49;
const ESCAPE_KEYCODE: u16 = 53;
const LEFT_ARROW_KEYCODE: u16 = 123;
const RIGHT_ARROW_KEYCODE: u16 = 124;
const DOWN_ARROW_KEYCODE: u16 = 125;
const UP_ARROW_KEYCODE: u16 = 126;

#[derive(Clone, Debug)]
struct HitRegion {
    id: String,
    rect: NSRect,
    action: HitAction,
}

#[derive(Clone, Debug)]
enum HitAction {
    Dock(DockAction),
    FocusTextField,
    SubmitTextField(MessageId),
}

#[derive(Clone, Debug)]
struct DockLayout {
    panel_size: NSSize,
    pill_rect: NSRect,
    mark_rect: Option<NSRect>,
    avatar_rects: Vec<(String, NSRect)>,
    overflow_rect: Option<NSRect>,
    test_badge_rect: Option<NSRect>,
    pause_rect: Option<NSRect>,
    overlay_rect: Option<NSRect>,
    pointer_tip_x: Option<f64>,
    text_field_rect: Option<(MessageId, NSRect)>,
    hits: Vec<HitRegion>,
    list_viewport: Option<NSRect>,
    list_content_h: f64,
}

impl DockLayout {
    fn hover_region(&self) -> DockHoverRegion {
        DockHoverRegion::new(
            ns_rect_to_dock_rect(self.pill_rect),
            self.overlay_rect.map(ns_rect_to_dock_rect),
            CARD_RADIUS,
        )
    }
}

fn ns_rect_to_dock_rect(r: NSRect) -> DockRect {
    DockRect::new(r.origin.x, r.origin.y, r.size.width, r.size.height)
}

fn screen_to_local(panel_frame: NSRect, screen_pt: NSPoint) -> NSPoint {
    NSPoint::new(
        screen_pt.x - panel_frame.origin.x,
        panel_frame.origin.y + panel_frame.size.height - screen_pt.y,
    )
}

fn tracking_area_options() -> NSTrackingAreaOptions {
    NSTrackingAreaOptions::MouseEnteredAndExited
        | NSTrackingAreaOptions::MouseMoved
        | NSTrackingAreaOptions::ActiveAlways
        | NSTrackingAreaOptions::InVisibleRect
}

fn reconcile_hover_from_mouse() {
    let transition = STATE.with(|slot| {
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return None;
        };
        let host = slot.as_mut()?;
        if host.model.as_ref().is_some_and(|m| m.test_beneath) {
            return None;
        }
        let layout = host.layout.as_ref()?;
        let local = screen_to_local(host.panel.frame(), NSEvent::mouseLocation());
        let region = layout.hover_region();
        host.hover.update_pointer(local.x, local.y, &region)
    });
    if let Some(hovered) = transition {
        push_action(DockAction::HoverChanged(hovered));
    }
}

define_class!(
    // SAFETY: `NSPanel` is the standard AppKit superclass for floating utility
    // panels. Only the main thread instantiates or accesses `DockPanel`.
    #[unsafe(super = NSPanel)]
    #[thread_kind = MainThreadOnly]
    #[ivars = Cell<bool>]
    struct DockPanel;

    impl DockPanel {
        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            false
        }

        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            self.ivars().get()
        }

        #[unsafe(method(resignKeyWindow))]
        fn resign_key_window(&self) {
            self.ivars().set(false);
            // SAFETY: Calling `[super resignKeyWindow]` on an `NSPanel`
            // subclass on the main thread preserves AppKit's key-window state.
            unsafe {
                let _: () = msg_send![super(self), resignKeyWindow];
            }
            STATE.with(|slot| {
                if let Ok(mut slot) = slot.try_borrow_mut()
                    && let Some(host) = slot.as_mut()
                {
                    host.focused_hit = None;
                    host.canvas.setNeedsDisplay(true);
                }
            });
            push_action(DockAction::KeyboardFocusChanged(false));
        }
    }
);

impl DockPanel {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(Cell::new(false));
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        // SAFETY: `initWithContentRect:styleMask:backing:defer:` is `NSPanel`'s
        // designated initializer and is called on the main thread.
        unsafe {
            msg_send![
                super(this),
                initWithContentRect: frame,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        }
    }

    fn set_accepts_key(&self, accepts: bool) {
        self.ivars().set(accepts);
    }
}

define_class!(
    // SAFETY: `NSView` is the standard AppKit view superclass. All callbacks
    // execute on the main thread and read only the thread-local dock state.
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    struct DockCanvasView;

    impl DockCanvasView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            STATE.with(|slot| {
                if let Ok(slot) = slot.try_borrow()
                    && let Some(host) = slot.as_ref()
                    && let Some(model) = host.model.as_ref()
                    && let Some(layout) = host.layout.as_ref()
                {
                    draw_dock(model, layout, host.scroll_y, host.focused_hit, &host.images);
                }
            });
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {
            reconcile_hover_from_mouse();
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, _event: &NSEvent) {
            reconcile_hover_from_mouse();
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            let transition = STATE.with(|slot| {
                let Ok(mut slot) = slot.try_borrow_mut() else {
                    return None;
                };
                let host = slot.as_mut()?;
                if host.model.as_ref().is_some_and(|m| m.test_beneath) {
                    return None;
                }
                host.hover.pointer_exited()
            });
            if let Some(hovered) = transition {
                push_action(DockAction::HoverChanged(hovered));
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let point = self.convertPoint_fromView(event.locationInWindow(), None);
            let mut action = None;
            STATE.with(|slot| {
                let slot = slot.borrow();
                if let Some(host) = slot.as_ref()
                    && let Some(layout) = host.layout.as_ref()
                {
                    for hit in layout.hits.iter().rev() {
                        if point_in_rect(point, hit.rect) {
                            action = Some(hit.action.clone());
                            break;
                        }
                    }
                }
            });
            if let Some(action) = action {
                dispatch_hit_action(action);
            }
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let delta = event.scrollingDeltaY();
            STATE.with(|slot| {
                let mut slot = slot.borrow_mut();
                if let Some(host) = slot.as_mut()
                    && let Some(layout) = host.layout.as_ref()
                    && let Some(viewport) = layout.list_viewport
                {
                    let max_scroll = (layout.list_content_h - viewport.size.height).max(0.0);
                    let next = (host.scroll_y - delta).clamp(0.0, max_scroll);
                    if (next - host.scroll_y).abs() > 0.25 {
                        host.scroll_y = next;
                        if let Some(model) = host.model.clone() {
                            host.layout = Some(compute_layout(&model, host.max_overlay_h, host.scroll_y));
                        }
                        self.setNeedsDisplay(true);
                    }
                }
            });
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let code = event.keyCode();
            if code == ESCAPE_KEYCODE {
                handle_escape_key();
                return;
            }
            let shift = event
                .modifierFlags()
                .contains(NSEventModifierFlags::Shift);
            if matches!(
                code,
                TAB_KEYCODE
                    | RIGHT_ARROW_KEYCODE
                    | DOWN_ARROW_KEYCODE
                    | LEFT_ARROW_KEYCODE
                    | UP_ARROW_KEYCODE
            ) {
                let backward = matches!(code, LEFT_ARROW_KEYCODE | UP_ARROW_KEYCODE)
                    || (code == TAB_KEYCODE && shift);
                STATE.with(|slot| {
                    if let Some(host) = slot.borrow_mut().as_mut()
                        && let Some(layout) = host.layout.as_ref()
                        && !layout.hits.is_empty()
                    {
                        let len = layout.hits.len();
                        let next = match host.focused_hit {
                            None => {
                                if backward {
                                    len - 1
                                } else {
                                    0
                                }
                            }
                            Some(cur) if backward => (cur + len - 1) % len,
                            Some(cur) => (cur + 1) % len,
                        };
                        host.focused_hit = Some(next);
                        host.canvas.setNeedsDisplay(true);
                    }
                });
                return;
            }
            if matches!(code, RETURN_KEYCODE | SPACE_KEYCODE) {
                let action = STATE.with(|slot| {
                    let slot = slot.borrow();
                    let host = slot.as_ref()?;
                    let layout = host.layout.as_ref()?;
                    let idx = host.focused_hit?;
                    layout.hits.get(idx).map(|h| h.action.clone())
                });
                if let Some(action) = action {
                    dispatch_hit_action(action);
                }
            }
        }
    }
);

impl DockCanvasView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        // SAFETY: `initWithFrame:` is `NSView`'s designated initializer, run on
        // the main thread.
        unsafe { msg_send![mtm.alloc::<Self>(), initWithFrame: frame] }
    }
}

define_class!(
    // SAFETY: Stateless `NSObject` target receiving AppKit callbacks on the
    // main thread; touches only thread-local main-thread state or action queue.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}

    impl Target {
        #[unsafe(method(screensChanged:))]
        fn screens_changed(&self, _note: Option<&AnyObject>) {
            reposition_current();
        }

        #[unsafe(method(focusDock:))]
        fn focus_dock(&self, _sender: Option<&AnyObject>) {
            focus();
        }

        #[unsafe(method(submitAnswer:))]
        fn submit_answer(&self, _sender: Option<&AnyObject>) {
            let question_id = STATE.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .and_then(|host| host.active_text_question.clone())
            });
            if let Some(id) = question_id {
                submit_text_field(id);
            }
        }
    }
);

impl Target {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: `NSObject::new` initializes this stateless subclass safely.
        unsafe { msg_send![mtm.alloc::<Self>(), init] }
    }
}

define_class!(
    // SAFETY: Stateless `NSObject` observer registered on `NSNotificationCenter`
    // on the main thread; reads AppKit active/key window state and enqueues
    // frontmost-window edge transitions into the synchronized dock action queue.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    struct AppLifecycleObserver;

    unsafe impl NSObjectProtocol for AppLifecycleObserver {}

    impl AppLifecycleObserver {
        #[unsafe(method(appOrWindowChanged:))]
        fn app_or_window_changed(&self, _note: Option<&AnyObject>) {
            publish_frontmost_if_changed();
        }
    }
);

impl AppLifecycleObserver {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: `init` is `NSObject`'s designated initializer on the main thread.
        unsafe { msg_send![mtm.alloc::<Self>(), init] }
    }
}

define_class!(
    // SAFETY: Subclassing `NSAccessibilityElement` on the main thread to wire
    // VoiceOver's `accessibilityPerformPress` to the dock's `HitAction`.
    #[unsafe(super = NSAccessibilityElement)]
    #[ivars = RefCell<Option<HitAction>>]
    struct DockAccessibleElement;

    impl DockAccessibleElement {
        #[unsafe(method(isAccessibilityEnabled))]
        fn is_accessibility_enabled(&self) -> bool {
            true
        }

        #[unsafe(method(accessibilityPerformPress))]
        fn accessibility_perform_press(&self) -> bool {
            let action = self.ivars().borrow().clone();
            if let Some(action) = action {
                dispatch_hit_action(action);
                true
            } else {
                false
            }
        }
    }
);

impl DockAccessibleElement {
    fn new(action: Option<HitAction>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(RefCell::new(action));
        // SAFETY: `init` is `NSAccessibilityElement`'s designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

fn write_pasteboard(text: &str) {
    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    let ns_text = NSString::from_str(text);
    // SAFETY: `NSPasteboardTypeString` is a static AppKit pasteboard type constant.
    let _ = pb.setString_forType(&ns_text, unsafe { NSPasteboardTypeString });
}

fn dispatch_hit_action(action: HitAction) {
    match action {
        HitAction::Dock(dock_action) => {
            // Activate `NSApp` directly inside the click event's handling so
            // macOS treats bringing the window forward as a user action.
            if matches!(
                dock_action,
                DockAction::FocusMainWindow | DockAction::OpenSession(_)
            ) {
                crate::notification_route::activate_application();
            }
            // Write straight to macOS's pasteboard so Copy succeeds even while
            // the main window is hidden.
            if let DockAction::CopyCommand(ref cmd) = dock_action {
                write_pasteboard(cmd);
            }
            push_action(dock_action);
        }
        HitAction::FocusTextField => {
            let target = STATE.with(|slot| {
                let slot = slot.borrow();
                let host = slot.as_ref()?;
                let field = host.text_field.as_ref()?;
                Some((host.panel.clone(), field.clone()))
            });
            if let Some((panel, field)) = target {
                panel.set_accepts_key(true);
                panel.makeKeyAndOrderFront(None);
                let _ = panel.makeFirstResponder(Some(&field));
            }
        }
        HitAction::SubmitTextField(question_id) => {
            submit_text_field(question_id);
        }
    }
}

struct ImageCache {
    mark: Option<Retained<NSImage>>,
    logos: HashMap<(Logo, bool), Retained<NSImage>>,
}

impl ImageCache {
    fn new() -> Self {
        let mark_data = NSData::with_bytes(include_bytes!("../mark.png"));
        let mark = NSImage::initWithData(NSImage::alloc(), &mark_data);
        Self {
            mark,
            logos: HashMap::new(),
        }
    }

    fn logo(&mut self, logo: Logo, dark: bool) -> Option<Retained<NSImage>> {
        if let Some(existing) = self.logos.get(&(logo, dark)) {
            return Some(existing.clone());
        }
        let data = NSData::with_bytes(logo.png_bytes(dark));
        let image = NSImage::initWithData(NSImage::alloc(), &data)?;
        self.logos.insert((logo, dark), image.clone());
        Some(image)
    }
}

struct Host {
    panel: Retained<DockPanel>,
    canvas: Retained<DockCanvasView>,
    target: Retained<Target>,
    _tracking: Retained<NSTrackingArea>,
    hover: DockHoverTracker,
    text_field: Option<Retained<NSTextField>>,
    active_text_question: Option<MessageId>,
    images: ImageCache,
    model: Option<DockViewModel>,
    layout: Option<DockLayout>,
    scroll_y: f64,
    max_overlay_h: f64,
    focused_hit: Option<usize>,
    a11y_children: Vec<Retained<DockAccessibleElement>>,
    tooltip_owners: Vec<Retained<NSString>>,
    outside_global_monitor: Option<Retained<AnyObject>>,
    outside_local_monitor: Option<Retained<AnyObject>>,
}

thread_local! {
    static STATE: RefCell<Option<Host>> = const { RefCell::new(None) };
    static MENU_TARGET: RefCell<Option<Retained<Target>>> = const { RefCell::new(None) };
    static LIFECYCLE_OBSERVER: RefCell<Option<Retained<AppLifecycleObserver>>> = const { RefCell::new(None) };
    static LAST_FRONTMOST: Cell<Option<bool>> = const { Cell::new(None) };
    static AUDIT_ANNOUNCEMENTS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

fn outside_click_mask() -> NSEventMask {
    // Monitor mouse-down events only (left, right, other) — never key events.
    NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown | NSEventMask::OtherMouseDown
}

fn point_inside_visible_dock(screen_pt: NSPoint) -> bool {
    STATE.with(|slot| {
        let Ok(slot) = slot.try_borrow() else {
            return true;
        };
        let Some(host) = slot.as_ref() else {
            return false;
        };
        let Some(layout) = host.layout.as_ref() else {
            return false;
        };
        let local = screen_to_local(host.panel.frame(), screen_pt);
        point_in_rect(local, layout.pill_rect)
            || layout.overlay_rect.is_some_and(|r| point_in_rect(local, r))
    })
}

fn dismiss_from_outside_click() {
    let resign = STATE.with(|slot| {
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return None;
        };
        let host = slot.as_mut()?;
        host.focused_hit = None;
        host.panel.set_accepts_key(false);
        host.panel.isKeyWindow().then(|| host.panel.clone())
    });
    if let Some(panel) = resign {
        panel.resignKeyWindow();
    }
    push_action(DockAction::CloseOverlay);
}

fn sync_outside_click_monitors(host: &mut Host, surface: &DockSurface) {
    let want = matches!(surface, DockSurface::List | DockSurface::Card(_));
    if !want {
        remove_outside_click_monitors(host);
        return;
    }
    let mask = outside_click_mask();
    if host.outside_global_monitor.is_none() {
        // AppKit global monitors are observational and never consume the event,
        // which is what we want: clicking outside in another app (for example
        // a terminal) closes the open card or list and goes straight through
        // to the window underneath without stealing focus or requiring a second click.
        let global_block = RcBlock::new(|_event: NonNull<NSEvent>| {
            if !point_inside_visible_dock(NSEvent::mouseLocation()) {
                dismiss_from_outside_click();
            }
        });
        host.outside_global_monitor =
            NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &global_block);
    }
    if host.outside_local_monitor.is_none() {
        // Local monitor handles clicks inside our own process (for example on
        // the transparent gutter around the pill/card or on our own window)
        // and returns `event.as_ptr()` unchanged so the click is never consumed.
        let local_block = RcBlock::new(|event: NonNull<NSEvent>| -> *mut NSEvent {
            if !point_inside_visible_dock(NSEvent::mouseLocation()) {
                dismiss_from_outside_click();
            }
            event.as_ptr()
        });
        // SAFETY: The block returns `event.as_ptr()` (a valid non-null `NSEvent`
        // pointer supplied by AppKit), and the returned monitor handle is
        // removed via `NSEvent::removeMonitor:` on every close/teardown path.
        host.outside_local_monitor =
            unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &local_block) };
    }
}

fn remove_outside_click_monitors(host: &mut Host) {
    if let Some(monitor) = host.outside_global_monitor.take() {
        // SAFETY: `monitor` was returned by `addGlobalMonitorForEventsMatchingMask:handler:`.
        unsafe { NSEvent::removeMonitor(&monitor) };
    }
    if let Some(monitor) = host.outside_local_monitor.take() {
        // SAFETY: `monitor` was returned by `addLocalMonitorForEventsMatchingMask:handler:`.
        unsafe { NSEvent::removeMonitor(&monitor) };
    }
}

fn outside_monitors_installed() -> bool {
    STATE.with(|slot| {
        slot.try_borrow().ok().is_some_and(|s| {
            s.as_ref().is_some_and(|host| {
                host.outside_global_monitor.is_some() || host.outside_local_monitor.is_some()
            })
        })
    })
}

fn sync_tooltips(host: &mut Host, model: &DockViewModel, layout: &DockLayout) {
    host.canvas.removeAllToolTips();
    host.tooltip_owners.clear();

    let mut add_tip = |rect: NSRect, label: &str| {
        let owner = NSString::from_str(label);
        let owner_obj: &AnyObject = &owner;
        // SAFETY: AppKit documents `NSString` as a valid tooltip owner for
        // `addToolTipRect:owner:userData:`; `owner` is retained in
        // `host.tooltip_owners` until the next `removeAllToolTips()` or teardown.
        unsafe {
            host.canvas
                .addToolTipRect_owner_userData(rect, owner_obj, std::ptr::null_mut());
        }
        host.tooltip_owners.push(owner);
    };

    if let Some(mark_rect) = layout.mark_rect {
        add_tip(mark_rect, "Open AgentDocker window");
    }
    for (agent, (_, rect)) in model.pill_avatars().iter().zip(layout.avatar_rects.iter()) {
        add_tip(*rect, &agent.tooltip);
    }
    if let Some(pause_rect) = layout.pause_rect {
        add_tip(
            pause_rect,
            if model.all_paused {
                "Paused"
            } else {
                "Pause everything"
            },
        );
    }
}

fn publish_frontmost_if_changed() {
    let now = main_window_is_frontmost();
    let changed = LAST_FRONTMOST.with(|cell| {
        if cell.get() == Some(now) {
            false
        } else {
            cell.set(Some(now));
            true
        }
    });
    if changed {
        push_action(DockAction::MainWindowFrontmostChanged(now));
    }
}

pub(super) fn install_app_observers() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    LIFECYCLE_OBSERVER.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_some() {
            return;
        }
        let observer = AppLifecycleObserver::new(mtm);
        let center = NSNotificationCenter::defaultCenter();
        // SAFETY: `observer` is retained in `LIFECYCLE_OBSERVER` for the
        // process lifetime and implements `appOrWindowChanged:`; each
        // notification name is a valid static AppKit constant.
        unsafe {
            for name in [
                NSApplicationDidBecomeActiveNotification,
                NSApplicationDidResignActiveNotification,
                NSApplicationDidHideNotification,
                NSApplicationDidUnhideNotification,
                NSWindowDidBecomeKeyNotification,
                NSWindowDidResignKeyNotification,
                NSWindowDidMiniaturizeNotification,
                NSWindowDidDeminiaturizeNotification,
            ] {
                center.addObserver_selector_name_object(
                    &observer,
                    sel!(appOrWindowChanged:),
                    Some(name),
                    None,
                );
            }
        }
        *slot = Some(observer);
    });
    LAST_FRONTMOST.with(|cell| cell.set(Some(main_window_is_frontmost())));
}

pub(super) fn main_window_is_frontmost() -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let app = NSApplication::sharedApplication(mtm);
    if !app.isActive() || app.isHidden() {
        return false;
    }
    let Some(key_window) = app.keyWindow() else {
        return false;
    };
    if key_window.isMiniaturized() || !key_window.isVisible() {
        return false;
    }
    let is_dock_panel = STATE.with(|slot| {
        slot.try_borrow().ok().and_then(|s| {
            s.as_ref().map(|host| {
                let panel_ptr: *const AnyObject = (&*host.panel as &AnyObject) as *const AnyObject;
                let key_ptr: *const AnyObject = (&*key_window as &AnyObject) as *const AnyObject;
                panel_ptr == key_ptr
            })
        })
    });
    !is_dock_panel.unwrap_or(false)
}

fn handle_escape_key() {
    let panel = STATE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let host = slot.as_mut()?;
        host.focused_hit = None;
        host.panel.set_accepts_key(false);
        Some(host.panel.clone())
    });
    if let Some(panel) = panel {
        panel.resignKeyWindow();
    }
    push_action(DockAction::CloseOverlay);
}

fn submit_text_field(question_id: MessageId) {
    let outcome = STATE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let host = slot.as_mut()?;
        let field = host.text_field.as_ref()?;
        let value = field.stringValue().to_string();
        let trimmed = value.trim().to_owned();
        let resign = if !trimmed.is_empty() {
            field.setStringValue(&NSString::from_str(""));
            host.panel.set_accepts_key(false);
            Some(host.panel.clone())
        } else {
            None
        };
        Some((trimmed, resign))
    });
    if let Some((text, resign)) = outcome {
        if let Some(panel) = resign {
            panel.resignKeyWindow();
        }
        if !text.is_empty() {
            push_action(DockAction::AnswerText { question_id, text });
        }
    }
}

fn screen_id(screen: &NSScreen) -> u32 {
    let desc = screen.deviceDescription();
    let key = NSString::from_str("NSScreenNumber");
    // SAFETY: `deviceDescription` maps `NSDeviceDescriptionKey` (`NSString`)
    // to Foundation values; `"NSScreenNumber"` is documented by AppKit as an
    // `NSNumber` holding the `CGDirectDisplayID`.
    let raw: Option<Retained<AnyObject>> = unsafe { msg_send![&desc, objectForKey: &*key] };
    raw.and_then(|obj| obj.downcast::<NSNumber>().ok())
        .map_or(0, |n| n.unsignedIntValue())
}

pub(super) fn displays() -> Vec<DisplayChoice> {
    let Some(mtm) = MainThreadMarker::new() else {
        return Vec::new();
    };
    let screens = NSScreen::screens(mtm);
    let mut out = Vec::with_capacity(screens.count());
    for i in 0..screens.count() {
        let screen = screens.objectAtIndex(i);
        let id = screen_id(&screen);
        let name = screen.localizedName().to_string();
        out.push(DisplayChoice {
            id,
            name,
            is_primary: i == 0,
        });
    }
    out
}

fn pick_screen(mtm: MainThreadMarker, pref: &DockScreen) -> Option<Retained<NSScreen>> {
    let screens = NSScreen::screens(mtm);
    if screens.count() == 0 {
        return None;
    }
    if let DockScreen::Display { id, .. } = pref {
        for i in 0..screens.count() {
            let screen = screens.objectAtIndex(i);
            if screen_id(&screen) == *id {
                return Some(screen);
            }
        }
    }
    Some(screens.objectAtIndex(0))
}

fn ensure_host(mtm: MainThreadMarker) {
    STATE.with(|slot| {
        if slot.borrow().is_some() {
            return;
        }
        let initial = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(200.0, 56.0));
        let panel = DockPanel::new(mtm, initial);
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(true);
        panel.setLevel(NSStatusWindowLevel);
        panel.setHidesOnDeactivate(false);
        panel.setExcludedFromWindowsMenu(true);
        panel.setAccessibilityTitle(Some(&NSString::from_str(FIRST_MENTION)));
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );

        let canvas = DockCanvasView::new(mtm, NSRect::new(NSPoint::new(0.0, 0.0), initial.size));
        canvas.setAccessibilityElement(true);
        // SAFETY: `NSAccessibilityToolbarRole` is a valid AppKit role constant.
        canvas.setAccessibilityRole(Some(unsafe { NSAccessibilityToolbarRole }));
        canvas.setAccessibilityLabel(Some(&NSString::from_str(FIRST_MENTION)));
        panel.setContentView(Some(&canvas));

        let target = Target::new(mtm);
        let center = NSNotificationCenter::defaultCenter();
        // SAFETY: `target` lives inside `Host` and is unregistered on teardown
        // in `sync(None)`; `screensChanged:` matches the selector on `Target`.
        unsafe {
            center.addObserver_selector_name_object(
                &target,
                sel!(screensChanged:),
                Some(NSApplicationDidChangeScreenParametersNotification),
                None,
            );
        }

        let options = tracking_area_options();
        // SAFETY: `canvas` is a valid `NSView` on the main thread and owns the
        // `InVisibleRect` tracking area for the host's lifetime.
        let tracking = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                NSRect::new(NSPoint::new(0.0, 0.0), initial.size),
                options,
                Some(&canvas),
                None,
            )
        };
        canvas.addTrackingArea(&tracking);

        *slot.borrow_mut() = Some(Host {
            panel,
            canvas,
            target,
            _tracking: tracking,
            hover: DockHoverTracker::new(),
            text_field: None,
            active_text_question: None,
            images: ImageCache::new(),
            model: None,
            layout: None,
            scroll_y: 0.0,
            max_overlay_h: 420.0,
            focused_hit: None,
            a11y_children: Vec::new(),
            tooltip_owners: Vec::new(),
            outside_global_monitor: None,
            outside_local_monitor: None,
        });
    });
}

fn teardown_host() {
    let cleared_hover = STATE.with(|slot| {
        if let Some(mut host) = slot.borrow_mut().take() {
            remove_outside_click_monitors(&mut host);
            host.canvas.removeAllToolTips();
            host.tooltip_owners.clear();
            let center = NSNotificationCenter::defaultCenter();
            // SAFETY: Removing our own observer registered in `ensure_host`.
            unsafe {
                center.removeObserver(&host.target);
            }
            host.panel.orderOut(None);
            host.hover.pointer_exited()
        } else {
            None
        }
    });
    if let Some(hovered) = cleared_hover {
        push_action(DockAction::HoverChanged(hovered));
    }
}

pub(super) fn sync(shown: Option<&DockViewModel>) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(model) = shown else {
        teardown_host();
        return;
    };
    ensure_host(mtm);
    let Some(screen) = pick_screen(mtm, &model.screen) else {
        return;
    };
    let screen_frame = screen.frame();
    let visible_frame = screen.visibleFrame();
    let safe = screen.safeAreaInsets();
    let max_overlay_h = (visible_frame.size.height * 0.60).clamp(180.0, 560.0);

    STATE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(host) = slot.as_mut() else { return };

        // Pre-warm logos referenced by this model so drawRect never allocates.
        for agent in &model.agents {
            if let Some(logo) = agent.primary_logo {
                let _ = host.images.logo(logo, model.theme.dark);
            }
            if let Some(logo) = agent.corner_logo {
                let _ = host.images.logo(logo, model.theme.dark);
            }
        }

        // Update window level and full-screen collection behavior.
        host.panel.setLevel(if model.test_beneath {
            NSNormalWindowLevel - 1
        } else {
            NSStatusWindowLevel
        });
        let mut behavior = NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle;
        if !model.hide_in_fullscreen && !model.test_beneath {
            behavior |= NSWindowCollectionBehavior::FullScreenAuxiliary;
        }
        host.panel.setCollectionBehavior(behavior);

        // Reset list scroll when leaving List surface.
        if !matches!(model.surface, DockSurface::List) {
            host.scroll_y = 0.0;
        }
        host.max_overlay_h = max_overlay_h;

        let layout = compute_layout(model, max_overlay_h, host.scroll_y);

        // Position top-centre of chosen screen, directly under any notch.
        let top_y = if safe.top > 0.0 {
            screen_frame.origin.y + screen_frame.size.height - safe.top - 4.0
        } else {
            visible_frame.origin.y + visible_frame.size.height - 6.0
        };
        let desired_x =
            screen_frame.origin.x + (screen_frame.size.width - layout.panel_size.width) * 0.5;
        let min_x = screen_frame.origin.x + SCREEN_MARGIN - SHADOW_PAD;
        let max_x = (screen_frame.origin.x + screen_frame.size.width - SCREEN_MARGIN + SHADOW_PAD
            - layout.panel_size.width)
            .max(min_x);
        let panel_x = desired_x.clamp(min_x, max_x);
        let panel_y =
            (top_y - layout.panel_size.height + SHADOW_PAD).max(visible_frame.origin.y + 8.0);
        let panel_frame = NSRect::new(NSPoint::new(panel_x, panel_y), layout.panel_size);

        host.panel.setFrame_display(panel_frame, false);
        let bounds = NSRect::new(NSPoint::new(0.0, 0.0), layout.panel_size);
        host.canvas.setFrame(bounds);

        // Reconcile hover once on geometry change using the exact same
        // visible-region + bridge-gap geometry as `mouseEntered:` /
        // `mouseMoved:` (zero polling at rest).
        if !model.test_beneath {
            let local = screen_to_local(panel_frame, NSEvent::mouseLocation());
            let region = layout.hover_region();
            if let Some(hovered) = host.hover.update_pointer(local.x, local.y, &region) {
                push_action(DockAction::HoverChanged(hovered));
            }
        }

        // Sync native NSTextField for free-text question answers.
        let should_resign = sync_text_field(mtm, host, &layout, model.theme);

        // Sync outside-click monitors strictly while a card or list is open;
        // torn down immediately at rest or on any model-driven close.
        sync_outside_click_monitors(host, &model.surface);

        // Sync native hover tooltips for the AgentDocker mark, avatars, and pause.
        sync_tooltips(host, model, &layout);

        // Sync macOS accessibility tree directly from model.accessible_tree().
        sync_accessibility(host, model, &layout, panel_frame);

        let announcement = model.announcement.clone();
        let canvas = host.canvas.clone();
        let panel = host.panel.clone();

        let test_beneath = model.test_beneath;
        if let Some(idx) = host.focused_hit
            && idx >= layout.hits.len()
        {
            host.focused_hit = (!layout.hits.is_empty()).then_some(0);
        }
        host.model = Some(model.clone());
        host.layout = Some(layout);
        canvas.setNeedsDisplay(true);
        drop(slot);

        if should_resign {
            panel.resignKeyWindow();
        }
        if let Some(announcement) = &announcement {
            post_announcement(mtm, announcement);
        }
        if test_beneath {
            panel.orderBack(None);
        } else {
            panel.orderFrontRegardless();
        }
    });
}

fn reposition_current() {
    let model = STATE.with(|slot| slot.borrow().as_ref().and_then(|h| h.model.clone()));
    if let Some(model) = model {
        sync(Some(&model));
    }
}

pub(super) fn app_is_active() -> bool {
    MainThreadMarker::new().is_none_or(|mtm| NSApplication::sharedApplication(mtm).isActive())
}

pub(super) fn focus() {
    let Some(_mtm) = MainThreadMarker::new() else {
        return;
    };
    let target = STATE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let host = slot.as_mut()?;
        host.focused_hit = host
            .layout
            .as_ref()
            .and_then(|l| (!l.hits.is_empty()).then_some(0));
        host.panel.set_accepts_key(true);
        host.canvas.setNeedsDisplay(true);
        Some((host.panel.clone(), host.canvas.clone()))
    });
    if let Some((panel, canvas)) = target {
        panel.makeKeyAndOrderFront(None);
        let _ = panel.makeFirstResponder(Some(&canvas));
        push_action(DockAction::KeyboardFocusChanged(true));
    }
}

pub(super) fn install_menu_item() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let Some(main_menu) = app.mainMenu() else {
        return;
    };
    let items = main_menu.itemArray();
    for i in 0..items.count() {
        let item = items.objectAtIndex(i);
        if item.title().to_string() != "Window" {
            continue;
        }
        let Some(submenu) = item.submenu() else {
            continue;
        };
        let sub_items = submenu.itemArray();
        let already = (0..sub_items.count())
            .any(|idx| sub_items.objectAtIndex(idx).title().to_string() == "Focus dock");
        if already {
            return;
        }
        let target = MENU_TARGET.with(|slot| {
            let mut slot = slot.borrow_mut();
            slot.get_or_insert_with(|| Target::new(mtm)).clone()
        });
        // SAFETY: `initWithTitle:action:keyEquivalent:` is `NSMenuItem`'s
        // designated initializer on the main thread; `target` is retained in
        // `MENU_TARGET` for the process lifetime and implements `focusDock:`.
        let focus_item: Retained<NSMenuItem> = unsafe {
            let item: Retained<NSMenuItem> = msg_send![
                mtm.alloc::<NSMenuItem>(),
                initWithTitle: &*NSString::from_str("Focus dock"),
                action: Some(sel!(focusDock:)),
                keyEquivalent: &*NSString::from_str("")
            ];
            let target_obj: &AnyObject = &target;
            let _: () = msg_send![&item, setTarget: target_obj];
            item
        };
        submenu.addItem(&focus_item);
        return;
    }
}

fn sync_text_field(
    mtm: MainThreadMarker,
    host: &mut Host,
    layout: &DockLayout,
    theme: DockTheme,
) -> bool {
    match &layout.text_field_rect {
        Some((question_id, rect)) => {
            let same_question = host.active_text_question.as_ref() == Some(question_id);
            let field = if let Some(existing) = host.text_field.as_ref() {
                existing.clone()
            } else {
                // SAFETY: `initWithFrame:` initializes `NSTextField` on the
                // main thread; `host.target` outlives the field and handles
                // `submitAnswer:`.
                let created: Retained<NSTextField> = unsafe {
                    let f: Retained<NSTextField> =
                        msg_send![mtm.alloc::<NSTextField>(), initWithFrame: *rect];
                    let target_obj: &AnyObject = &host.target;
                    let _: () = msg_send![&f, setTarget: target_obj];
                    let _: () = msg_send![&f, setAction: Some(sel!(submitAnswer:))];
                    f
                };
                created.setPlaceholderString(Some(&NSString::from_str("Write an answer…")));
                host.canvas.addSubview(&created);
                host.text_field = Some(created.clone());
                created
            };
            if !same_question {
                field.setStringValue(&NSString::from_str(""));
                host.active_text_question = Some(question_id.clone());
            }
            field.setFrame(*rect);
            field.setFont(Some(&NSFont::systemFontOfSize(12.5)));
            field.setTextColor(Some(&ns_color(theme.text)));
            field.setBackgroundColor(Some(&ns_color(theme.raised_bg)));
            field.setDrawsBackground(true);
            field.setBezeled(true);
            false
        }
        None => {
            let mut should_resign = false;
            if let Some(field) = host.text_field.take() {
                field.removeFromSuperview();
                if host.focused_hit.is_none() {
                    host.panel.set_accepts_key(false);
                    should_resign = host.panel.isKeyWindow();
                }
            }
            host.active_text_question = None;
            should_resign
        }
    }
}

fn sync_accessibility(
    host: &mut Host,
    model: &DockViewModel,
    layout: &DockLayout,
    panel_frame: NSRect,
) {
    let nodes = model.accessible_tree();
    let mut owned_elements: Vec<Retained<DockAccessibleElement>> = Vec::with_capacity(nodes.len());
    enum ChildSlot {
        Element(usize),
        TextField,
    }
    let mut slots: Vec<ChildSlot> = Vec::with_capacity(nodes.len());

    for node in nodes {
        if node.role == AccessibleRole::Toolbar {
            host.canvas
                .setAccessibilityLabel(Some(&NSString::from_str(&node.label)));
            if let Some(value) = node.value {
                let value_ns = NSString::from_str(&value);
                // SAFETY: `NSString` is a valid Objective-C object for
                // `accessibilityValue`.
                unsafe { host.canvas.setAccessibilityValue(Some(&value_ns)) };
            }
            continue;
        }

        // Expose the actual `NSTextField` subview in `accessibilityChildren` so
        // VoiceOver focuses and types directly into the live native field.
        if node.role == AccessibleRole::TextField
            && let Some(field) = host.text_field.as_ref()
        {
            field.setAccessibilityLabel(Some(&NSString::from_str(&node.label)));
            // SAFETY: `NSAccessibilityTextFieldRole` is a valid AppKit role constant.
            field.setAccessibilityRole(Some(unsafe { NSAccessibilityTextFieldRole }));
            slots.push(ChildSlot::TextField);
            continue;
        }

        // Match the visual hit region for accurate VoiceOver bounding boxes and press dispatch.
        let hit = layout.hits.iter().find(|h| h.id == node.id);
        let local_rect = hit
            .map(|h| h.rect)
            .or(layout.overlay_rect)
            .unwrap_or(layout.pill_rect);

        // Convert flipped view coordinates to AppKit screen coordinates.
        let screen_rect = NSRect::new(
            NSPoint::new(
                panel_frame.origin.x + local_rect.origin.x,
                panel_frame.origin.y + panel_frame.size.height
                    - (local_rect.origin.y + local_rect.size.height),
            ),
            local_rect.size,
        );

        let elem = DockAccessibleElement::new(hit.map(|h| h.action.clone()));
        // SAFETY: Each AppKit role constant is a valid `NSAccessibilityRole`.
        let role: &NSAccessibilityRole = unsafe {
            match node.role {
                AccessibleRole::Toolbar => NSAccessibilityToolbarRole,
                AccessibleRole::Button => NSAccessibilityButtonRole,
                AccessibleRole::List => NSAccessibilityListRole,
                AccessibleRole::Group => NSAccessibilityGroupRole,
                AccessibleRole::TextField => NSAccessibilityTextFieldRole,
            }
        };
        elem.setAccessibilityRole(Some(role));
        elem.setAccessibilityLabel(Some(&NSString::from_str(&node.label)));
        elem.setAccessibilityFrame(screen_rect);
        if let Some(val) = node.value {
            let val_ns = NSString::from_str(&val);
            // SAFETY: `NSString` is a valid Objective-C value object.
            unsafe { elem.setAccessibilityValue(Some(&val_ns)) };
        }
        // SAFETY: `host.canvas` is the parent `NSView` owning `a11y_children`.
        unsafe {
            let parent: &AnyObject = &host.canvas;
            let _: () = msg_send![&elem, setAccessibilityParent: parent];
        }
        let idx = owned_elements.len();
        owned_elements.push(elem);
        slots.push(ChildSlot::Element(idx));
    }

    let child_refs: Vec<&AnyObject> = slots
        .iter()
        .filter_map(|slot| match *slot {
            ChildSlot::Element(idx) => Some(&**owned_elements.get(idx)? as &AnyObject),
            ChildSlot::TextField => host.text_field.as_deref().map(|f| f as &AnyObject),
        })
        .collect();
    let array = NSArray::from_slice(&child_refs);
    // SAFETY: Every child in `array` is retained by `host.a11y_children` or
    // `host.text_field` (subview of `host.canvas`) for the duration of its use.
    unsafe {
        host.canvas.setAccessibilityChildren(Some(&array));
    }
    host.a11y_children = owned_elements;
}

fn post_announcement(mtm: MainThreadMarker, message: &str) {
    AUDIT_ANNOUNCEMENTS.with(|slot| {
        if let Some(log) = slot.borrow_mut().as_mut() {
            log.push(message.to_owned());
        }
    });
    let app = NSApplication::sharedApplication(mtm);
    let text = NSString::from_str(message);
    let priority = NSNumber::new_isize(NSAccessibilityPriorityLevel::High.0);
    // SAFETY: AppKit documents posting `NSAccessibilityAnnouncementRequestedNotification`
    // on `NSApp` with `NSAccessibilityAnnouncementKey` and `NSAccessibilityPriorityKey`
    // on the main thread so VoiceOver announces notifications for non-activating panels.
    unsafe {
        let keys = [NSAccessibilityAnnouncementKey, NSAccessibilityPriorityKey];
        let vals: [&AnyObject; 2] = [&text, &priority];
        let dict = NSDictionary::from_slices(&keys, &vals);
        NSAccessibilityPostNotificationWithUserInfo(
            &app,
            NSAccessibilityAnnouncementRequestedNotification,
            Some(&dict),
        );
    }
}

fn compute_layout(model: &DockViewModel, max_overlay_h: f64, scroll_y: f64) -> DockLayout {
    let resting = matches!(model.surface, DockSurface::Resting);
    let show_mark = !resting || model.agents.is_empty();
    let pill_h = if resting { PILL_RESTING_H } else { PILL_OPEN_H };
    let avatar_d = if resting { 28.0 } else { 30.0 };
    let avatar_gap = if resting { 6.0 } else { 8.0 };
    let visible = model.pill_avatars();

    let mut pill_w = 12.0;
    if show_mark {
        pill_w += if visible.is_empty() && resting {
            24.0
        } else {
            22.0 + 8.0
        };
    }
    if !visible.is_empty() {
        pill_w +=
            visible.len() as f64 * avatar_d + (visible.len().saturating_sub(1) as f64) * avatar_gap;
    }
    if model.overflow_count > 0 {
        pill_w += avatar_gap + 30.0;
    }
    if resting && model.test_data {
        pill_w += avatar_gap + 42.0;
    }
    let header_w = if resting {
        0.0
    } else {
        (model.header_word.len() as f64 * 7.4).clamp(64.0, 240.0) + 12.0
    };
    if !resting {
        pill_w += header_w + 30.0 + 6.0; // header text + pause control
    }
    pill_w += 12.0;

    let overlay_w = match &model.surface {
        DockSurface::Resting | DockSurface::Open => 0.0,
        DockSurface::List => LIST_WIDTH,
        DockSurface::Card(_) => CARD_WIDTH,
    };

    let content_w = pill_w.max(overlay_w);
    let pill_x = SHADOW_PAD + (content_w - pill_w) * 0.5;
    let pill_y = SHADOW_PAD;
    let pill_rect = NSRect::new(NSPoint::new(pill_x, pill_y), NSSize::new(pill_w, pill_h));

    let mut hits = Vec::new();
    let mut avatar_rects = Vec::new();
    let mut cursor_x = pill_x + 12.0;
    let mark_rect = if show_mark {
        let hit_rect = NSRect::new(
            NSPoint::new(pill_x + 8.0, pill_y + (pill_h - 28.0) * 0.5),
            NSSize::new(28.0, 28.0),
        );
        hits.push(HitRegion {
            id: "dock-open-app".into(),
            rect: hit_rect,
            action: HitAction::Dock(DockAction::FocusMainWindow),
        });
        cursor_x += if visible.is_empty() && resting {
            24.0
        } else {
            30.0
        };
        Some(hit_rect)
    } else {
        None
    };
    let avatar_y = pill_y + (pill_h - avatar_d) * 0.5;
    for agent in visible {
        let rect = NSRect::new(
            NSPoint::new(cursor_x, avatar_y),
            NSSize::new(avatar_d, avatar_d),
        );
        avatar_rects.push((agent.id.clone(), rect));
        hits.push(HitRegion {
            id: format!("dock-avatar-{}", agent.id),
            rect,
            action: HitAction::Dock(DockAction::OpenAgentCard(agent.id.clone())),
        });
        cursor_x += avatar_d + avatar_gap;
    }

    let overflow_rect = if model.overflow_count > 0 {
        let rect = NSRect::new(
            NSPoint::new(cursor_x, avatar_y + 2.0),
            NSSize::new(30.0, avatar_d - 4.0),
        );
        hits.push(HitRegion {
            id: "dock-overflow".into(),
            rect,
            action: HitAction::Dock(DockAction::ToggleList),
        });
        Some(rect)
    } else {
        None
    };

    let test_badge_rect = if resting && model.test_data {
        let rect = NSRect::new(
            NSPoint::new(cursor_x, pill_y + (pill_h - 20.0) * 0.5),
            NSSize::new(42.0, 20.0),
        );
        Some(rect)
    } else {
        None
    };

    let pause_rect = if !resting {
        let rect = NSRect::new(
            NSPoint::new(
                pill_x + pill_w - 12.0 - 26.0,
                pill_y + (pill_h - 26.0) * 0.5,
            ),
            NSSize::new(26.0, 26.0),
        );
        hits.push(HitRegion {
            id: "dock-pause-all".into(),
            rect,
            action: HitAction::Dock(DockAction::OpenPauseAll),
        });
        Some(rect)
    } else {
        None
    };

    // Clicking the pill background (outside avatars / pause) toggles the list.
    hits.insert(
        0,
        HitRegion {
            id: "dock-list-toggle".into(),
            rect: pill_rect,
            action: HitAction::Dock(DockAction::ToggleList),
        },
    );

    let mut overlay_rect = None;
    let mut pointer_tip_x = None;
    let mut text_field_rect = None;
    let mut list_viewport = None;
    let mut list_content_h = 0.0;
    let mut total_h = pill_y + pill_h + SHADOW_PAD;

    match &model.surface {
        DockSurface::Resting | DockSurface::Open => {}
        DockSurface::List => {
            let header_h = 36.0;
            list_content_h = (model.agents.len().max(1) as f64) * LIST_ROW_H + 8.0;
            let body_h = list_content_h.min((max_overlay_h - header_h).max(120.0));
            let ov_h = header_h + body_h;
            let ov_x = SHADOW_PAD + (content_w - LIST_WIDTH) * 0.5;
            let ov_y = pill_y + pill_h + OVERLAY_GAP;
            let ov = NSRect::new(NSPoint::new(ov_x, ov_y), NSSize::new(LIST_WIDTH, ov_h));
            overlay_rect = Some(ov);
            let vp = NSRect::new(
                NSPoint::new(ov_x, ov_y + header_h),
                NSSize::new(LIST_WIDTH, body_h),
            );
            list_viewport = Some(vp);

            // Close button in list header.
            hits.push(HitRegion {
                id: "dock-close".into(),
                rect: NSRect::new(
                    NSPoint::new(ov_x + LIST_WIDTH - 32.0, ov_y + 6.0),
                    NSSize::new(24.0, 24.0),
                ),
                action: HitAction::Dock(DockAction::CloseOverlay),
            });

            // Row hit targets (clipped to list viewport).
            for (idx, agent) in model.agents.iter().enumerate() {
                let row_y = vp.origin.y + 4.0 + (idx as f64) * LIST_ROW_H - scroll_y;
                if row_y + LIST_ROW_H < vp.origin.y || row_y > vp.origin.y + vp.size.height {
                    continue;
                }
                let row_rect = NSRect::new(
                    NSPoint::new(ov_x + 8.0, row_y),
                    NSSize::new(LIST_WIDTH - 16.0, LIST_ROW_H - 4.0),
                );
                hits.push(HitRegion {
                    id: format!("dock-row-{}", agent.id),
                    rect: row_rect,
                    action: HitAction::Dock(DockAction::OpenAgentCard(agent.id.clone())),
                });

                // Inline Copy and Dismiss buttons for held deliveries in the list.
                if let Some(WaitCard::Delivery(d)) = &agent.wait {
                    let mut right_edge = ov_x + LIST_WIDTH - 16.0;
                    if d.can_dismiss {
                        let dismiss_w = 64.0;
                        right_edge -= dismiss_w;
                        hits.push(HitRegion {
                            id: format!("dock-row-dismiss-{}", agent.id),
                            rect: NSRect::new(
                                NSPoint::new(right_edge, row_y + 16.0),
                                NSSize::new(dismiss_w, 24.0),
                            ),
                            action: HitAction::Dock(DockAction::DismissDelivery(agent.id.clone())),
                        });
                        right_edge -= 6.0;
                    }
                    if let Some(cmd) = &d.copy_command {
                        let copy_w = 54.0;
                        right_edge -= copy_w;
                        hits.push(HitRegion {
                            id: format!("dock-row-copy-{}", agent.id),
                            rect: NSRect::new(
                                NSPoint::new(right_edge, row_y + 16.0),
                                NSSize::new(copy_w, 24.0),
                            ),
                            action: HitAction::Dock(DockAction::CopyCommand(cmd.clone())),
                        });
                    }
                }
            }
            total_h = ov_y + ov_h + SHADOW_PAD;
        }
        DockSurface::Card(target) => {
            let source_center_x = match target {
                CardTarget::Agent(id) => model
                    .card_anchor_avatar_index(id)
                    .and_then(|idx| avatar_rects.get(idx))
                    .map(|(_, r)| r.origin.x + r.size.width * 0.5)
                    .or_else(|| overflow_rect.map(|r| r.origin.x + r.size.width * 0.5))
                    .unwrap_or(pill_x + pill_w * 0.5),
                CardTarget::PauseAll => pause_rect
                    .map(|r| r.origin.x + r.size.width * 0.5)
                    .unwrap_or(pill_x + pill_w - 25.0),
            };
            let ov_x = f64::from(clamped_card_x(
                source_center_x as f32,
                CARD_WIDTH as f32,
                SHADOW_PAD as f32,
                content_w as f32,
                0.0,
            ));
            let ov_y = pill_y + pill_h + POINTER_H + 2.0;
            let tip_rel = f64::from(pointer_offset_x(
                source_center_x as f32,
                ov_x as f32,
                CARD_WIDTH as f32,
                CARD_RADIUS as f32,
            ));
            pointer_tip_x = Some(ov_x + tip_rel);

            let ov_h = match target {
                CardTarget::Agent(_) => layout_agent_card(
                    model.active_card_agent(),
                    ov_x,
                    ov_y,
                    &mut hits,
                    &mut text_field_rect,
                ),
                CardTarget::PauseAll => layout_pause_card(model, ov_x, ov_y, &mut hits),
            };
            overlay_rect = Some(NSRect::new(
                NSPoint::new(ov_x, ov_y),
                NSSize::new(CARD_WIDTH, ov_h),
            ));
            hits.push(HitRegion {
                id: "dock-close".into(),
                rect: NSRect::new(
                    NSPoint::new(ov_x + CARD_WIDTH - 32.0, ov_y + 10.0),
                    NSSize::new(22.0, 22.0),
                ),
                action: HitAction::Dock(DockAction::CloseOverlay),
            });
            total_h = ov_y + ov_h + SHADOW_PAD;
        }
    }

    DockLayout {
        panel_size: NSSize::new(content_w + SHADOW_PAD * 2.0, total_h),
        pill_rect,
        mark_rect,
        avatar_rects,
        overflow_rect,
        test_badge_rect,
        pause_rect,
        overlay_rect,
        pointer_tip_x,
        text_field_rect,
        hits,
        list_viewport,
        list_content_h,
    }
}

fn layout_agent_card(
    agent: Option<&DockAgent>,
    ov_x: f64,
    ov_y: f64,
    hits: &mut Vec<HitRegion>,
    text_field_rect: &mut Option<(MessageId, NSRect)>,
) -> f64 {
    let Some(agent) = agent else { return 96.0 };
    let mut y = ov_y + 56.0; // header (avatar, name, role, tool)
    match &agent.wait {
        Some(WaitCard::Question(q)) => {
            y += 46.0; // prompt text
            if !q.options.is_empty() && !q.multi_select {
                let mut bx = ov_x + 14.0;
                for (index, option) in q.options.iter().take(4).enumerate() {
                    let bw = ((option.len() as f64) * 7.2 + 22.0).clamp(64.0, CARD_WIDTH - 28.0);
                    if bx + bw > ov_x + CARD_WIDTH - 14.0 {
                        bx = ov_x + 14.0;
                        y += 32.0;
                    }
                    hits.push(HitRegion {
                        id: format!("dock-option-{index}"),
                        rect: NSRect::new(NSPoint::new(bx, y), NSSize::new(bw, 26.0)),
                        action: HitAction::Dock(DockAction::AnswerChoice {
                            question_id: q.question_id.clone(),
                            value: option.clone(),
                        }),
                    });
                    bx += bw + 8.0;
                }
                y += 34.0;
            }
            if q.allow_free_text && !q.sending {
                let field_w = CARD_WIDTH - 14.0 - 14.0 - 68.0 - 8.0;
                let field_rect =
                    NSRect::new(NSPoint::new(ov_x + 14.0, y), NSSize::new(field_w, 26.0));
                *text_field_rect = Some((q.question_id.clone(), field_rect));
                hits.push(HitRegion {
                    id: "dock-answer-input".into(),
                    rect: field_rect,
                    action: HitAction::FocusTextField,
                });
                hits.push(HitRegion {
                    id: "dock-answer-send".into(),
                    rect: NSRect::new(
                        NSPoint::new(ov_x + 14.0 + field_w + 8.0, y),
                        NSSize::new(68.0, 26.0),
                    ),
                    action: HitAction::SubmitTextField(q.question_id.clone()),
                });
                y += 34.0;
            }
            if q.error.is_some() {
                y += 20.0;
            }
        }
        Some(WaitCard::Prompt(_)) => {
            y += 44.0; // summary + detail
        }
        Some(WaitCard::Delivery(d)) => {
            y += 42.0; // reason + hint
            if let Some(cmd) = &d.copy_command {
                let mut right_edge = ov_x + CARD_WIDTH - 14.0;
                if d.can_dismiss {
                    let dismiss_w = 66.0;
                    right_edge -= dismiss_w;
                    hits.push(HitRegion {
                        id: "dock-dismiss-delivery".into(),
                        rect: NSRect::new(
                            NSPoint::new(right_edge, y),
                            NSSize::new(dismiss_w, 26.0),
                        ),
                        action: HitAction::Dock(DockAction::DismissDelivery(agent.id.clone())),
                    });
                    right_edge -= 6.0;
                }
                let copy_w = 54.0;
                right_edge -= copy_w;
                hits.push(HitRegion {
                    id: "dock-copy-fix".into(),
                    rect: NSRect::new(NSPoint::new(right_edge, y), NSSize::new(copy_w, 26.0)),
                    action: HitAction::Dock(DockAction::CopyCommand(cmd.clone())),
                });
                y += 34.0;
            } else if d.can_dismiss {
                hits.push(HitRegion {
                    id: "dock-dismiss-delivery".into(),
                    rect: NSRect::new(
                        NSPoint::new(ov_x + CARD_WIDTH - 14.0 - 66.0, y),
                        NSSize::new(66.0, 26.0),
                    ),
                    action: HitAction::Dock(DockAction::DismissDelivery(agent.id.clone())),
                });
                y += 34.0;
            }
        }
        None => {
            y += 30.0;
        }
    }
    // Footer Open session button.
    hits.push(HitRegion {
        id: "dock-open-session".into(),
        rect: NSRect::new(NSPoint::new(ov_x + 14.0, y), NSSize::new(116.0, 26.0)),
        action: HitAction::Dock(DockAction::OpenSession(agent.id.clone())),
    });
    y += 40.0;
    (y - ov_y).max(116.0)
}

fn layout_pause_card(
    model: &DockViewModel,
    ov_x: f64,
    ov_y: f64,
    hits: &mut Vec<HitRegion>,
) -> f64 {
    let projects_h = (model.pause_all.projects.len().max(1) as f64) * 24.0;
    let footer_y = ov_y + 42.0 + 34.0 + projects_h + 12.0;
    if model.pause_all.any_unpaused {
        hits.push(HitRegion {
            id: "dock-confirm-pause-all".into(),
            rect: NSRect::new(
                NSPoint::new(ov_x + 14.0, footer_y),
                NSSize::new(128.0, 28.0),
            ),
            action: HitAction::Dock(DockAction::ConfirmPauseAll),
        });
    }
    hits.push(HitRegion {
        id: "dock-cancel-pause-all".into(),
        rect: NSRect::new(
            NSPoint::new(ov_x + 150.0, footer_y),
            NSSize::new(76.0, 28.0),
        ),
        action: HitAction::Dock(DockAction::CloseOverlay),
    });
    (footer_y + 42.0 - ov_y).max(148.0)
}

fn draw_dock(
    model: &DockViewModel,
    layout: &DockLayout,
    scroll_y: f64,
    focused_hit: Option<usize>,
    images: &ImageCache,
) {
    let theme = model.theme;
    let resting = matches!(model.surface, DockSurface::Resting);

    // 1. Pill surface.
    let pill_r = layout.pill_rect.size.height * 0.5;
    let pill_path =
        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(layout.pill_rect, pill_r, pill_r);
    ns_color(theme.pill_bg).setFill();
    pill_path.fill();
    ns_color(theme.border).setStroke();
    pill_path.setLineWidth(1.0);
    pill_path.stroke();

    // AgentDocker mark in expanded pill (and empty resting pill) brings the window back.
    if layout.mark_rect.is_some()
        && let Some(mark) = images.mark.as_ref()
    {
        let mark_rect = NSRect::new(
            NSPoint::new(
                layout.pill_rect.origin.x + 12.0,
                layout.pill_rect.origin.y + (layout.pill_rect.size.height - 18.0) * 0.5,
            ),
            NSSize::new(18.0, 18.0),
        );
        mark.drawInRect(mark_rect);
    }

    // 2. Pill avatars.
    for (agent, (_, rect)) in model.pill_avatars().iter().zip(layout.avatar_rects.iter()) {
        draw_avatar(agent, *rect, !resting, theme, images);
    }

    // 3. Overflow +N chip.
    if let Some(ov_rect) = layout.overflow_rect {
        let chip_path =
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(ov_rect, 11.0, 11.0);
        ns_color(if model.overflow_needs_you {
            Rgba::new(theme.amber.r, theme.amber.g, theme.amber.b, 48)
        } else {
            theme.raised_bg
        })
        .setFill();
        chip_path.fill();
        ns_color(if model.overflow_needs_you {
            theme.amber
        } else {
            theme.border
        })
        .setStroke();
        chip_path.setLineWidth(1.0);
        chip_path.stroke();
        draw_text(
            &format!("+{}", model.overflow_count),
            NSRect::new(
                NSPoint::new(ov_rect.origin.x + 4.0, ov_rect.origin.y + 4.0),
                NSSize::new(ov_rect.size.width - 8.0, 18.0),
            ),
            11.0,
            true,
            if model.overflow_needs_you {
                theme.amber
            } else {
                theme.text
            },
        );
    }

    // 3b. Resting test-data chip (fixture runs only, never in normal sessions).
    if let Some(test_rect) = layout.test_badge_rect {
        let chip_path =
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(test_rect, 10.0, 10.0);
        ns_color(Rgba::new(theme.amber.r, theme.amber.g, theme.amber.b, 42)).setFill();
        chip_path.fill();
        ns_color(theme.amber).setStroke();
        chip_path.setLineWidth(1.0);
        chip_path.stroke();
        draw_text(
            "TEST",
            NSRect::new(
                NSPoint::new(test_rect.origin.x + 6.0, test_rect.origin.y + 3.0),
                NSSize::new(test_rect.size.width - 12.0, 15.0),
            ),
            10.0,
            true,
            theme.amber,
        );
    }

    // 4. Header phrase & pause button when open.
    if !resting {
        let text_x = layout
            .overflow_rect
            .or_else(|| layout.avatar_rects.last().map(|(_, r)| *r))
            .map_or(layout.pill_rect.origin.x + 40.0, |r| {
                r.origin.x + r.size.width + 10.0
            });
        let pause_x = layout.pause_rect.map_or(
            layout.pill_rect.origin.x + layout.pill_rect.size.width - 12.0,
            |r| r.origin.x - 8.0,
        );
        let header_color = if model.needs_you_count > 0 {
            theme.amber
        } else {
            theme.text
        };
        draw_text(
            &model.header_word,
            NSRect::new(
                NSPoint::new(text_x, layout.pill_rect.origin.y + 14.0),
                NSSize::new((pause_x - text_x).max(20.0), 18.0),
            ),
            12.5,
            model.needs_you_count > 0 || model.all_paused,
            header_color,
        );
        if let Some(pr) = layout.pause_rect {
            let p_path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(pr, 7.0, 7.0);
            ns_color(if model.all_paused {
                Rgba::new(theme.amber.r, theme.amber.g, theme.amber.b, 48)
            } else {
                theme.raised_bg
            })
            .setFill();
            p_path.fill();
            ns_color(if model.all_paused {
                theme.amber
            } else {
                theme.text
            })
            .setFill();
            let bar_y = pr.origin.y + 7.0;
            NSBezierPath::fillRect(NSRect::new(
                NSPoint::new(pr.origin.x + 9.0, bar_y),
                NSSize::new(3.0, 12.0),
            ));
            NSBezierPath::fillRect(NSRect::new(
                NSPoint::new(pr.origin.x + 14.0, bar_y),
                NSSize::new(3.0, 12.0),
            ));
        }
    }

    // 5. Expanded List or Pointer Card.
    match &model.surface {
        DockSurface::Resting | DockSurface::Open => {}
        DockSurface::List => {
            if let Some(ov) = layout.overlay_rect {
                let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                    ov,
                    CARD_RADIUS,
                    CARD_RADIUS,
                );
                ns_color(theme.card_bg).setFill();
                path.fill();
                ns_color(theme.border).setStroke();
                path.setLineWidth(1.0);
                path.stroke();
                draw_list(model, ov, layout, scroll_y, images);
            }
        }
        DockSurface::Card(target) => {
            if let Some(ov) = layout.overlay_rect {
                let tip_x = layout
                    .pointer_tip_x
                    .unwrap_or(ov.origin.x + ov.size.width * 0.5);
                let path = card_with_pointer_path(ov, CARD_RADIUS, tip_x);
                ns_color(theme.card_bg).setFill();
                path.fill();
                ns_color(theme.border).setStroke();
                path.setLineWidth(1.0);
                path.stroke();
                draw_close_x(ov, theme);
                match target {
                    CardTarget::Agent(_) => {
                        if let Some(agent) = model.active_card_agent() {
                            draw_agent_card(agent, ov, layout, theme, images);
                        }
                    }
                    CardTarget::PauseAll => draw_pause_card(model, ov, layout, theme),
                }
            }
        }
    }

    // 6. Visible keyboard focus ring when focused via Window → Focus dock or Command+K.
    if let Some(idx) = focused_hit
        && let Some(hit) = layout.hits.get(idx)
    {
        let ring_rect = NSRect::new(
            NSPoint::new(hit.rect.origin.x - 2.0, hit.rect.origin.y - 2.0),
            NSSize::new(hit.rect.size.width + 4.0, hit.rect.size.height + 4.0),
        );
        let radius = (ring_rect.size.height * 0.5).min(10.0);
        let ring =
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(ring_rect, radius, radius);
        ns_color(theme.accent).setStroke();
        ring.setLineWidth(2.0);
        ring.stroke();
    }
}

/// Unified closed path for a card with an integrated top-edge pointer aimed at
/// `tip_x`, so the fill, hairline border and WindowServer shadow all follow it.
fn card_with_pointer_path(rect: NSRect, radius: f64, tip_x: f64) -> Retained<NSBezierPath> {
    let x0 = rect.origin.x;
    let y0 = rect.origin.y;
    let x1 = x0 + rect.size.width;
    let y1 = y0 + rect.size.height;
    let r = radius
        .min(rect.size.width * 0.5)
        .min(rect.size.height * 0.5);
    let tx = tip_x.clamp(x0 + r + POINTER_HALF_W + 2.0, x1 - r - POINTER_HALF_W - 2.0);

    let path = NSBezierPath::bezierPath();
    path.moveToPoint(NSPoint::new(x0 + r, y0));
    // Top edge up to pointer base, pointer triangle, and remaining top edge.
    path.lineToPoint(NSPoint::new(tx - POINTER_HALF_W, y0));
    path.lineToPoint(NSPoint::new(tx, y0 - POINTER_H));
    path.lineToPoint(NSPoint::new(tx + POINTER_HALF_W, y0));
    path.lineToPoint(NSPoint::new(x1 - r, y0));
    // Top-right corner
    path.curveToPoint_controlPoint1_controlPoint2(
        NSPoint::new(x1, y0 + r),
        NSPoint::new(x1 - r * 0.45, y0),
        NSPoint::new(x1, y0 + r * 0.45),
    );
    // Right edge & bottom-right corner
    path.lineToPoint(NSPoint::new(x1, y1 - r));
    path.curveToPoint_controlPoint1_controlPoint2(
        NSPoint::new(x1 - r, y1),
        NSPoint::new(x1, y1 - r * 0.45),
        NSPoint::new(x1 - r * 0.45, y1),
    );
    // Bottom edge & bottom-left corner
    path.lineToPoint(NSPoint::new(x0 + r, y1));
    path.curveToPoint_controlPoint1_controlPoint2(
        NSPoint::new(x0, y1 - r),
        NSPoint::new(x0 + r * 0.45, y1),
        NSPoint::new(x0, y1 - r * 0.45),
    );
    // Left edge & top-left corner
    path.lineToPoint(NSPoint::new(x0, y0 + r));
    path.curveToPoint_controlPoint1_controlPoint2(
        NSPoint::new(x0 + r, y0),
        NSPoint::new(x0, y0 + r * 0.45),
        NSPoint::new(x0 + r * 0.45, y0),
    );
    path.closePath();
    path
}

fn draw_avatar(
    agent: &DockAgent,
    rect: NSRect,
    show_badges_and_corner: bool,
    theme: DockTheme,
    images: &ImageCache,
) {
    let disc = NSBezierPath::bezierPathWithOvalInRect(rect);
    ns_color(theme.card_bg).setFill();
    disc.fill();
    ns_color(theme.ring_rgba(agent.ring_color)).setStroke();
    disc.setLineWidth(if agent.standing.needs_you() { 2.0 } else { 1.5 });
    disc.stroke();

    // Primary logo mark (never a monogram).
    let pad = rect.size.width * 0.22;
    let logo_rect = NSRect::new(
        NSPoint::new(rect.origin.x + pad, rect.origin.y + pad),
        NSSize::new(rect.size.width - pad * 2.0, rect.size.height - pad * 2.0),
    );
    if let Some(logo) = agent.primary_logo
        && let Some(img) = images.logos.get(&(logo, theme.dark))
    {
        img.drawInRect(logo_rect);
    }

    if !show_badges_and_corner {
        return;
    }

    // Tool corner mark when tool is not the model maker's own.
    if let Some(corner_logo) = agent.corner_logo
        && let Some(img) = images.logos.get(&(corner_logo, theme.dark))
    {
        let corner_d = 12.0;
        let corner_rect = NSRect::new(
            NSPoint::new(
                rect.origin.x - 2.0,
                rect.origin.y + rect.size.height - corner_d + 2.0,
            ),
            NSSize::new(corner_d, corner_d),
        );
        let bg = NSBezierPath::bezierPathWithOvalInRect(corner_rect);
        ns_color(theme.pill_bg).setFill();
        bg.fill();
        ns_color(theme.border).setStroke();
        bg.setLineWidth(1.0);
        bg.stroke();
        img.drawInRect(NSRect::new(
            NSPoint::new(corner_rect.origin.x + 2.0, corner_rect.origin.y + 2.0),
            NSSize::new(corner_d - 4.0, corner_d - 4.0),
        ));
    }

    // Standing badge shape at bottom-right.
    let badge_d = 12.0;
    let badge_rect = NSRect::new(
        NSPoint::new(
            rect.origin.x + rect.size.width - badge_d + 2.0,
            rect.origin.y + rect.size.height - badge_d + 2.0,
        ),
        NSSize::new(badge_d, badge_d),
    );
    draw_badge(agent.badge, badge_rect, theme);
}

fn draw_badge(shape: BadgeShape, rect: NSRect, theme: DockTheme) {
    let bg = NSBezierPath::bezierPathWithOvalInRect(rect);
    let fill = match shape {
        BadgeShape::DiamondAmber => theme.amber,
        BadgeShape::Cross => theme.red,
        _ => theme.pill_bg,
    };
    ns_color(fill).setFill();
    bg.fill();
    ns_color(theme.border).setStroke();
    bg.setLineWidth(0.75);
    bg.stroke();

    let cx = rect.origin.x + rect.size.width * 0.5;
    let cy = rect.origin.y + rect.size.height * 0.5;
    let path = NSBezierPath::bezierPath();

    match shape {
        BadgeShape::DiamondAmber => {
            ns_color(Rgba::new(0x11, 0x11, 0x11, 0xff)).setFill();
            path.moveToPoint(NSPoint::new(cx, cy - 3.2));
            path.lineToPoint(NSPoint::new(cx + 3.2, cy));
            path.lineToPoint(NSPoint::new(cx, cy + 3.2));
            path.lineToPoint(NSPoint::new(cx - 3.2, cy));
            path.closePath();
            path.fill();
        }
        BadgeShape::Cross => {
            ns_color(Rgba::new(0xff, 0xff, 0xff, 0xff)).setStroke();
            path.setLineWidth(1.5);
            path.moveToPoint(NSPoint::new(cx - 2.6, cy - 2.6));
            path.lineToPoint(NSPoint::new(cx + 2.6, cy + 2.6));
            path.moveToPoint(NSPoint::new(cx + 2.6, cy - 2.6));
            path.lineToPoint(NSPoint::new(cx - 2.6, cy + 2.6));
            path.stroke();
        }
        BadgeShape::Triangle => {
            ns_color(theme.green).setFill();
            path.moveToPoint(NSPoint::new(cx - 2.2, cy - 3.0));
            path.lineToPoint(NSPoint::new(cx + 3.2, cy));
            path.lineToPoint(NSPoint::new(cx - 2.2, cy + 3.0));
            path.closePath();
            path.fill();
        }
        BadgeShape::Square => {
            ns_color(theme.muted).setFill();
            NSBezierPath::fillRect(NSRect::new(
                NSPoint::new(cx - 2.5, cy - 2.5),
                NSSize::new(5.0, 5.0),
            ));
        }
        BadgeShape::ThreeDots => {
            ns_color(theme.muted).setFill();
            for dx in [-3.0, 0.0, 3.0] {
                NSBezierPath::bezierPathWithOvalInRect(NSRect::new(
                    NSPoint::new(cx + dx - 1.0, cy - 1.0),
                    NSSize::new(2.0, 2.0),
                ))
                .fill();
            }
        }
        BadgeShape::Tick => {
            ns_color(theme.accent).setStroke();
            path.setLineWidth(1.5);
            path.moveToPoint(NSPoint::new(cx - 3.0, cy));
            path.lineToPoint(NSPoint::new(cx - 0.8, cy + 2.4));
            path.lineToPoint(NSPoint::new(cx + 3.2, cy - 2.4));
            path.stroke();
        }
        BadgeShape::FilledDot => {
            ns_color(theme.green).setFill();
            NSBezierPath::bezierPathWithOvalInRect(NSRect::new(
                NSPoint::new(cx - 2.8, cy - 2.8),
                NSSize::new(5.6, 5.6),
            ))
            .fill();
        }
        BadgeShape::Ring => {
            ns_color(theme.muted).setStroke();
            let ring = NSBezierPath::bezierPathWithOvalInRect(NSRect::new(
                NSPoint::new(cx - 2.8, cy - 2.8),
                NSSize::new(5.6, 5.6),
            ));
            ring.setLineWidth(1.4);
            ring.stroke();
        }
        BadgeShape::PauseBars => {
            ns_color(theme.amber).setFill();
            NSBezierPath::fillRect(NSRect::new(
                NSPoint::new(cx - 2.4, cy - 2.8),
                NSSize::new(1.8, 5.6),
            ));
            NSBezierPath::fillRect(NSRect::new(
                NSPoint::new(cx + 0.6, cy - 2.8),
                NSSize::new(1.8, 5.6),
            ));
        }
    }
}

fn draw_list(
    model: &DockViewModel,
    ov: NSRect,
    layout: &DockLayout,
    scroll_y: f64,
    images: &ImageCache,
) {
    let theme = model.theme;
    draw_text(
        &format!("Sessions · {}", model.header_word),
        NSRect::new(
            NSPoint::new(ov.origin.x + 14.0, ov.origin.y + 10.0),
            NSSize::new(ov.size.width - 54.0, 18.0),
        ),
        12.5,
        true,
        theme.text,
    );
    draw_close_x(ov, theme);

    let Some(vp) = layout.list_viewport else {
        return;
    };
    ns_color(theme.border).setFill();
    NSBezierPath::fillRect(NSRect::new(
        NSPoint::new(ov.origin.x, vp.origin.y),
        NSSize::new(ov.size.width, 1.0),
    ));

    if model.agents.is_empty() {
        draw_text(
            "No active sessions.",
            NSRect::new(
                NSPoint::new(ov.origin.x + 14.0, vp.origin.y + 18.0),
                NSSize::new(ov.size.width - 28.0, 20.0),
            ),
            12.5,
            false,
            theme.muted,
        );
        return;
    }

    for (idx, agent) in model.agents.iter().enumerate() {
        let row_y = vp.origin.y + 4.0 + (idx as f64) * LIST_ROW_H - scroll_y;
        if row_y + LIST_ROW_H < vp.origin.y || row_y > vp.origin.y + vp.size.height {
            continue;
        }
        let avatar_rect = NSRect::new(
            NSPoint::new(ov.origin.x + 14.0, row_y + 14.0),
            NSSize::new(30.0, 30.0),
        );
        draw_avatar(agent, avatar_rect, true, theme, images);

        let text_x = ov.origin.x + 54.0;
        let copy_hit = layout
            .hits
            .iter()
            .find(|h| h.id == format!("dock-row-copy-{}", agent.id));
        let dismiss_hit = layout
            .hits
            .iter()
            .find(|h| h.id == format!("dock-row-dismiss-{}", agent.id));
        let buttons_left = copy_hit
            .map(|h| h.rect.origin.x)
            .or_else(|| dismiss_hit.map(|h| h.rect.origin.x))
            .unwrap_or(ov.origin.x + ov.size.width - 14.0);
        let max_w = (buttons_left - text_x - 8.0).max(80.0);

        let role_suffix = if agent.role_names.is_empty() {
            String::new()
        } else {
            format!(" · {}", agent.role_names.join(", "))
        };
        draw_text(
            &format!("{}{role_suffix}", agent.disambiguated_name),
            NSRect::new(NSPoint::new(text_x, row_y + 10.0), NSSize::new(max_w, 18.0)),
            12.5,
            agent.standing.calls_for_attention(),
            theme.text,
        );

        let mut detail = format!("{} · {}", agent.tool_label, agent.reading);
        if let Some(ended) = &agent.ended_at_label {
            detail = format!("{} · {ended} · {}", agent.tool_label, agent.reading);
        }
        if let Some(limit) = &agent.limit_reading {
            detail.push_str(&format!(" · {limit}"));
        }
        draw_text(
            &detail,
            NSRect::new(NSPoint::new(text_x, row_y + 30.0), NSSize::new(max_w, 18.0)),
            11.5,
            false,
            if agent.standing.needs_you() {
                theme.amber
            } else {
                theme.muted
            },
        );

        if let Some(hit) = copy_hit {
            draw_button("Copy", hit.rect, false, theme);
        }
        if let Some(hit) = dismiss_hit {
            draw_button("Dismiss", hit.rect, false, theme);
        }

        if idx + 1 < model.agents.len() {
            ns_color(Rgba::new(
                theme.border.r,
                theme.border.g,
                theme.border.b,
                120,
            ))
            .setFill();
            NSBezierPath::fillRect(NSRect::new(
                NSPoint::new(ov.origin.x + 14.0, row_y + LIST_ROW_H - 1.0),
                NSSize::new(ov.size.width - 28.0, 1.0),
            ));
        }
    }
}

fn draw_agent_card(
    agent: &DockAgent,
    ov: NSRect,
    layout: &DockLayout,
    theme: DockTheme,
    images: &ImageCache,
) {
    let avatar_rect = NSRect::new(
        NSPoint::new(ov.origin.x + 14.0, ov.origin.y + 14.0),
        NSSize::new(30.0, 30.0),
    );
    draw_avatar(agent, avatar_rect, true, theme, images);

    let title_x = ov.origin.x + 54.0;
    let role_suffix = if agent.role_names.is_empty() {
        String::new()
    } else {
        format!(" · {}", agent.role_names.join(", "))
    };
    draw_text(
        &format!("{}{role_suffix}", agent.disambiguated_name),
        NSRect::new(
            NSPoint::new(title_x, ov.origin.y + 12.0),
            NSSize::new(ov.size.width - 92.0, 18.0),
        ),
        13.0,
        true,
        theme.text,
    );
    let mut sub = match &agent.ended_at_label {
        Some(ended) => format!("{} · {ended} · {}", agent.tool_label, agent.reading),
        None => format!("{} · {}", agent.tool_label, agent.reading),
    };
    if let Some(limit) = &agent.limit_reading {
        sub.push_str(&format!(" · {limit}"));
    }
    draw_text(
        &sub,
        NSRect::new(
            NSPoint::new(title_x, ov.origin.y + 30.0),
            NSSize::new(ov.size.width - 68.0, 16.0),
        ),
        11.5,
        false,
        if agent.standing.needs_you() {
            theme.amber
        } else {
            theme.muted
        },
    );

    let body_y = ov.origin.y + 56.0;
    match &agent.wait {
        Some(WaitCard::Question(q)) => {
            draw_text(
                &q.prompt,
                NSRect::new(
                    NSPoint::new(ov.origin.x + 14.0, body_y),
                    NSSize::new(ov.size.width - 28.0, 40.0),
                ),
                12.5,
                false,
                theme.text,
            );
            for (index, option) in q.options.iter().take(4).enumerate() {
                if let Some(hit) = layout
                    .hits
                    .iter()
                    .find(|h| h.id == format!("dock-option-{index}"))
                {
                    draw_button(option, hit.rect, index == 0, theme);
                }
            }
            if let Some(hit) = layout.hits.iter().find(|h| h.id == "dock-answer-send") {
                draw_button("Send", hit.rect, true, theme);
            }
            if let Some(err) = &q.error {
                draw_text(
                    err,
                    NSRect::new(
                        NSPoint::new(ov.origin.x + 14.0, ov.origin.y + ov.size.height - 58.0),
                        NSSize::new(ov.size.width - 28.0, 18.0),
                    ),
                    11.0,
                    false,
                    theme.red,
                );
            }
        }
        Some(WaitCard::Prompt(p)) => {
            let line = match &p.detail {
                Some(detail) => format!("{}: {detail}", p.summary),
                None => p.summary.clone(),
            };
            draw_text(
                &line,
                NSRect::new(
                    NSPoint::new(ov.origin.x + 14.0, body_y),
                    NSSize::new(ov.size.width - 28.0, 38.0),
                ),
                12.5,
                false,
                theme.text,
            );
        }
        Some(WaitCard::Delivery(d)) => {
            draw_text(
                &format!("{} — {}", d.reason, d.hint),
                NSRect::new(
                    NSPoint::new(ov.origin.x + 14.0, body_y),
                    NSSize::new(ov.size.width - 28.0, 36.0),
                ),
                12.0,
                false,
                theme.text,
            );
            if let Some(cmd) = &d.copy_command {
                let copy_left = layout
                    .hits
                    .iter()
                    .find(|h| h.id == "dock-copy-fix")
                    .map_or(ov.origin.x + ov.size.width - 72.0, |h| h.rect.origin.x);
                let cmd_rect = NSRect::new(
                    NSPoint::new(ov.origin.x + 14.0, body_y + 42.0),
                    NSSize::new((copy_left - (ov.origin.x + 14.0) - 8.0).max(80.0), 26.0),
                );
                let well =
                    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(cmd_rect, 6.0, 6.0);
                ns_color(theme.raised_bg).setFill();
                well.fill();
                draw_mono_text(
                    cmd,
                    NSRect::new(
                        NSPoint::new(cmd_rect.origin.x + 8.0, cmd_rect.origin.y + 5.0),
                        NSSize::new(cmd_rect.size.width - 14.0, 18.0),
                    ),
                    11.0,
                    theme.text,
                );
                if let Some(hit) = layout.hits.iter().find(|h| h.id == "dock-copy-fix") {
                    draw_button("Copy", hit.rect, true, theme);
                }
            }
            if let Some(hit) = layout.hits.iter().find(|h| h.id == "dock-dismiss-delivery") {
                draw_button("Dismiss", hit.rect, false, theme);
            }
        }
        None => {
            let line = match &agent.effective_model {
                Some(model) => format!("Model: {model}"),
                None => agent.reading.clone(),
            };
            draw_text(
                &line,
                NSRect::new(
                    NSPoint::new(ov.origin.x + 14.0, body_y),
                    NSSize::new(ov.size.width - 28.0, 24.0),
                ),
                12.0,
                false,
                theme.muted,
            );
        }
    }

    if let Some(hit) = layout.hits.iter().find(|h| h.id == "dock-open-session") {
        draw_button(
            "Open session",
            hit.rect,
            matches!(agent.wait, Some(WaitCard::Prompt(_))),
            theme,
        );
    }
}

fn draw_pause_card(model: &DockViewModel, ov: NSRect, layout: &DockLayout, theme: DockTheme) {
    draw_text(
        "Pause everything",
        NSRect::new(
            NSPoint::new(ov.origin.x + 14.0, ov.origin.y + 12.0),
            NSSize::new(ov.size.width - 54.0, 20.0),
        ),
        13.5,
        true,
        theme.text,
    );
    draw_text(
        &format!("Agents will read: \"{}\"", model.pause_all.reason),
        NSRect::new(
            NSPoint::new(ov.origin.x + 14.0, ov.origin.y + 38.0),
            NSSize::new(ov.size.width - 28.0, 32.0),
        ),
        11.5,
        false,
        theme.muted,
    );
    let mut y = ov.origin.y + 76.0;
    if model.pause_all.projects.is_empty() {
        draw_text(
            "No projects with live sessions.",
            NSRect::new(
                NSPoint::new(ov.origin.x + 14.0, y),
                NSSize::new(ov.size.width - 28.0, 20.0),
            ),
            12.0,
            false,
            theme.muted,
        );
    } else {
        for item in &model.pause_all.projects {
            let (status, color) = if let Some(err) = &item.error {
                (format!("{} — refused: {err}", item.name), theme.red)
            } else if item.pending {
                (format!("{} — pausing…", item.name), theme.muted)
            } else if item.already_paused {
                (format!("{} — paused", item.name), theme.amber)
            } else {
                (item.name.clone(), theme.text)
            };
            draw_text(
                &status,
                NSRect::new(
                    NSPoint::new(ov.origin.x + 14.0, y),
                    NSSize::new(ov.size.width - 28.0, 20.0),
                ),
                12.0,
                item.error.is_some(),
                color,
            );
            y += 24.0;
        }
    }
    if let Some(hit) = layout
        .hits
        .iter()
        .find(|h| h.id == "dock-confirm-pause-all")
    {
        draw_button("Pause everything", hit.rect, true, theme);
    }
    if let Some(hit) = layout.hits.iter().find(|h| h.id == "dock-cancel-pause-all") {
        draw_button("Cancel", hit.rect, false, theme);
    }
}

fn draw_button(label: &str, rect: NSRect, primary: bool, theme: DockTheme) {
    let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, 6.0, 6.0);
    ns_color(if primary {
        theme.primary_bg
    } else {
        theme.raised_bg
    })
    .setFill();
    path.fill();
    if !primary {
        ns_color(theme.border).setStroke();
        path.setLineWidth(1.0);
        path.stroke();
    }
    draw_text(
        label,
        NSRect::new(
            NSPoint::new(rect.origin.x + 8.0, rect.origin.y + 5.0),
            NSSize::new((rect.size.width - 16.0).max(8.0), rect.size.height - 6.0),
        ),
        12.0,
        primary,
        if primary {
            theme.primary_fg
        } else {
            theme.text
        },
    );
}

fn draw_close_x(ov: NSRect, theme: DockTheme) {
    let cx = ov.origin.x + ov.size.width - 21.0;
    let cy = ov.origin.y + 20.0;
    ns_color(theme.muted).setStroke();
    let path = NSBezierPath::bezierPath();
    path.setLineWidth(1.4);
    path.moveToPoint(NSPoint::new(cx - 4.0, cy - 4.0));
    path.lineToPoint(NSPoint::new(cx + 4.0, cy + 4.0));
    path.moveToPoint(NSPoint::new(cx + 4.0, cy - 4.0));
    path.lineToPoint(NSPoint::new(cx - 4.0, cy + 4.0));
    path.stroke();
}

fn draw_text(text: &str, rect: NSRect, size: f64, bold: bool, color: Rgba) {
    let font = if bold {
        NSFont::boldSystemFontOfSize(size)
    } else {
        NSFont::systemFontOfSize(size)
    };
    draw_with_font(text, rect, &font, color);
}

fn draw_mono_text(text: &str, rect: NSRect, size: f64, color: Rgba) {
    // SAFETY: `NSFontWeightMedium` is a static AppKit font-weight constant.
    let font = NSFont::monospacedSystemFontOfSize_weight(size, unsafe { NSFontWeightMedium });
    draw_with_font(text, rect, &font, color);
}

fn draw_with_font(text: &str, rect: NSRect, font: &NSFont, color: Rgba) {
    let ns_text = NSString::from_str(text);
    let ns_col = ns_color(color);
    // SAFETY: `NSFontAttributeName` and `NSForegroundColorAttributeName` map to
    // `NSFont` and `NSColor` as documented by AppKit; `drawInRect:withAttributes:`
    // runs inside `drawRect:` on the main thread with a live graphics context.
    unsafe {
        let keys: [&NSString; 2] = [NSFontAttributeName, NSForegroundColorAttributeName];
        let vals: [&AnyObject; 2] = [font, &ns_col];
        let attrs = NSDictionary::from_slices(&keys, &vals);
        ns_text.drawInRect_withAttributes(rect, Some(&attrs));
    }
}

fn ns_color(c: Rgba) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(
        f64::from(c.r) / 255.0,
        f64::from(c.g) / 255.0,
        f64::from(c.b) / 255.0,
        f64::from(c.a) / 255.0,
    )
}

fn point_in_rect(p: NSPoint, r: NSRect) -> bool {
    p.x >= r.origin.x
        && p.x <= r.origin.x + r.size.width
        && p.y >= r.origin.y
        && p.y <= r.origin.y + r.size.height
}

/// Fixture-only live macOS `NSAccessibility` verification invoked by
/// `--audit-dock-a11y <output.json>`. Instantiates the real `DockPanel`,
/// `DockCanvasView`, `DockAccessibleElement` children, and `NSTextField` on the
/// main thread (beneath normal windows), exercises press/typing/Escape and
/// records the live AppKit accessibility tree and announcements vs
/// `DockViewModel::accessible_tree()`.
pub(super) fn run_accessibility_audit(output: &std::path::Path) -> anyhow::Result<()> {
    use agentdocker_core::RoleColor;
    use agentdocker_core::standing::{Need, Standing};

    use super::model::{
        AgentInput, DockTestMode, DockUiState, PauseProjectItem, QuestionCard, WaitCard,
    };
    use crate::theme::DockSettings;

    let mtm = MainThreadMarker::new()
        .ok_or_else(|| anyhow::anyhow!("--audit-dock-a11y must run on the main thread"))?;
    let _app = NSApplication::sharedApplication(mtm);

    AUDIT_ANNOUNCEMENTS.with(|slot| *slot.borrow_mut() = Some(Vec::new()));
    let drain_announcements = || -> Vec<String> {
        AUDIT_ANNOUNCEMENTS.with(|slot| {
            slot.borrow_mut()
                .as_mut()
                .map(std::mem::take)
                .unwrap_or_default()
        })
    };

    let inspect_live = |model: &DockViewModel| -> serde_json::Value {
        STATE.with(|slot| {
            let slot = slot.borrow();
            let host = slot.as_ref().expect("host initialized");
            let panel_title = host
                .panel
                .accessibilityTitle()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let toolbar_role = host
                .canvas
                .accessibilityRole()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let toolbar_label = host
                .canvas
                .accessibilityLabel()
                .map(|s| s.to_string())
                .unwrap_or_default();
            // SAFETY: `host.canvas` is a live `DockCanvasView` on the main
            // thread and `accessibilityValue` returns an optional `id`.
            let toolbar_value: Option<String> = unsafe {
                let raw: Option<Retained<AnyObject>> =
                    msg_send![&host.canvas, accessibilityValue];
                raw.and_then(|o| o.downcast::<NSString>().ok())
                    .map(|s| s.to_string())
            };
            let mut live_children = Vec::new();
            if let Some(children) = host.canvas.accessibilityChildren() {
                for i in 0..children.count() {
                    let obj = children.objectAtIndex(i);
                    // SAFETY: Every child in `accessibilityChildren` is a live
                    // `DockAccessibleElement` or `NSTextField` on the main thread
                    // implementing `NSAccessibility` getters.
                    let role: Option<String> = unsafe {
                        let r: Option<Retained<NSString>> = msg_send![&*obj, accessibilityRole];
                        r.map(|s| s.to_string())
                    };
                    // SAFETY: Same live `NSAccessibility` element on main thread.
                    let label: Option<String> = unsafe {
                        let l: Option<Retained<NSString>> = msg_send![&*obj, accessibilityLabel];
                        l.map(|s| s.to_string())
                    };
                    // SAFETY: Same live `NSAccessibility` element on main thread.
                    let value: Option<String> = unsafe {
                        let v: Option<Retained<AnyObject>> = msg_send![&*obj, accessibilityValue];
                        v.and_then(|o| o.downcast::<NSString>().ok())
                            .map(|s| s.to_string())
                    };
                    // SAFETY: Same live `NSAccessibility` element on main thread.
                    let enabled: bool = unsafe { msg_send![&*obj, isAccessibilityEnabled] };
                    // SAFETY: `NSObject` exposes `class` and `description` on every
                    // Objective-C object on the main thread.
                    let class_name: String = unsafe {
                        let cls: &AnyObject = msg_send![&*obj, class];
                        let name: Retained<NSString> = msg_send![cls, description];
                        name.to_string()
                    };
                    live_children.push(serde_json::json!({
                        "role": role,
                        "label": label,
                        "value": value,
                        "enabled": enabled,
                        "class": class_name,
                    }));
                }
            }
            let expected: Vec<serde_json::Value> = model
                .accessible_tree()
                .into_iter()
                .filter(|n| n.role != AccessibleRole::Toolbar)
                .map(|n| {
                    serde_json::json!({
                        "id": n.id,
                        "role": format!("{:?}", n.role),
                        "label": n.label,
                        "value": n.value,
                    })
                })
                .collect();
            let live_labels: Vec<String> = live_children
                .iter()
                .filter_map(|c| c.get("label").and_then(|v| v.as_str()).map(str::to_owned))
                .collect();
            let expected_labels: Vec<String> = expected
                .iter()
                .filter_map(|c| c.get("label").and_then(|v| v.as_str()).map(str::to_owned))
                .collect();
            serde_json::json!({
                "panel_title": panel_title,
                "toolbar": {
                    "role": toolbar_role,
                    "label": toolbar_label,
                    "value": toolbar_value,
                },
                "children_count": live_children.len(),
                "expected_count": expected.len(),
                "labels_match_accessible_tree": live_labels == expected_labels,
                "pointer_omitted": !live_labels.iter().any(|l| l.to_ascii_lowercase().contains("pointer")),
                "children": live_children,
            })
        })
    };

    let press_child_by_label = |target_label: &str| -> bool {
        let child: Option<Retained<AnyObject>> = STATE.with(|slot| {
            let slot = slot.borrow();
            let host = slot.as_ref()?;
            let children = host.canvas.accessibilityChildren()?;
            for i in 0..children.count() {
                let obj = children.objectAtIndex(i);
                // SAFETY: `obj` is a live child in `accessibilityChildren` on
                // the main thread implementing `accessibilityLabel`.
                let label: Option<String> = unsafe {
                    let l: Option<Retained<NSString>> = msg_send![&*obj, accessibilityLabel];
                    l.map(|s| s.to_string())
                };
                if label.as_deref() == Some(target_label) {
                    return Some(obj);
                }
            }
            None
        });
        match child {
            // SAFETY: `obj` is retained for the duration of this call on the
            // main thread and implements `accessibilityPerformPress`.
            Some(obj) => unsafe { msg_send![&*obj, accessibilityPerformPress] },
            None => false,
        }
    };

    let qid = MessageId::from("q-audit-1".to_owned());
    let sample_inputs = || {
        vec![
            AgentInput {
                id: "a1".into(),
                name: "helper".into(),
                project_root: Some("/fixture/alpha".into()),
                project_name: Some("alpha".into()),
                project_paused: false,
                runtime: "opencode".into(),
                tool_label: "OpenCode".into(),
                effective_model: Some("claude-sonnet-4-6".into()),
                role_names: vec!["Implementer".into()],
                role_color: Some(RoleColor::Blue),
                standing: Standing::NeedsYou(Need::Question),
                reading: "needs input".into(),
                limit_reading: None,
                wait: Some(WaitCard::Question(QuestionCard {
                    question_id: qid.clone(),
                    prompt: "Run migration?".into(),
                    options: vec!["Approve".into(), "Decline".into()],
                    allow_free_text: true,
                    multi_select: false,
                    sending: false,
                    error: None,
                })),
                wait_key: Some("q:q-audit-1".into()),
                wait_since_order: 1,
                created_order: 1,
                is_live: true,
                ended_at_label: None,
            },
            AgentInput {
                id: "a2".into(),
                name: "builder".into(),
                project_root: Some("/fixture/alpha".into()),
                project_name: Some("alpha".into()),
                project_paused: false,
                runtime: "codex".into(),
                tool_label: "Codex".into(),
                effective_model: Some("gpt-5.4".into()),
                role_names: vec![],
                role_color: None,
                standing: Standing::Working,
                reading: "working".into(),
                limit_reading: Some("42%".into()),
                wait: None,
                wait_key: None,
                wait_since_order: 2,
                created_order: 2,
                is_live: true,
                ended_at_label: None,
            },
            AgentInput {
                id: "a3".into(),
                name: "scout".into(),
                project_root: Some("/fixture/alpha".into()),
                project_name: Some("alpha".into()),
                project_paused: false,
                runtime: "antigravity".into(),
                tool_label: "Antigravity CLI".into(),
                effective_model: Some("gemini-2.5-pro".into()),
                role_names: vec![],
                role_color: None,
                standing: Standing::Idle,
                reading: "idle".into(),
                limit_reading: None,
                wait: None,
                wait_key: None,
                wait_since_order: 3,
                created_order: 3,
                is_live: true,
                ended_at_label: None,
            },
        ]
    };
    let pause_projects = || {
        vec![PauseProjectItem {
            root: "/fixture/alpha".into(),
            name: "alpha".into(),
            already_paused: false,
            pending: false,
            error: None,
        }]
    };

    let mut ui = DockUiState::default();
    ui.hovered = true;
    ui.test_mode = DockTestMode::Beneath;
    let settings = DockSettings {
        auto_open_questions: false,
        ..DockSettings::default()
    };

    // 1. Open pill (toolbar + mark + 3 avatar spoken names + pause button).
    let open_model = ui.build(sample_inputs(), pause_projects(), &settings, true);
    sync(Some(&open_model));
    let _ = super::take_actions();
    let monitors_at_open = outside_monitors_installed();
    let open_announcements = drain_announcements();
    let open_snapshot = inspect_live(&open_model);

    // 2. List surface + one-shot list announcement + outside-click monitors active.
    ui.open_list();
    let list_model = ui.build(sample_inputs(), pause_projects(), &settings, true);
    sync(Some(&list_model));
    let monitors_at_list = outside_monitors_installed();
    let list_announcements = drain_announcements();
    let list_snapshot = inspect_live(&list_model);

    // 3. Press avatar via real Objective-C `accessibilityPerformPress` -> opens question card.
    ui.close_overlay(&list_model.agents);
    let back_open = ui.build(sample_inputs(), pause_projects(), &settings, true);
    sync(Some(&back_open));
    let monitors_after_close = outside_monitors_installed();
    let _ = drain_announcements();
    let _ = super::take_actions();
    let avatar_label = "helper, needs input, Anthropic in OpenCode, Implementer";
    let avatar_pressed = press_child_by_label(avatar_label);
    let avatar_actions = super::take_actions();
    if let Some(DockAction::OpenAgentCard(id)) = avatar_actions.first() {
        ui.open_agent_card(id.clone(), &back_open.agents);
    }
    let card_model = ui.build(sample_inputs(), pause_projects(), &settings, true);
    sync(Some(&card_model));
    let monitors_at_card = outside_monitors_installed();
    let card_announcements = drain_announcements();
    let card_snapshot = inspect_live(&card_model);

    // 4. Press answer option button ("Approve") via real `accessibilityPerformPress`.
    let _ = super::take_actions();
    let option_pressed = press_child_by_label("Approve");
    let option_actions = super::take_actions();

    // 5. Native `NSTextField` presence, typing, and submit.
    let _ = super::take_actions();
    let text_field_info = STATE.with(|slot| {
        let slot = slot.borrow();
        let host = slot.as_ref().expect("host");
        let field = host.text_field.as_ref().expect("native NSTextField");
        let placeholder = field
            .placeholderString()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let label = field
            .accessibilityLabel()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let role = field
            .accessibilityRole()
            .map(|s| s.to_string())
            .unwrap_or_default();
        field.setStringValue(&NSString::from_str("Run after backup"));
        serde_json::json!({
            "role": role,
            "label": label,
            "placeholder": placeholder,
            "typed_value": field.stringValue().to_string(),
        })
    });
    submit_text_field(qid.clone());
    let text_actions = super::take_actions();

    // 6. Pause everything card ("Pause everything" button + announcement).
    ui.open_pause_all(&card_model.agents);
    let pause_model = ui.build(sample_inputs(), pause_projects(), &settings, true);
    sync(Some(&pause_model));
    let pause_announcements = drain_announcements();
    let pause_snapshot = inspect_live(&pause_model);

    // 7. Outside-click hit geometry & non-focus-stealing dismissal check, then
    //    model-driven close verifying outside-click monitors tear down on every path.
    let outside_hit_check = STATE.with(|slot| {
        let slot = slot.borrow();
        let host = slot.as_ref().expect("host");
        let frame = host.panel.frame();
        let layout = host.layout.as_ref().expect("layout");
        let to_screen = |r: NSRect| {
            NSPoint::new(
                frame.origin.x + r.origin.x + r.size.width * 0.5,
                frame.origin.y + frame.size.height - (r.origin.y + r.size.height * 0.5),
            )
        };
        let inside_pill = to_screen(layout.pill_rect);
        let inside_card = to_screen(layout.overlay_rect.expect("card overlay rect"));
        let outside_pt = NSPoint::new(frame.origin.x - 40.0, frame.origin.y - 40.0);
        (inside_pill, inside_card, outside_pt)
    });
    let inside_pill_hit = point_inside_visible_dock(outside_hit_check.0);
    let inside_card_hit = point_inside_visible_dock(outside_hit_check.1);
    let outside_pt_hit = point_inside_visible_dock(outside_hit_check.2);
    let _ = super::take_actions();
    dismiss_from_outside_click();
    let outside_dismiss_actions = super::take_actions();

    let mut cleared_inputs = sample_inputs();
    cleared_inputs[0].standing = Standing::Working;
    cleared_inputs[0].reading = "working".into();
    cleared_inputs[0].wait = None;
    cleared_inputs[0].wait_key = None;
    ui.hovered = false;
    ui.open_card = None;
    ui.list_open = false;
    let resting_model = ui.build(cleared_inputs, pause_projects(), &settings, true);
    sync(Some(&resting_model));
    let monitors_after_model_close = outside_monitors_installed();

    // 8. Keyboard focus + Escape closes overlay and resigns key window.
    ui.hovered = true;
    ui.open_pause_all(&resting_model.agents);
    let pause_again = ui.build(sample_inputs(), pause_projects(), &settings, true);
    sync(Some(&pause_again));
    focus();
    let _ = super::take_actions();
    handle_escape_key();
    let escape_actions = super::take_actions();
    let escape_state = STATE.with(|slot| {
        let slot = slot.borrow();
        let host = slot.as_ref().expect("host");
        serde_json::json!({
            "can_become_key": host.panel.canBecomeKeyWindow(),
            "is_key_window": host.panel.isKeyWindow(),
            "focused_hit": host.focused_hit,
            "actions": escape_actions.iter().map(|a| format!("{a:?}")).collect::<Vec<_>>(),
        })
    });

    teardown_host();
    let monitors_after_teardown = outside_monitors_installed();
    AUDIT_ANNOUNCEMENTS.with(|slot| *slot.borrow_mut() = None);

    let report = serde_json::json!({
        "monitors": {
            "at_open": monitors_at_open,
            "at_list": monitors_at_list,
            "after_close": monitors_after_close,
            "at_card": monitors_at_card,
            "after_model_close": monitors_after_model_close,
            "after_teardown": monitors_after_teardown,
            "inside_pill_hit": inside_pill_hit,
            "inside_card_hit": inside_card_hit,
            "outside_pt_hit": outside_pt_hit,
            "outside_dismiss_actions": outside_dismiss_actions
                .iter()
                .map(|a| format!("{a:?}"))
                .collect::<Vec<_>>(),
        },
        "open": {
            "snapshot": open_snapshot,
            "announcements": open_announcements,
        },
        "list": {
            "snapshot": list_snapshot,
            "announcements": list_announcements,
        },
        "avatar_press": {
            "target_label": avatar_label,
            "perform_press_returned": avatar_pressed,
            "actions": avatar_actions.iter().map(|a| format!("{a:?}")).collect::<Vec<_>>(),
        },
        "question_card": {
            "snapshot": card_snapshot,
            "announcements": card_announcements,
        },
        "option_press": {
            "target_label": "Approve",
            "perform_press_returned": option_pressed,
            "actions": option_actions.iter().map(|a| format!("{a:?}")).collect::<Vec<_>>(),
        },
        "text_field": {
            "field": text_field_info,
            "actions": text_actions.iter().map(|a| format!("{a:?}")).collect::<Vec<_>>(),
        },
        "pause_card": {
            "snapshot": pause_snapshot,
            "announcements": pause_announcements,
        },
        "escape": escape_state,
    });
    std::fs::write(output, serde_json::to_string_pretty(&report)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::standing::{Need, Standing};

    use super::super::model::{AgentInput, DeliveryCard, DockUiState, WaitCard};
    use crate::theme::DockSettings;

    fn hit_at(layout: &DockLayout, rect: NSRect) -> Option<&HitRegion> {
        let center = NSPoint::new(
            rect.origin.x + rect.size.width * 0.5,
            rect.origin.y + rect.size.height * 0.5,
        );
        layout
            .hits
            .iter()
            .rev()
            .find(|hit| point_in_rect(center, hit.rect))
    }

    #[test]
    fn outside_click_mask_monitors_mouse_down_only_never_key_events() {
        let mask = outside_click_mask();
        assert!(mask.contains(NSEventMask::LeftMouseDown));
        assert!(mask.contains(NSEventMask::RightMouseDown));
        assert!(mask.contains(NSEventMask::OtherMouseDown));
        assert!(!mask.contains(NSEventMask::KeyDown));
        assert!(!mask.contains(NSEventMask::KeyUp));
        assert!(!mask.contains(NSEventMask::FlagsChanged));
    }

    #[test]
    fn tracking_area_listens_to_mouse_moved_always_inside_visible_rect() {
        let opts = tracking_area_options();
        assert!(opts.contains(NSTrackingAreaOptions::MouseEnteredAndExited));
        assert!(opts.contains(NSTrackingAreaOptions::MouseMoved));
        assert!(opts.contains(NSTrackingAreaOptions::ActiveAlways));
        assert!(opts.contains(NSTrackingAreaOptions::InVisibleRect));
        assert!(!opts.contains(NSTrackingAreaOptions::ActiveInKeyWindow));
    }

    #[test]
    fn computed_layout_hover_region_matches_margin_bar_and_gap_rules() {
        let mut ui = DockUiState::default();
        let settings = DockSettings::default();
        let working = AgentInput {
            id: "w1".into(),
            name: "worker".into(),
            project_root: Some("/work/app".into()),
            project_name: Some("app".into()),
            project_paused: false,
            runtime: "codex".into(),
            tool_label: "Codex".into(),
            effective_model: None,
            role_names: vec![],
            role_color: None,
            standing: Standing::Working,
            reading: "working".into(),
            limit_reading: None,
            wait: None,
            wait_key: None,
            wait_since_order: 1,
            created_order: 1,
            is_live: true,
            ended_at_label: None,
        };

        // 1. Resting bar: shadow margin does not open; layout in margin does
        //    not block later open when reaching the visible pill edge; leaving
        //    the pill back into the shadow margin closes hover.
        let resting_model = ui.build(vec![working.clone()], Vec::new(), &settings, true);
        let resting_layout = compute_layout(&resting_model, 420.0, 0.0);
        let resting_region = resting_layout.hover_region();
        let pill = resting_layout.pill_rect;
        let cx = pill.origin.x + pill.size.width * 0.5;
        let mut tracker = DockHoverTracker::new();

        // Enter in bottom shadow margin.
        let margin_y = pill.origin.y + pill.size.height + SHADOW_PAD * 0.5;
        assert_eq!(tracker.update_pointer(cx, margin_y, &resting_region), None);
        // Layout runs while pointer sits in margin.
        let relayout = compute_layout(&resting_model, 420.0, 0.0).hover_region();
        assert_eq!(tracker.update_pointer(cx, margin_y, &relayout), None);
        // Pointer moves slowly onto pill bottom edge -> opens.
        assert_eq!(
            tracker.update_pointer(cx, pill.origin.y + pill.size.height, &relayout),
            Some(true)
        );
        // Pointer steps back into the transparent margin -> closes.
        assert_eq!(
            tracker.update_pointer(cx, pill.origin.y + pill.size.height + 2.0, &relayout),
            Some(false)
        );

        // 2. Open card: pointer resting in the gap between pill and card stays
        //    hovered across re-layout.
        ui.hovered = true;
        ui.open_agent_card("w1".into(), &resting_model.agents);
        let card_model = ui.build(vec![working], Vec::new(), &settings, true);
        let card_layout = compute_layout(&card_model, 420.0, 0.0);
        let card_region = card_layout.hover_region();
        let ov = card_layout.overlay_rect.expect("card overlay");
        let gap_y =
            (card_layout.pill_rect.origin.y + card_layout.pill_rect.size.height + ov.origin.y)
                * 0.5;
        let card_cx = card_layout.pill_rect.origin.x + card_layout.pill_rect.size.width * 0.5;
        assert_eq!(
            tracker.update_pointer(card_cx, card_layout.pill_rect.origin.y + 16.0, &card_region),
            Some(true)
        );
        assert_eq!(tracker.update_pointer(card_cx, gap_y, &card_region), None);
        assert!(tracker.is_hovered());
    }

    #[test]
    fn resting_pill_edges_stay_hovered_after_expanding_to_open_layout() {
        let mut ui = DockUiState::default();
        let settings = DockSettings::default();
        let working = AgentInput {
            id: "w1".into(),
            name: "worker".into(),
            project_root: Some("/work/app".into()),
            project_name: Some("app".into()),
            project_paused: false,
            runtime: "codex".into(),
            tool_label: "Codex".into(),
            effective_model: None,
            role_names: vec![],
            role_color: None,
            standing: Standing::Working,
            reading: "working".into(),
            limit_reading: None,
            wait: None,
            wait_key: None,
            wait_since_order: 1,
            created_order: 1,
            is_live: true,
            ended_at_label: None,
        };

        let resting_model = ui.build(vec![working.clone()], Vec::new(), &settings, true);
        let resting_layout = compute_layout(&resting_model, 420.0, 0.0);
        ui.hovered = true;
        let open_model = ui.build(vec![working], Vec::new(), &settings, true);
        let open_layout = compute_layout(&open_model, 420.0, 0.0);

        // Mirror `sync()`'s screen positioning (top-anchored at `top_y`,
        // horizontally centred on a 1440x900 screen).
        let screen_w = 1440.0;
        let top_y = 860.0;
        let frame_for = |layout: &DockLayout| {
            let x = (screen_w - layout.panel_size.width) * 0.5;
            let y = top_y - layout.panel_size.height + SHADOW_PAD;
            NSRect::new(NSPoint::new(x, y), layout.panel_size)
        };
        let resting_frame = frame_for(&resting_layout);
        let open_frame = frame_for(&open_layout);

        // Convert a resting-local point to screen coordinates and back to open-local.
        let resting_to_open = |rx: f64, ry: f64| -> NSPoint {
            let screen_pt = NSPoint::new(
                resting_frame.origin.x + rx,
                resting_frame.origin.y + resting_frame.size.height - ry,
            );
            screen_to_local(open_frame, screen_pt)
        };

        let rp = resting_layout.pill_rect;
        let rcx = rp.origin.x + rp.size.width * 0.5;
        let rcy = rp.origin.y + rp.size.height * 0.5;
        let resting_region = resting_layout.hover_region();
        let open_region = open_layout.hover_region();

        for (edge, (rx, ry)) in [
            ("bottom", (rcx, rp.origin.y + rp.size.height)),
            ("top", (rcx, rp.origin.y)),
            ("left", (rp.origin.x, rcy)),
            ("right", (rp.origin.x + rp.size.width, rcy)),
        ] {
            let mut tracker = DockHoverTracker::new();
            assert_eq!(
                tracker.update_pointer(rx, ry, &resting_region),
                Some(true),
                "{edge} edge must open resting pill"
            );
            let open_pt = resting_to_open(rx, ry);
            assert_eq!(
                tracker.update_pointer(open_pt.x, open_pt.y, &open_region),
                None,
                "{edge} edge of resting pill must stay hovered after expanding to Open layout (no boundary flicker)"
            );
            assert!(tracker.is_hovered());
        }
    }

    #[test]
    fn every_control_hit_region_resolves_cleanly_on_auto_opened_card() {
        let mut ui = DockUiState::default();
        let settings = DockSettings::default();
        let inputs = vec![
            AgentInput {
                id: "a1".into(),
                name: "held".into(),
                project_root: Some("/work/app".into()),
                project_name: Some("app".into()),
                project_paused: false,
                runtime: "codex".into(),
                tool_label: "Codex".into(),
                effective_model: None,
                role_names: vec![],
                role_color: None,
                standing: Standing::NeedsYou(Need::Delivery),
                reading: "not receiving messages".into(),
                limit_reading: None,
                wait: Some(WaitCard::Delivery(DeliveryCard {
                    reason: "not receiving messages".into(),
                    hint: "Run this in a terminal.".into(),
                    copy_command: Some("agentdocker reconnect held".into()),
                    can_dismiss: true,
                })),
                wait_key: Some("d:held".into()),
                wait_since_order: 1,
                created_order: 1,
                is_live: true,
                ended_at_label: None,
            },
            AgentInput {
                id: "a2".into(),
                name: "peer".into(),
                project_root: Some("/work/app".into()),
                project_name: Some("app".into()),
                project_paused: false,
                runtime: "claude-code".into(),
                tool_label: "Claude Code".into(),
                effective_model: None,
                role_names: vec![],
                role_color: None,
                standing: Standing::Working,
                reading: "working".into(),
                limit_reading: None,
                wait: None,
                wait_key: None,
                wait_since_order: 2,
                created_order: 2,
                is_live: true,
                ended_at_label: None,
            },
        ];

        let model = ui.build(inputs, Vec::new(), &settings, true);
        assert_eq!(
            model.surface,
            DockSurface::Card(CardTarget::Agent("a1".into()))
        );
        let layout = compute_layout(&model, 420.0, 0.0);

        for expected_id in [
            "dock-open-app",
            "dock-avatar-a1",
            "dock-avatar-a2",
            "dock-pause-all",
            "dock-copy-fix",
            "dock-dismiss-delivery",
            "dock-open-session",
            "dock-close",
        ] {
            let region = layout
                .hits
                .iter()
                .find(|h| h.id == expected_id)
                .unwrap_or_else(|| panic!("missing hit region {expected_id}"));
            let resolved = hit_at(&layout, region.rect).expect("resolved hit");
            assert_eq!(
                resolved.id, expected_id,
                "clicking center of {expected_id} must resolve to {expected_id}, not {}",
                resolved.id
            );
        }
    }
}
