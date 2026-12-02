//! Bounds-checked Android `resources.arsc` parser and configuration-aware resolver.
//!
//! Every candidate value of a resource ID is retained with its `ResTable_config`;
//! the value returned to the guest is selected for the current display and locale.
//! Supported entry encodings: simple, compact, complex (bag), sparse and 16-bit
//! offset type chunks. Bags back arrays, plurals and styles.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};

pub use crate::resource_config::{DeviceConfig, ResourceConfig, DEFAULT_SDK_VERSION};
use crate::resource_format::{plural_category, PLURAL_OTHER};

pub const TYPE_NULL: u8 = 0x00;
pub const TYPE_REFERENCE: u8 = 0x01;
pub const TYPE_ATTRIBUTE: u8 = 0x02;
pub const TYPE_STRING: u8 = 0x03;
pub const TYPE_FLOAT: u8 = 0x04;
pub const TYPE_DIMENSION: u8 = 0x05;
pub const TYPE_FRACTION: u8 = 0x06;
pub const TYPE_DYNAMIC_REFERENCE: u8 = 0x07;
pub const TYPE_INT_DEC: u8 = 0x10;
pub const TYPE_INT_HEX: u8 = 0x11;
pub const TYPE_INT_BOOLEAN: u8 = 0x12;
pub const TYPE_FIRST_COLOR: u8 = 0x1c;
pub const TYPE_LAST_INT: u8 = 0x1f;

/// Reference chains deeper than this are treated as cycles.
const MAX_REFERENCE_DEPTH: usize = 20;
/// Style parent chains deeper than this are treated as cycles.
const MAX_STYLE_DEPTH: usize = 32;
/// Upper bound on bag items across one table, guarding overlapping-offset input.
const MAX_BAG_ITEMS: usize = 2_000_000;

/// One `Res_value`. `text` is set for string values (including file paths).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResValue {
    pub data_type: u8,
    pub data: u32,
    pub text: Option<Arc<str>>,
}

impl ResValue {
    pub fn new(data_type: u8, data: u32) -> Self {
        Self { data_type, data, text: None }
    }

    pub fn string(text: &str) -> Self {
        Self { data_type: TYPE_STRING, data: 0, text: Some(Arc::from(text)) }
    }

    fn is_reference(&self) -> bool {
        matches!(self.data_type, TYPE_REFERENCE | TYPE_DYNAMIC_REFERENCE) && self.data != 0
    }
}

/// The value of one entry in one configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResEntry {
    Value(ResValue),
    /// Complex entry: an optional parent plus `(attribute or index, value)` items.
    Bag { parent: u32, items: Arc<[(u32, ResValue)]> },
}

#[derive(Debug, Clone)]
struct Candidate {
    config: ResourceConfig,
    entry: ResEntry,
}

#[derive(Debug, Default, Clone)]
struct Table {
    entries: HashMap<u32, Vec<Candidate>>,
    /// id -> (type name, entry name)
    names: HashMap<u32, (Arc<str>, Arc<str>)>,
    ids: HashMap<(Arc<str>, Arc<str>), u32>,
    packages: BTreeMap<u32, String>,
}

impl Table {
    fn push(&mut self, id: u32, config: ResourceConfig, entry: ResEntry) {
        let candidates = self.entries.entry(id).or_default();
        match candidates.iter_mut().find(|candidate| candidate.config == config) {
            Some(existing) => existing.entry = entry,
            None => candidates.push(Candidate { config, entry }),
        }
    }
}

/// Parsed resources shared cheaply between the renderer and the JNI bridge.
#[derive(Debug, Default, Clone)]
pub struct ResourceCatalog {
    table: Arc<Table>,
    display: Option<DisplayInfo>,
    /// `(language, region, script)`; empty language means `en-US`.
    locale: (String, String, String),
    file_cache: OnceLock<Arc<Vec<(u32, String)>>>,
    default_theme: u32,
}

/// Display parameters used for configuration selection and dimension conversion.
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

/// Mantissa/radix part shared by complex dimension and fraction values.
pub(crate) fn complex_to_float(data: u32) -> f32 {
    const RADIX_MULT: [f32; 4] = [0.003_906_25, 3.051_758e-5, 1.192_092_9e-7, 4.656_612_9e-10];
    (data & 0xFFFF_FF00) as i32 as f32 * RADIX_MULT[((data >> 4) & 0x3) as usize]
}

