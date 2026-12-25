use std::cell::{Cell, RefCell};

use objc2::rc::{Retained, Weak};
use objc2::runtime::Sel;
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSButton, NSColor, NSEvent, NSFont, NSImage, NSImageScaling, NSImageView,
    NSPanel, NSRunningApplication, NSScreen, NSTextAlignment, NSTextField, NSTrackingArea,
    NSTrackingAreaOptions, NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial,
    NSVisualEffectState, NSVisualEffectView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSObject, NSObjectProtocol, NSString};
use objc2_quartz_core::CATransaction;

use crate::accessibility::{HiddenAppItem, ManageableAppItem};

const TILE_SIZE: f64 = 36.0;
const TILE_GAP: f64 = 6.0;
const PADDING_X: f64 = 11.0;
const PADDING_Y: f64 = 9.0;
const MAX_PER_ROW: usize = 10;
const UTILITY_W: f64 = 38.0; // divider + gear only
const BANNER_H: f64 = 24.0;
const DRAG_THRESHOLD: f64 = 5.0;

pub struct HoverTileIvars {
    hovered: Cell<bool>,
    highlighted: Cell<bool>,
}

define_class!(
    #[unsafe(super(NSButton))]
    #[thread_kind = MainThreadOnly]
    #[ivars = HoverTileIvars]
    pub struct HoverTileButton;

    unsafe impl NSObjectProtocol for HoverTileButton {}

    impl HoverTileButton {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {
            self.ivars().hovered.set(true);
            self.update_style();
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.ivars().hovered.set(false);
            self.update_style();
        }
    }
);

impl HoverTileButton {
    pub fn new(mtm: MainThreadMarker, frame: CGRect) -> Retained<Self> {
        Self::new_styled(mtm, frame, false)
    }

    pub fn new_styled(mtm: MainThreadMarker, frame: CGRect, highlighted: bool) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(HoverTileIvars {
            hovered: Cell::new(false),
            highlighted: Cell::new(highlighted),
        });
        let btn: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        btn.setBordered(false);
        btn.setWantsLayer(true);
        btn.setImageScaling(NSImageScaling::ScaleProportionallyDown);

        if let Some(layer) = btn.layer() {
            layer.setCornerRadius(8.0);
            layer.setMasksToBounds(true);
        }
        btn.update_style();

        let opts = NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::ActiveAlways
            | NSTrackingAreaOptions::InVisibleRect;
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                mtm.alloc(),
                btn.bounds(),
                opts,
                Some(&btn),
                None,
            )
        };
        btn.addTrackingArea(&area);
        btn
    }

    fn update_style(&self) {
        if let Some(layer) = self.layer() {
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            if self.ivars().highlighted.get() {
                let bg =
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.24, 0.78, 0.96, 0.22).CGColor();
                let border =
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.38, 0.88, 1.0, 0.70).CGColor();
                layer.setBackgroundColor(Some(&bg));
                layer.setBorderWidth(1.0);
                layer.setBorderColor(Some(&border));
            } else if self.ivars().hovered.get() {
                let bg = NSColor::colorWithCalibratedWhite_alpha(1.0, 0.14).CGColor();
                layer.setBackgroundColor(Some(&bg));
                layer.setBorderWidth(0.0);
            } else {
                layer.setBackgroundColor(None);
                layer.setBorderWidth(0.0);
            }
            CATransaction::commit();
        }
    }
}

