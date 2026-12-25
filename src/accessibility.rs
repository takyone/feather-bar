use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs;
use std::path::Path;
use std::ptr;
use std::time::Instant;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{msg_send, ClassType};
use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFRetained, CFString, CGPoint, CGSize,
};
use objc2_foundation::{
    NSData, NSDictionary, NSPropertyListFormat, NSPropertyListMutabilityOptions,
    NSPropertyListSerialization, NSString,
};

use crate::native_hider::{diag_log, AppIdentity, AppLocation, TrackedRecord};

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
    fn AXUIElementCopyElementAtPosition(
        application: AXUIElementRef,
        x: f32,
        y: f32,
        element: *mut AXUIElementRef,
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

/// Pure-Rust `Send` info for one running process, safe to pass to background AX threads.
#[derive(Debug, Clone)]
pub struct RunningProcessInfo {
    pub pid: i32,
    pub app_name: String,
    pub identity: AppIdentity,
    pub is_helper_or_xpc: bool,
}

/// Snapshot of running processes + `com.apple.MenuBarAgent` PID.
#[derive(Debug, Clone, Default)]
pub struct RunningAppSnapshot {
    pub by_pid: HashMap<i32, RunningProcessInfo>,
    pub agent_pid: Option<i32>,
    pub my_pid: i32,
}

/// An app currently hidden (shown inside FeatherBar's floating bar).
#[derive(Debug, Clone)]
pub struct HiddenAppItem {
    pub identity: AppIdentity,
    pub app_name: String,
    /// Preferred PID for rendering the app's icon in the floating bar (e.g. main `.app` PID).
    pub pid: i32,
    /// All running PIDs that may own this app's menu bar status item (e.g. helper + main app).
    pub menu_item_pids: Vec<i32>,
}

/// A live third-party item currently drawn on macOS's top menu bar (target for ⌘/⌥+drag down).
#[derive(Debug, Clone)]
pub struct VisibleTopItem {
    pub identity: AppIdentity,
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
    pub identity: AppIdentity,
    pub app_name: String,
    pub pid: i32,
    pub is_hidden: bool,
}

/// Result of a live `AXUIElementCopyElementAtPosition` hit-test at `⌘/⌥+MouseDown`.
#[derive(Debug, Clone)]
pub enum LiveHitResult {
    /// Definitely hit a hideable third-party app directly under the cursor.
    Hideable(VisibleTopItem),
    /// Definitely hit FeatherBar itself or an Apple system menu bar item (`com.apple.*`).
    SystemOrSelf,
    /// Could not resolve an owning PID directly (e.g. `MenuBarAgent` container or timeout) -> fall back to cache.
    Indeterminate,
}

/// Capture all running processes in <0.5ms on the main thread (Send-safe for background AX queries).
pub fn snapshot_running_apps() -> RunningAppSnapshot {
    let my_pid = std::process::id() as i32;
    let workspace = NSWorkspace::sharedWorkspace();
    let running = workspace.runningApplications();
    let mut by_pid = HashMap::new();
    let mut agent_pid = None;
    let mut parent_bundle_cache: HashMap<String, Option<String>> = HashMap::new();

    for app in running.iter() {
        let pid = app.processIdentifier();
        if pid <= 0 {
            continue;
        }
        let bundle_id = app
            .bundleIdentifier()
            .map(|s| s.to_string())
            .unwrap_or_default();
        if bundle_id == "com.apple.MenuBarAgent" {
            agent_pid = Some(pid);
        }

        let (executable_url, executable_path) = match app.executableURL() {
            Some(url) => {
                let u = url.absoluteString().map(|s| s.to_string());
                let p = url.path().map(|s| s.to_string());
                (u, p)
            }
            None => (None, None),
        };

        let is_helper_or_xpc = executable_path.as_deref().is_some_and(|p| {
            p.contains(".xpc/") || p.contains(".appex/") || p.contains("/XPCServices/")
        });

        let parent_bundle_id = if !bundle_id.starts_with("com.apple.") {
            executable_path
                .as_deref()
                .and_then(|p| resolve_enclosing_app_bundle_id(p, &bundle_id, &mut parent_bundle_cache))
        } else {
            None
        };

        let app_name = app
            .localizedName()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| short_name(&bundle_id));

        by_pid.insert(
            pid,
            RunningProcessInfo {
                pid,
                app_name,
                identity: AppIdentity {
                    bundle_id,
                    executable_url,
                    executable_path,
                    parent_bundle_id,
                    alias_bundle_ids: Vec::new(),
                },
                is_helper_or_xpc,
            },
        );
    }

    RunningAppSnapshot {
        by_pid,
        agent_pid,
        my_pid,
    }
}

