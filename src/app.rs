use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSBezierPath, NSButton, NSColor, NSCompositingOperation,
    NSControlStateValueOff, NSControlStateValueOn, NSEvent, NSEventMask, NSEventModifierFlags,
    NSEventType, NSGraphicsContext, NSImage, NSLineCapStyle, NSLineJoinStyle, NSMenu, NSMenuItem,
    NSScreen, NSSquareStatusItemLength, NSStatusBar, NSStatusItem,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSDate, NSObject, NSObjectProtocol, NSRunLoop, NSString, NSTimer};

use crate::accessibility::{self, HiddenAppItem, ManageableAppItem};
use crate::config::BarConfig;
use crate::floating_panel::{DraggableTileView, FloatingBarPanel, SetupStatus};
use crate::native_hider::{diag_log, AppIdentity, NativeHider};
use crate::option_drag::{DragGhostWindow, OptionDragTap, TopBarCandidate};

#[link(name = "System", kind = "dylib")]
unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

/// Wrapper to carry a `Weak<NSObject>` from main -> bg thread -> back to main via `dispatch_async_f`.
/// Never loaded or dropped on the background thread; ownership returns to `_dispatch_main_q`.
struct SendWeakObj(Weak<NSObject>);
unsafe impl Send for SendWeakObj {}

struct BgAxScanDelivery {
    controller: SendWeakObj,
    generation: u64,
    candidates: Vec<TopBarCandidate>,
}

extern "C" fn apply_bg_ax_scan_on_main(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    let delivery = unsafe { Box::from_raw(ctx as *mut BgAxScanDelivery) };
    let Some(obj) = delivery.controller.0.load() else {
        return;
    };
    let ctrl: &FeatherBarController =
        unsafe { &*(Retained::as_ptr(&obj) as *const FeatherBarController) };
    ctrl.apply_background_ax_candidates(delivery.generation, delivery.candidates);
}

