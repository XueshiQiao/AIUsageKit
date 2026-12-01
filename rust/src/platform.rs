//! Everything that differs by operating system lives here, and nowhere else: where the cache
//! lives, and how other programs hear that it changed. Only macOS is supported today; a Linux
//! port replaces this file (a cache under `$XDG_CACHE_HOME`, and readers watching the file
//! instead of a distributed notification). The provider readers do not change.

use std::path::PathBuf;

pub(crate) fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// `~/Library/Caches/AIUsageKit`: the same folder the Swift package uses
/// (`FileManager.urls(for: .cachesDirectory)` for a non-sandboxed process).
pub fn default_base_directory() -> PathBuf {
    home().join("Library/Caches/AIUsageKit")
}

/// `me.xueshi.AIUsageKit.didUpdate`, object = the provider's raw name. Same name, same object type
/// (a string) as Swift's `DistributedNotificationCenter.postNotificationName(_:object:userInfo:deliverImmediately:)`,
/// so a Swift `AIUsage.observeUpdates` hears a write made here.
pub const DID_UPDATE: &str = "me.xueshi.AIUsageKit.didUpdate";

#[cfg(target_os = "macos")]
mod cf {
    use std::ffi::c_void;
    pub type CFStringRef = *const c_void;
    pub type CFNotificationCenterRef = *const c_void;
    pub const UTF8: u32 = 0x0800_0100;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        pub fn CFNotificationCenterGetDistributedCenter() -> CFNotificationCenterRef;
        pub fn CFNotificationCenterPostNotification(
            center: CFNotificationCenterRef,
            name: CFStringRef,
            object: *const c_void,
            user_info: *const c_void,
            deliver_immediately: u8,
        );
        pub fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            len: isize,
            encoding: u32,
            external: u8,
        ) -> CFStringRef;
        pub fn CFRelease(cf: *const c_void);
    }

    pub fn string(s: &str) -> CFStringRef {
        unsafe { CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as isize, UTF8, 0) }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn post_did_update(object: &str) {
    unsafe {
        let center = cf::CFNotificationCenterGetDistributedCenter();
        let name = cf::string(DID_UPDATE);
        let obj = cf::string(object);
        if !center.is_null() && !name.is_null() && !obj.is_null() {
            cf::CFNotificationCenterPostNotification(center, name, obj, std::ptr::null(), 1);
        }
        if !name.is_null() {
            cf::CFRelease(name);
        }
        if !obj.is_null() {
            cf::CFRelease(obj);
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn post_did_update(_object: &str) {}
