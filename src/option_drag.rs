use std::cell::Cell;
use std::ffi::c_void;
use std::ptr;

use objc2::rc::{Retained, Weak};
use objc2::{msg_send, MainThreadMarker};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSImageScaling, NSImageView, NSPanel, NSRunningApplication,
    NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::NSObject;
use objc2_quartz_core::CATransaction;

use crate::accessibility::{self, LiveHitResult, RunningAppSnapshot};
use crate::native_hider::{diag_log, AppIdentity};

type CGEventTapProxy = *mut c_void;
type CGEventRef = *mut c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFStringRef = *const c_void;

const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;

const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

type CGEventTapCallBack = unsafe extern "C" fn(
    proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventGetFlags(event: CGEventRef) -> u64;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: CFMachPortRef,
        order: isize,
    ) -> CFRunLoopSourceRef;
    fn CFMachPortInvalidate(port: CFMachPortRef);
    fn CFRunLoopGetMain() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRelease(cf: *const c_void);
    static kCFRunLoopCommonModes: CFStringRef;
}

const GHOST_SIZE: f64 = 42.0;

/// Flicker-free cursor-following icon window shown during drag & drop.
/// Uses a solid translucent CALayer instead of NSVisualEffectView(BehindWindow) so WindowServer
/// never re-blurs on every pixel of movement.
pub struct DragGhostWindow {
    panel: Retained<NSPanel>,
    body: Retained<NSView>,
    icon_view: Retained<NSImageView>,
    drop_ready: Cell<bool>,
}

impl DragGhostWindow {
    pub fn new(mtm: MainThreadMarker) -> Self {
        let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(GHOST_SIZE, GHOST_SIZE));
        let mask = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            rect,
            mask,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setLevel(1000);
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(true);
        panel.setIgnoresMouseEvents(true);
        panel.setHidesOnDeactivate(false);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Transient,
        );

        let body = NSView::initWithFrame(mtm.alloc(), rect);
        body.setWantsLayer(true);
        if let Some(layer) = body.layer() {
            layer.setCornerRadius(12.0);
            layer.setMasksToBounds(true);
            let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.13, 0.18, 0.88).CGColor();
            layer.setBackgroundColor(Some(&bg));
            layer.setBorderWidth(1.5);
            let border =
                NSColor::colorWithSRGBRed_green_blue_alpha(0.36, 0.86, 1.0, 0.85).CGColor();
            layer.setBorderColor(Some(&border));
        }

        let icon_view = NSImageView::initWithFrame(
            mtm.alloc(),
            CGRect::new(
                CGPoint::new((GHOST_SIZE - 26.0) / 2.0, (GHOST_SIZE - 26.0) / 2.0),
                CGSize::new(26.0, 26.0),
            ),
        );
        icon_view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        body.addSubview(&icon_view);

        panel.setContentView(Some(&body));

        Self {
            panel,
            body,
            icon_view,
            drop_ready: Cell::new(false),
        }
    }

    pub fn show_for_pid(&self, pid: i32, appkit_center: CGPoint) {
        if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
            self.icon_view.setImage(app.icon().as_deref());
        } else {
            self.icon_view.setImage(None);
        }
        self.apply_drop_ready(false, true);
        self.move_to(appkit_center);
        self.panel.orderFrontRegardless();
    }

    pub fn move_to(&self, appkit_center: CGPoint) {
        let origin = CGPoint::new(
            (appkit_center.x - GHOST_SIZE / 2.0).round(),
            (appkit_center.y - GHOST_SIZE / 2.0).round(),
        );
        self.panel.setFrameOrigin(origin);
    }

    pub fn set_drop_ready(&self, ready: bool) {
        self.apply_drop_ready(ready, false);
    }

    fn apply_drop_ready(&self, ready: bool, force: bool) {
        if !force && self.drop_ready.get() == ready {
            return;
        }
        self.drop_ready.set(ready);
        if let Some(layer) = self.body.layer() {
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            let (bg, border) = if ready {
                (
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.08, 0.22, 0.18, 0.92).CGColor(),
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.24, 0.92, 0.66, 0.95).CGColor(),
                )
            } else {
                (
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.13, 0.18, 0.88).CGColor(),
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.36, 0.86, 1.0, 0.82).CGColor(),
                )
            };
            layer.setBackgroundColor(Some(&bg));
            layer.setBorderColor(Some(&border));
            CATransaction::commit();
        }
    }

    pub fn hide(&self) {
        self.panel.orderOut(None);
    }
}