pub struct ControllerIvars {
    /// Single status bar icon only — no spacer item, no inline menu bar expansion.
    toggle_item: Retained<NSStatusItem>,
    floating_panel: FloatingBarPanel,
    drag_ghost: DragGhostWindow,
    native_hider: RefCell<NativeHider>,
    hidden_items: RefCell<Vec<HiddenAppItem>>,
    /// Staged multi-select state for instant zero-lag toggling inside the bulk picker.
    manageable_items: RefCell<Vec<ManageableAppItem>>,
    /// Single source of truth for panel visibility (drives Ice-style outline <-> filled icon).
    is_open: Cell<bool>,
    bulk_picker_open: Cell<bool>,
    bulk_dirty: Cell<bool>,
    is_dragging: Cell<bool>,
    panel_open_anchor_y: Cell<f64>,
    ax_scan_generation: Cell<u64>,
    config: RefCell<BarConfig>,
    auto_collapse_timer: RefCell<Option<Retained<NSTimer>>>,
    /// Post-change background AX refresh timers (re-sync candidates after MenuBarAgent's ~0.78s animation).
    post_change_timers: RefCell<Vec<Retained<NSTimer>>>,
    /// Deferred `true -> false` flip timer for brand-new apps added to `trackedApplications`.
    switch_off_timer: RefCell<Option<Retained<NSTimer>>>,
    pending_switch_off: RefCell<Vec<AppIdentity>>,
    /// Only active while floating panel is open (all torn down immediately on close -> 0% idle CPU).
    menubar_watch_timer: RefCell<Option<Retained<NSTimer>>>,
    global_click_monitor: RefCell<Option<Retained<AnyObject>>>,
    local_event_monitor: RefCell<Option<Retained<AnyObject>>>,
    option_drag_tap: RefCell<Option<OptionDragTap>>,
    pending_hide_identity: RefCell<Option<AppIdentity>>,
    /// Temporarily revealed app when user clicks a hidden app in the floating bar.
    temporarily_revealed_identity: RefCell<Option<AppIdentity>>,
    rehide_click_monitor: RefCell<Option<Retained<AnyObject>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ControllerIvars]
    pub struct FeatherBarController;

    unsafe impl NSObjectProtocol for FeatherBarController {}

    impl FeatherBarController {
        #[unsafe(method(onToggleButtonClicked:))]
        fn on_toggle_button_clicked(&self, _sender: Option<&NSObject>) {
            let mtm = MainThreadMarker::from(self);
            let app = NSApplication::sharedApplication(mtm);
            let is_right_click = app.currentEvent().is_some_and(|ev| {
                let ty = ev.r#type();
                let mods = ev.modifierFlags();
                ty == NSEventType::RightMouseUp
                    || ty == NSEventType::RightMouseDown
                    || mods.contains(NSEventModifierFlags::Control)
            });

            if is_right_click {
                self.close_floating_panel(mtm);
                self.show_context_menu(mtm);
                return;
            }

            if self.ivars().is_open.get() {
                self.close_floating_panel(mtm);
            } else {
                self.ivars().bulk_picker_open.set(false);
                self.open_floating_panel(mtm);
            }
        }

        #[unsafe(method(onPanelItemClicked:))]
        fn on_panel_item_clicked(&self, sender: Option<&DraggableTileView>) {
            let mtm = MainThreadMarker::from(self);
            let Some(tile) = sender else { return };
            let idx = tile.item_index();
            let item = self.ivars().hidden_items.borrow().get(idx).cloned();

            self.close_floating_panel(mtm);

            let Some(item) = item else { return };
            self.open_hidden_app_item(&item);
        }

        // === Drag from Floating Bar upward to Top Menu Bar (Show Permanently) ===
        #[unsafe(method(onTileDragStarted:))]
        fn on_tile_drag_started(&self, sender: Option<&DraggableTileView>) {
            let Some(tile) = sender else { return };
            self.ivars().is_dragging.set(true);
            self.cancel_timer();
            self.ivars()
                .drag_ghost
                .show_for_pid(tile.pid(), tile.last_screen_point());
        }

        #[unsafe(method(onTileDragMoved:))]
        fn on_tile_drag_moved(&self, sender: Option<&DraggableTileView>) {
            let mtm = MainThreadMarker::from(self);
            let Some(tile) = sender else { return };
            let screen_pt = tile.last_screen_point();
            self.ivars().drag_ghost.move_to(screen_pt);
            let over_top_bar = self.is_in_top_menu_bar_band(screen_pt, mtm);
            self.ivars().drag_ghost.set_drop_ready(over_top_bar);
        }

        #[unsafe(method(onTileDropped:))]
        fn on_tile_dropped(&self, sender: Option<&DraggableTileView>) {
            let mtm = MainThreadMarker::from(self);
            self.ivars().is_dragging.set(false);
            self.ivars().drag_ghost.hide();

            let Some(tile) = sender else {
                self.schedule_auto_collapse();
                return;
            };
            let screen_pt = tile.last_screen_point();
            if !self.is_in_top_menu_bar_band(screen_pt, mtm) {
                self.schedule_auto_collapse();
                return;
            }

            let idx = tile.item_index();
            let identity = self
                .ivars()
                .hidden_items
                .borrow()
                .get(idx)
                .map(|it| it.identity.clone());

            let Some(identity) = identity else {
                self.schedule_auto_collapse();
                return;
            };

            self.set_apps_hidden(mtm, &[(identity, false)]);
        }

        // === Drag from Top Menu Bar down into Floating Bar (⌘+drag or ⌥+drag) ===
        #[unsafe(method(onTopBarOptionDragStartPid:x:y:))]
        fn on_top_bar_option_drag_start(&self, pid: i32, x: f64, y: f64) {
            self.ivars().is_dragging.set(true);
            self.cancel_timer();
            self.ivars()
                .drag_ghost
                .show_for_pid(pid, CGPoint::new(x, y));
        }

        #[unsafe(method(onTopBarOptionDragMoveX:y:overPanel:))]
        fn on_top_bar_option_drag_move(&self, x: f64, y: f64, over_panel: bool) {
            self.ivars().drag_ghost.move_to(CGPoint::new(x, y));
            self.ivars().drag_ghost.set_drop_ready(over_panel);
            self.ivars().floating_panel.highlight_outer_drop(over_panel);
        }

        #[unsafe(method(onTopBarOptionDragEndInPanel:))]
        fn on_top_bar_option_drag_end(&self, in_panel: bool) {
            self.ivars().is_dragging.set(false);
            self.ivars().drag_ghost.hide();
            self.ivars().floating_panel.highlight_outer_drop(false);

            if !in_panel {
                self.schedule_auto_collapse();
                return;
            }

            let dropped = self
                .ivars()
                .option_drag_tap
                .borrow()
                .as_ref()
                .and_then(|tap| tap.take_dropped_candidate());

            if let Some(cand) = dropped {
                *self.ivars().pending_hide_identity.borrow_mut() = Some(cand.identity);
                unsafe {
                    let _ = NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                        0.001,
                        self,
                        sel!(onExecutePendingTopDrop:),
                        None,
                        false,
                    );
                }
            }
        }

        #[unsafe(method(onExecutePendingTopDrop:))]
        fn on_execute_pending_top_drop(&self, _timer: Option<&NSTimer>) {
            let mtm = MainThreadMarker::from(self);
            let Some(identity) = self.ivars().pending_hide_identity.borrow_mut().take() else {
                return;
            };
            // Force a true->false re-transition if the plist already says false while the icon is still visible!
            self.set_apps_hidden_opts(mtm, &[(identity, true)], true);
        }

        #[unsafe(method(onPostChangeAxRefreshTimer:))]
        fn on_post_change_ax_refresh_timer(&self, _timer: Option<&NSTimer>) {
            if !self.ivars().is_open.get() || self.ivars().bulk_picker_open.get() {
                return;
            }
            self.trigger_background_ax_refresh();
        }

        #[unsafe(method(onSwitchOffNewAppsTimer:))]
        fn on_switch_off_new_apps_timer(&self, _timer: Option<&NSTimer>) {
            let mtm = MainThreadMarker::from(self);
            self.ivars().switch_off_timer.borrow_mut().take();
            let pending: Vec<AppIdentity> =
                self.ivars().pending_switch_off.borrow_mut().drain(..).collect();
            if pending.is_empty() {
                return;
            }
            diag_log(&format!(
                "switch_off_new_apps firing for {} newly tracked app(s)",
                pending.len()
            ));
            let updates: Vec<(AppIdentity, bool)> =
                pending.into_iter().map(|id| (id, false)).collect();
            let _ = self
                .ivars()
                .native_hider
                .borrow_mut()
                .set_apps_allowed(&updates);
            if self.ivars().is_open.get() && !self.ivars().bulk_picker_open.get() {
                self.open_floating_panel(mtm);
                self.schedule_post_change_ax_refreshes();
            }
        }

        // === Bulk Actions: Instant Staged Multi-Select + Single Batch Write ===
        #[unsafe(method(onOpenBulkPickerClicked:))]
        fn on_open_bulk_picker_clicked(&self, _sender: Option<&NSObject>) {
            let mtm = MainThreadMarker::from(self);
            self.ivars().bulk_picker_open.set(true);
            self.ivars().bulk_dirty.set(false);

            let records = self
                .ivars()
                .native_hider
                .borrow_mut()
                .read_tracked_records()
                .unwrap_or_default();
            let snapshot = accessibility::snapshot_running_apps();
            let manageable = accessibility::resolve_manageable_apps(&records, &snapshot);
            *self.ivars().manageable_items.borrow_mut() = manageable;

            self.open_floating_panel(mtm);
        }

        /// Instant zero-I/O toggle in memory; written all at once when clicking Apply.
        #[unsafe(method(onBulkAppChipClicked:))]
        fn on_bulk_app_chip_clicked(&self, sender: Option<&NSButton>) {
            let mtm = MainThreadMarker::from(self);
            let Some(btn) = sender else { return };
            let idx = btn.tag() as usize;
            {
                let mut items = self.ivars().manageable_items.borrow_mut();
                if let Some(item) = items.get_mut(idx) {
                    item.is_hidden = !item.is_hidden;
                    self.ivars().bulk_dirty.set(true);
                }
            }
            self.render_bulk_picker(mtm);
        }

        #[unsafe(method(onBulkPickerDoneClicked:))]
        fn on_bulk_picker_done_clicked(&self, _sender: Option<&NSObject>) {
            let mtm = MainThreadMarker::from(self);
            let dirty = self.ivars().bulk_dirty.replace(false);
            self.ivars().bulk_picker_open.set(false);

            if dirty {
                let updates: Vec<(AppIdentity, bool)> = self
                    .ivars()
                    .manageable_items
                    .borrow()
                    .iter()
                    .map(|a| (a.identity.clone(), a.is_hidden))
                    .collect();
                self.set_apps_hidden(mtm, &updates);
            } else {
                self.open_floating_panel(mtm);
            }
        }

        #[unsafe(method(onBulkHideAllClicked:))]
        fn on_bulk_hide_all_clicked(&self, _sender: Option<&NSObject>) {
            let mtm = MainThreadMarker::from(self);
            if self.ivars().bulk_picker_open.get() {
                {
                    let mut items = self.ivars().manageable_items.borrow_mut();
                    for item in items.iter_mut() {
                        item.is_hidden = true;
                    }
                    self.ivars().bulk_dirty.set(true);
                }
                self.render_bulk_picker(mtm);
                return;
            }

            let records = self
                .ivars()
                .native_hider
                .borrow_mut()
                .read_tracked_records()
                .unwrap_or_default();
            let snapshot = accessibility::snapshot_running_apps();
            let manageable = accessibility::resolve_manageable_apps(&records, &snapshot);
            let updates: Vec<(AppIdentity, bool)> = manageable
                .into_iter()
                .filter(|a| !a.is_hidden)
                .map(|a| (a.identity, true))
                .collect();

            if updates.is_empty() {
                self.open_floating_panel(mtm);
            } else {
                self.set_apps_hidden(mtm, &updates);
            }
        }

        #[unsafe(method(onBulkShowAllClicked:))]
        fn on_bulk_show_all_clicked(&self, _sender: Option<&NSObject>) {
            let mtm = MainThreadMarker::from(self);
            if self.ivars().bulk_picker_open.get() {
                {
                    let mut items = self.ivars().manageable_items.borrow_mut();
                    for item in items.iter_mut() {
                        item.is_hidden = false;
                    }
                    self.ivars().bulk_dirty.set(true);
                }
                self.render_bulk_picker(mtm);
                return;
            }

            self.clear_temporary_reveal();
            match self.ivars().native_hider.borrow_mut().allow_all_tracked() {
                Ok(_) => {
                    let mut cfg = self.ivars().config.borrow_mut();
                    cfg.hidden_bundles.clear();
                    cfg.save();
                }
                Err(err) => {
                    self.ivars().native_hider.borrow_mut().last_error = Some(err);
                }
            }
            self.open_floating_panel(mtm);
            self.schedule_post_change_ax_refreshes();
        }

        #[unsafe(method(onGrantPlistAccessClicked:))]
        fn on_grant_plist_access_clicked(&self, _sender: Option<&NSObject>) {
            let mtm = MainThreadMarker::from(self);
            self.close_floating_panel(mtm);
            let ok = self.ivars().native_hider.borrow_mut().request_access(mtm);
            if ok {
                self.open_floating_panel(mtm);
            }
        }

        #[unsafe(method(onGrantAccessibilityClicked:))]
        fn on_grant_accessibility_clicked(&self, _sender: Option<&NSObject>) {
            let mtm = MainThreadMarker::from(self);
            self.close_floating_panel(mtm);
            accessibility::prompt_accessibility_permission();
        }

        #[unsafe(method(onPanelSettingsClicked:))]
        fn on_panel_settings_clicked(&self, _sender: Option<&NSObject>) {
            let mtm = MainThreadMarker::from(self);
            self.close_floating_panel(mtm);
            self.show_context_menu(mtm);
        }

        #[unsafe(method(onAutoCollapseSelected:))]
        fn on_auto_collapse_selected(&self, sender: Option<&NSMenuItem>) {
            let Some(item) = sender else { return };
            let tag = item.tag();
            let secs = if tag <= 0 { None } else { Some(tag as u64) };
            {
                let mut cfg = self.ivars().config.borrow_mut();
                cfg.auto_collapse_secs = secs;
                cfg.save();
            }
            if self.ivars().is_open.get() && !self.ivars().bulk_picker_open.get() {
                self.schedule_auto_collapse();
            }
        }

        #[unsafe(method(onAutoCollapseTimerFired:))]
        fn on_auto_collapse_timer_fired(&self, _timer: Option<&NSTimer>) {
            let mtm = MainThreadMarker::from(self);
            self.ivars().auto_collapse_timer.borrow_mut().take();
            if self.ivars().is_dragging.get() || self.ivars().bulk_picker_open.get() {
                return;
            }
            if self.ivars().is_open.get() {
                self.close_floating_panel(mtm);
            }
        }

        #[unsafe(method(onMenuBarWatchTick:))]
        fn on_menubar_watch_tick(&self, _timer: Option<&NSTimer>) {
            let mtm = MainThreadMarker::from(self);
            if !self.ivars().is_open.get() {
                self.stop_panel_monitors();
                return;
            }
            if self.ivars().is_dragging.get() {
                return;
            }

            let menubar_retracted =
                match self.ivars().toggle_item.button(mtm).and_then(|b| b.window()) {
                    Some(win) => {
                        if !win.isVisible() || win.alphaValue() < 0.1 {
                            true
                        } else {
                            let cur_rect = self.toggle_button_screen_rect(mtm);
                            let open_y = self.ivars().panel_open_anchor_y.get();
                            let moved_up = cur_rect.origin.y > open_y + 6.0;
                            let off_screen_top = NSScreen::mainScreen(mtm).is_some_and(|s| {
                                let max_y = s.frame().origin.y + s.frame().size.height;
                                cur_rect.origin.y >= max_y - 2.0
                            });
                            moved_up || off_screen_top
                        }
                    }
                    None => true,
                };

            if menubar_retracted {
                self.close_floating_panel(mtm);
            }
        }

        #[unsafe(method(onQuit:))]
        fn on_quit(&self, _sender: Option<&NSObject>) {
            let mtm = MainThreadMarker::from(self);
            self.close_floating_panel(mtm);
            self.clear_temporary_reveal();
            NSApplication::sharedApplication(mtm).terminate(None);
        }
    }
);

