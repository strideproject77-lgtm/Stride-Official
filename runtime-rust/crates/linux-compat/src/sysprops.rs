//! Android system-property surface (`__system_property_get` semantics).
//!
//! One immutable table per runtime, supplied by the integration layer.
//! `default_property_table()` answers a coherent Android 14 Pixel-8-class
//! profile consistent with what the Stride launcher reports to the guest;
//! `get` performs exact-key lookup with first-match-wins precedence.

/// `__system_property_get` name limits (Android `system_properties.h`).
pub const PROP_NAME_MAX: usize = 92;
pub const PROP_VALUE_MAX: usize = 92;

/// Copies `value` into a NUL-terminated guest buffer of `PROP_VALUE_MAX`
/// bytes, returning the value length (0 for unknown properties), exactly
/// like `__system_property_get`'s int return.
pub fn copy_into(table: &[(&str, &str)], key: &str, buffer: &mut [u8; PROP_VALUE_MAX]) -> usize {
    match get(table, key) {
        Some(value) if value.len() < PROP_VALUE_MAX => {
            buffer[..value.len()].copy_from_slice(value.as_bytes());
            buffer[value.len()] = 0;
            value.len()
        }
        _ => 0,
    }
}

/// Exact-key lookup, first match wins.
pub fn get<'a>(table: &'a [(&'a str, &'a str)], key: &str) -> Option<&'a str> {
    table.iter().find(|(name, _)| *name == key).map(|(_, value)| *value)
}

/// The coherent baseline profile: Android 14 on a Pixel-8-class arm64 device.
pub fn default_property_table() -> Vec<(&'static str, &'static str)> {
    vec![
        ("ro.build.version.sdk", "34"),
        ("ro.build.version.release", "14"),
        ("ro.build.version.codename", "REL"),
        ("ro.build.version.security_patch", "2024-05-05"),
        ("ro.build.id", "UD2A.240805.006"),
        ("ro.build.display.id", "UD2A.240805.006"),
        ("ro.build.fingerprint", "google/shiba/shiba:14/UD2A.240805.006/user/release-keys"),
        ("ro.product.brand", "google"),
        ("ro.product.manufacturer", "Google"),
        ("ro.product.model", "Pixel 8"),
        ("ro.product.device", "shiba"),
        ("ro.product.name", "shiba"),
        ("ro.product.cpu.abi", "arm64-v8a"),
        ("ro.product.cpu.abilist", "arm64-v8a,armeabi-v7a,armeabi"),
        ("ro.product.cpu.abilist64", "arm64-v8a"),
        ("ro.product.cpu.abilist32", "armeabi-v7a,armeabi"),
        ("ro.hardware", "shiba"),
        ("ro.board.platform", "zuma"),
        ("ro.arch", "aarch64"),
        ("ro.zygote", "zygote64_32"),
        ("ro.debuggable", "0"),
        ("ro.secure", "1"),
        ("ro.boot.verifiedbootstate", "green"),
        ("ro.boot.flash.locked", "1"),
        ("ro.boot.vbmeta.device_state", "locked"),
        ("ro.crypto.state", "encrypted"),
        ("ro.crypto.type", "file"),
        ("ro.runtime.firstboot", "1700000000000"),
        ("ro.opengles.version", "196610"),
        ("ro.vulkan.apaverse", "0"),
        ("ro.vndk.version", "34"),
        ("ro.build.characteristics", "nosdcard"),
        ("ro.build.user", "android-build"),
        ("ro.build.host", "abfarm-release-2004"),
        ("ro.build.tags", "release-keys"),
        ("ro.build.type", "user"),
        ("ro.build.version.incremental", "202408050006"),
        ("ro.build.version.min_supported_target_sdk", "23"),
        ("dalvik.vm.heapgrowthlimit", "256m"),
        ("dalvik.vm.heapsize", "512m"),
        ("persist.sys.timezone", "UTC"),
        ("persist.sys.locale", "en-US"),
        ("sys.boot_completed", "1"),
        ("vold.decrypt", "trigger_restart_framework"),
        ("init.svc.bootanim", "stopped"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_is_exact_and_first_match_wins() {
        let table = default_property_table();
        assert_eq!(get(&table, "ro.product.model"), Some("Pixel 8"));
        assert_eq!(get(&table, "ro.product.cpu.abi"), Some("arm64-v8a"));
        assert_eq!(get(&table, "does.not.exist"), None);
        assert_eq!(get(&table, ""), None);
        // Case differences are not properties.
        assert_eq!(get(&table, "RO.PRODUCT.MODEL"), None);
    }

    #[test]
    fn copy_into_writes_nul_terminated_value_and_returns_length() {
        let table = default_property_table();
        let mut buffer = [0u8; PROP_VALUE_MAX];
        let length = copy_into(&table, "ro.build.version.sdk", &mut buffer);
        assert_eq!(length, 2);
        assert_eq!(&buffer[..3], b"34\0");
        // Unknown property leaves the buffer untouched and returns 0.
        let mut untouched = [0xEEu8; PROP_VALUE_MAX];
        assert_eq!(copy_into(&table, "missing.key", &mut untouched), 0);
        assert!(untouched.iter().all(|byte| *byte == 0xEE));
    }

    #[test]
    fn values_fit_the_guest_buffer_limit() {
        for (key, value) in default_property_table() {
            assert!(value.len() < PROP_VALUE_MAX, "{key} value too long");
            assert!(key.len() <= PROP_NAME_MAX, "{key} name too long");
        }
    }

    #[test]
    fn profile_is_coherent_android_14_arm64() {
        let table = default_property_table();
        assert_eq!(get(&table, "ro.build.version.sdk"), Some("34"));
        assert_eq!(get(&table, "ro.build.version.release"), Some("14"));
        assert_eq!(get(&table, "ro.product.cpu.abi"), Some("arm64-v8a"));
        assert_eq!(get(&table, "ro.debuggable"), Some("0"));
        assert_eq!(get(&table, "sys.boot_completed"), Some("1"));
    }
}