/// If `exe_path` belongs to a nested helper `.app` inside an outer `.app` bundle
/// (e.g. `/Applications/Gemini.app/Contents/Helpers/GeminiAppLauncher.app/Contents/MacOS/GeminiAppLauncher`),
/// read the outer `.app/Contents/Info.plist`'s `CFBundleIdentifier`.
fn resolve_enclosing_app_bundle_id(
    exe_path: &str,
    own_bundle_id: &str,
    cache: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    let first_app_idx = exe_path.find(".app/")?;
    let outer_app_root = &exe_path[..first_app_idx + 4];
    let remainder = &exe_path[first_app_idx + 5..];
    // Only treat as a nested helper if there is another `.app/` or `.appex/` inside the outer `.app`
    if !remainder.contains(".app/") && !remainder.contains(".appex/") {
        return None;
    }

    let outer_bid = cache
        .entry(outer_app_root.to_string())
        .or_insert_with(|| read_bundle_id_from_app_dir(outer_app_root))
        .clone()?;

    if !outer_bid.is_empty() && outer_bid != own_bundle_id {
        Some(outer_bid)
    } else {
        None
    }
}

fn read_bundle_id_from_app_dir(app_dir: &str) -> Option<String> {
    let info_plist = Path::new(app_dir).join("Contents/Info.plist");
    let bytes = fs::read(info_plist).ok()?;
    let ns_data = NSData::with_bytes(&bytes);
    let mut fmt = NSPropertyListFormat::BinaryFormat_v1_0;
    let obj = unsafe {
        NSPropertyListSerialization::propertyListWithData_options_format_error(
            &ns_data,
            NSPropertyListMutabilityOptions::Immutable,
            &mut fmt,
        )
        .ok()?
    };
    let is_dict: bool =
        unsafe { msg_send![&*obj, isKindOfClass: NSDictionary::<NSString, AnyObject>::class()] };
    if !is_dict {
        return None;
    }
    let dict: &NSDictionary<NSString, AnyObject> =
        unsafe { &*(Retained::as_ptr(&obj) as *const NSDictionary<NSString, AnyObject>) };
    let key = NSString::from_str("CFBundleIdentifier");
    let val: Option<Retained<AnyObject>> = unsafe { msg_send![dict, objectForKey: &*key] };
    let v = val?;
    let is_str: bool = unsafe { msg_send![&*v, isKindOfClass: NSString::class()] };
    if is_str {
        let s: &NSString = unsafe { &*(Retained::as_ptr(&v) as *const NSString) };
        Some(s.to_string())
    } else {
        None
    }
}

