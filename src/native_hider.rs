use std::collections::HashSet;
use std::ffi::c_void;
#[cfg(not(test))]
use std::fs::OpenOptions;
use std::fs;
#[cfg(not(test))]
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;
#[cfg(not(test))]
use std::time::{SystemTime, UNIX_EPOCH};

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{msg_send, ClassType, MainThreadMarker};
use objc2_app_kit::{NSApplication, NSModalResponseOK, NSOpenPanel};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_foundation::{
    NSArray, NSData, NSDictionary, NSMutableArray, NSMutableDictionary, NSNumber,
    NSPropertyListFormat, NSPropertyListMutabilityOptions, NSPropertyListSerialization, NSString,
    NSURLBookmarkCreationOptions, NSURLBookmarkResolutionOptions, NSURL,
};

use crate::config::BarConfig;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFPreferencesSetAppValue(
        key: *const CFString,
        value: *const c_void,
        application_id: *const CFString,
    );
    fn CFPreferencesAppSynchronize(application_id: *const CFString) -> bool;
}

const CONTROL_CENTER_GROUP_REL: &str =
    "Library/Group Containers/group.com.apple.controlcenter/Library/Preferences";
const CONTROL_CENTER_PLIST_NAME: &str = "group.com.apple.controlcenter.plist";

pub fn control_center_prefs_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(CONTROL_CENTER_GROUP_REL))
}

pub fn control_center_plist_path() -> Option<PathBuf> {
    Some(control_center_prefs_dir()?.join(CONTROL_CENTER_PLIST_NAME))
}

fn control_center_cf_domain() -> Option<String> {
    let dir = control_center_prefs_dir()?;
    Some(
        dir.join("group.com.apple.controlcenter")
            .to_string_lossy()
            .into_owned(),
    )
}

/// Lightweight rotating diagnostic logger (`~/Library/Logs/FeatherBar.log`, capped at 64 KB).
pub fn diag_log(msg: &str) {
    #[cfg(test)]
    {
        let _ = msg;
        return;
    }
    #[cfg(not(test))]
    {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        let log_dir = PathBuf::from(home).join("Library/Logs");
        let _ = fs::create_dir_all(&log_dir);
        let path = log_dir.join("FeatherBar.log");
        if let Ok(meta) = fs::metadata(&path) {
            if meta.len() > 65_536 {
                let _ = fs::write(&path, "");
            }
        }
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "[{ts_ms}] {msg}");
        }
    }
}

/// Normalized identity of a running macOS app / menu bar helper.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AppIdentity {
    pub bundle_id: String,
    pub executable_url: Option<String>,
    pub executable_path: Option<String>,
    pub parent_bundle_id: Option<String>,
    /// Optional helper / companion bundle IDs (e.g. `com.google.GeminiMacOS.launcher` under `com.google.GeminiMacOS`).
    pub alias_bundle_ids: Vec<String>,
}

impl AppIdentity {
    pub fn from_bundle_id(bundle_id: impl Into<String>) -> Self {
        Self {
            bundle_id: bundle_id.into(),
            executable_url: None,
            executable_path: None,
            parent_bundle_id: None,
            alias_bundle_ids: Vec::new(),
        }
    }

    pub fn canonical_id(&self) -> String {
        if let Some(ref parent) = self.parent_bundle_id {
            if !parent.is_empty() {
                return parent.clone();
            }
        }
        if !self.bundle_id.is_empty() {
            return self.bundle_id.clone();
        }
        if let Some(ref url) = self.executable_url {
            return format!("adhoc:{url}");
        }
        if let Some(ref p) = self.executable_path {
            return format!("adhoc:file://{p}");
        }
        String::new()
    }
}

/// Swift `AppLocation` enum stored inside macOS 27 `trackedApplications`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AppLocation {
    Bundle(String),
    AdhocBinary(String),
}

impl AppLocation {
    pub fn matches_identity(&self, id: &AppIdentity) -> bool {
        match self {
            AppLocation::Bundle(b) => {
                (!id.bundle_id.is_empty() && b == &id.bundle_id)
                    || id.parent_bundle_id.as_deref() == Some(b.as_str())
                    || id.alias_bundle_ids.iter().any(|a| a == b)
            }
            AppLocation::AdhocBinary(url) => {
                let target_path = normalize_file_url_to_path(url);
                if let Some(ref exe_path) = id.executable_path {
                    if !exe_path.is_empty() && target_path == *exe_path {
                        return true;
                    }
                }
                if let Some(ref exe_url) = id.executable_url {
                    if exe_url == url || normalize_file_url_to_path(exe_url) == target_path {
                        return true;
                    }
                }
                false
            }
        }
    }

    pub fn is_feather_bar_self(&self) -> bool {
        match self {
            AppLocation::Bundle(b) => b == "com.takyone.feather-bar",
            AppLocation::AdhocBinary(u) => {
                let p = normalize_file_url_to_path(u);
                p.ends_with("/feather-bar") || p.contains("FeatherBar.app")
            }
        }
    }
}

/// One decoded `[key, value]` record from `trackedApplications`.
#[derive(Debug, Clone)]
pub struct TrackedRecord {
    pub key: AppLocation,
    pub menu_item_locations: Vec<AppLocation>,
    pub is_allowed: bool,
}

impl TrackedRecord {
    pub fn matches_identity(&self, id: &AppIdentity) -> bool {
        if self.key.matches_identity(id) {
            return true;
        }
        self.menu_item_locations
            .iter()
            .any(|loc| loc.matches_identity(id))
    }

    pub fn is_only_feather_bar_self(&self) -> bool {
        self.key.is_feather_bar_self()
    }
}

/// Outcome of a batch plist update.
#[derive(Debug, Default)]
pub struct BatchUpdateResult {
    /// Apps that were brand-new to `trackedApplications` and initially added as `isAllowed = true`,
    /// requiring a deferred `true -> false` flip so `MenuBarAgent` removes their active icon.
    pub pending_switch_off: Vec<AppIdentity>,
    pub matched_existing: usize,
    pub added_new: usize,
}

