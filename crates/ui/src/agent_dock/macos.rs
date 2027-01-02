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

use agentdocker_core::MessageId;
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
    NSAccessibilityToolbarRole, NSApplication, NSApplicationDidChangeScreenParametersNotification,
    NSBackingStoreType, NSBezierPath, NSColor, NSEvent, NSEventModifierFlags, NSFont,
    NSFontAttributeName, NSFontWeightMedium, NSForegroundColorAttributeName, NSImage, NSMenuItem,
    NSNormalWindowLevel, NSPanel, NSScreen, NSStatusWindowLevel, NSStringDrawing, NSTextField,
    NSTrackingArea, NSTrackingAreaOptions, NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{
    NSArray, NSData, NSDictionary, NSNotificationCenter, NSNumber, NSObject, NSObjectProtocol,
    NSPoint, NSRect, NSSize, NSString,
};

use super::model::{
    AccessibleRole, BadgeShape, CardTarget, DisplayChoice, DockAction, DockAgent, DockSurface,
    DockTheme, DockViewModel, FIRST_MENTION, Rgba, WaitCard, clamped_card_x, pointer_offset_x,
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
            let ignored = STATE.with(|slot| {
                if let Ok(mut slot) = slot.try_borrow_mut()
                    && let Some(host) = slot.as_mut()
                {
                    if host.model.as_ref().is_some_and(|m| m.test_beneath) {
                        return true;
                    }
                    host.hovered_reported = true;
                }
                false
            });
            if !ignored {
                push_action(DockAction::HoverChanged(true));
            }
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            let ignored = STATE.with(|slot| {
                if let Ok(mut slot) = slot.try_borrow_mut()
                    && let Some(host) = slot.as_mut()
                {
                    if host.model.as_ref().is_some_and(|m| m.test_beneath) {
                        return true;
                    }
                    host.hovered_reported = false;
                }
                false
            });
            if !ignored {
                push_action(DockAction::HoverChanged(false));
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

fn dispatch_hit_action(action: HitAction) {
    match action {
        HitAction::Dock(dock_action) => push_action(dock_action),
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
    hovered_reported: bool,
    text_field: Option<Retained<NSTextField>>,
    active_text_question: Option<MessageId>,
    images: ImageCache,
    model: Option<DockViewModel>,
    layout: Option<DockLayout>,
    scroll_y: f64,
    max_overlay_h: f64,
    focused_hit: Option<usize>,
    a11y_children: Vec<Retained<DockAccessibleElement>>,
}

thread_local! {
    static STATE: RefCell<Option<Host>> = const { RefCell::new(None) };
    static MENU_TARGET: RefCell<Option<Retained<Target>>> = const { RefCell::new(None) };
    static AUDIT_ANNOUNCEMENTS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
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

        let options = NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::ActiveAlways
            | NSTrackingAreaOptions::InVisibleRect;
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
            hovered_reported: false,
            text_field: None,
            active_text_question: None,
            images: ImageCache::new(),
            model: None,
            layout: None,
            scroll_y: 0.0,
            max_overlay_h: 420.0,
            focused_hit: None,
            a11y_children: Vec::new(),
        });
    });
}

