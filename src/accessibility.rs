use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr;

use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFRetained, CFString, CGPoint, CGSize,
};
use objc2_foundation::NSString;

type AXUIElementRef = *const c_void;
type AXError = i32;
type AXValueType = u32;

const K_AX_ERROR_SUCCESS: AXError = 0;
const K_AX_VALUE_CGPOINT_TYPE: AXValueType = 1;
const K_AX_VALUE_CGSIZE_TYPE: AXValueType = 2;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const CFDictionary) -> bool;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut i32) -> AXError;
    fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_in_seconds: f32) -> AXError;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: *const CFString,
        value: *mut *const c_void,
    ) -> AXError;
    fn AXUIElementPerformAction(element: AXUIElementRef, action: *const CFString) -> AXError;
    fn AXValueGetValue(value: *const c_void, value_type: AXValueType, out: *mut c_void) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
    fn CFArrayGetCount(the_array: *const CFArray) -> isize;
    fn CFArrayGetValueAtIndex(the_array: *const CFArray, idx: isize) -> *const c_void;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const CFDictionary;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
}

pub struct AxRef(*const c_void);

impl AxRef {
    unsafe fn from_owned(ptr: *const c_void) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self(ptr))
        }
    }

    unsafe fn retain(ptr: *const c_void) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            unsafe { CFRetain(ptr) };
            Some(Self(ptr))
        }
    }

    pub fn as_ptr(&self) -> *const c_void {
        self.0
    }
}

impl Drop for AxRef {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

/// An app currently hidden (shown inside FeatherBar's floating bar).
#[derive(Debug, Clone)]
pub struct HiddenAppItem {
    pub bundle_id: String,
    pub app_name: String,
    pub pid: i32,
}

/// A live third-party item currently drawn on macOS's top menu bar (target for ⌘/⌥+drag down).
#[derive(Debug, Clone)]
pub struct VisibleTopItem {
    pub bundle_id: String,
    #[allow(dead_code)]
    pub app_name: String,
    pub pid: i32,
    pub cg_x: f64,
    #[allow(dead_code)]
    pub cg_y: f64,
    pub width: f64,
    #[allow(dead_code)]
    pub height: f64,
}

/// Entry shown in the bulk "Select Apps to Hide" picker.
#[derive(Debug, Clone)]
pub struct ManageableAppItem {
    pub bundle_id: String,
    pub app_name: String,
    pub pid: i32,
    pub is_hidden: bool,
}

/// List all running third-party apps that are tracked by macOS Control Center or currently on the menu bar.
pub fn resolve_manageable_apps(
    tracked: &HashMap<String, bool>,
    visible_top: &[VisibleTopItem],
) -> Vec<ManageableAppItem> {
    let my_pid = std::process::id() as i32;
    let visible_set: HashSet<&str> = visible_top.iter().map(|v| v.bundle_id.as_str()).collect();
    let workspace = NSWorkspace::sharedWorkspace();
    let running = workspace.runningApplications();
    let mut by_bundle: HashMap<String, ManageableAppItem> = HashMap::new();

    for app in running.iter() {
        let pid = app.processIdentifier();
        if pid <= 0 || pid == my_pid {
            continue;
        }
        let Some(bid_ns) = app.bundleIdentifier() else {
            continue;
        };
        let bundle_id = bid_ns.to_string();
        if !is_hideable_third_party_bundle(&bundle_id) {
            continue;
        }
        let is_known = tracked.contains_key(&bundle_id) || visible_set.contains(bundle_id.as_str());
        if !is_known {
            continue;
        }
        let is_hidden = tracked.get(&bundle_id).copied().map(|a| !a).unwrap_or(false);
        let app_name = app
            .localizedName()
            .map(|s| s.to_string())
            .unwrap_or_else(|| short_name(&bundle_id));

        by_bundle
            .entry(bundle_id.clone())
            .or_insert(ManageableAppItem {
                bundle_id,
                app_name,
                pid,
                is_hidden,
            });
    }

    let mut list: Vec<ManageableAppItem> = by_bundle.into_values().collect();
    list.sort_by(|a, b| a.app_name.to_lowercase().cmp(&b.app_name.to_lowercase()));
    list
}

pub fn is_accessibility_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

pub fn prompt_accessibility_permission() {
    unsafe {
        let key = CFString::from_str("AXTrustedCheckOptionPrompt");
        let val = CFBoolean::new(true);
        let keys = [CFRetained::as_ptr(&key).as_ptr() as *const c_void];
        let vals = [val as *const CFBoolean as *const c_void];
        let dict = CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );
        if !dict.is_null() {
            let _ = AXIsProcessTrustedWithOptions(dict);
            CFRelease(dict as *const c_void);
        }
    }
    if let Some(url) = objc2_foundation::NSURL::URLWithString(&NSString::from_str(
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
    )) {
        NSWorkspace::sharedWorkspace().openURL(&url);
    }
}