impl FeatherBarController {
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let config = BarConfig::load();
        let status_bar = NSStatusBar::systemStatusBar();

        let toggle_item = status_bar.statusItemWithLength(NSSquareStatusItemLength);
        toggle_item.setAutosaveName(Some(&NSString::from_str("FeatherBarIcon")));

        let floating_panel = FloatingBarPanel::new(mtm);
        let drag_ghost = DragGhostWindow::new(mtm);
        let native_hider = NativeHider::new();

        let this = mtm.alloc::<Self>().set_ivars(ControllerIvars {
            toggle_item,
            floating_panel,
            drag_ghost,
            native_hider: RefCell::new(native_hider),
            hidden_items: RefCell::new(Vec::new()),
            manageable_items: RefCell::new(Vec::new()),
            is_open: Cell::new(false),
            bulk_picker_open: Cell::new(false),
            bulk_dirty: Cell::new(false),
            is_dragging: Cell::new(false),
            panel_open_anchor_y: Cell::new(0.0),
            ax_scan_generation: Cell::new(0),
            config: RefCell::new(config),
            auto_collapse_timer: RefCell::new(None),
            post_change_timers: RefCell::new(Vec::new()),
            switch_off_timer: RefCell::new(None),
            pending_switch_off: RefCell::new(Vec::new()),
            menubar_watch_timer: RefCell::new(None),
            global_click_monitor: RefCell::new(None),
            local_event_monitor: RefCell::new(None),
            option_drag_tap: RefCell::new(None),
            pending_hide_identity: RefCell::new(None),
            temporarily_revealed_identity: RefCell::new(None),
            rehide_click_monitor: RefCell::new(None),
        });
        let controller: Retained<Self> = unsafe { msg_send![super(this), init] };