/// Interactive floating bar icon tile: click to open app item, drag up to top menu bar to show permanently.
pub struct DraggableTileIvars {
    item_index: Cell<usize>,
    pid: Cell<i32>,
    hovered: Cell<bool>,
    dragging: Cell<bool>,
    down_screen: Cell<CGPoint>,
    last_screen: Cell<CGPoint>,
    controller: RefCell<Option<Weak<NSObject>>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DraggableTileIvars]
    pub struct DraggableTileView;

    unsafe impl NSObjectProtocol for DraggableTileView {}

    impl DraggableTileView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(hitTest:))]
        fn hit_test(&self, point: CGPoint) -> *mut NSView {
            let f = self.frame();
            if point.x >= f.origin.x
                && point.x <= f.origin.x + f.size.width
                && point.y >= f.origin.y
                && point.y <= f.origin.y + f.size.height
            {
                self as *const Self as *mut NSView
            } else {
                std::ptr::null_mut()
            }
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {
            if self.ivars().dragging.get() {
                return;
            }
            self.ivars().hovered.set(true);
            self.refresh_style();
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            if self.ivars().dragging.get() {
                return;
            }
            self.ivars().hovered.set(false);
            self.refresh_style();
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _event: &NSEvent) {
            let screen_pt = NSEvent::mouseLocation();
            self.ivars().dragging.set(false);
            self.ivars().down_screen.set(screen_pt);
            self.ivars().last_screen.set(screen_pt);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, _event: &NSEvent) {
            let screen_pt = NSEvent::mouseLocation();
            let start = self.ivars().down_screen.get();
            let dx = screen_pt.x - start.x;
            let dy = screen_pt.y - start.y;

            self.ivars().last_screen.set(screen_pt);

            if !self.ivars().dragging.get() {
                if (dx * dx + dy * dy).sqrt() < DRAG_THRESHOLD {
                    return;
                }
                self.ivars().dragging.set(true);
                self.refresh_style();
                self.notify_controller(sel!(onTileDragStarted:));
            }
            self.notify_controller(sel!(onTileDragMoved:));
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            self.ivars().last_screen.set(NSEvent::mouseLocation());

            if self.ivars().dragging.get() {
                self.ivars().dragging.set(false);
                self.ivars().hovered.set(false);
                self.refresh_style();
                self.notify_controller(sel!(onTileDropped:));
            } else {
                self.notify_controller(sel!(onPanelItemClicked:));
            }
        }
    }
);

impl DraggableTileView {
    pub fn new(
        mtm: MainThreadMarker,
        frame: CGRect,
        item_index: usize,
        item: &HiddenAppItem,
        controller: &NSObject,
    ) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(DraggableTileIvars {
            item_index: Cell::new(item_index),
            pid: Cell::new(item.pid),
            hovered: Cell::new(false),
            dragging: Cell::new(false),
            down_screen: Cell::new(CGPoint::new(0.0, 0.0)),
            last_screen: Cell::new(CGPoint::new(0.0, 0.0)),
            controller: RefCell::new(Some(Weak::new(controller))),
        });
        let tile: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        tile.setWantsLayer(true);

        let tip = format!(
            "{}\nClick to open • Drag up to menu bar to show",
            item.app_name
        );
        tile.setToolTip(Some(&NSString::from_str(&tip)));

        if let Some(layer) = tile.layer() {
            layer.setCornerRadius(9.0);
            layer.setMasksToBounds(true);
        }

        let icon_view = NSImageView::initWithFrame(
            mtm.alloc(),
            CGRect::new(
                CGPoint::new((TILE_SIZE - 22.0) / 2.0, (TILE_SIZE - 22.0) / 2.0),
                CGSize::new(22.0, 22.0),
            ),
        );
        icon_view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        if let Some(running) = NSRunningApplication::runningApplicationWithProcessIdentifier(item.pid)
        {
            if let Some(icon) = running.icon() {
                icon_view.setImage(Some(&icon));
            }
        }
        tile.addSubview(&icon_view);

        let opts = NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::ActiveAlways
            | NSTrackingAreaOptions::InVisibleRect;
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                mtm.alloc(),
                tile.bounds(),
                opts,
                Some(&tile),
                None,
            )
        };
        tile.addTrackingArea(&area);
        tile
    }

    pub fn item_index(&self) -> usize {
        self.ivars().item_index.get()
    }

    pub fn pid(&self) -> i32 {
        self.ivars().pid.get()
    }

    pub fn last_screen_point(&self) -> CGPoint {
        self.ivars().last_screen.get()
    }

    fn refresh_style(&self) {
        if let Some(layer) = self.layer() {
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            if self.ivars().dragging.get() {
                let bg = NSColor::colorWithCalibratedWhite_alpha(1.0, 0.06).CGColor();
                layer.setBackgroundColor(Some(&bg));
                self.setAlphaValue(0.30);
            } else if self.ivars().hovered.get() {
                let bg = NSColor::colorWithCalibratedWhite_alpha(1.0, 0.14).CGColor();
                layer.setBackgroundColor(Some(&bg));
                self.setAlphaValue(1.0);
            } else {
                layer.setBackgroundColor(None);
                self.setAlphaValue(1.0);
            }
            CATransaction::commit();
        }
    }

    fn notify_controller(&self, action: Sel) {
        let target = self
            .ivars()
            .controller
            .borrow()
            .as_ref()
            .and_then(|w| w.load());
        let Some(target) = target else { return };
        unsafe {
            let _: () = msg_send![&*target, performSelector: action, withObject: self];
        }
    }
}

