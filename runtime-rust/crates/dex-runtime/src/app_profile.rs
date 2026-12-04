//! Lightweight APK native-payload classifier used only for launch guidance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NativeWeight { Light, Medium, Heavy }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppProfile {
    pub weight: NativeWeight,
    pub needs_native: bool,
    pub has_arm64: bool,
    pub arm64_native_bytes: u64,
    pub engines: Vec<String>,
}

pub fn classify(entries: &[(String, u64)]) -> AppProfile {
    let mut needs_native = false;
    let mut has_arm64 = false;
    let mut arm64_native_bytes = 0u64;
    let mut engines = Vec::new();
    for (path, size) in entries {
        let lower = path.to_ascii_lowercase();
        if lower.ends_with(".so") {
            needs_native = true;
            if lower.contains("arm64-v8a") {
                has_arm64 = true;
                arm64_native_bytes = arm64_native_bytes.saturating_add(*size);
                for (prefix, engine) in [("libunity", "unity"), ("libil2cpp", "il2cpp"), ("libflutter", "flutter"), ("libgdx", "gdx"), ("libcocos", "cocos"), ("libgodot", "godot"), ("libue4", "ue4"), ("libmonosgen", "monosgen")] {
                    if lower.rsplit('/').next().unwrap_or("").starts_with(prefix) && !engines.iter().any(|e| e == engine) { engines.push(engine.to_string()); }
                }
            }
        }
    }
    let heavy = !engines.is_empty() || arm64_native_bytes > 20 * 1024 * 1024;
    let weight = if heavy { NativeWeight::Heavy } else if has_arm64 { NativeWeight::Medium } else { NativeWeight::Light };
    AppProfile { weight, needs_native, has_arm64, arm64_native_bytes, engines }
}

pub fn classify_listing(listing: &str) -> AppProfile {
    let entries: Vec<(String, u64)> = listing.lines().filter_map(|line| {
        let (path, size) = line.split_once('\t')?;
        Some((path.to_string(), size.trim().parse::<u64>().ok()?))
    }).collect();
    classify(&entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn classifies_arm64_and_engine_payloads() {
        assert_eq!(classify_listing("lib/arm64-v8a/libx.so\t1000").weight, NativeWeight::Medium);
        assert_eq!(classify_listing("lib/arm64-v8a/libunity.so\t100").weight, NativeWeight::Heavy);
    }
    #[test] fn libmain_alone_is_not_heavy() {
        assert_eq!(classify_listing("lib/arm64-v8a/libmain.so\t100").weight, NativeWeight::Medium);
    }
}