fn copy_ax_attr(el: AXUIElementRef, attr_name: &str) -> Option<AxRef> {
    let attr = CFString::from_str(attr_name);
    let mut out: *const c_void = ptr::null();
    let err = unsafe {
        AXUIElementCopyAttributeValue(el, CFRetained::as_ptr(&attr).as_ptr(), &mut out)
    };
    if err == K_AX_ERROR_SUCCESS {
        unsafe { AxRef::from_owned(out) }
    } else {
        None
    }
}

fn read_ax_position(el: AXUIElementRef) -> Option<CGPoint> {
    let val = copy_ax_attr(el, "AXPosition")?;
    let mut pt = CGPoint::new(0.0, 0.0);
    let ok = unsafe {
        AXValueGetValue(
            val.as_ptr(),
            K_AX_VALUE_CGPOINT_TYPE,
            &mut pt as *mut CGPoint as *mut c_void,
        )
    };
    if ok { Some(pt) } else { None }
}

fn read_ax_size(el: AXUIElementRef) -> Option<CGSize> {
    let val = copy_ax_attr(el, "AXSize")?;
    let mut sz = CGSize::new(0.0, 0.0);
    let ok = unsafe {
        AXValueGetValue(
            val.as_ptr(),
            K_AX_VALUE_CGSIZE_TYPE,
            &mut sz as *mut CGSize as *mut c_void,
        )
    };
    if ok { Some(sz) } else { None }
}

fn ax_element_pid(el: AXUIElementRef) -> Option<i32> {
    let mut pid: i32 = 0;
    let err = unsafe { AXUIElementGetPid(el, &mut pid) };
    if err == K_AX_ERROR_SUCCESS && pid > 0 {
        Some(pid)
    } else {
        None
    }
}

/// Build list of running apps that are currently hidden via Native Hiding.
pub fn resolve_hidden_apps(hidden_bundle_ids: &HashSet<String>) -> Vec<HiddenAppItem> {
    let my_pid = std::process::id() as i32;
    let workspace = NSWorkspace::sharedWorkspace();
    let running = workspace.runningApplications();
    let mut by_bundle: HashMap<String, HiddenAppItem> = HashMap::new();

    for app in running.iter() {
        let pid = app.processIdentifier();
        if pid <= 0 || pid == my_pid {
            continue;
        }
        let Some(bid_ns) = app.bundleIdentifier() else {
            continue;
        };
        let bundle_id = bid_ns.to_string();
        if bundle_id == "com.takyone.feather-bar" || !hidden_bundle_ids.contains(&bundle_id) {
            continue;
        }
        let app_name = app
            .localizedName()
            .map(|s| s.to_string())
            .unwrap_or_else(|| short_name(&bundle_id));

        by_bundle.entry(bundle_id.clone()).or_insert(HiddenAppItem {
            bundle_id,
            app_name,
            pid,
        });
    }

    let mut list: Vec<HiddenAppItem> = by_bundle.into_values().collect();
    list.sort_by(|a, b| a.app_name.to_lowercase().cmp(&b.app_name.to_lowercase()));
    list
}

