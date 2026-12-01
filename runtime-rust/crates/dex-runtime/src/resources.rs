//! Bounds-checked Android resources.arsc value resolver (simple scalar entries).
use std::collections::BTreeMap;

#[derive(Debug, Default, Clone)]
pub struct ResourceCatalog {
    strings: BTreeMap<u32, String>,
    colors: BTreeMap<u32, u32>,
    files: BTreeMap<u32, String>,
    /// Scalar typed values (dimension, integer, boolean, float, fraction, reference):
    /// id -> (came from the default configuration, Res_value data type, raw data).
    values: BTreeMap<u32, (bool, u8, u32)>,
    display: Option<DisplayInfo>,
}

/// Display parameters used to convert complex resource dimensions to pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayInfo {
    pub width_pixels: u32,
    pub height_pixels: u32,
    pub density: f32,
    pub scaled_density: f32,
    pub density_dpi: u32,
    pub xdpi: f32,
    pub ydpi: f32,
}

impl Default for DisplayInfo {
    fn default() -> Self {
        Self {
            width_pixels: 1080,
            height_pixels: 1920,
            density: 3.0,
            scaled_density: 3.0,
            density_dpi: 480,
            xdpi: 480.0,
            ydpi: 480.0,
        }
    }
}

impl From<&crate::graphics::DisplayMetrics> for DisplayInfo {
    fn from(metrics: &crate::graphics::DisplayMetrics) -> Self {
        Self {
            width_pixels: metrics.width_pixels,
            height_pixels: metrics.height_pixels,
            density: metrics.density,
            scaled_density: metrics.scaled_density,
            density_dpi: metrics.density_dpi,
            xdpi: metrics.xdpi,
            ydpi: metrics.ydpi,
        }
    }
}

const TYPE_REFERENCE: u8 = 0x01;
const TYPE_FLOAT: u8 = 0x04;
const TYPE_DIMENSION: u8 = 0x05;
const TYPE_FRACTION: u8 = 0x06;
const TYPE_INT_DEC: u8 = 0x10;
const TYPE_INT_HEX: u8 = 0x11;
const TYPE_INT_BOOLEAN: u8 = 0x12;
/// Reference chains deeper than this are treated as cycles.
const MAX_REFERENCE_DEPTH: usize = 8;

/// True when the ResTable_config at `chunk + 20` has every field after `size` zeroed.
fn config_is_default(data: &[u8], chunk: usize, header: usize, limit: usize) -> bool {
    let start = chunk + 20;
    if header < 24 {
        return true;
    }
    let Ok(size) = u32_at(data, start, limit) else {
        return false;
    };
    let size = size as usize;
    let Some(end) = start.checked_add(size) else {
        return false;
    };
    if size < 4 || end > limit || end > chunk + header {
        return false;
    }
    data[start + 4..end].iter().all(|byte| *byte == 0)
}

/// Converts a TYPE_DIMENSION `data` word to pixels (Android TypedValue.complexToDimension).
fn decode_dimension(data: u32, display: &DisplayInfo) -> Option<f32> {
    const RADIX_MULT: [f32; 4] = [0.003_906_25, 3.051_758e-5, 1.192_092_9e-7, 4.656_612_9e-10];
    let unit = data & 0xF;
    let radix = ((data >> 4) & 0x3) as usize;
    let value = (data & 0xFFFF_FF00) as i32 as f32 * RADIX_MULT[radix];
    Some(match unit {
        0 => value,
        1 => value * display.density,
        2 => value * display.scaled_density,
        3 => value * display.xdpi * (1.0 / 72.0),
        4 => value * display.xdpi,
        5 => value * display.xdpi * (1.0 / 25.4),
        _ => return None,
    })
}

