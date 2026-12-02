//! `ResTable_config` decoding and Android-style best-configuration selection.
//!
//! A resource ID usually has several candidate values (per language, density,
//! orientation, screen size, API level, ...). `ResourceConfig::matches` removes
//! candidates that cannot apply to the device and `is_better_than` ranks the rest
//! in the same qualifier precedence order the Android framework documents.

/// SDK level used for `-vNN` qualifier selection.
pub const DEFAULT_SDK_VERSION: u16 = 33;

const DENSITY_DEFAULT_ASSUMED: u32 = 160;
const DENSITY_ANY: u16 = 0xfffe;
const DENSITY_NONE: u16 = 0xffff;

/// The device-side values a resource configuration is compared against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceConfig {
    pub language: String,
    pub region: String,
    pub script: String,
    pub orientation: u8,
    pub density_dpi: u16,
    pub width_px: u32,
    pub height_px: u32,
    pub smallest_width_dp: u16,
    pub width_dp: u16,
    pub height_dp: u16,
    /// 1 small, 2 normal, 3 large, 4 xlarge.
    pub screen_size: u8,
    pub screen_long: bool,
    pub night: bool,
    pub sdk_version: u16,
}

impl DeviceConfig {
    pub fn right_to_left(&self) -> bool {
        matches!(self.language.as_str(), "ar" | "fa" | "he" | "iw" | "ur" | "yi" | "ji")
    }
}

/// Decoded `ResTable_config`. Zero in a field means "any".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceConfig {
    pub mcc: u16,
    pub mnc: u16,
    pub language: [u8; 2],
    pub region: [u8; 2],
    pub orientation: u8,
    pub touchscreen: u8,
    pub density: u16,
    pub keyboard: u8,
    pub navigation: u8,
    pub input_flags: u8,
    pub screen_width: u16,
    pub screen_height: u16,
    pub sdk_version: u16,
    pub screen_layout: u8,
    pub ui_mode: u8,
    pub smallest_width_dp: u16,
    pub width_dp: u16,
    pub height_dp: u16,
    pub script: [u8; 4],
    pub variant: [u8; 8],
    pub screen_layout2: u8,
    pub color_mode: u8,
}

/// Unpacks the two-byte language/region encoding, including packed 3-letter codes.
fn unpack_code(packed: [u8; 2], base: u8) -> String {
    if packed == [0, 0] {
        return String::new();
    }
    if packed[0] & 0x80 == 0 {
        return packed.iter().filter(|byte| **byte != 0).map(|byte| *byte as char).collect();
    }
    let first = packed[1] & 0x1f;
    let second = ((packed[1] & 0xe0) >> 5) | ((packed[0] & 0x03) << 3);
    let third = (packed[0] & 0x7c) >> 2;
    [first, second, third].iter().map(|part| (base + part) as char).collect()
}

/// Maps the legacy ISO codes still emitted by Android tooling onto current ones.
fn canonical_language(code: &str) -> &str {
    match code {
        "iw" => "he",
        "in" => "id",
        "ji" => "yi",
        "fil" => "tl",
        other => other,
    }
}