fn teardown_host() {
    STATE.with(|slot| {
        if let Some(host) = slot.borrow_mut().take() {
            let center = NSNotificationCenter::defaultCenter();
            // SAFETY: Removing our own observer registered in `ensure_host`.
            unsafe {
                center.removeObserver(&host.target);
            }
            host.panel.orderOut(None);
        }
    });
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

        // If the panel shrank away from a stationary pointer (for example when
        // an auto-opened card closed), AppKit may not emit `mouseExited:`.
        // Reconcile once here on geometry change; zero polling at rest.
        if host.hovered_reported {
            let mouse = NSEvent::mouseLocation();
            let local = NSPoint::new(
                mouse.x - panel_frame.origin.x,
                panel_frame.origin.y + panel_frame.size.height - mouse.y,
            );
            let over_visible = point_in_rect(local, layout.pill_rect)
                || layout.overlay_rect.is_some_and(|r| point_in_rect(local, r));
            if !over_visible {
                host.hovered_reported = false;
                push_action(DockAction::HoverChanged(false));
            }
        }

        // Sync native NSTextField for free-text question answers.
        let should_resign = sync_text_field(mtm, host, &layout, model.theme);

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
    let pill_h = if resting { PILL_RESTING_H } else { PILL_OPEN_H };
    let avatar_d = if resting { 28.0 } else { 30.0 };
    let avatar_gap = if resting { 6.0 } else { 8.0 };
    let visible = model.pill_avatars();

    let mut pill_w = 12.0;
    if !resting {
        pill_w += 22.0 + 8.0; // AgentDocker mark
    }
    if visible.is_empty() {
        if resting {
            pill_w += 24.0;
        }
    } else {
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
    if !resting {
        cursor_x += 30.0; // mark
    }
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

                // Inline Copy button for held deliveries in the list.
                if let Some(WaitCard::Delivery(d)) = &agent.wait
                    && let Some(cmd) = &d.copy_command
                {
                    let copy_rect = NSRect::new(
                        NSPoint::new(ov_x + LIST_WIDTH - 70.0, row_y + 16.0),
                        NSSize::new(54.0, 24.0),
                    );
                    hits.push(HitRegion {
                        id: format!("dock-row-copy-{}", agent.id),
                        rect: copy_rect,
                        action: HitAction::Dock(DockAction::CopyCommand(cmd.clone())),
                    });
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
                hits.push(HitRegion {
                    id: "dock-copy-fix".into(),
                    rect: NSRect::new(
                        NSPoint::new(ov_x + CARD_WIDTH - 14.0 - 58.0, y),
                        NSSize::new(58.0, 26.0),
                    ),
                    action: HitAction::Dock(DockAction::CopyCommand(cmd.clone())),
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

    // AgentDocker mark in expanded pill.
    if !resting && let Some(mark) = images.mark.as_ref() {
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
                draw_list(model, ov, layout.list_viewport, scroll_y, images);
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
    viewport: Option<NSRect>,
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

    let Some(vp) = viewport else { return };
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
        let has_copy = matches!(
            &agent.wait,
            Some(WaitCard::Delivery(d)) if d.copy_command.is_some()
        );
        let max_w = ov.size.width - 68.0 - if has_copy { 66.0 } else { 0.0 };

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

        if has_copy {
            let copy_rect = NSRect::new(
                NSPoint::new(ov.origin.x + ov.size.width - 70.0, row_y + 16.0),
                NSSize::new(54.0, 24.0),
            );
            draw_button("Copy", copy_rect, false, theme);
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
    let mut sub = format!("{} · {}", agent.tool_label, agent.reading);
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
                let cmd_rect = NSRect::new(
                    NSPoint::new(ov.origin.x + 14.0, body_y + 42.0),
                    NSSize::new(ov.size.width - 96.0, 26.0),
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
                    let role: Option<String> = unsafe {
                        let r: Option<Retained<NSString>> = msg_send![&*obj, accessibilityRole];
                        r.map(|s| s.to_string())
                    };
                    let label: Option<String> = unsafe {
                        let l: Option<Retained<NSString>> = msg_send![&*obj, accessibilityLabel];
                        l.map(|s| s.to_string())
                    };
                    let value: Option<String> = unsafe {
                        let v: Option<Retained<AnyObject>> = msg_send![&*obj, accessibilityValue];
                        v.and_then(|o| o.downcast::<NSString>().ok())
                            .map(|s| s.to_string())
                    };
                    let enabled: bool = unsafe { msg_send![&*obj, isAccessibilityEnabled] };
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

    // 1. Open pill (toolbar + 3 avatar spoken names + pause button).
    let open_model = ui.build(sample_inputs(), pause_projects(), &settings, true);
    sync(Some(&open_model));
    let _ = super::take_actions();
    let open_announcements = drain_announcements();
    let open_snapshot = inspect_live(&open_model);

    // 2. List surface + one-shot list announcement.
    ui.open_list();
    let list_model = ui.build(sample_inputs(), pause_projects(), &settings, true);
    sync(Some(&list_model));
    let list_announcements = drain_announcements();
    let list_snapshot = inspect_live(&list_model);

    // 3. Press avatar via real Objective-C `accessibilityPerformPress` -> opens question card.
    ui.close_overlay(&list_model.agents);
    let back_open = ui.build(sample_inputs(), pause_projects(), &settings, true);
    sync(Some(&back_open));
    let _ = drain_announcements();
    let _ = super::take_actions();
    let avatar_label = "helper, needs input, Anthropic in OpenCode, Implementer";
    let avatar_pressed = press_child_by_label(avatar_label);
    let avatar_actions = super::take_actions();
    if let Some(DockAction::OpenAgentCard(id)) = avatar_actions.first() {
        ui.open_agent_card(id.clone());
    }
    let card_model = ui.build(sample_inputs(), pause_projects(), &settings, true);
    sync(Some(&card_model));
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
    ui.open_pause_all();
    let pause_model = ui.build(sample_inputs(), pause_projects(), &settings, true);
    sync(Some(&pause_model));
    let pause_announcements = drain_announcements();
    let pause_snapshot = inspect_live(&pause_model);

    // 7. Keyboard focus + Escape closes overlay and resigns key window.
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
    AUDIT_ANNOUNCEMENTS.with(|slot| *slot.borrow_mut() = None);

    let report = serde_json::json!({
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