        if let Some(button) = controller.ivars().toggle_item.button(mtm) {
            button.setToolTip(Some(&NSString::from_str(
                "FeatherBar: Click to toggle floating bar (Right-click for bulk actions)",
            )));
            unsafe {
                button.setTarget(Some(&controller));
                button.setAction(Some(sel!(onToggleButtonClicked:)));
                let mask = NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp;
                button.sendActionOn(mask);
            }
        }

        controller.update_toggle_icon(mtm);
        if let Ok(recs) = controller.ivars().native_hider.borrow_mut().read_tracked_records() {
            let summary: Vec<String> = recs
                .iter()
                .map(|r| format!("{:?}={}", r.key, r.is_allowed))
                .collect();
            diag_log(&format!(
                "FeatherBarController initialized; tracked({}): {}",
                recs.len(),
                summary.join(", ")
            ));
        } else {
            diag_log("FeatherBarController initialized (plist not yet readable)");
        }
        controller
    }

    fn update_toggle_icon(&self, mtm: MainThreadMarker) {
        let open = self.ivars().is_open.get();
        if let Some(button) = self.ivars().toggle_item.button(mtm) {
            let img = make_feather_menubar_icon(open);
            button.setImage(Some(&img));
            button.setTitle(&NSString::from_str(""));
        }
    }

    fn render_bulk_picker(&self, mtm: MainThreadMarker) {
        let anchor = self.toggle_button_screen_rect(mtm);
        let err_owned = self.ivars().native_hider.borrow().last_error.clone();
        let manageable_ref = self.ivars().manageable_items.borrow();
        self.ivars().floating_panel.show_bulk_picker(
            mtm,
            anchor,
            &manageable_ref,
            err_owned.as_deref(),
            self,
        );
    }

    /// Batch-update `(AppIdentity, hide)` via macOS 27 Native Hiding and immediately redraw (0ms sleep!).
    fn set_apps_hidden(&self, mtm: MainThreadMarker, updates: &[(AppIdentity, bool)]) {
        self.set_apps_hidden_opts(mtm, updates, false);
    }

    fn set_apps_hidden_opts(
        &self,
        mtm: MainThreadMarker,
        updates: &[(AppIdentity, bool)],
        force_retransition: bool,
    ) {
        // Optimistically remove any newly-hidden apps from cached drag targets immediately
        // so their pre-animation slot can never be re-grabbed during MenuBarAgent's slide-out.
        let hiding_ids: Vec<AppIdentity> = updates
            .iter()
            .filter_map(|(id, hide)| if *hide { Some(id.clone()) } else { None })
            .collect();
        if let Some(tap) = self.ivars().option_drag_tap.borrow().as_ref() {
            tap.remove_identities(&hiding_ids);
        }

        let native_updates: Vec<(AppIdentity, bool)> =
            updates.iter().map(|(id, hide)| (id.clone(), !*hide)).collect();

        let res = self
            .ivars()
            .native_hider
            .borrow_mut()
            .set_apps_allowed_opts(&native_updates, force_retransition);

        match res {
            Ok(batch_res) => {
                let mut cfg = self.ivars().config.borrow_mut();
                for (id, hide) in updates {
                    let canon = id.canonical_id();
                    if *hide {
                        cfg.hidden_bundles.insert(canon);
                    } else {
                        cfg.hidden_bundles.remove(&canon);
                        if !id.bundle_id.is_empty() {
                            cfg.hidden_bundles.remove(&id.bundle_id);
                        }
                    }
                }
                cfg.save();

                if !batch_res.pending_switch_off.is_empty() {
                    self.ivars()
                        .pending_switch_off
                        .borrow_mut()
                        .extend(batch_res.pending_switch_off);
                    if let Some(old) = self.ivars().switch_off_timer.borrow_mut().take() {
                        old.invalidate();
                    }
                    let t = unsafe {
                        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                            0.35,
                            self,
                            sel!(onSwitchOffNewAppsTimer:),
                            None,
                            false,
                        )
                    };
                    *self.ivars().switch_off_timer.borrow_mut() = Some(t);
                }
            }
            Err(err) => {
                self.ivars().native_hider.borrow_mut().last_error = Some(err);
            }
        }

        self.open_floating_panel(mtm);
        self.schedule_post_change_ax_refreshes();
    }

    fn open_hidden_app_item(&self, item: &HiddenAppItem) {
        self.clear_temporary_reveal();

        let has_native = self.ivars().native_hider.borrow().has_access();
        if has_native
            && self
                .ivars()
                .native_hider
                .borrow_mut()
                .set_app_allowed(&item.identity, true)
                .is_ok()
        {
            Self::pump_runloop(0.18);
            let pressed = accessibility::press_any_app_menu_bar_item(&item.menu_item_pids);
            if !pressed {
                accessibility::activate_app(item.pid);
                let _ = self
                    .ivars()
                    .native_hider
                    .borrow_mut()
                    .set_app_allowed(&item.identity, false);
                return;
            }

            *self.ivars().temporarily_revealed_identity.borrow_mut() = Some(item.identity.clone());
            let weak = Weak::new(self);
            let block = RcBlock::new(move |_ev: NonNull<NSEvent>| {
                if let Some(ctrl) = weak.load() {
                    let weak2 = Weak::new(&*ctrl);
                    let timer_block = RcBlock::new(move |_t: NonNull<NSTimer>| {
                        if let Some(c) = weak2.load() {
                            c.clear_temporary_reveal();
                        }
                    });
                    unsafe {
                        let _ = NSTimer::scheduledTimerWithTimeInterval_repeats_block(
                            0.35,
                            false,
                            &timer_block,
                        );
                    }
                }
            });
            let mon = NSEvent::addGlobalMonitorForEventsMatchingMask_handler(
                NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp,
                &block,
            );
            *self.ivars().rehide_click_monitor.borrow_mut() = mon;
        } else if !accessibility::press_any_app_menu_bar_item(&item.menu_item_pids) {
            accessibility::activate_app(item.pid);
        }
    }

    fn clear_temporary_reveal(&self) {
        if let Some(mon) = self.ivars().rehide_click_monitor.borrow_mut().take() {
            unsafe { NSEvent::removeMonitor(&mon) };
        }
        if let Some(id) = self.ivars().temporarily_revealed_identity.borrow_mut().take() {
            let _ = self
                .ivars()
                .native_hider
                .borrow_mut()
                .set_app_allowed(&id, false);
        }
    }

    fn primary_screen_height(mtm: MainThreadMarker) -> f64 {
        NSScreen::screens(mtm)
            .firstObject()
            .map(|s| s.frame().size.height)
            .unwrap_or(900.0)
    }

    fn is_in_top_menu_bar_band(&self, appkit_pt: CGPoint, mtm: MainThreadMarker) -> bool {
        let top = NSScreen::mainScreen(mtm)
            .map(|s| s.frame().origin.y + s.frame().size.height)
            .unwrap_or_else(|| Self::primary_screen_height(mtm));
        appkit_pt.y >= top - 44.0
    }

    fn toggle_button_screen_rect(&self, mtm: MainThreadMarker) -> CGRect {
        if let Some(btn) = self.ivars().toggle_item.button(mtm) {
            if let Some(win) = btn.window() {
                let in_win = btn.convertRect_toView(btn.bounds(), None);
                return win.convertRectToScreen(in_win);
            }
        }
        CGRect::new(CGPoint::new(1100.0, 860.0), CGSize::new(24.0, 24.0))
    }

    fn point_in_rect(pt: CGPoint, rect: CGRect) -> bool {
        pt.x >= rect.origin.x
            && pt.x <= rect.origin.x + rect.size.width
            && pt.y >= rect.origin.y
            && pt.y <= rect.origin.y + rect.size.height
    }

    fn pump_runloop(secs: f64) {
        let until = NSDate::dateWithTimeIntervalSinceNow(secs);
        NSRunLoop::currentRunLoop().runUntilDate(&until);
    }

    /// Opens or updates the floating panel instantaneously (<2ms): never blocks the main thread on AX!
    fn open_floating_panel(&self, mtm: MainThreadMarker) {
        self.clear_temporary_reveal();

        let anchor = self.toggle_button_screen_rect(mtm);
        self.ivars().panel_open_anchor_y.set(anchor.origin.y);

        let ax_granted = accessibility::is_accessibility_trusted();
        let plist_granted = self.ivars().native_hider.borrow().has_access();
        let snapshot = accessibility::snapshot_running_apps();

        if self.ivars().bulk_picker_open.get() && plist_granted {
            self.render_bulk_picker(mtm);
        } else {
            self.ivars().bulk_picker_open.set(false);
            let records = self
                .ivars()
                .native_hider
                .borrow_mut()
                .read_tracked_records()
                .unwrap_or_default();
            let fallback_ids = self.ivars().config.borrow().hidden_bundles.clone();
            let hidden_apps =
                accessibility::resolve_hidden_apps(&records, &fallback_ids, &snapshot);
            *self.ivars().hidden_items.borrow_mut() = hidden_apps;

            let err_owned = self.ivars().native_hider.borrow().last_error.clone();
            let hidden_ref = self.ivars().hidden_items.borrow();
            self.ivars().floating_panel.show(
                mtm,
                anchor,
                &hidden_ref,
                SetupStatus {
                    accessibility_granted: ax_granted,
                    plist_access_granted: plist_granted,
                    status_error: err_owned.as_deref(),
                },
                self,
            );
        }

        let was_open = self.ivars().is_open.replace(true);
        self.update_toggle_icon(mtm);

        let arm_top_bar_drag =
            ax_granted && plist_granted && !self.ivars().bulk_picker_open.get();
        self.ensure_panel_monitors(mtm, arm_top_bar_drag, anchor, snapshot, !was_open);

        if !self.ivars().bulk_picker_open.get() {
            self.schedule_auto_collapse();
        }
    }

    fn close_floating_panel(&self, mtm: MainThreadMarker) {
        self.ivars().is_open.set(false);
        self.ivars().bulk_picker_open.set(false);
        self.ivars().bulk_dirty.set(false);
        self.ivars().is_dragging.set(false);
        self.ivars().drag_ghost.hide();
        self.stop_panel_monitors();
        self.ivars().floating_panel.hide();
        self.cancel_timer();
        self.update_toggle_icon(mtm);
    }

    /// Arms or updates panel monitors in-place without tearing down `OptionDragTap` between drops!
    fn ensure_panel_monitors(
        &self,
        mtm: MainThreadMarker,
        arm_top_bar_drag: bool,
        anchor: CGRect,
        snapshot: accessibility::RunningAppSnapshot,
        trigger_initial_scan: bool,
    ) {
        // 1. Global outside-click monitor (create once while open)
        if self.ivars().global_click_monitor.borrow().is_none() {
            let weak_global = Weak::new(self);
            let global_block = RcBlock::new(move |_event: NonNull<NSEvent>| {
                let Some(ctrl) = weak_global.load() else {
                    return;
                };
                if ctrl.ivars().is_dragging.get() || !ctrl.ivars().is_open.get() {
                    return;
                }
                let mtm = MainThreadMarker::from(&*ctrl);
                let mouse_pt = NSEvent::mouseLocation();
                if ctrl.is_in_top_menu_bar_band(mouse_pt, mtm) {
                    return;
                }
                let panel_rect = ctrl.ivars().floating_panel.panel_frame();
                let toggle_rect = ctrl.toggle_button_screen_rect(mtm);
                if !Self::point_in_rect(mouse_pt, panel_rect)
                    && !Self::point_in_rect(mouse_pt, toggle_rect)
                {
                    ctrl.close_floating_panel(mtm);
                }
            });
            let click_mask = NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown;
            let global_mon =
                NSEvent::addGlobalMonitorForEventsMatchingMask_handler(click_mask, &global_block);
            *self.ivars().global_click_monitor.borrow_mut() = global_mon;
        }

        // 2. Local Escape key monitor (create once while open)
        if self.ivars().local_event_monitor.borrow().is_none() {
            let weak_local = Weak::new(self);
            let local_block = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
                let ev = unsafe { event.as_ref() };
                if ev.r#type() == NSEventType::KeyDown && ev.keyCode() == 53 {
                    if let Some(ctrl) = weak_local.load() {
                        if ctrl.ivars().is_open.get() {
                            let mtm = MainThreadMarker::from(&*ctrl);
                            ctrl.close_floating_panel(mtm);
                            return std::ptr::null_mut();
                        }
                    }
                }
                event.as_ptr()
            });
            let local_mon = unsafe {
                NSEvent::addLocalMonitorForEventsMatchingMask_handler(
                    NSEventMask::KeyDown,
                    &local_block,
                )
            };
            *self.ivars().local_event_monitor.borrow_mut() = local_mon;
        }

        // 3. Top-bar ⌘/⌥+drag tap: keep alive & update geometry/snapshot in-place!
        if arm_top_bar_drag {
            let primary_h = Self::primary_screen_height(mtm);
            let panel_rect = self.ivars().floating_panel.panel_frame();
            let tap_exists = {
                let tap_ref = self.ivars().option_drag_tap.borrow();
                if let Some(tap) = tap_ref.as_ref() {
                    tap.update_geometry(
                        anchor.origin.x,
                        anchor.origin.x + anchor.size.width,
                        primary_h,
                        panel_rect,
                    );
                    tap.update_snapshot(snapshot.clone());
                    true
                } else {
                    false
                }
            };

            if !tap_exists {
                let tap = OptionDragTap::start(
                    self,
                    Vec::new(),
                    snapshot,
                    anchor.origin.x,
                    anchor.origin.x + anchor.size.width,
                    primary_h,
                    panel_rect,
                );
                *self.ivars().option_drag_tap.borrow_mut() = tap;
                self.trigger_background_ax_refresh();
            } else if trigger_initial_scan {
                self.trigger_background_ax_refresh();
            }
        } else {
            self.ivars().option_drag_tap.borrow_mut().take();
        }

        // 4. Watch auto-hiding menu bar retraction (only while panel is visible).
        if self.ivars().menubar_watch_timer.borrow().is_none() {
            let timer = unsafe {
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    0.25,
                    self,
                    sel!(onMenuBarWatchTick:),
                    None,
                    true,
                )
            };
            *self.ivars().menubar_watch_timer.borrow_mut() = Some(timer);
        }
    }

    /// Spawn a background thread to scan MenuBarAgent AX coordinates without blocking the UI thread.
    fn trigger_background_ax_refresh(&self) {
        if !accessibility::is_accessibility_trusted() {
            return;
        }
        let scan_gen = self.ivars().ax_scan_generation.get().wrapping_add(1);
        self.ivars().ax_scan_generation.set(scan_gen);

        let snapshot = accessibility::snapshot_running_apps();
        if let Some(tap) = self.ivars().option_drag_tap.borrow().as_ref() {
            tap.update_snapshot(snapshot.clone());
        }

        let weak_ctrl = SendWeakObj(Weak::new(self));
        std::thread::spawn(move || {
            let items = accessibility::discover_visible_top_bar_items_from_snapshot(&snapshot);
            let candidates: Vec<TopBarCandidate> = items
                .into_iter()
                .map(|it| TopBarCandidate {
                    identity: it.identity,
                    pid: it.pid,
                    cg_x: it.cg_x,
                    width: it.width,
                })
                .collect();

            let delivery = Box::new(BgAxScanDelivery {
                controller: weak_ctrl,
                generation: scan_gen,
                candidates,
            });
            let ctx = Box::into_raw(delivery) as *mut c_void;
            unsafe {
                dispatch_async_f(
                    &_dispatch_main_q as *const c_void,
                    ctx,
                    apply_bg_ax_scan_on_main,
                );
            }
        });
    }

    fn apply_background_ax_candidates(&self, generation: u64, candidates: Vec<TopBarCandidate>) {
        if !self.ivars().is_open.get() || generation != self.ivars().ax_scan_generation.get() {
            return;
        }
        if let Some(tap) = self.ivars().option_drag_tap.borrow().as_ref() {
            tap.update_candidates(candidates);
        }
    }

    /// Re-scan MenuBarAgent candidates after `MenuBarAgent`'s slide animation settles (~0.78s).
    fn schedule_post_change_ax_refreshes(&self) {
        self.cancel_post_change_timers();
        if !self.ivars().is_open.get() || self.ivars().bulk_picker_open.get() {
            return;
        }
        let mut timers = self.ivars().post_change_timers.borrow_mut();
        for delay in [0.35, 1.00] {
            let t = unsafe {
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    delay,
                    self,
                    sel!(onPostChangeAxRefreshTimer:),
                    None,
                    false,
                )
            };
            timers.push(t);
        }
    }

    fn cancel_post_change_timers(&self) {
        for t in self.ivars().post_change_timers.borrow_mut().drain(..) {
            t.invalidate();
        }
    }

    fn stop_panel_monitors(&self) {
        self.cancel_post_change_timers();
        self.ivars().option_drag_tap.borrow_mut().take();
        if let Some(mon) = self.ivars().global_click_monitor.borrow_mut().take() {
            unsafe { NSEvent::removeMonitor(&mon) };
        }
        if let Some(mon) = self.ivars().local_event_monitor.borrow_mut().take() {
            unsafe { NSEvent::removeMonitor(&mon) };
        }
        if let Some(timer) = self.ivars().menubar_watch_timer.borrow_mut().take() {
            timer.invalidate();
        }
    }

    fn schedule_auto_collapse(&self) {
        self.cancel_timer();
        let Some(secs) = self.ivars().config.borrow().auto_collapse_secs else {
            return;
        };
        let timer = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                secs as f64,
                self,
                sel!(onAutoCollapseTimerFired:),
                None,
                false,
            )
        };
        *self.ivars().auto_collapse_timer.borrow_mut() = Some(timer);
    }

    fn cancel_timer(&self) {
        if let Some(timer) = self.ivars().auto_collapse_timer.borrow_mut().take() {
            timer.invalidate();
        }
    }

    fn show_context_menu(&self, mtm: MainThreadMarker) {
        let menu = NSMenu::new(mtm);
        let cfg = self.ivars().config.borrow().clone();

        let select_mi = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Select Apps to Hide…"),
                Some(sel!(onOpenBulkPickerClicked:)),
                &NSString::from_str(""),
            )
        };
        unsafe { select_mi.setTarget(Some(self)) };
        menu.addItem(&select_mi);

        let hide_all_mi = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Hide All Menu Bar Apps"),
                Some(sel!(onBulkHideAllClicked:)),
                &NSString::from_str(""),
            )
        };
        unsafe { hide_all_mi.setTarget(Some(self)) };
        menu.addItem(&hide_all_mi);

        let show_all_mi = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Show All Hidden Apps"),
                Some(sel!(onBulkShowAllClicked:)),
                &NSString::from_str(""),
            )
        };
        unsafe { show_all_mi.setTarget(Some(self)) };
        menu.addItem(&show_all_mi);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let auto_parent = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Auto-Close Bar"),
                None,
                &NSString::from_str(""),
            )
        };
        let auto_menu = NSMenu::new(mtm);
        for (label, secs) in [
            ("Off", None),
            ("After 5 seconds", Some(5)),
            ("After 10 seconds", Some(10)),
            ("After 30 seconds", Some(30)),
        ] {
            let mi = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str(label),
                    Some(sel!(onAutoCollapseSelected:)),
                    &NSString::from_str(""),
                )
            };
            unsafe { mi.setTarget(Some(self)) };
            mi.setTag(secs.unwrap_or(0) as isize);
            mi.setState(if cfg.auto_collapse_secs == secs {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
            auto_menu.addItem(&mi);
        }
        auto_parent.setSubmenu(Some(&auto_menu));
        menu.addItem(&auto_parent);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        if !self.ivars().native_hider.borrow().has_access() {
            let plist_mi = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str("Grant Menu Bar App List Access…"),
                    Some(sel!(onGrantPlistAccessClicked:)),
                    &NSString::from_str(""),
                )
            };
            unsafe { plist_mi.setTarget(Some(self)) };
            menu.addItem(&plist_mi);
        }

        if !accessibility::is_accessibility_trusted() {
            let ax_mi = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str("Grant Accessibility Access…"),
                    Some(sel!(onGrantAccessibilityClicked:)),
                    &NSString::from_str(""),
                )
            };
            unsafe { ax_mi.setTarget(Some(self)) };
            menu.addItem(&ax_mi);
        }

        let tip_mi = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("⌘/⌥+drag down to hide • Drag up to show"),
                None,
                &NSString::from_str(""),
            )
        };
        tip_mi.setEnabled(false);
        menu.addItem(&tip_mi);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let quit_mi = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Quit FeatherBar"),
                Some(sel!(onQuit:)),
                &NSString::from_str("q"),
            )
        };
        unsafe { quit_mi.setTarget(Some(self)) };
        menu.addItem(&quit_mi);

        self.ivars().toggle_item.setMenu(Some(&menu));
        if let Some(btn) = self.ivars().toggle_item.button(mtm) {
            unsafe { btn.performClick(None) };
        }
        self.ivars().toggle_item.setMenu(None);
    }
}

