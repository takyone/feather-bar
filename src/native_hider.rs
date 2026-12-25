use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;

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

/// Manages macOS 27 native per-app menu bar visibility via Control Center's `trackedApplications`.
///
/// On macOS 27, `trackedApplications` is a binary plist `NSData` blob encoding Swift's
/// `Dictionary<AppLocation, TrackedApp>` as an alternating flat array `[key0, val0, key1, val1, ...]`:
/// - Key:   `{ "bundle": { "_0": "<bundle_id>" } }` (or `{ "adhocBinary": ... }`)
/// - Value: `{ "location": { "bundle": { "_0": "<bundle_id>" } }, "menuItemLocations": [...], "isAllowed": Bool }`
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

    /// Read all tracked applications `(bundle_id -> isAllowed)` from macOS Control Center plist.
    pub fn read_tracked_apps(&mut self) -> Result<HashMap<String, bool>, String> {
        let Some(path) = self.effective_plist_path() else {
            return Err("Control Center plist path unavailable".to_string());
        };
        let bytes = fs::read(&path)
            .map_err(|e| format!("Cannot read Control Center plist ({e})"))?;

        let (root_dict, _fmt) = parse_plist_dict(&bytes)?;
        let Some((_key_name, tracked_obj)) = find_tracked_applications_entry(&root_dict) else {
            return Ok(HashMap::new());
        };

        let mut map = HashMap::new();
        collect_tracked_from_any(&tracked_obj, &mut map);
        Ok(map)
    }

    /// Convenience helper returning all bundle IDs currently switched off (`isAllowed == false`).
    pub fn read_disabled_bundles(&mut self) -> Result<HashSet<String>, String> {
        let all = self.read_tracked_apps()?;
        Ok(all
            .into_iter()
            .filter_map(|(k, allowed)| if !allowed { Some(k) } else { None })
            .collect())
    }

    /// Update a single app's native menu bar visibility.
    pub fn set_app_allowed(&mut self, bundle_id: &str, allowed: bool) -> Result<(), String> {
        self.set_apps_allowed(&[(bundle_id.to_string(), allowed)])
    }

    /// Batch-update multiple apps' `isAllowed` flags in a single atomic plist + CFPreferences sync.
    pub fn set_apps_allowed(&mut self, updates: &[(String, bool)]) -> Result<(), String> {
        if updates.is_empty() {
            return Ok(());
        }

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

        let updated_val = update_tracked_value_batch(&tracked_obj, updates)?;

        unsafe {
            let k = NSString::from_str(&key_name);
            let _: () = msg_send![&*root_dict, setObject: &*updated_val, forKey: &*k];
        }

        // 1. Primary path: write through CFPreferences so cfprefsd updates memory cache
        //    and notifies MenuBarAgent immediately (sub-100ms) without inode churn.
        let mut cf_sync_ok = false;
        let mtime_before = fs::metadata(&path).and_then(|m| m.modified()).ok();
        if let Some(domain) = control_center_cf_domain() {
            let key_cf = CFString::from_str(&key_name);
            let dom_cf = CFString::from_str(&domain);
            unsafe {
                CFPreferencesSetAppValue(
                    CFRetained::as_ptr(&key_cf).as_ptr(),
                    Retained::as_ptr(&updated_val) as *const c_void,
                    CFRetained::as_ptr(&dom_cf).as_ptr(),
                );
                cf_sync_ok = CFPreferencesAppSynchronize(CFRetained::as_ptr(&dom_cf).as_ptr());
            }
        }

        // 2. Verify disk write or fallback to atomic direct write via user-granted file URL.
        let mtime_after = fs::metadata(&path).and_then(|m| m.modified()).ok();
        let disk_changed = mtime_before.is_some() && mtime_after != mtime_before;
        if !cf_sync_ok || !disk_changed {
            let out_data = serialize_plist(&root_dict, orig_format)?;
            let out_bytes = unsafe { out_data.as_bytes_unchecked() };
            let tmp_path = path.with_extension("plist.feather.tmp");
            let direct_write_ok = fs::write(&tmp_path, out_bytes)
                .and_then(|_| fs::rename(&tmp_path, &path))
                .is_ok();
            if let Some(domain) = control_center_cf_domain() {
                let dom_cf = CFString::from_str(&domain);
                unsafe {
                    let _ = CFPreferencesAppSynchronize(CFRetained::as_ptr(&dom_cf).as_ptr());
                }
            }
            if !direct_write_ok && !cf_sync_ok {
                return Err(
                    "Failed to save Control Center plist (re-grant file access)".to_string(),
                );
            }
        }

        self.last_error = None;
        Ok(())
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

/// Extract `<bundle_id>` from Apple's Codable enum dict:
/// `{ "bundle": { "_0": "<bundle_id>" } }` or `{ "location": { "bundle": { "_0": "<bundle_id>" } } }`.
fn extract_codable_bundle_id(dict: &NSDictionary<NSString, AnyObject>) -> Option<String> {
    // 1. Direct `{ "bundle": { "_0": "..." } }` or `{ "bundle": "..." }`
    let bundle_key = NSString::from_str("bundle");
    let b_val: Option<Retained<AnyObject>> = unsafe { msg_send![dict, objectForKey: &*bundle_key] };
    if let Some(bv) = b_val {
        if is_kind_of::<NSString>(&bv) {
            let s: &NSString = unsafe { &*(Retained::as_ptr(&bv) as *const NSString) };
            return Some(s.to_string());
        }
        if is_kind_of::<NSDictionary>(&bv) {
            let inner: &NSDictionary<NSString, AnyObject> =
                unsafe { &*(Retained::as_ptr(&bv) as *const NSDictionary<NSString, AnyObject>) };
            let zero_key = NSString::from_str("_0");
            let z_val: Option<Retained<AnyObject>> =
                unsafe { msg_send![inner, objectForKey: &*zero_key] };
            if let Some(zv) = z_val {
                if is_kind_of::<NSString>(&zv) {
                    let s: &NSString = unsafe { &*(Retained::as_ptr(&zv) as *const NSString) };
                    return Some(s.to_string());
                }
            }
        }
    }

    // 2. Nested inside `"location": { "bundle": { "_0": "..." } }`
    let loc_key = NSString::from_str("location");
    let loc_val: Option<Retained<AnyObject>> = unsafe { msg_send![dict, objectForKey: &*loc_key] };
    if let Some(lv) = loc_val {
        if is_kind_of::<NSDictionary>(&lv) {
            let loc_dict: &NSDictionary<NSString, AnyObject> =
                unsafe { &*(Retained::as_ptr(&lv) as *const NSDictionary<NSString, AnyObject>) };
            if let Some(bid) = extract_codable_bundle_id(loc_dict) {
                return Some(bid);
            }
        }
    }

    // 3. Plain string keys fallback
    for k in ["bundleIdentifier", "bundleID", "bundleId", "identifier"] {
        let key = NSString::from_str(k);
        let val: Option<Retained<AnyObject>> = unsafe { msg_send![dict, objectForKey: &*key] };
        if let Some(v) = val {
            if is_kind_of::<NSString>(&v) {
                let s: &NSString = unsafe { &*(Retained::as_ptr(&v) as *const NSString) };
                return Some(s.to_string());
            }
        }
    }

    None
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

/// Construct a brand-new macOS 27 Codable pair `[keyDict, valDict]` for an app not yet tracked.
fn make_codable_pair(
    bundle_id: &str,
    allowed: bool,
) -> (
    Retained<NSMutableDictionary<NSString, AnyObject>>,
    Retained<NSMutableDictionary<NSString, AnyObject>>,
) {
    let make_loc = || {
        let inner = NSMutableDictionary::<NSString, AnyObject>::new();
        let zero_k = NSString::from_str("_0");
        let bid_s = NSString::from_str(bundle_id);
        unsafe {
            let _: () = msg_send![&*inner, setObject: &*bid_s, forKey: &*zero_k];
        }
        let loc = NSMutableDictionary::<NSString, AnyObject>::new();
        let bundle_k = NSString::from_str("bundle");
        unsafe {
            let _: () = msg_send![&*loc, setObject: &*inner, forKey: &*bundle_k];
        }
        loc
    };

    let key_dict = make_loc();
    let val_dict = NSMutableDictionary::<NSString, AnyObject>::new();

    let loc_for_val = make_loc();
    let loc_for_arr = make_loc();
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

fn collect_tracked_from_any(obj: &AnyObject, out: &mut HashMap<String, bool>) {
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
            collect_tracked_from_any(&nested, out);
        }
        return;
    }

    if is_kind_of::<NSArray>(obj) {
        let arr: &NSArray<AnyObject> =
            unsafe { &*(obj as *const AnyObject as *const NSArray<AnyObject>) };
        let count = arr.count();

        // Check macOS 27 Swift Codable alternating `[key, value, key, value, ...]` format first.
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
                        if let Some(allowed) = read_is_allowed(v_dict) {
                            matched_pairs = true;
                            if let Some(bid) = extract_codable_bundle_id(k_dict)
                                .or_else(|| extract_codable_bundle_id(v_dict))
                            {
                                out.insert(bid, allowed);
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
            collect_tracked_from_any(&elem, out);
        }
        return;
    }

    if is_kind_of::<NSDictionary>(obj) {
        let dict: &NSDictionary<NSString, AnyObject> =
            unsafe { &*(obj as *const AnyObject as *const NSDictionary<NSString, AnyObject>) };
        if let (Some(bid), Some(allowed)) =
            (extract_codable_bundle_id(dict), read_is_allowed(dict))
        {
            out.insert(bid, allowed);
        }
    }
}

fn update_tracked_value_batch(
    obj: &AnyObject,
    updates: &[(String, bool)],
) -> Result<Retained<AnyObject>, String> {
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

        update_codable_array_batch(&nested_obj, updates)?;
        let new_data = serialize_plist(&nested_obj, nested_fmt)?;
        return Ok(unsafe { Retained::cast_unchecked(new_data) });
    }

    update_codable_array_batch(obj, updates)?;
    let retained: Retained<AnyObject> = unsafe {
        let ptr = obj as *const AnyObject as *mut AnyObject;
        let _: *mut AnyObject = msg_send![ptr, retain];
        Retained::from_raw(ptr).ok_or_else(|| "Failed to retain updated array".to_string())?
    };
    Ok(retained)
}

fn update_codable_array_batch(
    obj: &AnyObject,
    updates: &[(String, bool)],
) -> Result<(), String> {
    if !is_kind_of::<NSArray>(obj) {
        return Err("trackedApplications payload is not a plist array".to_string());
    }

    let arr: &NSMutableArray<AnyObject> =
        unsafe { &*(obj as *const AnyObject as *const NSMutableArray<AnyObject>) };
    let mut pending: HashMap<&str, bool> = updates.iter().map(|(b, a)| (b.as_str(), *a)).collect();
    let count = arr.count();

    // Update existing alternating `[key, val]` pairs in-place (preserving all untouched entries).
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
                    if let Some(bid) = extract_codable_bundle_id(k_dict)
                        .or_else(|| extract_codable_bundle_id(v_dict))
                    {
                        if let Some(new_allowed) = pending.remove(bid.as_str()) {
                            write_is_allowed(v_dict, new_allowed);
                        }
                    }
                }
            }
            i += 2;
        }
    }

    // Append brand-new Codable pairs for any bundle IDs not yet present in the plist.
    for (bid, allowed) in pending {
        let (k_dict, v_dict) = make_codable_pair(bid, allowed);
        unsafe {
            let _: () = msg_send![arr, addObject: &*k_dict];
            let _: () = msg_send![arr, addObject: &*v_dict];
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codable_alternating_bplist_roundtrip_and_batch_update() {
        // Build a realistic macOS 27 nested binary plist payload matching group.com.apple.controlcenter.plist
        let inner = NSMutableArray::<AnyObject>::new();
        for (bid, allowed) in [
            ("jp.naver.line.mac", true),
            ("com.raycast.macos", true),
            ("com.if.Amphetamine", false),
        ] {
            let (k, v) = make_codable_pair(bid, allowed);
            unsafe {
                let _: () = msg_send![&*inner, addObject: &*k];
                let _: () = msg_send![&*inner, addObject: &*v];
            }
        }
        let inner_data = serialize_plist(&inner, NSPropertyListFormat::BinaryFormat_v1_0).unwrap();

        // Read back before updates
        let mut before = HashMap::new();
        collect_tracked_from_any(&inner_data, &mut before);
        assert_eq!(before.get("jp.naver.line.mac"), Some(&true));
        assert_eq!(before.get("com.raycast.macos"), Some(&true));
        assert_eq!(before.get("com.if.Amphetamine"), Some(&false));

        // Batch update: hide LINE, show Amphetamine, and add brand-new app
        let updated = update_tracked_value_batch(
            &inner_data,
            &[
                ("jp.naver.line.mac".to_string(), false),
                ("com.if.Amphetamine".to_string(), true),
                ("io.tailscale.ipn.macos".to_string(), false),
            ],
        )
        .unwrap();

        let mut after = HashMap::new();
        collect_tracked_from_any(&updated, &mut after);
        assert_eq!(after.get("jp.naver.line.mac"), Some(&false));
        assert_eq!(after.get("com.raycast.macos"), Some(&true));
        assert_eq!(after.get("com.if.Amphetamine"), Some(&true));
        assert_eq!(after.get("io.tailscale.ipn.macos"), Some(&false));
    }
}