/// Converts a TYPE_DIMENSION `data` word to pixels (Android TypedValue.complexToDimension).
pub(crate) fn decode_dimension(data: u32, display: &DisplayInfo) -> Option<f32> {
    let unit = data & 0xF;
    let value = complex_to_float(data);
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

/// Decodes the UTF-8 flavour used by Android string pools. In addition to
/// standard UTF-8 it accepts supplementary characters written as two 3-byte
/// surrogate halves (CESU-8, common for emoji) and `C0 80` for NUL.
fn decode_modified_utf8(raw: &[u8]) -> Option<String> {
    if let Ok(text) = std::str::from_utf8(raw) {
        return Some(text.to_owned());
    }
    let mut units = Vec::with_capacity(raw.len());
    let mut at = 0;
    while at < raw.len() {
        let lead = raw[at];
        let length = match lead {
            0x00..=0x7f => 1,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => return None,
        };
        let sequence = raw.get(at..at + length)?;
        if sequence[1..].iter().any(|byte| byte & 0xc0 != 0x80) {
            return None;
        }
        match length {
            1 => units.push(u16::from(lead)),
            2 => {
                let value = (u16::from(lead & 0x1f) << 6) | u16::from(sequence[1] & 0x3f);
                if value < 0x80 && value != 0 {
                    return None;
                }
                units.push(value);
            }
            3 => {
                let value = (u16::from(lead & 0x0f) << 12)
                    | (u16::from(sequence[1] & 0x3f) << 6)
                    | u16::from(sequence[2] & 0x3f);
                if value < 0x800 {
                    return None;
                }
                units.push(value);
            }
            _ => {
                let text = std::str::from_utf8(sequence).ok()?;
                units.extend(text.encode_utf16());
            }
        }
        at += length;
    }
    String::from_utf16(&units).ok()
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
            let value = decode_modified_utf8(raw)
                .ok_or_else(|| format!("resource string {index} contains invalid UTF-8"))?;
            if value.encode_utf16().count() != utf16_length {
                return Err(format!("resource string {index} UTF-16 length mismatch"));
            }
            strings.push(value);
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

/// The `android.R.color` constants applications use most. Their IDs and values
/// are part of the public framework API.
fn framework_color(id: u32) -> Option<u32> {
    Some(match id {
        0x0106_0000 => 0xffaa_aaaa, // darker_gray
        0x0106_000b => 0xffff_ffff, // white
        0x0106_000c => 0xff00_0000, // black
        0x0106_000d => 0x0000_0000, // transparent
        _ => return None,
    })
}

/// Reads a name pool referenced from a package header, if present.
fn package_pool(data: &[u8], package: usize, offset: usize, limit: usize) -> Result<Vec<Arc<str>>, String> {
    if offset == 0 {
        return Ok(Vec::new());
    }
    let start = package.checked_add(offset)
        .filter(|start| start.checked_add(8).is_some_and(|end| end <= limit))
        .ok_or_else(|| "resource name pool outside package".to_owned())?;
    let size = u32_at(data, start + 4, limit)? as usize;
    if u16_at(data, start, limit)? != 0x0001 || start.checked_add(size).is_none_or(|end| end > limit) {
        return Err("invalid resource name pool".into());
    }
    Ok(parse_string_pool(data, start, size)?.into_iter().map(Arc::from).collect())
}

struct TypeContext<'a> {
    data: &'a [u8],
    global: &'a [Arc<str>],
    bag_items: usize,
}

impl TypeContext<'_> {
    fn value(&self, at: usize, limit: usize) -> Option<ResValue> {
        if at.checked_add(8).is_none_or(|end| end > limit) || u16_at(self.data, at, limit).ok()? < 8 {
            return None;
        }
        let data_type = *self.data.get(at + 3)?;
        let data = u32_at(self.data, at + 4, limit).ok()?;
        self.typed(data_type, data)
    }

    fn typed(&self, data_type: u8, data: u32) -> Option<ResValue> {
        let text = if data_type == TYPE_STRING {
            Some(self.global.get(data as usize)?.clone())
        } else {
            None
        };
        Some(ResValue { data_type, data, text })
    }

    /// Decodes one entry, returning its key-pool index and value.
    fn entry(&mut self, at: usize, limit: usize) -> Result<Option<(u32, ResEntry)>, String> {
        if at.checked_add(8).is_none_or(|end| end > limit) {
            return Ok(None);
        }
        let first = u16_at(self.data, at, limit)?;
        let flags = u16_at(self.data, at + 2, limit)?;
        if flags & 0x0008 != 0 {
            // Compact entry: u16 key, u16 flags (data type in the high byte), u32 data.
            let data = u32_at(self.data, at + 4, limit)?;
            return Ok(self.typed((flags >> 8) as u8, data)
                .map(|value| (u32::from(first), ResEntry::Value(value))));
        }
        let size = first as usize;
        if size < 8 {
            return Ok(None);
        }
        let key = u32_at(self.data, at + 4, limit)?;
        if flags & 0x0001 == 0 {
            return Ok(self.value(at + size, limit).map(|value| (key, ResEntry::Value(value))));
        }
        if size < 16 || at.checked_add(16).is_none_or(|end| end > limit) {
            return Ok(None);
        }
        let parent = u32_at(self.data, at + 8, limit)?;
        let count = u32_at(self.data, at + 12, limit)? as usize;
        let start = at + size;
        if start > limit || count > (limit - start) / 12 {
            return Err("resource bag exceeds its type chunk".into());
        }
        self.bag_items += count;
        if self.bag_items > MAX_BAG_ITEMS {
            return Err("resources.arsc bag items exceed the safe bound".into());
        }
        let mut items = Vec::with_capacity(count);
        for index in 0..count {
            let item = start + index * 12;
            let name = u32_at(self.data, item, limit)?;
            if let Some(value) = self.value(item + 4, limit) {
                items.push((name, value));
            }
        }
        Ok(Some((key, ResEntry::Bag { parent, items: items.into() })))
    }
}