/// Manages macOS 27 native per-app menu bar visibility via Control Center's `trackedApplications`.
///
/// On macOS 27, `trackedApplications` is a binary plist `NSData` blob encoding Swift's
/// `Dictionary<AppLocation, TrackedApp>` as an alternating flat array `[key0, val0, key1, val1, ...]`:
/// - Key:   `{ "bundle": { "_0": "<bundle_id>" } }` or `{ "adhocBinary": { "_0": { "relative": "file:///..." } } }`
/// - Value: `{ "location": <AppLocation>, "menuItemLocations": [<AppLocation>, ...], "isAllowed": Bool }`
pub struct NativeHider {
    granted_url: Option<Retained<NSURL>>,
    access_started: bool,
    pub last_error: Option<String>,
}

impl NativeHider {
    pub fn new() -> Self {
        let mut hider = Self {
            granted_url: None,
            access_started: false,
            last_error: None,
        };
        hider.try_restore_bookmark();
        hider
    }

    pub fn has_access(&self) -> bool {
        if let Some(ref url) = self.granted_url {
            if let Some(p) = url.path() {
                if fs::metadata(p.to_string()).is_ok() {
                    return true;
                }
            }
        }
        if let Some(path) = control_center_plist_path() {
            if fs::read(&path).is_ok() {
                return true;
            }
        }
        false
    }

    fn effective_plist_path(&self) -> Option<PathBuf> {
        if let Some(ref url) = self.granted_url {
            if let Some(p) = url.path() {
                return Some(PathBuf::from(p.to_string()));
            }
        }
        control_center_plist_path()
    }

    fn try_restore_bookmark(&mut self) {
        let Some(bm_path) = BarConfig::bookmark_path() else {
            return;
        };
        let Ok(bytes) = fs::read(&bm_path) else {
            return;
        };
        let ns_data = NSData::with_bytes(&bytes);

        let mut is_stale = objc2::runtime::Bool::NO;
        let url_opt = unsafe {
            NSURL::URLByResolvingBookmarkData_options_relativeToURL_bookmarkDataIsStale_error(
                &ns_data,
                NSURLBookmarkResolutionOptions::WithSecurityScope,
                None,
                &mut is_stale,
            )
            .ok()
            .or_else(|| {
                NSURL::URLByResolvingBookmarkData_options_relativeToURL_bookmarkDataIsStale_error(
                    &ns_data,
                    NSURLBookmarkResolutionOptions::empty(),
                    None,
                    &mut is_stale,
                )
                .ok()
            })
        };

        if let Some(url) = url_opt {
            let started = unsafe { url.startAccessingSecurityScopedResource() };
            self.access_started = started;
            self.granted_url = Some(url);
        }
    }

    pub fn request_access(&mut self, mtm: MainThreadMarker) -> bool {
        let panel = NSOpenPanel::openPanel(mtm);
        panel.setTitle(Some(&NSString::from_str(
            "Grant Access to macOS Menu Bar App List",
        )));
        panel.setMessage(Some(&NSString::from_str(
            "Select “group.com.apple.controlcenter.plist” to let FeatherBar hide apps natively (the same switch as System Settings > Menu Bar).",
        )));
        panel.setPrompt(Some(&NSString::from_str("Grant Access")));
        panel.setCanChooseFiles(true);
        panel.setCanChooseDirectories(false);
        panel.setAllowsMultipleSelection(false);
        panel.setShowsHiddenFiles(true);

        if let Some(dir) = control_center_prefs_dir() {
            let dir_url = NSURL::fileURLWithPath_isDirectory(
                &NSString::from_str(&dir.to_string_lossy()),
                true,
            );
            panel.setDirectoryURL(Some(&dir_url));
        }

        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        let response = panel.runModal();
        if response != NSModalResponseOK {
            return false;
        }
        let Some(url) = panel.URL() else {
            return false;
        };

        if self.access_started {
            if let Some(ref old) = self.granted_url {
                unsafe { old.stopAccessingSecurityScopedResource() };
            }
            self.access_started = false;
        }

        if let Some(bm_path) = BarConfig::bookmark_path() {
            if let Some(parent) = bm_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let bm_data = url
                .bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
                    NSURLBookmarkCreationOptions::WithSecurityScope,
                    None,
                    None,
                )
                .ok()
                .or_else(|| {
                    url.bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
                        NSURLBookmarkCreationOptions::empty(),
                        None,
                        None,
                    )
                    .ok()
                });
            if let Some(data) = bm_data {
                let bytes = unsafe { data.as_bytes_unchecked() };
                let _ = fs::write(&bm_path, bytes);
            }
        }

        self.access_started = unsafe { url.startAccessingSecurityScopedResource() };
        self.granted_url = Some(url);
        self.last_error = None;
        self.has_access()
    }

    /// Read all tracked application records (both `bundle` and `adhocBinary`, with `menuItemLocations`).
    pub fn read_tracked_records(&mut self) -> Result<Vec<TrackedRecord>, String> {
        let Some(path) = self.effective_plist_path() else {
            return Err("Control Center plist path unavailable".to_string());
        };
        let bytes = fs::read(&path)
            .map_err(|e| format!("Cannot read Control Center plist ({e})"))?;

        let (root_dict, _fmt) = parse_plist_dict(&bytes)?;
        let Some((_key_name, tracked_obj)) = find_tracked_applications_entry(&root_dict) else {
            return Ok(Vec::new());
        };

        let mut records = Vec::new();
        collect_tracked_records_from_any(&tracked_obj, &mut records);
        Ok(records)
    }

    /// Update a single app's native menu bar visibility.
    pub fn set_app_allowed(
        &mut self,
        identity: &AppIdentity,
        allowed: bool,
    ) -> Result<BatchUpdateResult, String> {
        self.set_apps_allowed_opts(&[(identity.clone(), allowed)], false)
    }

    /// Batch-update multiple apps' `isAllowed` flags in a single atomic plist write + `cfprefsd` notify.
    pub fn set_apps_allowed(
        &mut self,
        updates: &[(AppIdentity, bool)],
    ) -> Result<BatchUpdateResult, String> {
        self.set_apps_allowed_opts(updates, false)
    }

    /// Like `set_apps_allowed`, but when `force_retransition_if_already_false` is true (used when
    /// dragging a still-visible icon off the top menu bar), any matched record that is ALREADY
    /// `isAllowed == false` is flipped to `true` first and queued in `pending_switch_off` so
    /// `MenuBarAgent` observes a real `true -> false` transition.
    pub fn set_apps_allowed_opts(
        &mut self,
        updates: &[(AppIdentity, bool)],
        force_retransition_if_already_false: bool,
    ) -> Result<BatchUpdateResult, String> {
        if updates.is_empty() {
            return Ok(BatchUpdateResult::default());
        }
        let t0 = Instant::now();

        let Some(path) = self.effective_plist_path() else {
            return Err("Control Center plist path unavailable".to_string());
        };
        let bytes = fs::read(&path)
            .map_err(|e| format!("Cannot read Control Center plist ({e})"))?;

        // One-time safety backup before ever modifying.
        if let Some(backup) = BarConfig::backup_plist_path() {
            if !backup.exists() {
                if let Some(parent) = backup.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::write(&backup, &bytes);
            }
        }

        let (root_dict, orig_format) = parse_plist_dict(&bytes)?;
        let Some((key_name, tracked_obj)) = find_tracked_applications_entry(&root_dict) else {
            return Err("No trackedApplications key found in Control Center plist".to_string());
        };

        let (updated_val, result) = update_tracked_value_batch(
            &tracked_obj,
            updates,
            force_retransition_if_already_false,
        )?;

        unsafe {
            let k = NSString::from_str(&key_name);
            let _: () = msg_send![&*root_dict, setObject: &*updated_val, forKey: &*k];
        }

        let out_data = serialize_plist(&root_dict, orig_format)?;
        let out_bytes = unsafe { out_data.as_bytes_unchecked() };

        let cf_sync_ok =
            write_plist_and_notify_cfprefsd(&path, &key_name, &updated_val, out_bytes);
        if !cf_sync_ok {
            let err_msg = "Failed to save Control Center plist (re-grant file access)".to_string();
            diag_log(&format!("set_apps_allowed ERROR: {err_msg}"));
            return Err(err_msg);
        }

        let summary: Vec<String> = updates
            .iter()
            .map(|(id, a)| format!("{}->{}", id.canonical_id(), a))
            .collect();
        diag_log(&format!(
            "set_apps_allowed ok in {:.1}ms: [{}] matched={} added={} pending_off={} cf_sync={}",
            t0.elapsed().as_secs_f64() * 1000.0,
            summary.join(", "),
            result.matched_existing,
            result.added_new,
            result.pending_switch_off.len(),
            cf_sync_ok
        ));

        self.last_error = None;
        Ok(result)
    }

    /// Flip every currently disabled tracked record back to `isAllowed = true`.
    pub fn allow_all_tracked(&mut self) -> Result<usize, String> {
        let records = self.read_tracked_records()?;
        let mut updates = Vec::new();
        for rec in records {
            if !rec.is_allowed && !rec.is_only_feather_bar_self() {
                let id = match rec.key {
                    AppLocation::Bundle(b) => AppIdentity::from_bundle_id(b),
                    AppLocation::AdhocBinary(u) => AppIdentity {
                        bundle_id: String::new(),
                        executable_path: Some(normalize_file_url_to_path(&u)),
                        executable_url: Some(u),
                        parent_bundle_id: None,
                        alias_bundle_ids: Vec::new(),
                    },
                };
                updates.push((id, true));
            }
        }
        let count = updates.len();
        if count > 0 {
            let _ = self.set_apps_allowed(&updates)?;
        }
        Ok(count)
    }
}