/// Custom Retina-crisp macOS template vector icon for FeatherBar:
/// - Closed (`filled = false`): airy geometric feather quill outline
/// - Open   (`filled = true`):  solid silhouette with negative-space center rachis
fn make_feather_menubar_icon(filled: bool) -> Retained<NSImage> {
    let size = CGSize::new(18.0, 18.0);
    let handler = RcBlock::new(move |_dst: CGRect| -> objc2::runtime::Bool {
        let body = NSBezierPath::bezierPath();
        body.moveToPoint(CGPoint::new(4.3, 4.5));
        body.curveToPoint_controlPoint1_controlPoint2(
            CGPoint::new(9.8, 14.0),
            CGPoint::new(3.7, 8.8),
            CGPoint::new(6.1, 12.6),
        );
        body.lineToPoint(CGPoint::new(9.9, 11.4));
        body.lineToPoint(CGPoint::new(11.8, 14.8));
        body.curveToPoint_controlPoint1_controlPoint2(
            CGPoint::new(16.0, 15.8),
            CGPoint::new(13.3, 15.5),
            CGPoint::new(14.8, 15.9),
        );
        body.curveToPoint_controlPoint1_controlPoint2(
            CGPoint::new(13.1, 7.7),
            CGPoint::new(16.0, 12.5),
            CGPoint::new(15.0, 9.7),
        );
        body.curveToPoint_controlPoint1_controlPoint2(
            CGPoint::new(4.3, 4.5),
            CGPoint::new(10.9, 5.4),
            CGPoint::new(7.7, 4.3),
        );
        body.closePath();

        NSColor::blackColor().setStroke();
        NSColor::blackColor().setFill();

        if filled {
            body.fill();

            let tail = NSBezierPath::bezierPath();
            tail.moveToPoint(CGPoint::new(2.0, 2.1));
            tail.lineToPoint(CGPoint::new(5.0, 5.1));
            tail.setLineWidth(1.55);
            tail.setLineCapStyle(NSLineCapStyle::Round);
            tail.stroke();

            let inner_spine = NSBezierPath::bezierPath();
            inner_spine.moveToPoint(CGPoint::new(5.5, 5.6));
            inner_spine.curveToPoint_controlPoint1_controlPoint2(
                CGPoint::new(12.9, 12.8),
                CGPoint::new(7.9, 7.9),
                CGPoint::new(10.5, 10.5),
            );
            inner_spine.setLineWidth(1.15);
            inner_spine.setLineCapStyle(NSLineCapStyle::Round);
            if let Some(ctx) = NSGraphicsContext::currentContext() {
                ctx.setCompositingOperation(NSCompositingOperation::DestinationOut);
                inner_spine.stroke();
                ctx.setCompositingOperation(NSCompositingOperation::SourceOver);
            }
        } else {
            body.setLineWidth(1.4);
            body.setLineJoinStyle(NSLineJoinStyle::Round);
            body.setLineCapStyle(NSLineCapStyle::Round);
            body.stroke();

            let stem = NSBezierPath::bezierPath();
            stem.moveToPoint(CGPoint::new(2.0, 2.1));
            stem.curveToPoint_controlPoint1_controlPoint2(
                CGPoint::new(12.5, 12.5),
                CGPoint::new(5.4, 5.4),
                CGPoint::new(9.2, 9.2),
            );
            stem.setLineWidth(1.3);
            stem.setLineCapStyle(NSLineCapStyle::Round);
            stem.stroke();
        }

        objc2::runtime::Bool::YES
    });

    let img = NSImage::imageWithSize_flipped_drawingHandler(size, false, &handler);
    img.setTemplate(true);
    img
}