/// Read all third-party items currently drawn on macOS 27's top menu bar.
/// Uses `com.apple.MenuBarAgent`'s own window first (single-process fast read on macOS 27),
/// then supplements with direct `AXExtrasMenuBar` lookup if needed.
pub fn discover_visible_top_bar_items() -> Vec<VisibleTopItem> {
    if !is_accessibility_trusted() {
        return Vec::new();
    }

    let my_pid = std::process::id() as i32;
    let workspace = NSWorkspace::sharedWorkspace();
    let running = workspace.runningApplications();

    let mut app_by_pid: HashMap<i32, (String, String)> = HashMap::new();
    let mut agent_pid: Option<i32> = None;

    for app in running.iter() {
        let pid = app.processIdentifier();
        if pid <= 0 {
            continue;
        }
        let bid = app
            .bundleIdentifier()
            .map(|s| s.to_string())
            .unwrap_or_default();
        if bid == "com.apple.MenuBarAgent" {
            agent_pid = Some(pid);
        }
        let name = app
            .localizedName()
            .map(|s| s.to_string())
            .unwrap_or_else(|| short_name(&bid));
        if !bid.is_empty() {
            app_by_pid.insert(pid, (bid, name));
        }
    }

    let mut found: Vec<VisibleTopItem> = Vec::new();
    let mut seen_keys: HashSet<(i32, i32)> = HashSet::new();

    // 1. Primary path (macOS 27): read MenuBarAgent's bar window children in one shot.
    if let Some(apid) = agent_pid {
        if let Some(agent_el) = unsafe { AxRef::from_owned(AXUIElementCreateApplication(apid)) } {
            unsafe { AXUIElementSetMessagingTimeout(agent_el.as_ptr(), 0.15) };
            if let Some(windows_arr) = copy_ax_attr(agent_el.as_ptr(), "AXWindows") {
                let win_count = unsafe { CFArrayGetCount(windows_arr.as_ptr() as *const CFArray) };
                for wi in 0..win_count {
                    let raw_win = unsafe {
                        CFArrayGetValueAtIndex(windows_arr.as_ptr() as *const CFArray, wi)
                    };
                    let Some(win_ref) = (unsafe { AxRef::retain(raw_win) }) else {
                        continue;
                    };
                    let Some(w_pos) = read_ax_position(win_ref.as_ptr()) else {
                        continue;
                    };
                    let Some(w_sz) = read_ax_size(win_ref.as_ptr()) else {
                        continue;
                    };
                    // Match top menu bar strip window (near y=0, thin height, wide width)
                    if w_pos.y > 10.0 || w_sz.height > 60.0 || w_sz.width < 300.0 {
                        continue;
                    }
                    let Some(children_arr) = copy_ax_attr(win_ref.as_ptr(), "AXChildren") else {
                        continue;
                    };
                    let c_count =
                        unsafe { CFArrayGetCount(children_arr.as_ptr() as *const CFArray) };
                    for ci in 0..c_count {
                        let raw_child = unsafe {
                            CFArrayGetValueAtIndex(children_arr.as_ptr() as *const CFArray, ci)
                        };
                        let Some(child_ref) = (unsafe { AxRef::retain(raw_child) }) else {
                            continue;
                        };
                        let Some(pos) = read_ax_position(child_ref.as_ptr()) else {
                            continue;
                        };
                        let sz = read_ax_size(child_ref.as_ptr())
                            .unwrap_or(CGSize::new(24.0, 24.0));
                        if sz.width < 1.0 || pos.x < 0.0 {
                            continue;
                        }

                        // Resolve true owner PID (either child itself or its first nested element)
                        let mut owner_pid = ax_element_pid(child_ref.as_ptr()).unwrap_or(apid);
                        if owner_pid == apid {
                            if let Some(grand_arr) = copy_ax_attr(child_ref.as_ptr(), "AXChildren")
                            {
                                if unsafe {
                                    CFArrayGetCount(grand_arr.as_ptr() as *const CFArray)
                                } > 0
                                {
                                    let raw_g = unsafe {
                                        CFArrayGetValueAtIndex(
                                            grand_arr.as_ptr() as *const CFArray,
                                            0,
                                        )
                                    };
                                    if let Some(g_pid) = ax_element_pid(raw_g) {
                                        owner_pid = g_pid;
                                    }
                                }
                            }
                        }

                        if owner_pid == my_pid || owner_pid == apid {
                            continue;
                        }
                        let Some((bid, name)) = app_by_pid.get(&owner_pid) else {
                            continue;
                        };
                        if !is_hideable_third_party_bundle(bid) {
                            continue;
                        }
                        if seen_keys.insert((owner_pid, pos.x.round() as i32)) {
                            found.push(VisibleTopItem {
                                bundle_id: bid.clone(),
                                app_name: name.clone(),
                                pid: owner_pid,
                                cg_x: pos.x,
                                cg_y: pos.y,
                                width: sz.width,
                                height: sz.height,
                            });
                        }
                    }
                }
            }
        }
    }

    // 2. Fallback / supplement: scan AXExtrasMenuBar of third-party apps if MenuBarAgent returned none.
    if found.is_empty() {
        for (&pid, (bid, name)) in &app_by_pid {
            if pid == my_pid || !is_hideable_third_party_bundle(bid) {
                continue;
            }
            let Some(app_el) = (unsafe { AxRef::from_owned(AXUIElementCreateApplication(pid)) })
            else {
                continue;
            };
            unsafe { AXUIElementSetMessagingTimeout(app_el.as_ptr(), 0.08) };
            let Some(extras) = copy_ax_attr(app_el.as_ptr(), "AXExtrasMenuBar") else {
                continue;
            };
            let Some(children) = copy_ax_attr(extras.as_ptr(), "AXChildren") else {
                continue;
            };
            let count = unsafe { CFArrayGetCount(children.as_ptr() as *const CFArray) };
            for i in 0..count {
                let raw = unsafe { CFArrayGetValueAtIndex(children.as_ptr() as *const CFArray, i) };
                let Some(child_ref) = (unsafe { AxRef::retain(raw) }) else {
                    continue;
                };
                let Some(pos) = read_ax_position(child_ref.as_ptr()) else {
                    continue;
                };
                let sz = read_ax_size(child_ref.as_ptr()).unwrap_or(CGSize::new(24.0, 24.0));
                if pos.x >= 0.0 && sz.width > 1.0 && seen_keys.insert((pid, pos.x.round() as i32)) {
                    found.push(VisibleTopItem {
                        bundle_id: bid.clone(),
                        app_name: name.clone(),
                        pid,
                        cg_x: pos.x,
                        cg_y: pos.y,
                        width: sz.width,
                        height: sz.height,
                    });
                }
            }
        }
    }

    found.sort_by(|a, b| {
        a.cg_x
            .partial_cmp(&b.cg_x)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    found
}

/// Press a running app's menu bar extra via Accessibility (returns true if AX action succeeded).
pub fn press_app_menu_bar_item(pid: i32) -> bool {
    if !is_accessibility_trusted() {
        return false;
    }
    let Some(app_el) = (unsafe { AxRef::from_owned(AXUIElementCreateApplication(pid)) }) else {
        return false;
    };
    unsafe { AXUIElementSetMessagingTimeout(app_el.as_ptr(), 0.25) };
    let Some(extras) = copy_ax_attr(app_el.as_ptr(), "AXExtrasMenuBar") else {
        return false;
    };
    let Some(children) = copy_ax_attr(extras.as_ptr(), "AXChildren") else {
        return false;
    };
    let count = unsafe { CFArrayGetCount(children.as_ptr() as *const CFArray) };
    if count <= 0 {
        return false;
    }
    let raw = unsafe { CFArrayGetValueAtIndex(children.as_ptr() as *const CFArray, 0) };
    if raw.is_null() {
        return false;
    }
    let press = CFString::from_str("AXPress");
    let err = unsafe { AXUIElementPerformAction(raw, CFRetained::as_ptr(&press).as_ptr()) };
    if err == K_AX_ERROR_SUCCESS {
        return true;
    }
    let show = CFString::from_str("AXShowMenu");
    let err2 = unsafe { AXUIElementPerformAction(raw, CFRetained::as_ptr(&show).as_ptr()) };
    err2 == K_AX_ERROR_SUCCESS
}

/// Fallback when AX press isn't available: bring the app to the front.
pub fn activate_app(pid: i32) {
    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        #[allow(deprecated)]
        let _ = app.activateWithOptions(
            objc2_app_kit::NSApplicationActivationOptions::ActivateIgnoringOtherApps,
        );
    }
}

fn is_hideable_third_party_bundle(bundle_id: &str) -> bool {
    !bundle_id.is_empty()
        && bundle_id != "com.takyone.feather-bar"
        && !bundle_id.starts_with("com.apple.")
}

fn short_name(bundle_id: &str) -> String {
    bundle_id
        .rsplit('.')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(bundle_id)
        .to_string()
}