impl Drop for NativeHider {
    fn drop(&mut self) {
        if self.access_started {
            if let Some(ref url) = self.granted_url {
                unsafe { url.stopAccessingSecurityScopedResource() };
            }
        }
    }
}

/// Convert a `file:///Applications/Proton%20Mail%20Bridge.app/...` URL into a normalized POSIX path.
pub fn normalize_file_url_to_path(url: &str) -> String {
    let stripped = url.strip_prefix("file://").unwrap_or(url);
    percent_decode(stripped)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_kind_of<T: ClassType>(obj: &AnyObject) -> bool {
    unsafe { msg_send![obj, isKindOfClass: T::class()] }
}

fn parse_plist_dict(
    bytes: &[u8],
) -> Result<(Retained<NSMutableDictionary<NSString, AnyObject>>, NSPropertyListFormat), String> {
    let ns_data = NSData::with_bytes(bytes);
    let mut format = NSPropertyListFormat::BinaryFormat_v1_0;
    let obj = unsafe {
        NSPropertyListSerialization::propertyListWithData_options_format_error(
            &ns_data,
            NSPropertyListMutabilityOptions::MutableContainersAndLeaves,
            &mut format,
        )
        .map_err(|e| format!("Failed to deserialize plist: {e}"))?
    };

    let dict = obj
        .downcast::<NSMutableDictionary>()
        .map_err(|_| "Control Center plist root is not a dictionary".to_string())?;
    let typed: Retained<NSMutableDictionary<NSString, AnyObject>> =
        unsafe { Retained::cast_unchecked(dict) };
    Ok((typed, format))
}

fn serialize_plist(
    obj: &AnyObject,
    format: NSPropertyListFormat,
) -> Result<Retained<NSData>, String> {
    unsafe {
        NSPropertyListSerialization::dataWithPropertyList_format_options_error(obj, format, 0)
            .map_err(|e| format!("Failed to serialize plist: {e}"))
    }
}

fn find_tracked_applications_entry(
    root: &NSMutableDictionary<NSString, AnyObject>,
) -> Option<(String, Retained<AnyObject>)> {
    let keys = root.allKeys();
    for key in keys.iter() {
        let k_str = key.to_string();
        if k_str.eq_ignore_ascii_case("trackedapplications") {
            let val: Option<Retained<AnyObject>> = unsafe { msg_send![root, objectForKey: &*key] };
            if let Some(v) = val {
                return Some((k_str, v));
            }
        }
    }
    None
}

fn get_string_for_key(dict: &NSDictionary<NSString, AnyObject>, key_name: &str) -> Option<String> {
    let key = NSString::from_str(key_name);
    let val: Option<Retained<AnyObject>> = unsafe { msg_send![dict, objectForKey: &*key] };
    let v = val?;
    if is_kind_of::<NSString>(&v) {
        let s: &NSString = unsafe { &*(Retained::as_ptr(&v) as *const NSString) };
        Some(s.to_string())
    } else {
        None
    }
}

/// Extract an `AppLocation` from Apple's Codable enum dict:
/// - `{ "bundle": { "_0": "<bundle_id>" } }`
/// - `{ "adhocBinary": { "_0": { "relative": "file:///..." } } }`
/// - or nested under `{ "location": ... }`
fn extract_codable_location(dict: &NSDictionary<NSString, AnyObject>) -> Option<AppLocation> {
    // 1. Direct `{ "bundle": { "_0": "..." } }` or `{ "bundle": "..." }`
    let bundle_key = NSString::from_str("bundle");
    let b_val: Option<Retained<AnyObject>> = unsafe { msg_send![dict, objectForKey: &*bundle_key] };
    if let Some(bv) = b_val {
        if is_kind_of::<NSString>(&bv) {
            let s: &NSString = unsafe { &*(Retained::as_ptr(&bv) as *const NSString) };
            return Some(AppLocation::Bundle(s.to_string()));
        }
        if is_kind_of::<NSDictionary>(&bv) {
            let inner: &NSDictionary<NSString, AnyObject> =
                unsafe { &*(Retained::as_ptr(&bv) as *const NSDictionary<NSString, AnyObject>) };
            if let Some(bid) = get_string_for_key(inner, "_0") {
                return Some(AppLocation::Bundle(bid));
            }
        }
    }

    // 2. Direct `{ "adhocBinary": { "_0": { "relative": "file:///..." } } }`
    let adhoc_key = NSString::from_str("adhocBinary");
    let a_val: Option<Retained<AnyObject>> = unsafe { msg_send![dict, objectForKey: &*adhoc_key] };
    if let Some(av) = a_val {
        if is_kind_of::<NSString>(&av) {
            let s: &NSString = unsafe { &*(Retained::as_ptr(&av) as *const NSString) };
            return Some(AppLocation::AdhocBinary(s.to_string()));
        }
        if is_kind_of::<NSDictionary>(&av) {
            let inner: &NSDictionary<NSString, AnyObject> =
                unsafe { &*(Retained::as_ptr(&av) as *const NSDictionary<NSString, AnyObject>) };
            let zero_key = NSString::from_str("_0");
            let z_val: Option<Retained<AnyObject>> =
                unsafe { msg_send![inner, objectForKey: &*zero_key] };
            if let Some(zv) = z_val {
                if is_kind_of::<NSString>(&zv) {
                    let s: &NSString = unsafe { &*(Retained::as_ptr(&zv) as *const NSString) };
                    return Some(AppLocation::AdhocBinary(s.to_string()));
                }
                if is_kind_of::<NSDictionary>(&zv) {
                    let url_dict: &NSDictionary<NSString, AnyObject> = unsafe {
                        &*(Retained::as_ptr(&zv) as *const NSDictionary<NSString, AnyObject>)
                    };
                    if let Some(rel) = get_string_for_key(url_dict, "relative") {
                        return Some(AppLocation::AdhocBinary(rel));
                    }
                }
            }
            if let Some(rel) = get_string_for_key(inner, "relative") {
                return Some(AppLocation::AdhocBinary(rel));
            }
        }
    }

    // 3. Nested inside `"location": { ... }`
    let loc_key = NSString::from_str("location");
    let loc_val: Option<Retained<AnyObject>> = unsafe { msg_send![dict, objectForKey: &*loc_key] };
    if let Some(lv) = loc_val {
        if is_kind_of::<NSDictionary>(&lv) {
            let loc_dict: &NSDictionary<NSString, AnyObject> =
                unsafe { &*(Retained::as_ptr(&lv) as *const NSDictionary<NSString, AnyObject>) };
            if let Some(loc) = extract_codable_location(loc_dict) {
                return Some(loc);
            }
        }
    }

    // 4. Plain string keys fallback
    for k in ["bundleIdentifier", "bundleID", "bundleId", "identifier"] {
        if let Some(s) = get_string_for_key(dict, k) {
            return Some(AppLocation::Bundle(s));
        }
    }

    None
}

fn extract_menu_item_locations(val_dict: &NSDictionary<NSString, AnyObject>) -> Vec<AppLocation> {
    let mut out = Vec::new();
    let key = NSString::from_str("menuItemLocations");
    let arr_val: Option<Retained<AnyObject>> = unsafe { msg_send![val_dict, objectForKey: &*key] };
    let Some(av) = arr_val else {
        return out;
    };
    if !is_kind_of::<NSArray>(&av) {
        return out;
    }
    let arr: &NSArray<AnyObject> =
        unsafe { &*(Retained::as_ptr(&av) as *const NSArray<AnyObject>) };
    for elem in arr.iter() {
        if is_kind_of::<NSDictionary>(&elem) {
            let d: &NSDictionary<NSString, AnyObject> =
                unsafe { &*(Retained::as_ptr(&elem) as *const NSDictionary<NSString, AnyObject>) };
            if let Some(loc) = extract_codable_location(d) {
                out.push(loc);
            }
        }
    }
    out
}

fn read_is_allowed(dict: &NSDictionary<NSString, AnyObject>) -> Option<bool> {
    for k in ["isAllowed", "allowed", "enabled"] {
        let key = NSString::from_str(k);
        let val: Option<Retained<AnyObject>> = unsafe { msg_send![dict, objectForKey: &*key] };
        if let Some(v) = val {
            if is_kind_of::<NSNumber>(&v) {
                let num: &NSNumber = unsafe { &*(Retained::as_ptr(&v) as *const NSNumber) };
                return Some(num.boolValue());
            }
        }
    }
    None
}

fn write_is_allowed(dict: &NSMutableDictionary<NSString, AnyObject>, allowed: bool) -> bool {
    for k in ["isAllowed", "allowed", "enabled"] {
        let key = NSString::from_str(k);
        let exists: Option<Retained<AnyObject>> = unsafe { msg_send![dict, objectForKey: &*key] };
        if exists.is_some() {
            let num = NSNumber::new_bool(allowed);
            unsafe {
                let _: () = msg_send![dict, setObject: &*num, forKey: &*key];
            }
            return true;
        }
    }
    false
}

fn make_codable_location_dict(
    loc: &AppLocation,
) -> Retained<NSMutableDictionary<NSString, AnyObject>> {
    match loc {
        AppLocation::Bundle(bundle_id) => {
            let inner = NSMutableDictionary::<NSString, AnyObject>::new();
            let zero_k = NSString::from_str("_0");
            let bid_s = NSString::from_str(bundle_id);
            unsafe {
                let _: () = msg_send![&*inner, setObject: &*bid_s, forKey: &*zero_k];
            }
            let outer = NSMutableDictionary::<NSString, AnyObject>::new();
            let bundle_k = NSString::from_str("bundle");
            unsafe {
                let _: () = msg_send![&*outer, setObject: &*inner, forKey: &*bundle_k];
            }
            outer
        }
        AppLocation::AdhocBinary(file_url) => {
            let url_dict = NSMutableDictionary::<NSString, AnyObject>::new();
            let rel_k = NSString::from_str("relative");
            let url_s = NSString::from_str(file_url);
            unsafe {
                let _: () = msg_send![&*url_dict, setObject: &*url_s, forKey: &*rel_k];
            }
            let inner = NSMutableDictionary::<NSString, AnyObject>::new();
            let zero_k = NSString::from_str("_0");
            unsafe {
                let _: () = msg_send![&*inner, setObject: &*url_dict, forKey: &*zero_k];
            }
            let outer = NSMutableDictionary::<NSString, AnyObject>::new();
            let adhoc_k = NSString::from_str("adhocBinary");
            unsafe {
                let _: () = msg_send![&*outer, setObject: &*inner, forKey: &*adhoc_k];
            }
            outer
        }
    }
}

/// Construct a brand-new macOS 27 Codable pair `[keyDict, valDict]` for an app not yet tracked.
fn make_codable_pair(
    loc: &AppLocation,
    allowed: bool,
) -> (
    Retained<NSMutableDictionary<NSString, AnyObject>>,
    Retained<NSMutableDictionary<NSString, AnyObject>>,
) {
    let key_dict = make_codable_location_dict(loc);
    let val_dict = NSMutableDictionary::<NSString, AnyObject>::new();

    let loc_for_val = make_codable_location_dict(loc);
    let loc_for_arr = make_codable_location_dict(loc);
    let menu_locs = NSMutableArray::<AnyObject>::new();
    unsafe {
        let _: () = msg_send![&*menu_locs, addObject: &*loc_for_arr];
    }
    let allowed_num = NSNumber::new_bool(allowed);

    unsafe {
        let k_loc = NSString::from_str("location");
        let k_menu = NSString::from_str("menuItemLocations");
        let k_allow = NSString::from_str("isAllowed");
        let _: () = msg_send![&*val_dict, setObject: &*loc_for_val, forKey: &*k_loc];
        let _: () = msg_send![&*val_dict, setObject: &*menu_locs, forKey: &*k_menu];
        let _: () = msg_send![&*val_dict, setObject: &*allowed_num, forKey: &*k_allow];
    }

    (key_dict, val_dict)
}

fn collect_tracked_records_from_any(obj: &AnyObject, out: &mut Vec<TrackedRecord>) {
    if is_kind_of::<NSData>(obj) {
        let data: &NSData = unsafe { &*(obj as *const AnyObject as *const NSData) };
        let mut fmt = NSPropertyListFormat::BinaryFormat_v1_0;
        if let Ok(nested) = unsafe {
            NSPropertyListSerialization::propertyListWithData_options_format_error(
                data,
                NSPropertyListMutabilityOptions::Immutable,
                &mut fmt,
            )
        } {
            collect_tracked_records_from_any(&nested, out);
        }
        return;
    }

    if is_kind_of::<NSArray>(obj) {
        let arr: &NSArray<AnyObject> =
            unsafe { &*(obj as *const AnyObject as *const NSArray<AnyObject>) };
        let count = arr.count();

        // macOS 27 Swift Codable alternating `[key, value, key, value, ...]` format.
        let mut matched_pairs = false;
        if count >= 2 && count % 2 == 0 {
            let mut i = 0;
            while i + 1 < count {
                let k_obj: Option<Retained<AnyObject>> =
                    unsafe { msg_send![arr, objectAtIndex: i] };
                let v_obj: Option<Retained<AnyObject>> =
                    unsafe { msg_send![arr, objectAtIndex: i + 1] };
                if let (Some(ko), Some(vo)) = (k_obj, v_obj) {
                    if is_kind_of::<NSDictionary>(&ko) && is_kind_of::<NSDictionary>(&vo) {
                        let k_dict: &NSDictionary<NSString, AnyObject> = unsafe {
                            &*(Retained::as_ptr(&ko) as *const NSDictionary<NSString, AnyObject>)
                        };
                        let v_dict: &NSDictionary<NSString, AnyObject> = unsafe {
                            &*(Retained::as_ptr(&vo) as *const NSDictionary<NSString, AnyObject>)
                        };
                        if let Some(is_allowed) = read_is_allowed(v_dict) {
                            matched_pairs = true;
                            if let Some(key_loc) = extract_codable_location(k_dict)
                                .or_else(|| extract_codable_location(v_dict))
                            {
                                let menu_item_locations = extract_menu_item_locations(v_dict);
                                out.push(TrackedRecord {
                                    key: key_loc,
                                    menu_item_locations,
                                    is_allowed,
                                });
                            }
                        }
                    }
                }
                i += 2;
            }
        }
        if matched_pairs {
            return;
        }

        // Fallback: flat array of record dictionaries
        for elem in arr.iter() {
            collect_tracked_records_from_any(&elem, out);
        }
        return;
    }

    if is_kind_of::<NSDictionary>(obj) {
        let dict: &NSDictionary<NSString, AnyObject> =
            unsafe { &*(obj as *const AnyObject as *const NSDictionary<NSString, AnyObject>) };
        if let (Some(key_loc), Some(is_allowed)) =
            (extract_codable_location(dict), read_is_allowed(dict))
        {
            let menu_item_locations = extract_menu_item_locations(dict);
            out.push(TrackedRecord {
                key: key_loc,
                menu_item_locations,
                is_allowed,
            });
        }
    }
}

/// Proven 3-step macOS 27 sync sequence for `group.com.apple.controlcenter.plist`:
/// 1. `CFPreferencesSetAppValue` + `CFPreferencesAppSynchronize` (primes cfprefsd domain & change notice)
/// 2. Atomic `write(tmp) + rename(tmp, path)` via the user-granted plist URL
/// 3. `CFPreferencesAppSynchronize` so `cfprefsd` reloads disk and delivers `Preferences: changed 'trackedApplications'`
///    to `MenuBarAgent` within ~2ms.
fn write_plist_and_notify_cfprefsd(
    path: &PathBuf,
    key_name: &str,
    updated_val: &AnyObject,
    out_bytes: &[u8],
) -> bool {
    let mut cf_sync_ok = false;
    let mtime_before = fs::metadata(path).and_then(|m| m.modified()).ok();
    if let Some(domain) = control_center_cf_domain() {
        let key_cf = CFString::from_str(key_name);
        let dom_cf = CFString::from_str(&domain);
        unsafe {
            CFPreferencesSetAppValue(
                CFRetained::as_ptr(&key_cf).as_ptr(),
                updated_val as *const AnyObject as *const c_void,
                CFRetained::as_ptr(&dom_cf).as_ptr(),
            );
            cf_sync_ok = CFPreferencesAppSynchronize(CFRetained::as_ptr(&dom_cf).as_ptr());
        }
    }

    let mtime_after = fs::metadata(path).and_then(|m| m.modified()).ok();
    let disk_changed = mtime_before.is_some() && mtime_after != mtime_before;
    let mut direct_write_ok = false;
    let mut sync2_ok = false;
    if !cf_sync_ok || !disk_changed {
        let tmp_path = path.with_extension("plist.feather.tmp");
        direct_write_ok = fs::write(&tmp_path, out_bytes)
            .and_then(|_| fs::rename(&tmp_path, path))
            .or_else(|_| {
                let _ = fs::remove_file(&tmp_path);
                fs::write(path, out_bytes)
            })
            .is_ok();
        if let Some(domain) = control_center_cf_domain() {
            let dom_cf = CFString::from_str(&domain);
            unsafe {
                sync2_ok = CFPreferencesAppSynchronize(CFRetained::as_ptr(&dom_cf).as_ptr());
            }
        }
    }

    diag_log(&format!(
        "write_notify: cf_sync1={} disk_changed={} direct_ok={} sync2={}",
        cf_sync_ok, disk_changed, direct_write_ok, sync2_ok
    ));

    direct_write_ok || cf_sync_ok
}

fn ensure_location_in_menu_items(
    val_dict: &NSMutableDictionary<NSString, AnyObject>,
    existing_locs: &[AppLocation],
    loc: &AppLocation,
) {
    if existing_locs.iter().any(|l| l == loc) {
        return;
    }
    let key = NSString::from_str("menuItemLocations");
    let arr_val: Option<Retained<AnyObject>> = unsafe { msg_send![val_dict, objectForKey: &*key] };
    let new_entry = make_codable_location_dict(loc);
    if let Some(av) = arr_val {
        if is_kind_of::<NSMutableArray>(&av) {
            let arr: &NSMutableArray<AnyObject> =
                unsafe { &*(Retained::as_ptr(&av) as *const NSMutableArray<AnyObject>) };
            unsafe {
                let _: () = msg_send![arr, addObject: &*new_entry];
            }
            return;
        }
    }
    let arr = NSMutableArray::<AnyObject>::new();
    for old in existing_locs {
        let d = make_codable_location_dict(old);
        unsafe {
            let _: () = msg_send![&*arr, addObject: &*d];
        }
    }
    unsafe {
        let _: () = msg_send![&*arr, addObject: &*new_entry];
        let _: () = msg_send![val_dict, setObject: &*arr, forKey: &*key];
    }
}

fn update_tracked_value_batch(
    obj: &AnyObject,
    updates: &[(AppIdentity, bool)],
    force_retransition_if_already_false: bool,
) -> Result<(Retained<AnyObject>, BatchUpdateResult), String> {
    if is_kind_of::<NSData>(obj) {
        let data: &NSData = unsafe { &*(obj as *const AnyObject as *const NSData) };
        let mut nested_fmt = NSPropertyListFormat::BinaryFormat_v1_0;
        let nested_obj = unsafe {
            NSPropertyListSerialization::propertyListWithData_options_format_error(
                data,
                NSPropertyListMutabilityOptions::MutableContainersAndLeaves,
                &mut nested_fmt,
            )
            .map_err(|e| format!("Failed to decode nested trackedApplications plist: {e}"))?
        };

        let result = update_codable_array_batch(
            &nested_obj,
            updates,
            force_retransition_if_already_false,
        )?;
        let new_data = serialize_plist(&nested_obj, nested_fmt)?;
        return Ok((unsafe { Retained::cast_unchecked(new_data) }, result));
    }

    let result = update_codable_array_batch(obj, updates, force_retransition_if_already_false)?;
    let retained: Retained<AnyObject> = unsafe {
        let ptr = obj as *const AnyObject as *mut AnyObject;
        let _: *mut AnyObject = msg_send![ptr, retain];
        Retained::from_raw(ptr).ok_or_else(|| "Failed to retain updated array".to_string())?
    };
    Ok((retained, result))
}

fn update_codable_array_batch(
    obj: &AnyObject,
    updates: &[(AppIdentity, bool)],
    force_retransition_if_already_false: bool,
) -> Result<BatchUpdateResult, String> {
    if !is_kind_of::<NSArray>(obj) {
        return Err("trackedApplications payload is not a plist array".to_string());
    }

    let arr: &NSMutableArray<AnyObject> =
        unsafe { &*(obj as *const AnyObject as *const NSMutableArray<AnyObject>) };
    let count = arr.count();
    let mut matched_update_indices: HashSet<usize> = HashSet::new();
    let mut queued_retransition_indices: HashSet<usize> = HashSet::new();
    let mut matched_keys_log: Vec<String> = Vec::new();
    let mut seen_record_keys: HashSet<AppLocation> = HashSet::new();
    let mut duplicate_pair_starts: Vec<usize> = Vec::new();
    let mut result = BatchUpdateResult::default();

    // Update EVERY existing alternating `[key, val]` pair matching key, location, or menuItemLocations
    // (covers normal bundles, helper launchers like GeminiAppLauncher, AND adhocBinary apps like Proton Mail Bridge).
    // Also detect any exact duplicate keys so Swift's PropertyListDecoder never sees duplicate Dictionary keys.
    if count >= 2 && count % 2 == 0 {
        let mut i = 0;
        while i + 1 < count {
            let k_obj: Option<Retained<AnyObject>> = unsafe { msg_send![arr, objectAtIndex: i] };
            let v_obj: Option<Retained<AnyObject>> =
                unsafe { msg_send![arr, objectAtIndex: i + 1] };
            if let (Some(ko), Some(vo)) = (k_obj, v_obj) {
                if is_kind_of::<NSDictionary>(&ko) && is_kind_of::<NSDictionary>(&vo) {
                    let k_dict: &NSDictionary<NSString, AnyObject> = unsafe {
                        &*(Retained::as_ptr(&ko) as *const NSDictionary<NSString, AnyObject>)
                    };
                    let v_dict: &NSMutableDictionary<NSString, AnyObject> = unsafe {
                        &*(Retained::as_ptr(&vo) as *const NSMutableDictionary<NSString, AnyObject>)
                    };
                    if let Some(key_loc) = extract_codable_location(k_dict)
                        .or_else(|| extract_codable_location(v_dict))
                    {
                        if !seen_record_keys.insert(key_loc.clone()) {
                            duplicate_pair_starts.push(i);
                            i += 2;
                            continue;
                        }
                        let menu_item_locations = extract_menu_item_locations(v_dict);
                        let was_allowed = read_is_allowed(v_dict).unwrap_or(true);
                        let record = TrackedRecord {
                            key: key_loc.clone(),
                            menu_item_locations: menu_item_locations.clone(),
                            is_allowed: was_allowed,
                        };
                        if !record.is_only_feather_bar_self() {
                            for (u_idx, (identity, new_allowed)) in updates.iter().enumerate() {
                                if record.matches_identity(identity) {
                                    // Repair missing self-bundle in menuItemLocations (e.g. Antigravity's
                                    // record originally only listing an old ad-hoc helper).
                                    if matches!(key_loc, AppLocation::Bundle(_))
                                        && !identity.bundle_id.is_empty()
                                    {
                                        ensure_location_in_menu_items(
                                            v_dict,
                                            &menu_item_locations,
                                            &AppLocation::Bundle(identity.bundle_id.clone()),
                                        );
                                    }

                                    let effective_allowed = if !*new_allowed
                                        && !was_allowed
                                        && force_retransition_if_already_false
                                    {
                                        if queued_retransition_indices.insert(u_idx) {
                                            result.pending_switch_off.push(identity.clone());
                                        }
                                        true
                                    } else {
                                        *new_allowed
                                    };

                                    write_is_allowed(v_dict, effective_allowed);
                                    matched_update_indices.insert(u_idx);
                                    matched_keys_log
                                        .push(format!("{:?}({}->{})", key_loc, was_allowed, effective_allowed));
                                }
                            }
                        }
                    }
                }
            }
            i += 2;
        }
    }

    // Remove any exact duplicate `[key, val]` pairs from back to front so indices stay valid.
    for dup_i in duplicate_pair_starts.into_iter().rev() {
        unsafe {
            let _: () = msg_send![arr, removeObjectAtIndex: dup_i + 1];
            let _: () = msg_send![arr, removeObjectAtIndex: dup_i];
        }
    }

    if !matched_keys_log.is_empty() {
        diag_log(&format!("matched_records: [{}]", matched_keys_log.join(", ")));
    }

    result.matched_existing = matched_update_indices.len();

    // Append brand-new Codable pairs for any apps genuinely not yet present in `trackedApplications`.
    // MenuBarAgent only removes an active menu bar icon on a `true -> false` transition, so new
    // records requested as hidden (`allowed == false`) are registered as `true` first and queued
    // for a deferred switch-off.
    let mut added_keys: HashSet<AppLocation> = HashSet::new();
    for (u_idx, (identity, new_allowed)) in updates.iter().enumerate() {
        if matched_update_indices.contains(&u_idx) {
            continue;
        }
        let loc = if let Some(ref parent) = identity.parent_bundle_id {
            if !parent.is_empty() {
                AppLocation::Bundle(parent.clone())
            } else if !identity.bundle_id.is_empty() {
                AppLocation::Bundle(identity.bundle_id.clone())
            } else if let Some(ref url) = identity.executable_url {
                AppLocation::AdhocBinary(url.clone())
            } else {
                continue;
            }
        } else if !identity.bundle_id.is_empty() {
            AppLocation::Bundle(identity.bundle_id.clone())
        } else if let Some(ref url) = identity.executable_url {
            AppLocation::AdhocBinary(url.clone())
        } else {
            continue;
        };

        if !added_keys.insert(loc.clone()) {
            continue;
        }

        let initial_allowed = if !*new_allowed {
            result.pending_switch_off.push(identity.clone());
            true
        } else {
            true
        };
        let (k_dict, v_dict) = make_codable_pair(&loc, initial_allowed);
        unsafe {
            let _: () = msg_send![arr, addObject: &*k_dict];
            let _: () = msg_send![arr, addObject: &*v_dict];
        }
        result.added_new += 1;
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_record_with_menu_locs(
        key: &AppLocation,
        menu_locs: &[AppLocation],
        allowed: bool,
    ) -> (
        Retained<NSMutableDictionary<NSString, AnyObject>>,
        Retained<NSMutableDictionary<NSString, AnyObject>>,
    ) {
        let key_dict = make_codable_location_dict(key);
        let val_dict = NSMutableDictionary::<NSString, AnyObject>::new();
        let loc_for_val = make_codable_location_dict(key);
        let arr = NSMutableArray::<AnyObject>::new();
        for ml in menu_locs {
            let d = make_codable_location_dict(ml);
            unsafe {
                let _: () = msg_send![&*arr, addObject: &*d];
            }
        }
        let allowed_num = NSNumber::new_bool(allowed);
        unsafe {
            let k_loc = NSString::from_str("location");
            let k_menu = NSString::from_str("menuItemLocations");
            let k_allow = NSString::from_str("isAllowed");
            let _: () = msg_send![&*val_dict, setObject: &*loc_for_val, forKey: &*k_loc];
            let _: () = msg_send![&*val_dict, setObject: &*arr, forKey: &*k_menu];
            let _: () = msg_send![&*val_dict, setObject: &*allowed_num, forKey: &*k_allow];
        }
        (key_dict, val_dict)
    }

    #[test]
    fn matches_bundle_helper_menu_item_locations_and_adhoc_binary() {
        let inner = NSMutableArray::<AnyObject>::new();

        // 1. Standard bundle record
        let (k1, v1) = make_codable_pair(&AppLocation::Bundle("jp.naver.line.mac".into()), true);
        // 2. Parent bundle with helper launcher in menuItemLocations (Gemini pattern)
        let (k2, v2) = make_record_with_menu_locs(
            &AppLocation::Bundle("com.google.GeminiMacOS".into()),
            &[
                AppLocation::Bundle("com.google.GeminiMacOS.launcher".into()),
                AppLocation::Bundle("com.google.GeminiMacOS".into()),
            ],
            true,
        );
        // 3. Adhoc binary record with percent-encoded spaces (Proton Mail Bridge pattern)
        let bridge_url =
            "file:///Applications/Proton%20Mail%20Bridge.app/Contents/MacOS/bridge-gui".to_string();
        let (k3, v3) = make_codable_pair(&AppLocation::AdhocBinary(bridge_url.clone()), true);

        for (k, v) in [(k1, v1), (k2, v2), (k3, v3)] {
            unsafe {
                let _: () = msg_send![&*inner, addObject: &*k];
                let _: () = msg_send![&*inner, addObject: &*v];
            }
        }
        let inner_data = serialize_plist(&inner, NSPropertyListFormat::BinaryFormat_v1_0).unwrap();

        // Read all 3 records
        let mut before = Vec::new();
        collect_tracked_records_from_any(&inner_data, &mut before);
        assert_eq!(before.len(), 3);

        // Hide:
        // - Gemini via its helper launcher bundle ID (NOT top-level key!)
        // - Proton Mail Bridge via its bundle ID + executable_path (matching adhocBinary!)
        // - Brand-new untracked app (should enter as isAllowed=true + pending_switch_off!)
        let gemini_helper = AppIdentity {
            bundle_id: "com.google.GeminiMacOS.launcher".into(),
            executable_url: None,
            executable_path: None,
            parent_bundle_id: None,
            alias_bundle_ids: Vec::new(),
        };
        let proton_bridge = AppIdentity {
            bundle_id: "com.protonmail.bridge".into(),
            executable_url: Some(bridge_url.clone()),
            executable_path: Some(
                "/Applications/Proton Mail Bridge.app/Contents/MacOS/bridge-gui".into(),
            ),
            parent_bundle_id: None,
            alias_bundle_ids: Vec::new(),
        };
        let brand_new = AppIdentity::from_bundle_id("com.example.brandnew");

        let (updated, res) = update_tracked_value_batch(
            &inner_data,
            &[
                (gemini_helper, false),
                (proton_bridge, false),
                (brand_new.clone(), false),
            ],
            false,
        )
        .unwrap();

        assert_eq!(res.matched_existing, 2);
        assert_eq!(res.added_new, 1);
        assert_eq!(res.pending_switch_off.len(), 1);
        assert_eq!(res.pending_switch_off[0].bundle_id, "com.example.brandnew");

        let mut after = Vec::new();
        collect_tracked_records_from_any(&updated, &mut after);
        assert_eq!(after.len(), 4);
        assert_eq!(
            after
                .iter()
                .find(|r| r.key == AppLocation::Bundle("jp.naver.line.mac".into()))
                .unwrap()
                .is_allowed,
            true
        );
        assert_eq!(
            after
                .iter()
                .find(|r| r.key == AppLocation::Bundle("com.google.GeminiMacOS".into()))
                .unwrap()
                .is_allowed,
            false
        );
        assert_eq!(
            after
                .iter()
                .find(|r| r.key == AppLocation::AdhocBinary(bridge_url.clone()))
                .unwrap()
                .is_allowed,
            false
        );
        // Brand-new app starts true on pass 1 so MenuBarAgent registers it
        assert_eq!(
            after
                .iter()
                .find(|r| r.key == AppLocation::Bundle("com.example.brandnew".into()))
                .unwrap()
                .is_allowed,
            true
        );

        // Pass 2: flip pending_switch_off to false
        let (updated2, res2) =
            update_tracked_value_batch(&updated, &[(brand_new, false)], false).unwrap();
        assert_eq!(res2.matched_existing, 1);
        assert_eq!(res2.added_new, 0);
        assert!(res2.pending_switch_off.is_empty());

        let mut after2 = Vec::new();
        collect_tracked_records_from_any(&updated2, &mut after2);
        assert_eq!(
            after2
                .iter()
                .find(|r| r.key == AppLocation::Bundle("com.example.brandnew".into()))
                .unwrap()
                .is_allowed,
            false
        );
    }

    #[test]
    fn deduplicates_exact_duplicate_keys_and_updates_antigravity_style_record() {
        let inner = NSMutableArray::<AnyObject>::new();
        let (k1, v1) = make_record_with_menu_locs(
            &AppLocation::Bundle("com.google.antigravity".into()),
            &[AppLocation::AdhocBinary(
                "file:///tmp/FeatherBar.app/Contents/MacOS/feather-bar".into(),
            )],
            true,
        );
        let (k2, v2) = make_codable_pair(&AppLocation::Bundle("com.google.antigravity".into()), false);
        for (k, v) in [(k1, v1), (k2, v2)] {
            unsafe {
                let _: () = msg_send![&*inner, addObject: &*k];
                let _: () = msg_send![&*inner, addObject: &*v];
            }
        }
        let inner_data = serialize_plist(&inner, NSPropertyListFormat::BinaryFormat_v1_0).unwrap();

        let (updated, res) = update_tracked_value_batch(
            &inner_data,
            &[(AppIdentity::from_bundle_id("com.google.antigravity"), false)],
            false,
        )
        .unwrap();
        assert_eq!(res.matched_existing, 1);
        assert_eq!(res.added_new, 0);

        let mut after = Vec::new();
        collect_tracked_records_from_any(&updated, &mut after);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].is_allowed, false);
        assert!(after[0]
            .menu_item_locations
            .contains(&AppLocation::Bundle("com.google.antigravity".into())));

        // Force re-transition when dragging an app that is already false on disk:
        let (retrans, res_rt) = update_tracked_value_batch(
            &updated,
            &[(AppIdentity::from_bundle_id("com.google.antigravity"), false)],
            true,
        )
        .unwrap();
        assert_eq!(res_rt.pending_switch_off.len(), 1);
        let mut after_rt = Vec::new();
        collect_tracked_records_from_any(&retrans, &mut after_rt);
        assert_eq!(after_rt[0].is_allowed, true);
    }
}