impl ResourceConfig {
    /// Parses a config whose first four bytes are its own size. `bytes` must be
    /// limited to the enclosing type-chunk header.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 4 {
            return None;
        }
        let size = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        if size < 4 || size > bytes.len() {
            return None;
        }
        let bytes = &bytes[..size];
        let byte = |at: usize| bytes.get(at).copied().unwrap_or(0);
        let word = |at: usize| u16::from_le_bytes([byte(at), byte(at + 1)]);
        let mut script = [0u8; 4];
        let mut variant = [0u8; 8];
        for (index, slot) in script.iter_mut().enumerate() {
            *slot = byte(36 + index);
        }
        for (index, slot) in variant.iter_mut().enumerate() {
            *slot = byte(40 + index);
        }
        Some(Self {
            mcc: word(4),
            mnc: word(6),
            language: [byte(8), byte(9)],
            region: [byte(10), byte(11)],
            orientation: byte(12),
            touchscreen: byte(13),
            density: word(14),
            keyboard: byte(16),
            navigation: byte(17),
            input_flags: byte(18),
            screen_width: word(20),
            screen_height: word(22),
            sdk_version: word(24),
            screen_layout: byte(28),
            ui_mode: byte(29),
            smallest_width_dp: word(30),
            width_dp: word(32),
            height_dp: word(34),
            script,
            variant,
            screen_layout2: byte(48),
            color_mode: byte(49),
        })
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn language_code(&self) -> String {
        unpack_code(self.language, b'a')
    }

    pub fn region_code(&self) -> String {
        unpack_code(self.region, b'0')
    }

    fn script_name(&self) -> String {
        self.script.iter().take_while(|byte| **byte != 0).map(|byte| *byte as char).collect()
    }

    /// Whether a value declared for this configuration may be used on `device`.
    pub fn matches(&self, device: &DeviceConfig) -> bool {
        // The runtime exposes no SIM, so carrier-qualified values never apply.
        if self.mcc != 0 || self.mnc != 0 {
            return false;
        }
        let language = self.language_code();
        if !language.is_empty() {
            if canonical_language(&language) != canonical_language(&device.language) {
                return false;
            }
            let script = self.script_name();
            if !script.is_empty() && !device.script.is_empty() && script != device.script {
                return false;
            }
        }
        // Locale variants are not modelled for the device.
        if self.variant.iter().any(|byte| *byte != 0) {
            return false;
        }
        let layout_direction = self.screen_layout >> 6;
        if layout_direction != 0 && layout_direction != if device.right_to_left() { 2 } else { 1 } {
            return false;
        }
        if self.smallest_width_dp > device.smallest_width_dp
            || self.width_dp > device.width_dp
            || self.height_dp > device.height_dp
        {
            return false;
        }
        if self.screen_layout & 0x0f > device.screen_size {
            return false;
        }
        let long = (self.screen_layout >> 4) & 0x3;
        if long != 0 && long != if device.screen_long { 2 } else { 1 } {
            return false;
        }
        // screenRound (1 = not round), wide colour gamut and HDR (2 = yes).
        if self.screen_layout2 & 0x3 == 2 || self.color_mode & 0x3 == 2 || (self.color_mode >> 2) & 0x3 == 2 {
            return false;
        }
        if self.orientation != 0 && self.orientation != device.orientation {
            return false;
        }
        let ui_type = self.ui_mode & 0x0f;
        if ui_type != 0 && ui_type != 1 {
            return false;
        }
        let night = (self.ui_mode >> 4) & 0x3;
        if night != 0 && night != if device.night { 2 } else { 1 } {
            return false;
        }
        // Finger touchscreen, no hardware keyboard, no hardware navigation.
        if (self.touchscreen != 0 && self.touchscreen != 3)
            || (self.keyboard != 0 && self.keyboard != 1)
            || (self.navigation != 0 && self.navigation != 1)
        {
            return false;
        }
        if u32::from(self.screen_width) > device.width_px || u32::from(self.screen_height) > device.height_px {
            return false;
        }
        self.sdk_version <= device.sdk_version
    }

    fn locale_rank(&self, device: &DeviceConfig) -> u8 {
        let language = self.language_code();
        if language.is_empty() {
            return 20;
        }
        let region = self.region_code();
        if region.is_empty() {
            40
        } else if region == device.region {
            if !self.script_name().is_empty() { 51 } else { 50 }
        } else if device.language == "en" && (device.region.is_empty() || device.region == "US") {
            // Unqualified strings are conventionally US English.
            10
        } else {
            30
        }
    }

    /// Android density preference: exact or "any" first, otherwise the candidate
    /// that needs the least harmful scaling (down-scaling is favoured).
    fn density_better(mine: u16, theirs: u16, requested: u16) -> Option<bool> {
        let effective = |density: u16| {
            if density == 0 { DENSITY_DEFAULT_ASSUMED } else { u32::from(density) }
        };
        let (mine_value, their_value) = (effective(mine), effective(theirs));
        if mine_value == their_value {
            return None;
        }
        if mine == DENSITY_ANY {
            return Some(true);
        }
        if theirs == DENSITY_ANY {
            return Some(false);
        }
        if mine == DENSITY_NONE || theirs == DENSITY_NONE {
            return Some(theirs == DENSITY_NONE);
        }
        let requested = u64::from(if requested == 0 { 160 } else { requested });
        let (mut high, mut low) = (u64::from(mine_value), u64::from(their_value));
        let mut mine_is_higher = true;
        if high < low {
            std::mem::swap(&mut high, &mut low);
            mine_is_higher = false;
        }
        if requested >= high {
            return Some(mine_is_higher);
        }
        if low >= requested {
            return Some(!mine_is_higher);
        }
        if (2 * low).saturating_sub(requested) * high > requested * requested {
            Some(!mine_is_higher)
        } else {
            Some(mine_is_higher)
        }
    }

    /// True when `self` should replace `other`. Both must already match `device`.
    pub fn is_better_than(&self, other: &Self, device: &DeviceConfig) -> bool {
        macro_rules! prefer {
            ($mine:expr, $theirs:expr) => {{
                let (mine, theirs) = ($mine, $theirs);
                if mine != theirs {
                    return mine > theirs;
                }
            }};
        }
        prefer!(self.locale_rank(device), other.locale_rank(device));
        prefer!(self.screen_layout >> 6, other.screen_layout >> 6);
        prefer!(self.smallest_width_dp, other.smallest_width_dp);
        // Available width/height: the closest (largest matching) pair wins.
        prefer!(
            u32::from(self.width_dp) + u32::from(self.height_dp),
            u32::from(other.width_dp) + u32::from(other.height_dp)
        );
        prefer!(self.screen_layout & 0x0f, other.screen_layout & 0x0f);
        prefer!((self.screen_layout >> 4) & 0x3, (other.screen_layout >> 4) & 0x3);
        prefer!(self.screen_layout2 & 0x3, other.screen_layout2 & 0x3);
        prefer!(self.color_mode, other.color_mode);
        prefer!(self.orientation, other.orientation);
        prefer!(self.ui_mode & 0x0f, other.ui_mode & 0x0f);
        prefer!((self.ui_mode >> 4) & 0x3, (other.ui_mode >> 4) & 0x3);
        if let Some(better) = Self::density_better(self.density, other.density, device.density_dpi) {
            return better;
        }
        prefer!(self.touchscreen, other.touchscreen);
        prefer!(self.input_flags, other.input_flags);
        prefer!(self.keyboard, other.keyboard);
        prefer!(self.navigation, other.navigation);
        prefer!(
            u32::from(self.screen_width) + u32::from(self.screen_height),
            u32::from(other.screen_width) + u32::from(other.screen_height)
        );
        prefer!(self.sdk_version, other.sdk_version);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phone() -> DeviceConfig {
        DeviceConfig {
            language: "en".into(),
            region: "US".into(),
            script: String::new(),
            orientation: 1,
            density_dpi: 480,
            width_px: 1080,
            height_px: 1920,
            smallest_width_dp: 360,
            width_dp: 360,
            height_dp: 640,
            screen_size: 2,
            screen_long: true,
            night: false,
            sdk_version: 33,
        }
    }

    fn locale(language: &str, region: &str) -> ResourceConfig {
        let pack = |code: &str| {
            let bytes = code.as_bytes();
            [bytes.first().copied().unwrap_or(0), bytes.get(1).copied().unwrap_or(0)]
        };
        ResourceConfig { language: pack(language), region: pack(region), ..Default::default() }
    }

    fn best<'a>(candidates: &'a [ResourceConfig], device: &DeviceConfig) -> Option<&'a ResourceConfig> {
        candidates.iter().filter(|c| c.matches(device)).fold(None, |best, next| match best {
            Some(current) if !next.is_better_than(current, device) => Some(current),
            _ => Some(next),
        })
    }

    #[test]
    fn foreign_languages_never_replace_default_strings() {
        let candidates = [ResourceConfig::default(), locale("fr", ""), locale("zu", "ZA")];
        assert_eq!(best(&candidates, &phone()), Some(&candidates[0]));
        let french = DeviceConfig { language: "fr".into(), region: "CA".into(), ..phone() };
        assert_eq!(best(&candidates, &french), Some(&candidates[1]));
    }

    #[test]
    fn exact_region_beats_language_only_and_us_english_keeps_the_default() {
        let candidates = [ResourceConfig::default(), locale("en", "GB"), locale("pt", ""), locale("pt", "BR")];
        assert_eq!(best(&candidates, &phone()), Some(&candidates[0]), "en-US keeps unqualified text");
        let british = DeviceConfig { region: "GB".into(), ..phone() };
        assert_eq!(best(&candidates, &british), Some(&candidates[1]));
        let brazil = DeviceConfig { language: "pt".into(), region: "BR".into(), ..phone() };
        assert_eq!(best(&candidates, &brazil), Some(&candidates[3]));
        let portugal = DeviceConfig { language: "pt".into(), region: "PT".into(), ..phone() };
        assert_eq!(best(&candidates, &portugal), Some(&candidates[2]));
    }

    #[test]
    fn density_prefers_exact_then_downscaling() {
        let density = |density| ResourceConfig { density, ..Default::default() };
        let candidates = [density(160), density(320), density(480), density(640)];
        assert_eq!(best(&candidates, &phone()), Some(&candidates[2]));
        let hdpi = DeviceConfig { density_dpi: 240, ..phone() };
        assert_eq!(best(&candidates, &hdpi), Some(&candidates[1]), "320 scales down better than 160 up");
        let with_any = [density(480), density(DENSITY_ANY)];
        assert_eq!(best(&with_any, &phone()), Some(&with_any[1]));
    }

    #[test]
    fn size_orientation_night_and_sdk_qualifiers_filter_and_rank() {
        let tablet = ResourceConfig { smallest_width_dp: 600, ..Default::default() };
        let land = ResourceConfig { orientation: 2, ..Default::default() };
        let night = ResourceConfig { ui_mode: 0x20, ..Default::default() };
        let v21 = ResourceConfig { sdk_version: 21, ..Default::default() };
        let v99 = ResourceConfig { sdk_version: 99, ..Default::default() };
        let candidates = [ResourceConfig::default(), tablet, land, night, v21, v99];
        assert_eq!(best(&candidates, &phone()), Some(&candidates[4]));
        let rotated = DeviceConfig { orientation: 2, ..phone() };
        assert_eq!(best(&candidates, &rotated), Some(&candidates[2]), "orientation outranks API level");
        let big = DeviceConfig { smallest_width_dp: 800, width_dp: 800, screen_size: 4, ..phone() };
        assert_eq!(best(&candidates, &big), Some(&candidates[1]));
    }

    #[test]
    fn parses_binary_fields_and_rejects_oversized_records() {
        let mut bytes = vec![0u8; 52];
        bytes[0..4].copy_from_slice(&52u32.to_le_bytes());
        bytes[8..10].copy_from_slice(b"de");
        bytes[14..16].copy_from_slice(&320u16.to_le_bytes());
        bytes[30..32].copy_from_slice(&600u16.to_le_bytes());
        let config = ResourceConfig::parse(&bytes).unwrap();
        assert_eq!((config.language_code().as_str(), config.density, config.smallest_width_dp), ("de", 320, 600));
        bytes[0..4].copy_from_slice(&64u32.to_le_bytes());
        assert!(ResourceConfig::parse(&bytes).is_none());
        // Packed three-letter language "fil".
        assert_eq!(unpack_code([0xad, 0x05], b'a'), "fil");
    }
}