/// Snapshot of a visible top-menu-bar item for ⌘/⌥+drag hit testing.
#[derive(Debug, Clone)]
pub struct TopBarCandidate {
    pub identity: AppIdentity,
    pub pid: i32,
    pub cg_x: f64,
    pub width: f64,
}

impl TopBarCandidate {
    fn hit_distance(&self, pt: CGPoint) -> Option<f64> {
        let min_x = self.cg_x - 6.0;
        let max_x = self.cg_x + self.width.max(20.0) + 6.0;
        if pt.x >= min_x && pt.x <= max_x {
            let cx = self.cg_x + self.width.max(20.0) / 2.0;
            Some((pt.x - cx).abs())
        } else {
            None
        }
    }
}

struct TapContext {
    port: CFMachPortRef,
    controller: Weak<NSObject>,
    candidates: Vec<TopBarCandidate>,
    snapshot: RunningAppSnapshot,
    toggle_cg_min_x: f64,
    toggle_cg_max_x: f64,
    active_candidate: Option<TopBarCandidate>,
    dropped_candidate: Option<TopBarCandidate>,
    primary_screen_h: f64,
    panel_appkit_rect: CGRect,
}

unsafe extern "C" fn top_bar_drag_callback(
    _proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if user_info.is_null() {
        return event;
    }
    let ctx = unsafe { &mut *(user_info as *mut TapContext) };

    if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT {
        if !ctx.port.is_null() {
            unsafe { CGEventTapEnable(ctx.port, true) };
        }
        return event;
    }

    let loc = unsafe { CGEventGetLocation(event) };
    let flags = unsafe { CGEventGetFlags(event) };
    // Accept either ⌘ (Command) or ⌥ (Option) for pulling icons down from the top menu bar.
    let modifier_held =
        (flags & (K_CG_EVENT_FLAG_MASK_ALTERNATE | K_CG_EVENT_FLAG_MASK_COMMAND)) != 0;

    // Fast path: never touch normal clicks/drags when not holding ⌘/⌥ and not mid-drag.
    if ctx.active_candidate.is_none() && !modifier_held {
        return event;
    }

    match event_type {
        K_CG_EVENT_LEFT_MOUSE_DOWN => {
            if loc.y <= 44.0
                && !(loc.x >= ctx.toggle_cg_min_x - 2.0 && loc.x <= ctx.toggle_cg_max_x + 2.0)
            {
                // 1. Primary: live pixel-accurate AX hit-test right under cursor (accurate even mid-animation!)
                let (chosen, source) =
                    match accessibility::hit_test_top_bar_item_at(loc, &ctx.snapshot) {
                        LiveHitResult::Hideable(item) => (
                            Some(TopBarCandidate {
                                identity: item.identity,
                                pid: item.pid,
                                cg_x: item.cg_x,
                                width: item.width,
                            }),
                            "live",
                        ),
                        LiveHitResult::SystemOrSelf => (None, "system"),
                        LiveHitResult::Indeterminate => {
                            // 2. Fallback: background-refreshed cached candidates
                            let cached = ctx
                                .candidates
                                .iter()
                                .filter_map(|c| c.hit_distance(loc).map(|d| (c, d)))
                                .min_by(|a, b| {
                                    a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal)
                                })
                                .map(|(c, _)| c.clone());
                            (cached, "cache")
                        }
                    };

                if let Some(cand) = chosen {
                    diag_log(&format!(
                        "drag_start ({source}): {} (bid={} pid={}) at ({:.1}, {:.1})",
                        cand.identity.canonical_id(),
                        cand.identity.bundle_id,
                        cand.pid,
                        loc.x,
                        loc.y
                    ));
                    let pid = cand.pid;
                    ctx.active_candidate = Some(cand);
                    let appkit_pt = CGPoint::new(loc.x, ctx.primary_screen_h - loc.y);
                    if let Some(ctrl) = ctx.controller.load() {
                        unsafe {
                            let _: () = msg_send![
                                &*ctrl,
                                onTopBarOptionDragStartPid: pid,
                                x: appkit_pt.x,
                                y: appkit_pt.y
                            ];
                        }
                    }
                    return ptr::null_mut();
                } else {
                    diag_log(&format!(
                        "drag_miss ({source}) at ({:.1}, {:.1}), cached_count={}",
                        loc.x,
                        loc.y,
                        ctx.candidates.len()
                    ));
                }
            }
            event
        }
        K_CG_EVENT_LEFT_MOUSE_DRAGGED => {
            if ctx.active_candidate.is_some() {
                let appkit_pt = CGPoint::new(loc.x, ctx.primary_screen_h - loc.y);
                let over_panel = point_in_expanded_rect(appkit_pt, ctx.panel_appkit_rect, 22.0);
                if let Some(ctrl) = ctx.controller.load() {
                    unsafe {
                        let _: () = msg_send![
                            &*ctrl,
                            onTopBarOptionDragMoveX: appkit_pt.x,
                            y: appkit_pt.y,
                            overPanel: over_panel
                        ];
                    }
                }
                return ptr::null_mut();
            }
            event
        }
        K_CG_EVENT_LEFT_MOUSE_UP => {
            if let Some(cand) = ctx.active_candidate.take() {
                let appkit_pt = CGPoint::new(loc.x, ctx.primary_screen_h - loc.y);
                let dropped_in_panel =
                    point_in_expanded_rect(appkit_pt, ctx.panel_appkit_rect, 24.0);
                diag_log(&format!(
                    "drag_end: {} in_panel={} at ({:.1}, {:.1})",
                    cand.identity.canonical_id(),
                    dropped_in_panel,
                    appkit_pt.x,
                    appkit_pt.y
                ));
                if dropped_in_panel {
                    ctx.dropped_candidate = Some(cand);
                }
                if let Some(ctrl) = ctx.controller.load() {
                    unsafe {
                        let _: () = msg_send![
                            &*ctrl,
                            onTopBarOptionDragEndInPanel: dropped_in_panel
                        ];
                    }
                }
                return ptr::null_mut();
            }
            event
        }
        _ => event,
    }
}