fn u16_at(bytes: &[u8], offset: usize, limit: usize) -> Result<u16, String> {
    let end = offset.checked_add(2).filter(|end| *end <= limit)
        .ok_or_else(|| "truncated resource u16".to_owned())?;
    let value = bytes.get(offset..end).ok_or_else(|| "resource u16 outside input".to_owned())?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

fn u32_at(bytes: &[u8], offset: usize, limit: usize) -> Result<u32, String> {
    let end = offset.checked_add(4).filter(|end| *end <= limit)
        .ok_or_else(|| "truncated resource u32".to_owned())?;
    let value = bytes.get(offset..end).ok_or_else(|| "resource u32 outside input".to_owned())?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn read_len8(bytes: &[u8], cursor: &mut usize, limit: usize) -> Result<usize, String> {
    let first = *bytes.get(*cursor).filter(|_| *cursor < limit)
        .ok_or_else(|| "truncated UTF-8 string length".to_owned())? as usize;
    *cursor += 1;
    if first & 0x80 == 0 {
        return Ok(first);
    }
    let second = *bytes.get(*cursor).filter(|_| *cursor < limit)
        .ok_or_else(|| "truncated UTF-8 string length".to_owned())? as usize;
    *cursor += 1;
    Ok(((first & 0x7f) << 8) | second)
}

fn read_len16(bytes: &[u8], cursor: &mut usize, limit: usize) -> Result<usize, String> {
    let first = u16_at(bytes, *cursor, limit)? as usize;
    *cursor += 2;
    if first & 0x8000 == 0 {
        return Ok(first);
    }
    let second = u16_at(bytes, *cursor, limit)? as usize;
    *cursor += 2;
    Ok(((first & 0x7fff) << 16) | second)
}

fn parse_string_pool(bytes: &[u8], base: usize, chunk_size: usize) -> Result<Vec<String>, String> {
    let chunk_end = base.checked_add(chunk_size).filter(|end| *end <= bytes.len())
        .ok_or_else(|| "resource string pool exceeds input".to_owned())?;
    let header_size = u16_at(bytes, base + 2, chunk_end)? as usize;
    if header_size < 28 || header_size > chunk_size {
        return Err("invalid resource string-pool header size".into());
    }
    let string_count = u32_at(bytes, base + 8, chunk_end)? as usize;
    let style_count = u32_at(bytes, base + 12, chunk_end)? as usize;
    let flags = u32_at(bytes, base + 16, chunk_end)?;
    let strings_start = u32_at(bytes, base + 20, chunk_end)? as usize;
    let styles_start = u32_at(bytes, base + 24, chunk_end)? as usize;
    if string_count > 1_000_000 || style_count > 1_000_000 {
        return Err("resource string pool exceeds safe count bound".into());
    }
    let offsets_bytes = string_count.checked_mul(4)
        .ok_or_else(|| "resource string offset table overflow".to_owned())?;
    let offsets_start = base.checked_add(header_size)
        .ok_or_else(|| "resource string offset table overflow".to_owned())?;
    let offsets_end = offsets_start.checked_add(offsets_bytes)
        .filter(|end| *end <= chunk_end)
        .ok_or_else(|| "resource string offset table outside chunk".to_owned())?;
    let string_data_start = base.checked_add(strings_start)
        .filter(|start| *start <= chunk_end)
        .ok_or_else(|| "resource string data offset outside chunk".to_owned())?;
    let string_data_end = if styles_start == 0 {
        chunk_end
    } else {
        base.checked_add(styles_start)
            .filter(|end| *end >= string_data_start && *end <= chunk_end)
            .ok_or_else(|| "resource style data offset outside chunk".to_owned())?
    };
    if string_data_start > string_data_end {
        return Err("invalid resource string data range".into());
    }

    let utf8 = flags & 0x100 != 0;
    let mut strings = Vec::with_capacity(string_count);
    for index in 0..string_count {
        let relative = u32_at(bytes, offsets_start + index * 4, offsets_end)? as usize;
        let mut cursor = string_data_start.checked_add(relative)
            .filter(|at| *at < string_data_end)
            .ok_or_else(|| format!("resource string {index} offset outside string data"))?;
        if utf8 {
            let utf16_length = read_len8(bytes, &mut cursor, string_data_end)?;
            let byte_length = read_len8(bytes, &mut cursor, string_data_end)?;
            let end = cursor.checked_add(byte_length)
                .filter(|end| *end < string_data_end)
                .ok_or_else(|| format!("resource string {index} exceeds string data"))?;
            if bytes.get(end) != Some(&0) {
                return Err(format!("resource string {index} has no UTF-8 terminator"));
            }
            let raw = bytes.get(cursor..end)
                .ok_or_else(|| format!("resource string {index} is truncated"))?;
            let value = std::str::from_utf8(raw)
                .map_err(|_| format!("resource string {index} contains invalid UTF-8"))?;
            if value.encode_utf16().count() != utf16_length {
                return Err(format!("resource string {index} UTF-16 length mismatch"));
            }
            strings.push(value.to_owned());
        } else {
            let units = read_len16(bytes, &mut cursor, string_data_end)?;
            let byte_length = units.checked_mul(2)
                .ok_or_else(|| format!("resource string {index} UTF-16 length overflow"))?;
            let end = cursor.checked_add(byte_length)
                .filter(|end| end.checked_add(2).is_some_and(|terminator_end| terminator_end <= string_data_end))
                .ok_or_else(|| format!("resource string {index} exceeds UTF-16 string data"))?;
            if u16_at(bytes, end, string_data_end)? != 0 {
                return Err(format!("resource string {index} has no UTF-16 terminator"));
            }
            let mut words = Vec::with_capacity(units);
            let mut at = cursor;
            while at < end {
                words.push(u16_at(bytes, at, end)?);
                at += 2;
            }
            let value = String::from_utf16(&words)
                .map_err(|_| format!("resource string {index} contains invalid UTF-16"))?;
            strings.push(value);
        }
    }
    Ok(strings)
}

impl ResourceCatalog {
    pub fn parse(data: &[u8]) -> Result<Self, String> {
        if data.len() < 12 || u16_at(data, 0, data.len())? != 0x0002 {
            return Err("invalid resources.arsc table header".into());
        }
        let table_header_size = u16_at(data, 2, data.len())? as usize;
        let total = u32_at(data, 4, data.len())? as usize;
        if table_header_size < 12 || total > data.len() || total < table_header_size {
            return Err("invalid resources.arsc size".into());
        }

        let mut catalog = Self::default();
        let mut global_strings = Vec::<String>::new();
        let mut position = table_header_size;
        while position.checked_add(8).is_some_and(|end| end <= total) {
            let kind = u16_at(data, position, total)?;
            let header_size = u16_at(data, position + 2, total)? as usize;
            let chunk_size = u32_at(data, position + 4, total)? as usize;
            let chunk_end = position.checked_add(chunk_size)
                .filter(|end| chunk_size >= header_size && header_size >= 8 && *end <= total)
                .ok_or_else(|| "resource chunk outside table bounds".to_owned())?;

            if kind == 0x0001 {
                global_strings = parse_string_pool(data, position, chunk_size)?;
            } else if kind == 0x0200 {
                if header_size < 12 {
                    return Err("resource package header is truncated".into());
                }
                let package_id = u32_at(data, position + 8, chunk_end)?;
                let mut child = position + header_size;
                while child.checked_add(8).is_some_and(|end| end <= chunk_end) {
                    let child_kind = u16_at(data, child, chunk_end)?;
                    let child_header = u16_at(data, child + 2, chunk_end)? as usize;
                    let child_size = u32_at(data, child + 4, chunk_end)? as usize;
                    let child_end = child.checked_add(child_size)
                        .filter(|end| child_size >= child_header && child_header >= 8 && *end <= chunk_end)
                        .ok_or_else(|| "invalid package resource chunk".to_owned())?;

                    if child_kind == 0x0201 {
                        if child_header < 20 {
                            return Err("resource type chunk header is truncated".into());
                        }
                        let type_id = u32::from(*data.get(child + 8).ok_or("missing resource type id")?);
                        let entry_count = u32_at(data, child + 12, child_end)? as usize;
                        let entries_start = u32_at(data, child + 16, child_end)? as usize;
                        if entry_count > 1_000_000 {
                            return Err("resource entry count exceeds bound".into());
                        }
                        let offsets_start = child.checked_add(child_header)
                            .ok_or_else(|| "resource entry offsets overflow".to_owned())?;
                        let offsets_end = offsets_start.checked_add(entry_count.checked_mul(4)
                            .ok_or_else(|| "resource entry offsets overflow".to_owned())?)
                            .filter(|end| *end <= child_end)
                            .ok_or_else(|| "resource entry offsets outside type chunk".to_owned())?;

                        for index in 0..entry_count {
                            let offset = u32_at(data, offsets_start + index * 4, offsets_end)?;
                            if offset == u32::MAX { continue; }
                            let entry = child.checked_add(entries_start)
                                .and_then(|start| start.checked_add(offset as usize))
                                .filter(|at| at.checked_add(8).is_some_and(|end| end <= child_end));
                            let Some(entry) = entry else { continue; };
                            let entry_size = u16_at(data, entry, child_end)? as usize;
                            let entry_flags = u16_at(data, entry + 2, child_end)?;
                            if entry_flags & 1 != 0 || entry_size < 8 { continue; }
                            let value_at = entry.checked_add(entry_size)
                                .filter(|at| at.checked_add(8).is_some_and(|end| end <= child_end));
                            let Some(value_at) = value_at else { continue; };
                            let value_size = u16_at(data, value_at, child_end)?;
                            if value_size < 8 { continue; }
                            let data_type = *data.get(value_at + 3).ok_or("missing resource value type")?;
                            let value = u32_at(data, value_at + 4, child_end)?;
                            let resource_id = ((package_id & 0xff) << 24)
                                | ((type_id & 0xff) << 16) | (index as u32 & 0xffff);
                            match data_type {
                                0x03 => if let Some(string) = global_strings.get(value as usize) {
                                    if string.starts_with("res/") || string.starts_with("assets/") {
                                        catalog.files.insert(resource_id, string.clone());
                                    } else {
                                        catalog.strings.insert(resource_id, string.clone());
                                    }
                                },
                                0x1c..=0x1f => { catalog.colors.insert(resource_id, value); }
                                TYPE_REFERENCE | TYPE_FLOAT | TYPE_DIMENSION | TYPE_FRACTION
                                | TYPE_INT_DEC | TYPE_INT_HEX | TYPE_INT_BOOLEAN => {
                                    let default_config = config_is_default(data, child, child_header, child_end);
                                    catalog.put_value(resource_id, default_config, data_type, value);
                                }
                                _ => {}
                            }
                        }
                    }
                    child = child_end;
                }
            }
            position = chunk_end;
        }
        if position != total {
            return Err("resources.arsc contains an incomplete trailing chunk".into());
        }
        Ok(catalog)
    }

    /// Merges a selected configuration split into the base resource catalog.
    /// Values from the later table override matching IDs, while unrelated IDs
    /// remain available from the base package.
    pub fn merge(&mut self, other: ResourceCatalog) {
        self.strings.extend(other.strings);
        self.colors.extend(other.colors);
        self.files.extend(other.files);
        for (id, (default_config, data_type, data)) in other.values {
            self.put_value(id, default_config, data_type, data);
        }
    }

    /// Records a scalar value. A default-configuration entry always wins; a
    /// qualified configuration (sw600dp, land, night, ...) only fills a gap, so
    /// the phone/default value is never replaced by a variant for another device.
    pub(crate) fn put_value(&mut self, id: u32, default_config: bool, data_type: u8, data: u32) {
        match self.values.get(&id) {
            Some(_) if !default_config => {}
            _ => {
                self.values.insert(id, (default_config, data_type, data));
            }
        }
    }

    pub(crate) fn put_file(&mut self, id: u32, path: &str) {
        self.files.insert(id, path.to_owned());
    }

    pub(crate) fn put_color(&mut self, id: u32, argb: u32) {
        self.colors.insert(id, argb);
    }

    pub fn set_display(&mut self, display: DisplayInfo) {
        self.display = Some(display);
    }

    pub fn display(&self) -> DisplayInfo {
        self.display.unwrap_or_default()
    }

    /// Follows reference chains and returns the final (type, data) pair.
    fn resolve_value(&self, id: u32) -> Option<(u8, u32)> {
        let mut current = id;
        for _ in 0..MAX_REFERENCE_DEPTH {
            let (_, data_type, data) = *self.values.get(&current)?;
            if data_type == TYPE_REFERENCE {
                current = data;
                continue;
            }
            return Some((data_type, data));
        }
        None
    }

    /// Integer or boolean resource (`Resources.getInteger`).
    pub fn integer(&self, id: u32) -> Option<i32> {
        match self.resolve_value(id)? {
            (TYPE_INT_DEC | TYPE_INT_HEX | TYPE_INT_BOOLEAN, data) => Some(data as i32),
            _ => None,
        }
    }

    /// Boolean resource (`Resources.getBoolean`); any non-zero integer is true.
    pub fn boolean(&self, id: u32) -> Option<bool> {
        self.integer(id).map(|value| value != 0)
    }

    /// Dimension resource in pixels at the current display density.
    pub fn dimension(&self, id: u32) -> Option<f32> {
        match self.resolve_value(id)? {
            (TYPE_DIMENSION, data) => decode_dimension(data, &self.display()),
            _ => None,
        }
    }

    pub fn string(&self, id: u32) -> Option<&str> {
        self.strings.get(&id).map(String::as_str)
    }

    pub fn color(&self, id: u32) -> Option<u32> {
        self.colors.get(&id).copied()
    }

    pub fn file(&self, id: u32) -> Option<&str> {
        self.files.get(&id).map(String::as_str)
    }

    pub fn file_entries(&self) -> Vec<(u32, String)> {
        self.files.iter().map(|(id, path)| (*id, path.clone())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le16(value: u16) -> [u8; 2] {
        value.to_le_bytes()
    }

    fn le32(value: u32) -> [u8; 4] {
        value.to_le_bytes()
    }

    /// Minimal resources.arsc: one package (id 0x7f) with one type chunk (id 2)
    /// whose entries are the given (Res_value type, data) pairs.
    fn table_with_values(entries: &[(u8, u32)], default_config: bool) -> Vec<u8> {
        let header = 28usize;
        let entries_start = header + entries.len() * 4;
        let mut chunk = Vec::new();
        chunk.extend(le16(0x0201));
        chunk.extend(le16(header as u16));
        chunk.extend(le32((entries_start + entries.len() * 16) as u32));
        chunk.extend([2u8, 0, 0, 0]); // type id, flags, reserved
        chunk.extend(le32(entries.len() as u32));
        chunk.extend(le32(entries_start as u32));
        chunk.extend(le32(8)); // ResTable_config.size
        let mut config_rest = [0u8; 4];
        if !default_config {
            config_rest[0] = 0x2C; // a non-zero field marks a qualified configuration
        }
        chunk.extend(config_rest);
        chunk.resize(header, 0);
        for index in 0..entries.len() {
            chunk.extend(le32((index * 16) as u32));
        }
        for (data_type, data) in entries {
            chunk.extend(le16(8)); // ResTable_entry.size
            chunk.extend(le16(0)); // flags: simple value
            chunk.extend(le32(0)); // key
            chunk.extend(le16(8)); // Res_value.size
            chunk.push(0);
            chunk.push(*data_type);
            chunk.extend(le32(*data));
        }
        let package_header = 288usize;
        let mut package = Vec::new();
        package.extend(le16(0x0200));
        package.extend(le16(package_header as u16));
        package.extend(le32((package_header + chunk.len()) as u32));
        package.extend(le32(0x7f));
        package.resize(package_header, 0);
        package.extend(&chunk);
        let mut table = Vec::new();
        table.extend(le16(0x0002));
        table.extend(le16(12));
        table.extend(le32((12 + package.len()) as u32));
        table.extend(le32(1));
        table.extend(package);
        table
    }

    #[test]
    fn parses_scalar_values_and_resolves_references() {
        let dp16 = (16u32 << 8) | 1; // 16dp, radix 23p0
        let table = table_with_values(
            &[(TYPE_DIMENSION, dp16), (TYPE_INT_DEC, 42), (TYPE_INT_BOOLEAN, 0xFFFF_FFFF), (TYPE_REFERENCE, 0x7f02_0001)],
            true,
        );
        let catalog = ResourceCatalog::parse(&table).unwrap();
        assert_eq!(catalog.dimension(0x7f02_0000), Some(48.0), "16dp at the default 3.0 density");
        assert_eq!(catalog.integer(0x7f02_0001), Some(42));
        assert_eq!(catalog.boolean(0x7f02_0002), Some(true));
        assert_eq!(catalog.integer(0x7f02_0003), Some(42), "reference chain resolves");
        assert_eq!(catalog.integer(0x7f02_0000), None, "a dimension is not an integer");
        assert_eq!(catalog.dimension(0x7f02_0099), None);
    }

    #[test]
    fn dimension_follows_the_configured_display_density() {
        let dp16 = (16u32 << 8) | 1;
        let table = table_with_values(&[(TYPE_DIMENSION, dp16)], true);
        let mut catalog = ResourceCatalog::parse(&table).unwrap();
        catalog.set_display(DisplayInfo { density: 2.0, ..DisplayInfo::default() });
        assert_eq!(catalog.dimension(0x7f02_0000), Some(32.0));
    }

    #[test]
    fn default_configuration_wins_regardless_of_chunk_order() {
        let mut catalog = ResourceCatalog::default();
        catalog.put_value(1, false, TYPE_INT_DEC, 10);
        catalog.put_value(1, true, TYPE_INT_DEC, 20);
        catalog.put_value(1, false, TYPE_INT_DEC, 30);
        assert_eq!(catalog.integer(1), Some(20));
        let qualified = ResourceCatalog::parse(&table_with_values(&[(TYPE_INT_DEC, 7)], false)).unwrap();
        assert_eq!(qualified.integer(0x7f02_0000), Some(7), "a qualified value still fills a gap");
    }

    #[test]
    fn reference_cycles_terminate() {
        let mut catalog = ResourceCatalog::default();
        catalog.put_value(1, true, TYPE_REFERENCE, 2);
        catalog.put_value(2, true, TYPE_REFERENCE, 1);
        assert_eq!(catalog.integer(1), None);
    }

    #[test]
    fn complex_dimension_units_convert_like_android() {
        let display = DisplayInfo { density: 2.0, scaled_density: 3.0, xdpi: 320.0, ..DisplayInfo::default() };
        assert_eq!(decode_dimension((10 << 8) | 0, &display), Some(10.0)); // px
        assert_eq!(decode_dimension((10 << 8) | 1, &display), Some(20.0)); // dp
        assert_eq!(decode_dimension((10 << 8) | 2, &display), Some(30.0)); // sp
        let points = decode_dimension((72 << 8) | 3, &display).unwrap();
        assert!((points - 320.0).abs() < 0.01, "72pt is one inch at 320 dpi");
        assert_eq!(decode_dimension((1 << 8) | 4, &display), Some(320.0)); // in
        assert_eq!(decode_dimension(((-4i32 as u32) << 8) | 1, &display), Some(-8.0));
        assert_eq!(decode_dimension((1 << 8) | 9, &display), None);
    }

    #[test]
    fn selected_split_catalog_overrides_matching_base_resource_ids() {
        let mut base = ResourceCatalog::default();
        base.strings.insert(0x7f010001, "Base".into());
        base.strings.insert(0x7f010002, "Keep".into());
        base.files.insert(0x7f020001, "res/drawable/base.png".into());
        let mut split = ResourceCatalog::default();
        split.strings.insert(0x7f010001, "Localized".into());
        split.colors.insert(0x7f030001, 0xff123456);
        base.merge(split);
        assert_eq!(base.string(0x7f010001), Some("Localized"));
        assert_eq!(base.string(0x7f010002), Some("Keep"));
        assert_eq!(base.color(0x7f030001), Some(0xff123456));
        assert_eq!(base.file(0x7f020001), Some("res/drawable/base.png"));
    }

    #[test]
    fn rejects_truncated_table() {
        assert!(ResourceCatalog::parse(&[2, 0, 12, 0, 12, 0, 0, 0]).is_err());
    }

    fn utf8_pool(value: &[u8], utf16_length: usize) -> Vec<u8> {
        let mut chunk = vec![0u8; 28];
        chunk[0..2].copy_from_slice(&1u16.to_le_bytes());
        chunk[2..4].copy_from_slice(&28u16.to_le_bytes());
        chunk[4..8].copy_from_slice(&((28 + 4 + 2 + 1 + value.len() + 1) as u32).to_le_bytes());
        chunk[8..12].copy_from_slice(&1u32.to_le_bytes());
        chunk[16..20].copy_from_slice(&0x100u32.to_le_bytes());
        chunk[20..24].copy_from_slice(&32u32.to_le_bytes());
        chunk.extend_from_slice(&0u32.to_le_bytes());
        let mut payload = Vec::new();
        payload.push(utf16_length as u8);
        payload.push(value.len() as u8);
        payload.extend_from_slice(value);
        payload.push(0);
        chunk.extend_from_slice(&payload);
        let size = chunk.len() as u32;
        chunk[4..8].copy_from_slice(&size.to_le_bytes());
        chunk
    }

    #[test]
    fn decodes_utf8_resource_pool_without_changing_unicode() {
        let pool = utf8_pool("Tap anywhere to blink".as_bytes(), "Tap anywhere to blink".encode_utf16().count());
        let decoded = parse_string_pool(&pool, 0, pool.len()).unwrap();
        assert_eq!(decoded, vec!["Tap anywhere to blink"]);
    }

    #[test]
    fn rejects_invalid_utf8_instead_of_silently_replacing_bytes() {
        let pool = utf8_pool(&[0xc3, 0x28], 2);
        assert!(parse_string_pool(&pool, 0, pool.len()).is_err());
    }

    #[test]
    fn rejects_unpaired_surrogates_in_utf16_resource_strings() {
        let mut pool = vec![0u8; 28];
        pool[0..2].copy_from_slice(&1u16.to_le_bytes());
        pool[2..4].copy_from_slice(&28u16.to_le_bytes());
        pool[8..12].copy_from_slice(&1u32.to_le_bytes());
        pool[20..24].copy_from_slice(&32u32.to_le_bytes());
        pool.extend_from_slice(&0u32.to_le_bytes());
        pool.extend_from_slice(&1u16.to_le_bytes());
        pool.extend_from_slice(&0xd800u16.to_le_bytes());
        pool.extend_from_slice(&0u16.to_le_bytes());
        let size = pool.len() as u32;
        pool[4..8].copy_from_slice(&size.to_le_bytes());
        assert!(parse_string_pool(&pool, 0, pool.len()).is_err());
    }

}