pub struct SetupStatus<'a> {
    pub accessibility_granted: bool,
    pub plist_access_granted: bool,
    pub status_error: Option<&'a str>,
}

/// Pure single-row frosted floating bar (+ optional bulk picker opened via gear menu).
pub struct FloatingBarPanel {
    panel: Retained<NSPanel>,
    effect_view: Retained<NSVisualEffectView>,
    outer_highlighted: Cell<bool>,
}

impl FloatingBarPanel {
    pub fn new(mtm: MainThreadMarker) -> Self {
        let initial_rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(280.0, 54.0));
        let mask = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            initial_rect,
            mask,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setLevel(26);
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(true);
        panel.setHidesOnDeactivate(false);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Transient,
        );

        let effect_view = NSVisualEffectView::initWithFrame(mtm.alloc(), initial_rect);
        effect_view.setMaterial(NSVisualEffectMaterial::HUDWindow);
        effect_view.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
        effect_view.setState(NSVisualEffectState::Active);
        effect_view.setWantsLayer(true);

        if let Some(layer) = effect_view.layer() {
            layer.setCornerRadius(18.0);
            layer.setMasksToBounds(true);
            layer.setBorderWidth(0.75);
            let border = NSColor::colorWithCalibratedWhite_alpha(1.0, 0.18).CGColor();
            layer.setBorderColor(Some(&border));
        }

        panel.setContentView(Some(&effect_view));

        Self {
            panel,
            effect_view,
            outer_highlighted: Cell::new(false),
        }
    }

    pub fn panel_frame(&self) -> CGRect {
        self.panel.frame()
    }

    pub fn hide(&self) {
        self.apply_outer_drop(false, true);
        self.panel.orderOut(None);
    }

    pub fn highlight_outer_drop(&self, active: bool) {
        self.apply_outer_drop(active, false);
    }

    fn apply_outer_drop(&self, active: bool, force: bool) {
        if !force && self.outer_highlighted.get() == active {
            return;
        }
        self.outer_highlighted.set(active);
        if let Some(layer) = self.effect_view.layer() {
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            if active {
                layer.setBorderWidth(1.8);
                let border =
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.24, 0.92, 0.66, 0.95).CGColor();
                layer.setBorderColor(Some(&border));
            } else {
                layer.setBorderWidth(0.75);
                let border = NSColor::colorWithCalibratedWhite_alpha(1.0, 0.18).CGColor();
                layer.setBorderColor(Some(&border));
            }
            CATransaction::commit();
        }
    }

    /// Standard 1-row sleek floating bar showing hidden apps.
    pub fn show(
        &self,
        mtm: MainThreadMarker,
        anchor_rect: CGRect,
        hidden_items: &[HiddenAppItem],
        setup: SetupStatus<'_>,
        target: &NSObject,
    ) {
        let old = self.effect_view.subviews();
        for v in old.iter() {
            v.removeFromSuperview();
        }

        let mut banners: Vec<(&str, Sel)> = Vec::new();
        if !setup.plist_access_granted {
            banners.push((
                "1. Grant Menu Bar App List Access (select plist)  →",
                sel!(onGrantPlistAccessClicked:),
            ));
        }
        if !setup.accessibility_granted {
            banners.push((
                "2. Grant Accessibility (for ⌘/⌥+drag from menu bar)  →",
                sel!(onGrantAccessibilityClicked:),
            ));
        }
        let err_extra = if setup.status_error.is_some() {
            20.0
        } else {
            0.0
        };

        let count = hidden_items.len();
        let cols = count.clamp(1, MAX_PER_ROW);
        let rows = count.max(1).div_ceil(MAX_PER_ROW);

        let min_content_w = if banners.is_empty() { 244.0 } else { 318.0 };
        let icons_w = if count == 0 {
            min_content_w
        } else {
            (cols as f64 * TILE_SIZE + (cols.saturating_sub(1)) as f64 * TILE_GAP)
                .max(if banners.is_empty() { 0.0 } else { min_content_w })
        };
        let panel_w = (PADDING_X * 2.0 + icons_w + UTILITY_W).max(304.0);
        let banners_h = if banners.is_empty() {
            0.0
        } else {
            banners.len() as f64 * (BANNER_H + 2.0) + 4.0
        };
        let icons_h = rows as f64 * TILE_SIZE + (rows.saturating_sub(1)) as f64 * TILE_GAP;
        let panel_h = PADDING_Y * 2.0 + icons_h + banners_h + err_extra;

        self.position_panel(mtm, anchor_rect, panel_w, panel_h);
        let top_y = panel_h - PADDING_Y;

        if hidden_items.is_empty() {
            let empty_text = if setup.plist_access_granted && setup.accessibility_granted {
                "⌘/⌥+drag here, or click ⚙ → Hide All / Select"
            } else {
                "Complete setup below to hide icons natively"
            };
            let empty_lbl = make_label(
                mtm,
                empty_text,
                CGRect::new(
                    CGPoint::new(PADDING_X + 2.0, top_y - TILE_SIZE + 10.0),
                    CGSize::new(panel_w - PADDING_X * 2.0 - UTILITY_W, 16.0),
                ),
                NSFont::systemFontOfSize(11.0),
                NSColor::secondaryLabelColor(),
            );
            self.effect_view.addSubview(&empty_lbl);
        } else {
            for (idx, item) in hidden_items.iter().enumerate() {
                let r = idx / MAX_PER_ROW;
                let c = idx % MAX_PER_ROW;
                let x = PADDING_X + c as f64 * (TILE_SIZE + TILE_GAP);
                let y = top_y - (r + 1) as f64 * TILE_SIZE - r as f64 * TILE_GAP;
                let tile = DraggableTileView::new(
                    mtm,
                    CGRect::new(CGPoint::new(x, y), CGSize::new(TILE_SIZE, TILE_SIZE)),
                    idx,
                    item,
                    target,
                );
                self.effect_view.addSubview(&tile);
            }
        }

        // Hairline vertical divider + Settings gear
        let div_x = panel_w - PADDING_X - UTILITY_W + 6.0;
        let div_y = top_y - TILE_SIZE + 6.0;
        let divider = NSView::initWithFrame(
            mtm.alloc(),
            CGRect::new(CGPoint::new(div_x, div_y), CGSize::new(1.0, TILE_SIZE - 12.0)),
        );
        divider.setWantsLayer(true);
        if let Some(layer) = divider.layer() {
            let c = NSColor::colorWithCalibratedWhite_alpha(1.0, 0.16).CGColor();
            layer.setBackgroundColor(Some(&c));
        }
        self.effect_view.addSubview(&divider);

        let gear_btn = HoverTileButton::new(
            mtm,
            CGRect::new(
                CGPoint::new(div_x + 7.0, top_y - TILE_SIZE + 3.0),
                CGSize::new(28.0, 30.0),
            ),
        );
        if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str("gearshape"),
            Some(&NSString::from_str("Settings & Bulk Actions")),
        ) {
            img.setTemplate(true);
            gear_btn.setImage(Some(&img));
        }
        gear_btn.setToolTip(Some(&NSString::from_str("Hide All / Select Apps / Settings")));
        unsafe {
            gear_btn.setTarget(Some(target));
            gear_btn.setAction(Some(sel!(onPanelSettingsClicked:)));
        }
        self.effect_view.addSubview(&gear_btn);

        let mut cur_y = PADDING_Y + err_extra;
        for (label, action) in banners.into_iter().rev() {
            let btn = HoverTileButton::new(
                mtm,
                CGRect::new(
                    CGPoint::new(PADDING_X, cur_y),
                    CGSize::new(panel_w - PADDING_X * 2.0, BANNER_H),
                ),
            );
            btn.setTitle(&NSString::from_str(label));
            btn.setFont(Some(&NSFont::systemFontOfSize(10.5)));
            btn.setContentTintColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                0.45, 0.88, 1.0, 0.95,
            )));
            unsafe {
                btn.setTarget(Some(target));
                btn.setAction(Some(action));
            }
            self.effect_view.addSubview(&btn);
            cur_y += BANNER_H + 2.0;
        }

        if let Some(err) = setup.status_error {
            let err_lbl = make_label(
                mtm,
                err,
                CGRect::new(
                    CGPoint::new(PADDING_X + 2.0, PADDING_Y - 2.0),
                    CGSize::new(panel_w - PADDING_X * 2.0, 16.0),
                ),
                NSFont::systemFontOfSize(10.0),
                NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 0.65, 0.35, 0.95),
            );
            self.effect_view.addSubview(&err_lbl);
        }

        self.apply_outer_drop(false, true);
        self.panel.orderFrontRegardless();
    }

    /// Bulk multi-select picker opened on-demand from `⚙ → Select Apps to Hide…`.
    /// Lets the user rapidly click apps to toggle Hidden / Visible, or hit Hide All / Show All.
    pub fn show_bulk_picker(
        &self,
        mtm: MainThreadMarker,
        anchor_rect: CGRect,
        apps: &[ManageableAppItem],
        status_error: Option<&str>,
        target: &NSObject,
    ) {
        let old = self.effect_view.subviews();
        for v in old.iter() {
            v.removeFromSuperview();
        }

        let cols = 2usize;
        let chip_w = 166.0;
        let chip_h = 34.0;
        let gap = 7.0;
        let pad = 12.0;
        let header_h = 32.0;
        let err_h = if status_error.is_some() { 20.0 } else { 0.0 };

        let rows = apps.len().max(1).div_ceil(cols);
        let grid_h = rows as f64 * chip_h + (rows.saturating_sub(1)) as f64 * gap;
        let panel_w = pad * 2.0 + cols as f64 * chip_w + (cols - 1) as f64 * gap;
        let panel_h = pad * 2.0 + header_h + 6.0 + grid_h + err_h;

        self.position_panel(mtm, anchor_rect, panel_w, panel_h);

        // Header row: Title + [Hide All] [Show All] [Done]
        let hy = panel_h - pad - header_h + 6.0;
        self.effect_view.addSubview(&make_label(
            mtm,
            "Click apps to hide in bar",
            CGRect::new(CGPoint::new(pad, hy + 4.0), CGSize::new(150.0, 16.0)),
            NSFont::systemFontOfSize_weight(11.5, 0.25),
            NSColor::labelColor(),
        ));

        let hide_all_btn = HoverTileButton::new(
            mtm,
            CGRect::new(CGPoint::new(panel_w - pad - 182.0, hy), CGSize::new(58.0, 24.0)),
        );
        hide_all_btn.setTitle(&NSString::from_str("Hide All"));
        hide_all_btn.setFont(Some(&NSFont::systemFontOfSize(10.5)));
        hide_all_btn.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
        unsafe {
            hide_all_btn.setTarget(Some(target));
            hide_all_btn.setAction(Some(sel!(onBulkHideAllClicked:)));
        }
        self.effect_view.addSubview(&hide_all_btn);

        let show_all_btn = HoverTileButton::new(
            mtm,
            CGRect::new(CGPoint::new(panel_w - pad - 120.0, hy), CGSize::new(62.0, 24.0)),
        );
        show_all_btn.setTitle(&NSString::from_str("Show All"));
        show_all_btn.setFont(Some(&NSFont::systemFontOfSize(10.5)));
        show_all_btn.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
        unsafe {
            show_all_btn.setTarget(Some(target));
            show_all_btn.setAction(Some(sel!(onBulkShowAllClicked:)));
        }
        self.effect_view.addSubview(&show_all_btn);

        let done_btn = HoverTileButton::new_styled(
            mtm,
            CGRect::new(CGPoint::new(panel_w - pad - 56.0, hy), CGSize::new(56.0, 24.0)),
            true,
        );
        done_btn.setTitle(&NSString::from_str("Apply"));
        done_btn.setFont(Some(&NSFont::systemFontOfSize_weight(11.0, 0.25)));
        done_btn.setContentTintColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            0.48, 0.90, 1.0, 1.0,
        )));
        unsafe {
            done_btn.setTarget(Some(target));
            done_btn.setAction(Some(sel!(onBulkPickerDoneClicked:)));
        }
        self.effect_view.addSubview(&done_btn);

        // App toggle chips grid
        let grid_top = panel_h - pad - header_h - 6.0;
        if apps.is_empty() {
            self.effect_view.addSubview(&make_label(
                mtm,
                "No third-party menu bar apps found.",
                CGRect::new(
                    CGPoint::new(pad, grid_top - chip_h + 8.0),
                    CGSize::new(panel_w - pad * 2.0, 18.0),
                ),
                NSFont::systemFontOfSize(11.5),
                NSColor::secondaryLabelColor(),
            ));
        } else {
            for (idx, app) in apps.iter().enumerate() {
                let r = idx / cols;
                let c = idx % cols;
                let x = pad + c as f64 * (chip_w + gap);
                let y = grid_top - (r + 1) as f64 * chip_h - r as f64 * gap;

                let chip = HoverTileButton::new_styled(
                    mtm,
                    CGRect::new(CGPoint::new(x, y), CGSize::new(chip_w, chip_h)),
                    app.is_hidden,
                );
                chip.setTag(idx as isize);
                chip.setAlignment(NSTextAlignment::Left);
                chip.setFont(Some(&NSFont::systemFontOfSize(11.5)));
                let prefix = if app.is_hidden { "✓ " } else { "  " };
                chip.setTitle(&NSString::from_str(&format!("{prefix}{}", app.app_name)));
                let tint = if app.is_hidden {
                    NSColor::labelColor()
                } else {
                    NSColor::secondaryLabelColor()
                };
                chip.setContentTintColor(Some(&tint));

                if let Some(running) =
                    NSRunningApplication::runningApplicationWithProcessIdentifier(app.pid)
                {
                    if let Some(icon) = running.icon() {
                        icon.setSize(CGSize::new(18.0, 18.0));
                        chip.setImage(Some(&icon));
                        chip.setImagePosition(objc2_app_kit::NSCellImagePosition::ImageLeading);
                    }
                }

                unsafe {
                    chip.setTarget(Some(target));
                    chip.setAction(Some(sel!(onBulkAppChipClicked:)));
                }
                self.effect_view.addSubview(&chip);
            }
        }

        if let Some(err) = status_error {
            self.effect_view.addSubview(&make_label(
                mtm,
                err,
                CGRect::new(
                    CGPoint::new(pad, pad - 2.0),
                    CGSize::new(panel_w - pad * 2.0, 16.0),
                ),
                NSFont::systemFontOfSize(10.0),
                NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 0.65, 0.35, 0.95),
            ));
        }

        self.apply_outer_drop(false, true);
        self.panel.orderFrontRegardless();
    }

    fn position_panel(
        &self,
        mtm: MainThreadMarker,
        anchor_rect: CGRect,
        panel_w: f64,
        panel_h: f64,
    ) {
        let screen_frame = NSScreen::mainScreen(mtm)
            .map(|s| s.visibleFrame())
            .unwrap_or_else(|| CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1440.0, 900.0)));

        let desired_x = anchor_rect.origin.x + (anchor_rect.size.width / 2.0) - (panel_w / 2.0);
        let min_x = screen_frame.origin.x + 10.0;
        let max_x = screen_frame.origin.x + screen_frame.size.width - panel_w - 10.0;
        let final_x = desired_x.clamp(min_x, max_x.max(min_x));
        let final_y = (anchor_rect.origin.y - panel_h - 6.0)
            .min(screen_frame.origin.y + screen_frame.size.height - panel_h - 6.0);

        self.panel.setFrame_display(
            CGRect::new(CGPoint::new(final_x, final_y), CGSize::new(panel_w, panel_h)),
            true,
        );
        self.effect_view.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(panel_w, panel_h),
        ));
    }
}

fn make_label(
    mtm: MainThreadMarker,
    text: &str,
    frame: CGRect,
    font: Retained<NSFont>,
    color: Retained<NSColor>,
) -> Retained<NSTextField> {
    let lbl = NSTextField::initWithFrame(mtm.alloc(), frame);
    lbl.setStringValue(&NSString::from_str(text));
    lbl.setBezeled(false);
    lbl.setDrawsBackground(false);
    lbl.setEditable(false);
    lbl.setSelectable(false);
    lbl.setFont(Some(&font));
    lbl.setTextColor(Some(&color));
    lbl.setAlignment(NSTextAlignment::Left);
    lbl
}