fn point_in_expanded_rect(pt: CGPoint, rect: CGRect, pad: f64) -> bool {
    pt.x >= rect.origin.x - pad
        && pt.x <= rect.origin.x + rect.size.width + pad
        && pt.y >= rect.origin.y - pad
        && pt.y <= rect.origin.y + rect.size.height + pad
}

/// Active only while the floating panel is open; completely destroyed on close (0% idle CPU).
/// Stays alive across drops/refreshes while open so there is never a dead window or tap churn.
pub struct OptionDragTap {
    port: CFMachPortRef,
    source: CFRunLoopSourceRef,
    ctx_ptr: *mut TapContext,
}

impl OptionDragTap {
    pub fn start(
        controller: &NSObject,
        candidates: Vec<TopBarCandidate>,
        snapshot: RunningAppSnapshot,
        toggle_cg_min_x: f64,
        toggle_cg_max_x: f64,
        primary_screen_h: f64,
        panel_appkit_rect: CGRect,
    ) -> Option<Self> {
        let ctx_ptr = Box::into_raw(Box::new(TapContext {
            port: ptr::null_mut(),
            controller: Weak::new(controller),
            candidates,
            snapshot,
            toggle_cg_min_x,
            toggle_cg_max_x,
            active_candidate: None,
            dropped_candidate: None,
            primary_screen_h,
            panel_appkit_rect,
        }));

        let mask: u64 = (1u64 << K_CG_EVENT_LEFT_MOUSE_DOWN)
            | (1u64 << K_CG_EVENT_LEFT_MOUSE_DRAGGED)
            | (1u64 << K_CG_EVENT_LEFT_MOUSE_UP);

        let port = unsafe {
            CGEventTapCreate(
                K_CG_SESSION_EVENT_TAP,
                K_CG_HEAD_INSERT_EVENT_TAP,
                K_CG_EVENT_TAP_OPTION_DEFAULT,
                mask,
                top_bar_drag_callback,
                ctx_ptr as *mut c_void,
            )
        };
        if port.is_null() {
            unsafe {
                let _ = Box::from_raw(ctx_ptr);
            }
            return None;
        }

        unsafe {
            (*ctx_ptr).port = port;
        }

        let source = unsafe { CFMachPortCreateRunLoopSource(ptr::null(), port, 0) };
        if source.is_null() {
            unsafe {
                CFMachPortInvalidate(port);
                CFRelease(port as *const c_void);
                let _ = Box::from_raw(ctx_ptr);
            }
            return None;
        }

        unsafe {
            CFRunLoopAddSource(CFRunLoopGetMain(), source, kCFRunLoopCommonModes);
            CGEventTapEnable(port, true);
        }

        Some(Self {
            port,
            source,
            ctx_ptr,
        })
    }