fn parse_package(
    context: &mut TypeContext<'_>,
    table: &mut Table,
    position: usize,
    header_size: usize,
    chunk_end: usize,
) -> Result<(), String> {
    let data = context.data;
    if header_size < 12 {
        return Err("resource package header is truncated".into());
    }
    let package_id = u32_at(data, position + 8, chunk_end)? & 0xff;
    let (mut type_names, mut key_names) = (Vec::new(), Vec::new());
    if header_size >= 284 {
        let mut units = Vec::new();
        for index in 0..128 {
            let unit = u16_at(data, position + 12 + index * 2, chunk_end)?;
            if unit == 0 { break; }
            units.push(unit);
        }
        table.packages.insert(package_id, String::from_utf16_lossy(&units));
        let types_at = u32_at(data, position + 268, chunk_end)? as usize;
        let keys_at = u32_at(data, position + 276, chunk_end)? as usize;
        type_names = package_pool(data, position, types_at, chunk_end)?;
        key_names = package_pool(data, position, keys_at, chunk_end)?;
    }
    let type_id_offset = if header_size >= 288 { u32_at(data, position + 284, chunk_end)? } else { 0 };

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
            let type_flags = *data.get(child + 9).ok_or("missing resource type flags")?;
            let (sparse, offset16) = (type_flags & 0x01 != 0, type_flags & 0x02 != 0);
            let entry_count = u32_at(data, child + 12, child_end)? as usize;
            let entries_start = u32_at(data, child + 16, child_end)? as usize;
            if entry_count > 1_000_000 {
                return Err("resource entry count exceeds bound".into());
            }
            let config = if child_header >= 24 {
                ResourceConfig::parse(&data[child + 20..child + child_header])
                    .ok_or_else(|| "invalid resource configuration".to_owned())?
            } else {
                ResourceConfig::default()
            };
            let stride = if offset16 && !sparse { 2 } else { 4 };
            let offsets_start = child + child_header;
            let offsets_end = offsets_start.checked_add(entry_count * stride)
                .filter(|end| *end <= child_end)
                .ok_or_else(|| "resource entry offsets outside type chunk".to_owned())?;
            let type_name = type_id.checked_sub(1 + type_id_offset)
                .and_then(|index| type_names.get(index as usize)).cloned();

            for slot in 0..entry_count {
                let at = offsets_start + slot * stride;
                let (index, offset) = if sparse {
                    let index = u32::from(u16_at(data, at, offsets_end)?);
                    (index, u32::from(u16_at(data, at + 2, offsets_end)?) * 4)
                } else if offset16 {
                    let raw = u16_at(data, at, offsets_end)?;
                    if raw == u16::MAX { continue; }
                    (slot as u32, u32::from(raw) * 4)
                } else {
                    let raw = u32_at(data, at, offsets_end)?;
                    if raw == u32::MAX { continue; }
                    (slot as u32, raw)
                };
                let Some(entry_at) = child.checked_add(entries_start)
                    .and_then(|start| start.checked_add(offset as usize)) else { continue };
                let Some((key, entry)) = context.entry(entry_at, child_end)? else { continue };
                let id = (package_id << 24) | (type_id << 16) | (index & 0xffff);
                if let (Some(type_name), Some(key_name)) = (type_name.as_ref(), key_names.get(key as usize)) {
                    table.names.entry(id).or_insert_with(|| (type_name.clone(), key_name.clone()));
                    table.ids.entry((type_name.clone(), key_name.clone())).or_insert(id);
                }
                table.push(id, config.clone(), entry);
            }
        }
        child = child_end;
    }
    Ok(())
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

        let mut table = Table::default();
        let mut global_strings = Vec::<Arc<str>>::new();
        let mut bag_items = 0usize;
        let mut position = table_header_size;
        while position.checked_add(8).is_some_and(|end| end <= total) {
            let kind = u16_at(data, position, total)?;
            let header_size = u16_at(data, position + 2, total)? as usize;
            let chunk_size = u32_at(data, position + 4, total)? as usize;
            let chunk_end = position.checked_add(chunk_size)
                .filter(|end| chunk_size >= header_size && header_size >= 8 && *end <= total)
                .ok_or_else(|| "resource chunk outside table bounds".to_owned())?;
            if kind == 0x0001 {
                global_strings = parse_string_pool(data, position, chunk_size)?
                    .into_iter().map(Arc::from).collect();
            } else if kind == 0x0200 {
                let mut context = TypeContext { data, global: &global_strings, bag_items };
                parse_package(&mut context, &mut table, position, header_size, chunk_end)?;
                bag_items = context.bag_items;
            }
            position = chunk_end;
        }
        if position != total {
            return Err("resources.arsc contains an incomplete trailing chunk".into());
        }
        Ok(Self { table: Arc::new(table), ..Self::default() })
    }

    /// Merges a configuration split into this catalog. A value for the same ID
    /// and configuration is replaced; other configurations are kept side by side.
    pub fn merge(&mut self, other: ResourceCatalog) {
        self.file_cache = OnceLock::new();
        if self.table.entries.is_empty() && self.table.names.is_empty() {
            self.table = other.table;
            return;
        }
        let other = Arc::try_unwrap(other.table).unwrap_or_else(|shared| (*shared).clone());
        let table = Arc::make_mut(&mut self.table);
        for (id, candidates) in other.entries {
            for candidate in candidates {
                table.push(id, candidate.config, candidate.entry);
            }
        }
        for (id, name) in other.names {
            table.ids.entry(name.clone()).or_insert(id);
            table.names.entry(id).or_insert(name);
        }
        for (id, name) in other.packages {
            table.packages.entry(id).or_insert(name);
        }
    }

    pub fn set_display(&mut self, display: DisplayInfo) {
        self.display = Some(display);
        self.file_cache = OnceLock::new();
    }

    pub fn display(&self) -> DisplayInfo {
        self.display.unwrap_or_default()
    }

    /// Sets the guest locale from a BCP-47 tag such as `en-US` or `zh-Hant-TW`.
    pub fn set_locale(&mut self, tag: &str) -> Result<(), String> {
        let mut parts = tag.split(['-', '_']);
        let language = parts.next().unwrap_or("").to_ascii_lowercase();
        if !(2..=3).contains(&language.len()) || !language.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err(format!("invalid locale tag {tag:?}"));
        }
        let (mut region, mut script) = (String::new(), String::new());
        for part in parts {
            if part.len() == 4 && script.is_empty() && part.bytes().all(|b| b.is_ascii_alphabetic()) {
                script = part[..1].to_ascii_uppercase() + &part[1..].to_ascii_lowercase();
            } else if (part.len() == 2 && part.bytes().all(|b| b.is_ascii_alphabetic()))
                || (part.len() == 3 && part.bytes().all(|b| b.is_ascii_digit()))
            {
                region = part.to_ascii_uppercase();
                break;
            }
        }
        if language == "zh" && script.is_empty() {
            script = if matches!(region.as_str(), "TW" | "HK" | "MO") { "Hant" } else { "Hans" }.to_owned();
        }
        self.locale = (language, region, script);
        self.file_cache = OnceLock::new();
        Ok(())
    }

    /// Theme style applied to a Context that never called `setTheme`.
    pub fn set_default_theme(&mut self, style: u32) {
        self.default_theme = style;
    }

    pub fn default_theme(&self) -> u32 {
        self.default_theme
    }

    /// `(language, region)` currently used for selection.
    pub fn locale(&self) -> (&str, &str) {
        if self.locale.0.is_empty() { ("en", "US") } else { (&self.locale.0, &self.locale.1) }
    }

    pub fn device_config(&self) -> DeviceConfig {
        let display = self.display();
        let density = if display.density > 0.0 { display.density } else { 1.0 };
        let width_dp = (display.width_pixels as f32 / density) as u16;
        let height_dp = (display.height_pixels as f32 / density) as u16;
        let (long_edge, short_edge) = (width_dp.max(height_dp), width_dp.min(height_dp));
        let screen_size = if long_edge >= 960 && short_edge >= 720 { 4 }
            else if long_edge >= 640 && short_edge >= 480 { 3 }
            else if long_edge >= 470 { 2 }
            else { 1 };
        let (language, region) = self.locale();
        DeviceConfig {
            language: language.to_owned(),
            region: region.to_owned(),
            script: self.locale.2.clone(),
            orientation: if display.width_pixels > display.height_pixels { 2 } else { 1 },
            density_dpi: display.density_dpi.min(u32::from(u16::MAX)) as u16,
            width_px: display.width_pixels,
            height_px: display.height_pixels,
            smallest_width_dp: short_edge,
            width_dp,
            height_dp,
            screen_size,
            screen_long: u32::from(long_edge) * 100 >= u32::from(short_edge) * 167,
            night: false,
            sdk_version: DEFAULT_SDK_VERSION,
        }
    }

    /// The entry selected for the current device. When no candidate matches (for
    /// example only an unloaded split would), the first declared value is used.
    pub fn entry(&self, id: u32) -> Option<&ResEntry> {
        let candidates = self.table.entries.get(&id)?;
        if let [only] = candidates.as_slice() {
            return Some(&only.entry);
        }
        let device = self.device_config();
        let mut best: Option<&Candidate> = None;
        for candidate in candidates.iter().filter(|candidate| candidate.config.matches(&device)) {
            if best.is_none_or(|current| candidate.config.is_better_than(&current.config, &device)) {
                best = Some(candidate);
            }
        }
        best.or_else(|| candidates.iter().find(|candidate| candidate.config.is_default()))
            .or_else(|| candidates.first())
            .map(|candidate| &candidate.entry)
    }

    /// Follows reference chains and returns the final ID and value.
    pub fn resolve(&self, id: u32) -> Option<(u32, &ResValue)> {
        let mut current = id;
        for _ in 0..MAX_REFERENCE_DEPTH {
            match self.entry(current)? {
                ResEntry::Value(value) if value.is_reference() => current = value.data,
                ResEntry::Value(value) => return Some((current, value)),
                ResEntry::Bag { .. } => return None,
            }
        }
        None
    }

    /// Resolves a value found inside a bag or an attribute set.
    pub fn deref_value<'a>(&'a self, value: &'a ResValue) -> Option<(u32, &'a ResValue)> {
        if value.is_reference() { self.resolve(value.data) } else { Some((0, value)) }
    }

    /// Integer or boolean resource (`Resources.getInteger`).
    pub fn integer(&self, id: u32) -> Option<i32> {
        match self.resolve(id)?.1 {
            value if (TYPE_INT_DEC..=TYPE_LAST_INT).contains(&value.data_type) => Some(value.data as i32),
            _ => None,
        }
    }

    /// Boolean resource (`Resources.getBoolean`); any non-zero integer is true.
    pub fn boolean(&self, id: u32) -> Option<bool> {
        self.integer(id).map(|value| value != 0)
    }

    /// Dimension resource in pixels at the current display density.
    pub fn dimension(&self, id: u32) -> Option<f32> {
        let value = self.resolve(id)?.1;
        (value.data_type == TYPE_DIMENSION).then_some(())?;
        decode_dimension(value.data, &self.display())
    }

    /// Float resource (`Resources.getFloat`).
    pub fn float(&self, id: u32) -> Option<f32> {
        let value = self.resolve(id)?.1;
        (value.data_type == TYPE_FLOAT).then(|| f32::from_bits(value.data))
    }

    /// Fraction resource scaled by `base` (`%`) or `parent_base` (`%p`).
    pub fn fraction(&self, id: u32, base: f32, parent_base: f32) -> Option<f32> {
        let value = self.resolve(id)?.1;
        (value.data_type == TYPE_FRACTION).then_some(())?;
        let amount = complex_to_float(value.data);
        Some(match value.data & 0xf {
            0 => amount * base,
            1 => amount * parent_base,
            _ => return None,
        })
    }

    fn is_file_path(&self, id: u32, text: &str) -> bool {
        let prefixed = text.starts_with("res/") || text.starts_with("assets/");
        match self.table.names.get(&id) {
            Some((type_name, _)) if &**type_name == "string" => false,
            Some((type_name, _)) => prefixed || (text.contains('/') && matches!(&**type_name,
                "drawable" | "mipmap" | "layout" | "anim" | "animator" | "xml" | "raw" | "font"
                | "menu" | "transition" | "interpolator" | "navigation" | "color")),
            None => prefixed,
        }
    }

    pub fn string(&self, id: u32) -> Option<&str> {
        let (resolved, value) = self.resolve(id)?;
        let text = value.text.as_deref()?;
        (!self.is_file_path(resolved, text)).then_some(text)
    }

    /// Color resource. Color state lists are files and are resolved by the caller.
    pub fn color(&self, id: u32) -> Option<u32> {
        if id >> 24 == 0x01 {
            return framework_color(id);
        }
        let (resolved, value) = self.resolve(id)?;
        match value.data_type {
            TYPE_FIRST_COLOR..=TYPE_LAST_INT => Some(value.data),
            TYPE_INT_DEC | TYPE_INT_HEX
                if self.table.names.get(&resolved).is_some_and(|(kind, _)| &**kind == "color") => Some(value.data),
            _ => None,
        }
    }

    /// Package path of a file-backed resource (drawable, layout, raw, ...).
    pub fn file(&self, id: u32) -> Option<&str> {
        let (resolved, value) = self.resolve(id)?;
        let text = value.text.as_deref()?;
        self.is_file_path(resolved, text).then_some(text)
    }

    /// Every file-backed resource with the path selected for this device, by ID.
    pub fn file_entries(&self) -> Arc<Vec<(u32, String)>> {
        self.file_cache.get_or_init(|| {
            let mut files: Vec<(u32, String)> = self.table.entries.keys()
                .filter_map(|id| self.file(*id).map(|path| (*id, path.to_owned())))
                .collect();
            files.sort_unstable_by_key(|(id, _)| *id);
            Arc::new(files)
        }).clone()
    }

    /// `(parent, items)` of an array, plurals or style resource.
    pub fn bag(&self, id: u32) -> Option<(u32, &[(u32, ResValue)])> {
        let mut current = id;
        for _ in 0..MAX_REFERENCE_DEPTH {
            match self.entry(current)? {
                ResEntry::Bag { parent, items } => return Some((*parent, items)),
                ResEntry::Value(value) if value.is_reference() => current = value.data,
                ResEntry::Value(_) => return None,
            }
        }
        None
    }

    /// Array items in declaration order.
    pub fn array(&self, id: u32) -> Option<Vec<ResValue>> {
        if self.table.names.get(&id).is_some_and(|(kind, _)| matches!(&**kind, "style" | "plurals")) {
            return None;
        }
        self.bag(id).map(|(_, items)| items.iter().map(|(_, value)| value.clone()).collect())
    }

    pub fn string_array(&self, id: u32) -> Option<Vec<Option<String>>> {
        Some(self.array(id)?.iter().map(|value| {
            self.deref_value(value).and_then(|(_, value)| value.text.as_deref().map(str::to_owned))
        }).collect())
    }

    pub fn int_array(&self, id: u32) -> Option<Vec<i32>> {
        Some(self.array(id)?.iter().map(|value| {
            self.deref_value(value)
                .filter(|(_, value)| (TYPE_INT_DEC..=TYPE_LAST_INT).contains(&value.data_type))
                .map_or(0, |(_, value)| value.data as i32)
        }).collect())
    }

    /// Plural string for `quantity` under the current language rules.
    pub fn plural(&self, id: u32, quantity: i64) -> Option<&str> {
        let (_, items) = self.bag(id)?;
        let wanted = plural_category(self.locale().0, quantity);
        let item = items.iter().find(|(key, _)| *key == wanted)
            .or_else(|| items.iter().find(|(key, _)| *key == PLURAL_OTHER))?;
        match &item.1 {
            value if value.is_reference() => self.string(value.data),
            value => value.text.as_deref(),
        }
    }

    /// Style attributes with parent styles applied first.
    pub fn style(&self, id: u32) -> Option<BTreeMap<u32, ResValue>> {
        let mut chain = Vec::new();
        let mut current = id;
        while current != 0 && chain.len() < MAX_STYLE_DEPTH {
            let Some((parent, items)) = self.bag(current) else { break };
            chain.push(items);
            current = parent;
        }
        if chain.is_empty() {
            return None;
        }
        let mut merged = BTreeMap::new();
        for items in chain.into_iter().rev() {
            for (attribute, value) in items {
                merged.insert(*attribute, value.clone());
            }
        }
        Some(merged)
    }

    /// `Resources.getIdentifier`; `name` may be `package:type/entry`.
    pub fn identifier(&self, name: &str, default_type: &str, default_package: &str) -> u32 {
        let (package, rest) = name.split_once(':').unwrap_or((default_package, name));
        let (kind, entry) = rest.split_once('/').unwrap_or((default_type, rest));
        if !package.is_empty() && !self.table.packages.is_empty()
            && !self.table.packages.values().any(|candidate| candidate == package)
        {
            return 0;
        }
        self.table.ids.get(&(Arc::from(kind), Arc::from(entry))).copied().unwrap_or(0)
    }

    /// `(package, type, entry)` names of a resource ID.
    pub fn names(&self, id: u32) -> Option<(&str, &str, &str)> {
        let (kind, entry) = self.table.names.get(&id)?;
        let package = self.table.packages.get(&(id >> 24)).map_or("", String::as_str);
        Some((package, kind, entry))
    }

    /// Number of resource IDs with at least one value.
    pub fn len(&self) -> usize {
        self.table.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.table.entries.is_empty()
    }
}