/// Build deduplicated list of running apps that are currently hidden via Native Hiding.
/// Matches BOTH `bundle` and `adhocBinary` records, groups helper launchers under their parent app,
/// and collects all matching `menu_item_pids` so clicking the tile opens the real menu bar popover.
pub fn resolve_hidden_apps(
    records: &[TrackedRecord],
    fallback_hidden_ids: &HashSet<String>,
    snapshot: &RunningAppSnapshot,
) -> Vec<HiddenAppItem> {
    let mut by_canonical: HashMap<String, HiddenAppItem> = HashMap::new();

    if !records.is_empty() {
        // Track canonical IDs that STILL have an allowed (visible) record in macOS's plist
        // (e.g. real `adhocBinary` isAllowed=true alongside a leftover bogus bundle record isAllowed=false).
        let mut still_allowed_canon: HashSet<String> = HashSet::new();
        for rec in records {
            if rec.is_allowed && !rec.is_only_feather_bar_self() {
                if let Some(item) = match_running_processes_for_record(rec, snapshot) {
                    still_allowed_canon.insert(item.identity.canonical_id());
                }
            }
        }

        for rec in records {
            if rec.is_allowed || rec.is_only_feather_bar_self() {
                continue;
            }
            if let Some(item) = match_running_processes_for_record(rec, snapshot) {
                let canon = item.identity.canonical_id();
                if still_allowed_canon.contains(&canon) {
                    continue;
                }
                if let Some(existing) = by_canonical.get_mut(&canon) {
                    for p in item.menu_item_pids {
                        if !existing.menu_item_pids.contains(&p) {
                            existing.menu_item_pids.push(p);
                        }
                    }
                    for a in item.identity.alias_bundle_ids {
                        if !existing.identity.alias_bundle_ids.contains(&a) {
                            existing.identity.alias_bundle_ids.push(a);
                        }
                    }
                    if !item.identity.bundle_id.is_empty()
                        && item.identity.bundle_id != existing.identity.bundle_id
                        && !existing.identity.alias_bundle_ids.contains(&item.identity.bundle_id)
                    {
                        existing.identity.alias_bundle_ids.push(item.identity.bundle_id);
                    }
                } else {
                    by_canonical.insert(canon, item);
                }
            }
        }
    } else {
        // Fallback if plist couldn't be read
        for proc_info in snapshot.by_pid.values() {
            if proc_info.pid == snapshot.my_pid
                || !is_hideable_identity(&proc_info.identity)
                || proc_info.is_helper_or_xpc
            {
                continue;
            }
            let canon = proc_info.identity.canonical_id();
            if fallback_hidden_ids.contains(&proc_info.identity.bundle_id)
                || fallback_hidden_ids.contains(&canon)
            {
                by_canonical.entry(canon).or_insert_with(|| HiddenAppItem {
                    identity: proc_info.identity.clone(),
                    app_name: proc_info.app_name.clone(),
                    pid: proc_info.pid,
                    menu_item_pids: vec![proc_info.pid],
                });
            }
        }
    }

    let mut list: Vec<HiddenAppItem> = by_canonical.into_values().collect();
    list.sort_by(|a, b| a.app_name.to_lowercase().cmp(&b.app_name.to_lowercase()));
    list
}

/// List all running third-party apps tracked by macOS Control Center (including `adhocBinary` apps
/// like Proton Mail Bridge and helper-owned menu bar apps like Gemini).
pub fn resolve_manageable_apps(
    records: &[TrackedRecord],
    snapshot: &RunningAppSnapshot,
) -> Vec<ManageableAppItem> {
    let mut by_canonical: HashMap<String, ManageableAppItem> = HashMap::new();

    for rec in records {
        if rec.is_only_feather_bar_self() {
            continue;
        }
        let Some(matched) = match_running_processes_for_record(rec, snapshot) else {
            continue;
        };
        let canon = matched.identity.canonical_id();
        let is_hidden = !rec.is_allowed;
        match by_canonical.get_mut(&canon) {
            Some(existing) => {
                // Only treat an app as hidden if ALL matching tracked records are hidden
                // (prevents a leftover stale duplicate from masking a still-allowed real record).
                existing.is_hidden = existing.is_hidden && is_hidden;
                for a in matched.identity.alias_bundle_ids {
                    if !existing.identity.alias_bundle_ids.contains(&a) {
                        existing.identity.alias_bundle_ids.push(a);
                    }
                }
                if !matched.identity.bundle_id.is_empty()
                    && matched.identity.bundle_id != existing.identity.bundle_id
                    && !existing.identity.alias_bundle_ids.contains(&matched.identity.bundle_id)
                {
                    existing
                        .identity
                        .alias_bundle_ids
                        .push(matched.identity.bundle_id);
                }
                if existing.identity.executable_path.is_none()
                    && matched.identity.executable_path.is_some()
                {
                    existing.identity.executable_path = matched.identity.executable_path;
                }
                if existing.identity.executable_url.is_none()
                    && matched.identity.executable_url.is_some()
                {
                    existing.identity.executable_url = matched.identity.executable_url;
                }
            }
            None => {
                by_canonical.insert(
                    canon,
                    ManageableAppItem {
                        identity: matched.identity,
                        app_name: matched.app_name,
                        pid: matched.pid,
                        is_hidden,
                    },
                );
            }
        }
    }

    let mut list: Vec<ManageableAppItem> = by_canonical.into_values().collect();
    list.sort_by(|a, b| a.app_name.to_lowercase().cmp(&b.app_name.to_lowercase()));
    list
}