    pub fn update_geometry(
        &self,
        toggle_cg_min_x: f64,
        toggle_cg_max_x: f64,
        primary_screen_h: f64,
        panel_appkit_rect: CGRect,
    ) {
        unsafe {
            let ctx = &mut *self.ctx_ptr;
            ctx.toggle_cg_min_x = toggle_cg_min_x;
            ctx.toggle_cg_max_x = toggle_cg_max_x;
            ctx.primary_screen_h = primary_screen_h;
            ctx.panel_appkit_rect = panel_appkit_rect;
        }
    }

    pub fn update_snapshot(&self, snapshot: RunningAppSnapshot) {
        unsafe {
            (*self.ctx_ptr).snapshot = snapshot;
        }
    }

    pub fn update_candidates(&self, candidates: Vec<TopBarCandidate>) {
        unsafe {
            (*self.ctx_ptr).candidates = candidates;
        }
    }

    /// Optimistically remove any just-hidden apps from cached candidates immediately on drop
    /// so their pre-animation slot can never be accidentally re-grabbed.
    pub fn remove_identities(&self, ids: &[AppIdentity]) {
        if ids.is_empty() {
            return;
        }
        unsafe {
            (*self.ctx_ptr).candidates.retain(|c| {
                !ids.iter().any(|id| {
                    c.identity.canonical_id() == id.canonical_id()
                        || (!c.identity.bundle_id.is_empty()
                            && c.identity.bundle_id == id.bundle_id)
                        || (c.identity.executable_path.is_some()
                            && c.identity.executable_path == id.executable_path)
                })
            });
        }
    }

    pub fn take_dropped_candidate(&self) -> Option<TopBarCandidate> {
        unsafe { (*self.ctx_ptr).dropped_candidate.take() }
    }
}

impl Drop for OptionDragTap {
    fn drop(&mut self) {
        unsafe {
            CGEventTapEnable(self.port, false);
            CFRunLoopRemoveSource(CFRunLoopGetMain(), self.source, kCFRunLoopCommonModes);
            CFMachPortInvalidate(self.port);
            CFRelease(self.source as *const c_void);
            CFRelease(self.port as *const c_void);
            let _ = Box::from_raw(self.ctx_ptr);
        }
    }
}