#[cfg(test)]
impl ResourceCatalog {
    pub(crate) fn put_entry(&mut self, id: u32, config: ResourceConfig, entry: ResEntry) {
        self.file_cache = OnceLock::new();
        Arc::make_mut(&mut self.table).push(id, config, entry);
    }

    pub(crate) fn put_value(&mut self, id: u32, default_config: bool, data_type: u8, data: u32) {
        let config = if default_config {
            ResourceConfig::default()
        } else {
            ResourceConfig { orientation: 2, ..ResourceConfig::default() }
        };
        self.put_entry(id, config, ResEntry::Value(ResValue::new(data_type, data)));
    }

    pub(crate) fn put_string(&mut self, id: u32, text: &str) {
        self.put_entry(id, ResourceConfig::default(), ResEntry::Value(ResValue::string(text)));
    }

    pub(crate) fn put_file(&mut self, id: u32, path: &str) {
        self.put_string(id, path);
    }

    pub(crate) fn put_color(&mut self, id: u32, argb: u32) {
        self.put_value(id, true, TYPE_FIRST_COLOR, argb);
    }

    pub(crate) fn put_bag(&mut self, id: u32, parent: u32, items: Vec<(u32, ResValue)>) {
        self.put_entry(id, ResourceConfig::default(), ResEntry::Bag { parent, items: items.into() });
    }

    pub(crate) fn put_name(&mut self, id: u32, package: &str, kind: &str, entry: &str) {
        let table = Arc::make_mut(&mut self.table);
        table.packages.insert(id >> 24, package.to_owned());
        table.names.insert(id, (Arc::from(kind), Arc::from(entry)));
        table.ids.insert((Arc::from(kind), Arc::from(entry)), id);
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
        base.put_string(0x7f010001, "Base");
        base.put_string(0x7f010002, "Keep");
        base.put_file(0x7f020001, "res/drawable/base.png");
        let mut split = ResourceCatalog::default();
        split.put_string(0x7f010001, "Localized");
        split.put_color(0x7f030001, 0xff123456);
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