/// Find running processes corresponding to one `TrackedRecord`.
/// Prefers the primary key process (main `.app`) for display name/icon, while putting
/// helper `menuItemLocations` PIDs first in `menu_item_pids` so clicking opens the status item.
fn match_running_processes_for_record(
    rec: &TrackedRecord,
    snapshot: &RunningAppSnapshot,
) -> Option<HiddenAppItem> {
    if let AppLocation::Bundle(ref b) = rec.key {
        if b.starts_with("com.apple.") || b == "com.takyone.feather-bar" {
            return None;
        }
    }

    let mut key_matches: Vec<&RunningProcessInfo> = Vec::new();
    let mut menu_loc_matches: Vec<&RunningProcessInfo> = Vec::new();

    for proc_info in snapshot.by_pid.values() {
        if proc_info.pid == snapshot.my_pid
            || proc_info.is_helper_or_xpc
            || !is_hideable_identity(&proc_info.identity)
        {
            continue;
        }
        if rec.key.matches_identity(&proc_info.identity) {
            key_matches.push(proc_info);
        } else if rec
            .menu_item_locations
            .iter()
            .any(|loc| loc.matches_identity(&proc_info.identity))
        {
            menu_loc_matches.push(proc_info);
        }
    }

    // Prefer a direct non-helper match on `rec.key` for the tile's icon & app name.
    let display_proc = key_matches
        .iter()
        .find(|p| p.identity.parent_bundle_id.is_none())
        .or_else(|| key_matches.first())
        .or_else(|| menu_loc_matches.first())
        .copied()?;

    // Collect menu_item_pids: helper/menu_item_locations processes first (e.g. GeminiAppLauncher),
    // followed by main key processes (e.g. Gemini), deduplicated.
    let mut menu_item_pids = Vec::new();
    for p in menu_loc_matches.iter().chain(key_matches.iter()) {
        if !menu_item_pids.contains(&p.pid) {
            menu_item_pids.push(p.pid);
        }
    }

    // Collect all companion helper bundle IDs (from menuItemLocations) so toggling syncs
    // both the parent record and any leftover standalone helper records.
    let mut alias_bundle_ids = Vec::new();
    for ml in &rec.menu_item_locations {
        if let AppLocation::Bundle(b) = ml {
            if !b.is_empty() && !alias_bundle_ids.contains(b) {
                alias_bundle_ids.push(b.clone());
            }
        }
    }

    // Build canonical identity carrying both bundle_id (from key or display_proc) and executable_path
    // so toggling this item always matches the exact `TrackedRecord` (whether bundle or adhocBinary).
    let identity = match &rec.key {
        AppLocation::Bundle(b) => {
            let parent_bid = display_proc
                .identity
                .parent_bundle_id
                .clone()
                .filter(|p| p != b);
            AppIdentity {
                bundle_id: b.clone(),
                executable_url: display_proc.identity.executable_url.clone(),
                executable_path: display_proc.identity.executable_path.clone(),
                parent_bundle_id: parent_bid,
                alias_bundle_ids,
            }
        }
        AppLocation::AdhocBinary(u) => AppIdentity {
            bundle_id: display_proc.identity.bundle_id.clone(),
            executable_url: Some(u.clone()),
            executable_path: display_proc
                .identity
                .executable_path
                .clone()
                .or_else(|| Some(crate::native_hider::normalize_file_url_to_path(u))),
            parent_bundle_id: display_proc.identity.parent_bundle_id.clone(),
            alias_bundle_ids,
        },
    };

    Some(HiddenAppItem {
        identity,
        app_name: display_proc.app_name.clone(),
        pid: display_proc.pid,
        menu_item_pids,
    })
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

/// Resolve the real owning PID of a MenuBarAgent AX child element (checks element, first child, or parent).
fn resolve_owner_pid_from_ax(el: AXUIElementRef, agent_pid: i32) -> i32 {
    let pid = ax_element_pid(el).unwrap_or(agent_pid);
    if pid != agent_pid {
        return pid;
    }
    if let Some(children_arr) = copy_ax_attr(el, "AXChildren") {
        let count = unsafe { CFArrayGetCount(children_arr.as_ptr() as *const CFArray) };
        for i in 0..count.min(3) {
            let raw_c = unsafe { CFArrayGetValueAtIndex(children_arr.as_ptr() as *const CFArray, i) };
            if let Some(c_pid) = ax_element_pid(raw_c) {
                if c_pid != agent_pid {
                    return c_pid;
                }
            }
        }
    }
    if let Some(parent) = copy_ax_attr(el, "AXParent") {
        if let Some(p_pid) = ax_element_pid(parent.as_ptr()) {
            if p_pid != agent_pid {
                return p_pid;
            }
        }
    }
    agent_pid
}

/// Fast live hit-test at exact cursor `(cg_pt.x, cg_pt.y)` inside `com.apple.MenuBarAgent`.
/// Uses a tight 40ms AX timeout so it never stalls `CGEventTap`, and remains pixel-accurate even
/// mid-animation or immediately after another icon slides out of the menu bar!
pub fn hit_test_top_bar_item_at(
    cg_pt: CGPoint,
    snapshot: &RunningAppSnapshot,
) -> LiveHitResult {
    let Some(apid) = snapshot.agent_pid else {
        return LiveHitResult::Indeterminate;
    };
    let Some(agent_el) = (unsafe { AxRef::from_owned(AXUIElementCreateApplication(apid)) }) else {
        return LiveHitResult::Indeterminate;
    };
    unsafe { AXUIElementSetMessagingTimeout(agent_el.as_ptr(), 0.04) };

    let mut raw_hit: AXUIElementRef = ptr::null();
    let err = unsafe {
        AXUIElementCopyElementAtPosition(
            agent_el.as_ptr(),
            cg_pt.x as f32,
            cg_pt.y as f32,
            &mut raw_hit,
        )
    };
    if err != K_AX_ERROR_SUCCESS || raw_hit.is_null() {
        return LiveHitResult::Indeterminate;
    }
    let Some(hit_ref) = (unsafe { AxRef::from_owned(raw_hit) }) else {
        return LiveHitResult::Indeterminate;
    };

    let owner_pid = resolve_owner_pid_from_ax(hit_ref.as_ptr(), apid);
    if owner_pid == apid {
        return LiveHitResult::Indeterminate;
    }
    if owner_pid == snapshot.my_pid {
        return LiveHitResult::SystemOrSelf;
    }
    let Some(proc_info) = snapshot.by_pid.get(&owner_pid) else {
        return LiveHitResult::Indeterminate;
    };
    if !is_hideable_identity(&proc_info.identity) {
        return LiveHitResult::SystemOrSelf;
    }

    let pos = read_ax_position(hit_ref.as_ptr()).unwrap_or(CGPoint::new(cg_pt.x - 12.0, 0.0));
    let sz = read_ax_size(hit_ref.as_ptr()).unwrap_or(CGSize::new(24.0, 24.0));

    LiveHitResult::Hideable(VisibleTopItem {
        identity: proc_info.identity.clone(),
        app_name: proc_info.app_name.clone(),
        pid: owner_pid,
        cg_x: pos.x,
        cg_y: pos.y,
        width: sz.width.max(20.0),
        height: sz.height.max(20.0),
    })
}

/// Read all third-party items currently drawn on macOS 27's top menu bar.
/// Thread-safe: designed to run off the main thread using a pre-captured `RunningAppSnapshot`.
pub fn discover_visible_top_bar_items_from_snapshot(
    snapshot: &RunningAppSnapshot,
) -> Vec<VisibleTopItem> {
    if !is_accessibility_trusted() {
        return Vec::new();
    }
    let t0 = Instant::now();
    let mut found: Vec<VisibleTopItem> = Vec::new();
    let mut seen_keys: HashSet<(i32, i32)> = HashSet::new();
    let mut agent_queried_ok = false;

    // 1. Primary path (macOS 27): read MenuBarAgent's bar window children in one shot.
    if let Some(apid) = snapshot.agent_pid {
        if let Some(agent_el) = unsafe { AxRef::from_owned(AXUIElementCreateApplication(apid)) } {
            unsafe { AXUIElementSetMessagingTimeout(agent_el.as_ptr(), 0.12) };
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
                    agent_queried_ok = true;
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

                        let owner_pid = resolve_owner_pid_from_ax(child_ref.as_ptr(), apid);
                        if owner_pid == snapshot.my_pid || owner_pid == apid {
                            continue;
                        }
                        let Some(proc_info) = snapshot.by_pid.get(&owner_pid) else {
                            continue;
                        };
                        if !is_hideable_identity(&proc_info.identity) {
                            continue;
                        }
                        if seen_keys.insert((owner_pid, pos.x.round() as i32)) {
                            found.push(VisibleTopItem {
                                identity: proc_info.identity.clone(),
                                app_name: proc_info.app_name.clone(),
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

    // 2. Fallback ONLY if MenuBarAgent itself could not be queried (NEVER run when MenuBarAgent
    //    answered cleanly with 0 visible 3rd-party items — avoids 1–3s multi-process timeout!).
    if !agent_queried_ok && found.is_empty() {
        for proc_info in snapshot.by_pid.values() {
            if proc_info.pid == snapshot.my_pid
                || proc_info.is_helper_or_xpc
                || !is_hideable_identity(&proc_info.identity)
            {
                continue;
            }
            let Some(app_el) =
                (unsafe { AxRef::from_owned(AXUIElementCreateApplication(proc_info.pid)) })
            else {
                continue;
            };
            unsafe { AXUIElementSetMessagingTimeout(app_el.as_ptr(), 0.05) };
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
                if pos.x >= 0.0
                    && sz.width > 1.0
                    && seen_keys.insert((proc_info.pid, pos.x.round() as i32))
                {
                    found.push(VisibleTopItem {
                        identity: proc_info.identity.clone(),
                        app_name: proc_info.app_name.clone(),
                        pid: proc_info.pid,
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

    let names: Vec<String> = found
        .iter()
        .map(|it| format!("{}@{:.0}", it.identity.canonical_id(), it.cg_x))
        .collect();
    diag_log(&format!(
        "ax_scan in {:.1}ms: agent_ok={} items={} [{}]",
        t0.elapsed().as_secs_f64() * 1000.0,
        agent_queried_ok,
        found.len(),
        names.join(", ")
    ));

    found
}

/// Press any of a hidden app's running menu bar extra processes via Accessibility.
pub fn press_any_app_menu_bar_item(pids: &[i32]) -> bool {
    if !is_accessibility_trusted() {
        return false;
    }
    for &pid in pids {
        if press_app_menu_bar_item(pid) {
            return true;
        }
    }
    false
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

fn is_hideable_identity(id: &AppIdentity) -> bool {
    if id.bundle_id == "com.takyone.feather-bar" || id.bundle_id.starts_with("com.apple.") {
        return false;
    }
    if let Some(ref parent) = id.parent_bundle_id {
        if parent == "com.takyone.feather-bar" || parent.starts_with("com.apple.") {
            return false;
        }
    }
    if id.bundle_id.is_empty() && id.executable_path.is_none() {
        return false;
    }
    true
}

fn short_name(bundle_id: &str) -> String {
    bundle_id
        .rsplit('.')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(bundle_id)
        .to_string()
}
