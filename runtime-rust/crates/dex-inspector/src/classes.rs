//! Bounds-checked discovery of DEX classes and encoded methods.
//! This is metadata parsing only; it does not verify or execute Android code.

use crate::{read_code_item, CodeItemError};

const HEADER: usize = 0x70;
const NO_INDEX: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassReadError {
    TruncatedHeader,
    InvalidMagic,
    InvalidFileSize,
    InvalidHeader,
    InvalidTable,
    InvalidIndex,
    InvalidClassData,
    InvalidClassDataAt { class_index: u32, offset: u32 },
    InvalidUleb128,
    InvalidCodeItem,
    InvalidInstructions,
    InstructionDecode { method_index: u32, code_offset: u32, reason: super::DecodeError },
    RegisterOperandDecode { method_index: u32, code_offset: u32, reason: super::DecodeError },
    InvalidRegisterLayoutAt { method_index: u32, code_offset: u32 },
    InvalidRegisterLayout,
    InvalidMethodKind,
    DuplicateMethod,
    InvalidFieldKind,
    DuplicateField,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodDefinition {
    pub method_index: u32,
    pub name: String,
    pub prototype: String,
    pub access_flags: u32,
    pub code_offset: u32,
    pub is_direct: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDefinition {
    pub field_index: u32,
    pub name: String,
    pub field_type: String,
    pub access_flags: u32,
    pub is_static: bool,
    /// Integer value from the class_def_item static_values encoded array.
    /// Android R resource fields use this to carry their actual resource IDs.
    pub initial_int_value: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassDefinition {
    pub class_index: u32,
    pub descriptor: String,
    pub access_flags: u32,
    pub superclass_index: Option<u32>,
    pub interface_descriptors: Vec<String>,
    pub static_field_count: u32,
    pub instance_field_count: u32,
    pub direct_method_count: u32,
    pub virtual_method_count: u32,
    pub fields: Vec<FieldDefinition>,
    pub methods: Vec<MethodDefinition>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodReference {
    pub method_index: u32,
    pub class_descriptor: String,
    pub name: String,
    pub prototype: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldReference {
    pub field_index: u32,
    pub class_descriptor: String,
    pub name: String,
    pub field_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassInventory {
    pub classes: Vec<ClassDefinition>,
    /// Resolved method_id table, including references to classes outside this DEX.
    pub method_references: Vec<MethodReference>,
    /// Resolved field_id table, including references to classes outside this DEX.
    pub field_references: Vec<FieldReference>,
    /// DEX string_ids table in its original index order.
    pub strings: Vec<String>,
    /// DEX type_ids table resolved to descriptors in its original index order.
    pub type_descriptors: Vec<String>,
    /// DEX proto_ids table resolved to full prototypes in its original index order.
    pub proto_references: Vec<String>,
    /// DEX 038+ method_handle_items resolved to their target members.
    pub method_handles: Vec<ResolvedMethodHandle>,
    /// DEX 038+ call_site_id_items resolved to their bootstrap method and
    /// static arguments. Empty for older DEX versions.
    pub call_sites: Vec<ResolvedCallSite>,
}

/// A resolved DEX method_handle_item: which member it points at and how it
/// is used. `signature` is the method prototype, or the field type
/// descriptor when the kind references a field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMethodHandle {
    pub index: u32,
    pub kind: crate::linkage::MethodHandleKind,
    pub class: String,
    pub name: String,
    pub signature: String,
}

/// One decoded call-site bootstrap argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapValue {
    Null,
    Boolean(bool),
    Int(i32),
    Long(i64),
    String(String),
    /// A method_handle encoded value, resolved against this DEX's handle table.
    MethodHandle(ResolvedMethodHandle),
    /// A method_type encoded value, resolved to its prototype descriptor.
    MethodType(String),
}

/// A resolved DEX call_site_id_item: the bootstrap method handle, the
/// invokedynamic signature and the static bootstrap arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCallSite {
    pub index: u32,
    pub bootstrap: ResolvedMethodHandle,
    pub method_type: String,
    pub arguments: Vec<BootstrapValue>,
}

fn u16le(b: &[u8], o: usize) -> Result<u16, ClassReadError> {
    let s = b.get(o..o.checked_add(2).ok_or(ClassReadError::InvalidTable)?)
        .ok_or(ClassReadError::InvalidTable)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn u32le(b: &[u8], o: usize) -> Result<u32, ClassReadError> {
    let s = b.get(o..o.checked_add(4).ok_or(ClassReadError::InvalidTable)?)
        .ok_or(ClassReadError::InvalidTable)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn table(b: &[u8], count: u32, offset: u32, item_size: usize) -> Result<std::ops::Range<usize>, ClassReadError> {
    let n = usize::try_from(count).map_err(|_| ClassReadError::InvalidTable)?;
    let start = usize::try_from(offset).map_err(|_| ClassReadError::InvalidTable)?;
    if n > 1_000_000 { return Err(ClassReadError::InvalidTable); }
    if n == 0 { return if start <= b.len() { Ok(start..start) } else { Err(ClassReadError::InvalidTable) }; }
    if start < HEADER || start % 4 != 0 { return Err(ClassReadError::InvalidTable); }
    let end = start.checked_add(n.checked_mul(item_size).ok_or(ClassReadError::InvalidTable)?)
        .filter(|e| *e <= b.len()).ok_or(ClassReadError::InvalidTable)?;
    Ok(start..end)
}

fn uleb(b: &[u8], p: &mut usize) -> Result<u32, ClassReadError> {
    let mut value = 0u32;
    for i in 0..5usize {
        let byte = *b.get(*p).ok_or(ClassReadError::InvalidClassData)?;
        *p += 1;
        if i == 4 && byte & 0xf0 != 0 { return Err(ClassReadError::InvalidUleb128); }
        value |= u32::from(byte & 0x7f) << (i * 7);
        if byte & 0x80 == 0 { return Ok(value); }
    }
    Err(ClassReadError::InvalidUleb128)
}

fn encoded_value_int(b: &[u8], p: &mut usize, depth: usize) -> Result<Option<i32>, ClassReadError> {
    if depth > 32 { return Err(ClassReadError::InvalidClassData); }
    let header = *b.get(*p).ok_or(ClassReadError::InvalidClassData)?;
    *p += 1;
    let value_type = header & 0x1f;
    let value_arg = usize::from(header >> 5);
    match value_type {
        0x00 | 0x02 | 0x03 | 0x04 => {
            let byte_count = value_arg + 1;
            let maximum = match value_type { 0x00 => 1, 0x02 | 0x03 => 2, _ => 4 };
            if byte_count > maximum { return Err(ClassReadError::InvalidClassData); }
            let end = (*p).checked_add(byte_count).filter(|end| *end <= b.len())
                .ok_or(ClassReadError::InvalidClassData)?;
            let mut raw = 0u32;
            for (shift, byte) in b[*p..end].iter().enumerate() {
                raw |= u32::from(*byte) << (shift * 8);
            }
            *p = end;
            let value = match value_type {
                0x00 => i32::from(raw as u8 as i8),
                0x02 => i32::from(raw as u16 as i16),
                0x03 => i32::from(raw as u16),
                _ => {
                    let shift = 32 - byte_count * 8;
                    ((raw << shift) as i32) >> shift
                }
            };
            Ok(Some(value))
        }
        0x1f => {
            if value_arg > 1 { return Err(ClassReadError::InvalidClassData); }
            Ok(Some(value_arg as i32))
        }
        0x1e => {
            if value_arg != 0 { return Err(ClassReadError::InvalidClassData); }
            Ok(None)
        }
        0x1c => {
            if value_arg != 0 { return Err(ClassReadError::InvalidClassData); }
            let count = usize::try_from(uleb(b, p)?).map_err(|_| ClassReadError::InvalidClassData)?;
            if count > 1_000_000 { return Err(ClassReadError::InvalidClassData); }
            for _ in 0..count { let _ = encoded_value_int(b, p, depth + 1)?; }
            Ok(None)
        }
        0x1d => {
            if value_arg != 0 { return Err(ClassReadError::InvalidClassData); }
            let _annotation_type = uleb(b, p)?;
            let count = usize::try_from(uleb(b, p)?).map_err(|_| ClassReadError::InvalidClassData)?;
            if count > 1_000_000 { return Err(ClassReadError::InvalidClassData); }
            for _ in 0..count {
                let _name_index = uleb(b, p)?;
                let _ = encoded_value_int(b, p, depth + 1)?;
            }
            Ok(None)
        }
        _ => {
            let byte_count = value_arg + 1;
            if byte_count > 8 { return Err(ClassReadError::InvalidClassData); }
            *p = (*p).checked_add(byte_count).filter(|end| *end <= b.len())
                .ok_or(ClassReadError::InvalidClassData)?;
            Ok(None)
        }
    }
}

fn encoded_array_int_values(b: &[u8], offset: u32) -> Result<Vec<Option<i32>>, ClassReadError> {
    let mut p = usize::try_from(offset).map_err(|_| ClassReadError::InvalidClassData)?;
    if p < HEADER || p >= b.len() { return Err(ClassReadError::InvalidClassData); }
    let count = usize::try_from(uleb(b, &mut p)?).map_err(|_| ClassReadError::InvalidClassData)?;
    if count > 1_000_000 { return Err(ClassReadError::InvalidClassData); }
    let mut values = Vec::with_capacity(count);
    for _ in 0..count { values.push(encoded_value_int(b, &mut p, 0)?); }
    Ok(values)
}

fn delta_index(previous: u32, delta: u32, count: u32) -> Result<u32, ClassReadError> {
    let value = previous.checked_add(delta).ok_or(ClassReadError::InvalidIndex)?;
    if value >= count { return Err(ClassReadError::InvalidIndex); }
    Ok(value)
}


fn dex_string(
    b: &[u8], strings: &std::ops::Range<usize>, string_count: u32, index: u32,
) -> Result<String, ClassReadError> {
    if index >= string_count { return Err(ClassReadError::InvalidIndex); }
    let at = strings.start.checked_add(index as usize * 4).ok_or(ClassReadError::InvalidIndex)?;
    let data_offset = usize::try_from(u32le(b, at)?).map_err(|_| ClassReadError::InvalidClassData)?;
    if data_offset < HEADER || data_offset >= b.len() { return Err(ClassReadError::InvalidClassData); }
    let mut p = data_offset;
    let utf16_length = usize::try_from(uleb(b, &mut p)?).map_err(|_| ClassReadError::InvalidClassData)?;
    if utf16_length > b.len() { return Err(ClassReadError::InvalidClassData); }
    let mut units = Vec::with_capacity(utf16_length);
    loop {
        let first = *b.get(p).ok_or(ClassReadError::InvalidClassData)?;
        p += 1;
        if first == 0 { break; }
        let unit = if first <= 0x7f {
            u16::from(first)
        } else if first & 0xe0 == 0xc0 {
            let second = *b.get(p).ok_or(ClassReadError::InvalidClassData)?;
            p += 1;
            if second & 0xc0 != 0x80 { return Err(ClassReadError::InvalidClassData); }
            let value = (u16::from(first & 0x1f) << 6) | u16::from(second & 0x3f);
            if value != 0 && value < 0x80 { return Err(ClassReadError::InvalidClassData); }
            value
        } else if first & 0xf0 == 0xe0 {
            let second = *b.get(p).ok_or(ClassReadError::InvalidClassData)?;
            let third = *b.get(p + 1).ok_or(ClassReadError::InvalidClassData)?;
            p += 2;
            if second & 0xc0 != 0x80 || third & 0xc0 != 0x80 {
                return Err(ClassReadError::InvalidClassData);
            }
            let value = (u16::from(first & 0x0f) << 12)
                | (u16::from(second & 0x3f) << 6) | u16::from(third & 0x3f);
            if value < 0x800 { return Err(ClassReadError::InvalidClassData); }
            value
        } else {
            return Err(ClassReadError::InvalidClassData);
        };
        units.push(unit);
        if units.len() > utf16_length { return Err(ClassReadError::InvalidClassData); }
    }
    if units.len() != utf16_length { return Err(ClassReadError::InvalidClassData); }
    // DEX Modified UTF-8 stores UTF-16 code units. Java strings may contain
    // isolated surrogate code units; Rust strings cannot represent those values,
    // so preserve the string table entry with U+FFFD rather than rejecting the
    // entire class inventory. Valid surrogate pairs still decode losslessly.
    Ok(String::from_utf16_lossy(&units))
}

fn type_descriptor(
    b: &[u8], strings: &std::ops::Range<usize>, types: &std::ops::Range<usize>,
    string_count: u32, type_count: u32, type_index: u32,
) -> Result<String, ClassReadError> {
    if type_index >= type_count { return Err(ClassReadError::InvalidIndex); }
    let at = types.start.checked_add(type_index as usize * 4).ok_or(ClassReadError::InvalidIndex)?;
    dex_string(b, strings, string_count, u32le(b, at)?)
}

fn proto_signature(
    b: &[u8], strings: &std::ops::Range<usize>, types: &std::ops::Range<usize>,
    protos: &std::ops::Range<usize>, string_count: u32, type_count: u32, proto_index: u32,
) -> Result<String, ClassReadError> {
    if proto_index as usize >= protos.len() / 12 { return Err(ClassReadError::InvalidIndex); }
    let at = protos.start + proto_index as usize * 12;
    let return_type = u32le(b, at + 4)?;
    let parameters_offset = u32le(b, at + 8)?;
    let mut signature = String::from("(");
    if parameters_offset != 0 {
        let list = usize::try_from(parameters_offset).map_err(|_| ClassReadError::InvalidClassData)?;
        if list < HEADER || list % 4 != 0 { return Err(ClassReadError::InvalidClassData); }
        let count = usize::try_from(u32le(b, list)?).map_err(|_| ClassReadError::InvalidClassData)?;
        if count > 1_000_000 || list.checked_add(4).and_then(|v| v.checked_add(count.checked_mul(2)?))
            .filter(|end| *end <= b.len()).is_none() {
            return Err(ClassReadError::InvalidClassData);
        }
        for i in 0..count {
            let type_index = u32::from(u16le(b, list + 4 + i * 2)?);
            signature.push_str(&type_descriptor(b, strings, types, string_count, type_count, type_index)?);
        }
    }
    signature.push(')');
    signature.push_str(&type_descriptor(b, strings, types, string_count, type_count, return_type)?);
    Ok(signature)
}

fn parameter_word_count(prototype: &str) -> Result<u16, ClassReadError> {
    let params = prototype.strip_prefix('(')
        .and_then(|value| value.split_once(')').map(|(args, _)| args))
        .ok_or(ClassReadError::InvalidRegisterLayout)?;
    let bytes = params.as_bytes();
    let mut cursor = 0usize;
    let mut words = 0u16;
    while cursor < bytes.len() {
        let mut dimensions = 0usize;
        while bytes.get(cursor) == Some(&b'[') {
            dimensions += 1;
            cursor += 1;
        }
        let kind = *bytes.get(cursor).ok_or(ClassReadError::InvalidRegisterLayout)?;
        cursor += 1;
        match kind {
            b'L' => {
                let tail = params.get(cursor..).ok_or(ClassReadError::InvalidRegisterLayout)?;
                let end = tail.find(';').ok_or(ClassReadError::InvalidRegisterLayout)?;
                if end == 0 { return Err(ClassReadError::InvalidRegisterLayout); }
                cursor += end + 1;
                let _ = dimensions;
                words = words.checked_add(1).ok_or(ClassReadError::InvalidRegisterLayout)?;
            }
            b'Z' | b'B' | b'C' | b'S' | b'I' | b'F' | b'J' | b'D' => {
                let width = if dimensions > 0 { 1 } else if matches!(kind, b'J' | b'D') { 2 } else { 1 };
                words = words.checked_add(width).ok_or(ClassReadError::InvalidRegisterLayout)?;
            }
            _ => return Err(ClassReadError::InvalidRegisterLayout),
        }
    }
    Ok(words)
}

pub fn validate_method_register_layout(
    registers_size: u16,
    ins_size: u16,
    access_flags: u32,
    prototype: &str,
) -> Result<(), ClassReadError> {
    let receiver_words = if access_flags & 0x0008 == 0 { 1u16 } else { 0u16 };
    let expected = parameter_word_count(prototype)?
        .checked_add(receiver_words)
        .ok_or(ClassReadError::InvalidRegisterLayout)?;
    if ins_size != expected || registers_size < ins_size {
        return Err(ClassReadError::InvalidRegisterLayout);
    }
    Ok(())
}

fn class_data(
    b: &[u8], offset: u32, class_index: u32, fields: &std::ops::Range<usize>,
    methods: &std::ops::Range<usize>, strings: &std::ops::Range<usize>,
    types: &std::ops::Range<usize>, protos: &std::ops::Range<usize>,
    field_count: u32, method_count: u32, string_count: u32, type_count: u32,
    validate_code_items: bool,
) -> Result<ClassDefinition, ClassReadError> {
    let mut p = usize::try_from(offset).map_err(|_| ClassReadError::InvalidClassData)?;
    if p < HEADER || p >= b.len() { return Err(ClassReadError::InvalidClassData); }
    let static_fields = uleb(b, &mut p)?;
    let instance_fields = uleb(b, &mut p)?;
    let direct_methods = uleb(b, &mut p)?;
    let virtual_methods = uleb(b, &mut p)?;
    if u64::from(static_fields) + u64::from(instance_fields) > b.len() as u64
        || u64::from(direct_methods) + u64::from(virtual_methods) > b.len() as u64 {
        return Err(ClassReadError::InvalidClassData);
    }

    let mut found_fields = Vec::new();
    let mut seen_field_indices = std::collections::HashSet::new();
    for (count, is_static) in [(static_fields, true), (instance_fields, false)] {
        let mut idx = 0;
        for _ in 0..count {
            idx = delta_index(idx, uleb(b, &mut p)?, field_count)?;
            let flags = uleb(b, &mut p)?;
            let at = fields.start.checked_add(idx as usize * 8).ok_or(ClassReadError::InvalidIndex)?;
            if at.checked_add(8).filter(|end| *end <= fields.end).is_none()
                || u32::from(u16le(b, at)?) != class_index {
                return Err(ClassReadError::InvalidIndex);
            }
            if !seen_field_indices.insert(idx) {
                return Err(ClassReadError::DuplicateField);
            }
            if (flags & 0x0008 != 0) != is_static {
                return Err(ClassReadError::InvalidFieldKind);
            }
            let type_index = u32::from(u16le(b, at + 2)?);
            let name_index = u32le(b, at + 4)?;
            found_fields.push(FieldDefinition {
                field_index: idx,
                name: dex_string(b, strings, string_count, name_index)?,
                field_type: type_descriptor(b, strings, types, string_count, type_count, type_index)?,
                access_flags: flags,
                is_static,
                initial_int_value: None,
            });
        }
    }

    let mut found = Vec::new();
    let mut seen_method_indices = std::collections::HashSet::new();
    for (count, is_direct) in [(direct_methods, true), (virtual_methods, false)] {
        let mut idx = 0;
        for _ in 0..count {
            idx = delta_index(idx, uleb(b, &mut p)?, method_count)?;
            let flags = uleb(b, &mut p)?;
            let code = uleb(b, &mut p)?;
            let at = methods.start.checked_add(idx as usize * 8).ok_or(ClassReadError::InvalidIndex)?;
            if at >= methods.end || u32::from(u16le(b, at)?) != class_index {
                return Err(ClassReadError::InvalidIndex);
            }
            let proto_index = u32::from(u16le(b, at + 2)?);
            let name_index = u32le(b, at + 4)?;
            let name = dex_string(b, strings, string_count, name_index)?;
            let prototype = proto_signature(b, strings, types, protos, string_count, type_count, proto_index)?;
            if !seen_method_indices.insert(idx) {
                return Err(ClassReadError::DuplicateMethod);
            }
            let should_be_direct = flags & (0x0002 | 0x0008 | 0x10000) != 0
                || name == "<init>" || name == "<clinit>";
            if should_be_direct != is_direct {
                return Err(ClassReadError::InvalidMethodKind);
            }
            if (name == "<init>" || name == "<clinit>") && flags & 0x10000 == 0 {
                return Err(ClassReadError::InvalidMethodKind);
            }
            if code != 0 && validate_code_items {
                let body = read_code_item(b, code).map_err(|error| match error {
                    CodeItemError::InstructionDecode(reason) => ClassReadError::InstructionDecode {
                        method_index: idx, code_offset: code, reason,
                    },
                    CodeItemError::InvalidInstructions => ClassReadError::InvalidInstructions,
                    _ => ClassReadError::InvalidCodeItem,
                })?;
                validate_method_register_layout(body.registers_size, body.ins_size, flags, &prototype)
                    .map_err(|_| ClassReadError::InvalidRegisterLayoutAt {
                        method_index: idx, code_offset: code,
                    })?;
                super::validate_register_operands(body.instructions, body.registers_size)
                    .map_err(|reason| ClassReadError::RegisterOperandDecode {
                        method_index: idx, code_offset: code, reason,
                    })?;
            }
            found.push(MethodDefinition {
                method_index: idx, name, prototype, access_flags: flags, code_offset: code, is_direct
            });
        }
    }
    Ok(ClassDefinition {
        class_index, descriptor: String::new(), access_flags: 0, superclass_index: None,
        interface_descriptors: Vec::new(),
        static_field_count: static_fields, instance_field_count: instance_fields,
        direct_method_count: direct_methods, virtual_method_count: virtual_methods,
        fields: found_fields,
        methods: found,
    })
}

/// Reads class definitions and their encoded fields/methods after validating DEX table bounds.
/// Resolves one raw method_handle_item against the method/field tables.
fn resolve_method_handle(
    b: &[u8],
    handle: &crate::linkage::DexMethodHandle,
    index: u32,
    string_ids: &std::ops::Range<usize>,
    types: &std::ops::Range<usize>,
    protos: &std::ops::Range<usize>,
    methods: &std::ops::Range<usize>,
    fields: &std::ops::Range<usize>,
    string_count: u32,
    type_count: u32,
    dex_string: &dyn Fn(&[u8], u32) -> Result<String, ClassReadError>,
) -> Result<ResolvedMethodHandle, ClassReadError> {
    let type_descriptor = |type_index: usize| -> Result<String, ClassReadError> {
        if type_index >= type_count as usize { return Err(ClassReadError::InvalidIndex); }
        let at = types.start.checked_add(type_index * 4).ok_or(ClassReadError::InvalidIndex)?;
        let string_index = u32le(b, at)?;
        if string_index >= string_count { return Err(ClassReadError::InvalidIndex); }
        dex_string(b, string_index)
    };
    if handle.kind.references_field() {
        let at = fields.start.checked_add(handle.member_index as usize * 8)
            .filter(|at| at.checked_add(8).map(|end| end <= fields.end).unwrap_or(false))
            .ok_or(ClassReadError::InvalidIndex)?;
        let class_index = usize::from(u16le(b, at)?);
        let type_index = usize::from(u16le(b, at + 2)?);
        let name_index = u32le(b, at + 4)?;
        Ok(ResolvedMethodHandle {
            index,
            kind: handle.kind,
            class: type_descriptor(class_index)?,
            name: dex_string(b, name_index)?,
            signature: type_descriptor(type_index)?,
        })
    } else {
        let at = methods.start.checked_add(handle.member_index as usize * 8)
            .filter(|at| at.checked_add(8).map(|end| end <= methods.end).unwrap_or(false))
            .ok_or(ClassReadError::InvalidIndex)?;
        let class_index = usize::from(u16le(b, at)?);
        let proto_index = usize::from(u16le(b, at + 2)?);
        let name_index = u32le(b, at + 4)?;
        Ok(ResolvedMethodHandle {
            index,
            kind: handle.kind,
            class: type_descriptor(class_index)?,
            name: dex_string(b, name_index)?,
            signature: proto_signature(b, string_ids, types, protos, string_count, type_count, proto_index as u32)?,
        })
    }
}

/// Decodes one encoded_value from a call-site bootstrap array into the subset
/// of value types bootstrap methods can meaningfully consume. Any other type
/// is an error: unknown bootstrap data must fail closed, not drop silently.
fn decode_bootstrap_value(
    b: &[u8],
    p: &mut usize,
    strings: &dyn Fn(&[u8], u32) -> Result<String, ClassReadError>,
    protos: &dyn Fn(u32) -> Result<String, ClassReadError>,
    handles: &[crate::linkage::DexMethodHandle],
    resolved_handles: &[ResolvedMethodHandle],
) -> Result<BootstrapValue, ClassReadError> {
    let header = *b.get(*p).ok_or(ClassReadError::InvalidClassData)?;
    *p += 1;
    let value_type = header & 0x1f;
    let value_arg = usize::from(header >> 5);
    let index_value = |p: &mut usize, arg: usize| -> Result<u32, ClassReadError> {
        if arg < 1 || arg > 4 { return Err(ClassReadError::InvalidClassData); }
        let end = p.checked_add(arg).filter(|end| *end <= b.len()).ok_or(ClassReadError::InvalidClassData)?;
        let mut raw = 0u32;
        for (shift, byte) in b[*p..end].iter().enumerate() {
            raw |= u32::from(*byte) << (shift * 8);
        }
        *p = end;
        Ok(raw)
    };
    let numeric = |p: &mut usize, arg: usize| -> Result<i64, ClassReadError> {
        let byte_count = arg + 1;
        if byte_count > 8 { return Err(ClassReadError::InvalidClassData); }
        let end = p.checked_add(byte_count).filter(|end| *end <= b.len()).ok_or(ClassReadError::InvalidClassData)?;
        let mut raw = 0u64;
        for (shift, byte) in b[*p..end].iter().enumerate() {
            raw |= u64::from(*byte) << (shift * 8);
        }
        *p = end;
        let shift = 64 - byte_count * 8;
        Ok(((raw << shift) as i64) >> shift)
    };
    match value_type {
        0x1e => Ok(BootstrapValue::Null),
        0x1f => {
            if value_arg > 1 { return Err(ClassReadError::InvalidClassData); }
            Ok(BootstrapValue::Boolean(value_arg != 0))
        }
        0x00 | 0x02 | 0x03 | 0x04 => Ok(BootstrapValue::Int(numeric(p, value_arg)? as i32)),
        0x05 => Ok(BootstrapValue::Long(numeric(p, value_arg)?)),
        0x0a => {
            let string_index = index_value(p, value_arg)?;
            Ok(BootstrapValue::String(strings(b, string_index)?))
        }
        0x08 => {
            let proto_index = index_value(p, value_arg)?;
            Ok(BootstrapValue::MethodType(protos(proto_index)?))
        }
        0x09 => {
            let handle_index = index_value(p, value_arg)?;
            let _raw = handles.get(handle_index as usize).ok_or(ClassReadError::InvalidIndex)?;
            Ok(BootstrapValue::MethodHandle(
                resolved_handles.get(handle_index as usize).cloned().ok_or(ClassReadError::InvalidIndex)?,
            ))
        }
        _ => Err(ClassReadError::InvalidClassData),
    }
}

fn inspect_classes_internal(bytes: &[u8], validate_code_items: bool) -> Result<ClassInventory, ClassReadError> {
    if bytes.len() < HEADER { return Err(ClassReadError::TruncatedHeader); }
    if bytes.get(0..4) != Some(&b"dex\n"[..])
        || !bytes.get(4..7).is_some_and(|v| v.iter().all(u8::is_ascii_digit))
        || bytes[7] != 0 {
        return Err(ClassReadError::InvalidMagic);
    }
    let size = usize::try_from(u32le(bytes, 0x20)?).map_err(|_| ClassReadError::InvalidFileSize)?;
    if size < HEADER || size > bytes.len() { return Err(ClassReadError::InvalidFileSize); }
    let b = &bytes[..size];
    if u32le(b, 0x24)? as usize != HEADER || u32le(b, 0x28)? != 0x1234_5678 {
        return Err(ClassReadError::InvalidHeader);
    }

    let string_count = u32le(b, 0x38)?;
    let type_count = u32le(b, 0x40)?;
    let proto_count = u32le(b, 0x48)?;
    let field_count = u32le(b, 0x50)?;
    let method_count = u32le(b, 0x58)?;
    let class_count = u32le(b, 0x60)?;
    let string_ids = table(b, string_count, u32le(b, 0x3c)?, 4)?;
    let types = table(b, type_count, u32le(b, 0x44)?, 4)?;
    let protos = table(b, proto_count, u32le(b, 0x4c)?, 12)?;
    let fields = table(b, field_count, u32le(b, 0x54)?, 8)?;
    let methods = table(b, method_count, u32le(b, 0x5c)?, 8)?;
    let defs = table(b, class_count, u32le(b, 0x64)?, 32)?;

    for i in 0..type_count as usize {
        if u32le(b, types.start + i * 4)? >= string_count { return Err(ClassReadError::InvalidIndex); }
    }
    for i in 0..proto_count as usize {
        let at = protos.start + i * 12;
        if u32le(b, at)? >= string_count || u32le(b, at + 4)? >= type_count {
            return Err(ClassReadError::InvalidIndex);
        }
    }
    for i in 0..field_count as usize {
        let at = fields.start + i * 8;
        if u32::from(u16le(b, at)?) >= type_count
            || u32::from(u16le(b, at + 2)?) >= type_count
            || u32le(b, at + 4)? >= string_count { return Err(ClassReadError::InvalidIndex); }
    }
    for i in 0..method_count as usize {
        let at = methods.start + i * 8;
        if u32::from(u16le(b, at)?) >= type_count
            || u32::from(u16le(b, at + 2)?) >= proto_count
            || u32le(b, at + 4)? >= string_count { return Err(ClassReadError::InvalidIndex); }
    }

    // Preserve the DEX identifier tables in their exact index order. DEX opcodes
    // refer to string_ids, type_ids, field_ids and method_ids independently.
    let mut strings = Vec::with_capacity(string_count as usize);
    for index in 0..string_count {
        strings.push(dex_string(b, &string_ids, string_count, index)?);
    }

    // Resolve the DEX identifier tables before class loading. These tables include
    // references to framework and library classes that are not defined in this DEX.
    let mut method_references = Vec::with_capacity(method_count as usize);
    for index in 0..method_count {
        let at = methods.start + index as usize * 8;
        let owner = u32::from(u16le(b, at)?);
        let proto = u32::from(u16le(b, at + 2)?);
        let name_index = u32le(b, at + 4)?;
        method_references.push(MethodReference {
            method_index: index,
            class_descriptor: type_descriptor(b, &string_ids, &types, string_count, type_count, owner)?,
            name: dex_string(b, &string_ids, string_count, name_index)?,
            prototype: proto_signature(b, &string_ids, &types, &protos, string_count, type_count, proto)?,
        });
    }

    let mut field_references = Vec::with_capacity(field_count as usize);
    for index in 0..field_count {
        let at = fields.start + index as usize * 8;
        let owner = u32::from(u16le(b, at)?);
        let field_type = u32::from(u16le(b, at + 2)?);
        let name_index = u32le(b, at + 4)?;
        field_references.push(FieldReference {
            field_index: index,
            class_descriptor: type_descriptor(b, &string_ids, &types, string_count, type_count, owner)?,
            name: dex_string(b, &string_ids, string_count, name_index)?,
            field_type: type_descriptor(b, &string_ids, &types, string_count, type_count, field_type)?,
        });
    }

    let mut classes = Vec::with_capacity(class_count as usize);
    for i in 0..class_count as usize {
        let at = defs.start + i * 32;
        let id = u32le(b, at)?;
        let flags = u32le(b, at + 4)?;
        let super_id = u32le(b, at + 8)?;
        let interfaces_off = u32le(b, at + 12)?;
        let data_off = u32le(b, at + 24)?;
        let static_values_off = u32le(b, at + 28)?;
        if id >= type_count || (super_id != NO_INDEX && super_id >= type_count) {
            return Err(ClassReadError::InvalidIndex);
        }
        let mut class = if data_off == 0 {
            ClassDefinition {
                class_index: id, descriptor: String::new(), access_flags: 0, superclass_index: None,
                interface_descriptors: Vec::new(),
                static_field_count: 0, instance_field_count: 0,
                direct_method_count: 0, virtual_method_count: 0, fields: Vec::new(), methods: Vec::new(),
            }
        } else {
            class_data(
                b, data_off, id, &fields, &methods, &string_ids, &types, &protos,
                field_count, method_count, string_count, type_count, validate_code_items,
            ).map_err(|error| match error {
                ClassReadError::InvalidClassData => ClassReadError::InvalidClassDataAt {
                    class_index: id,
                    offset: data_off,
                },
                other => other,
            })?
        };
        if static_values_off != 0 {
            let values = encoded_array_int_values(b, static_values_off)?;
            if values.len() > class.static_field_count as usize {
                return Err(ClassReadError::InvalidClassData);
            }
            for (field, value) in class.fields.iter_mut()
                .filter(|field| field.is_static)
                .zip(values.into_iter()) {
                field.initial_int_value = value;
            }
        }
        class.descriptor = type_descriptor(b, &string_ids, &types, string_count, type_count, id)?;
        class.access_flags = flags;
        class.superclass_index = (super_id != NO_INDEX).then_some(super_id);
        if interfaces_off != 0 {
            let list = usize::try_from(interfaces_off).map_err(|_| ClassReadError::InvalidClassData)?;
            if list < HEADER || list % 4 != 0 { return Err(ClassReadError::InvalidClassData); }
            let count = usize::try_from(u32le(b, list)?).map_err(|_| ClassReadError::InvalidClassData)?;
            list.checked_add(4).and_then(|start| start.checked_add(count.checked_mul(2)?))
                .filter(|end| *end <= b.len()).ok_or(ClassReadError::InvalidClassData)?;
            let mut seen_interfaces = std::collections::HashSet::new();
            for index in 0..count {
                let type_index = u32::from(u16le(b, list + 4 + index * 2)?);
                if type_index >= type_count || !seen_interfaces.insert(type_index) {
                    return Err(ClassReadError::InvalidIndex);
                }
                class.interface_descriptors.push(type_descriptor(
                    b, &string_ids, &types, string_count, type_count, type_index
                )?);
            }
        }
        classes.push(class);
    }
    let mut type_descriptors = Vec::with_capacity(type_count as usize);
    for index in 0..type_count {
        type_descriptors.push(type_descriptor(b, &string_ids, &types, string_count, type_count, index)?);
    }
    // Proto table in index order: needed by invoke-polymorphic/custom sites and
    // const-method-type to translate proto indices into prototypes.
    let mut proto_references = Vec::with_capacity(proto_count as usize);
    for i in 0..proto_count as usize {
        proto_references.push(proto_signature(b, &string_ids, &types, &protos, string_count, type_count, i as u32)?);
    }

    // DEX 038+ dynamic linkage: resolve method handles and call sites against
    // this DEX's tables. A DEX that claims call sites but carries malformed
    // linkage fails closed instead of loading silently-broken linkage.
    let mut method_handles = Vec::new();
    let mut call_sites = Vec::new();
    let linkage = match crate::linkage::inspect_dex_linkage(b) {
        Ok(meta) => meta,
        // A DEX without a map_list exposes no linkage tables at all; using
        // invoke-custom/const-method-handle against it fails closed at run
        // time with an out-of-range call-site/handle diagnostic. Malformed
        // tables that ARE discoverable still fail the load here.
        Err(crate::linkage::DexLinkageError::InvalidMap) => crate::linkage::DexLinkageMetadata {
            dex_version: 0,
            call_sites: Vec::new(),
            method_handles: Vec::new(),
        },
        Err(_) => return Err(ClassReadError::InvalidClassData),
    };
    if !linkage.method_handles.is_empty() || !linkage.call_sites.is_empty() {
        let string_reader = |b: &[u8], index: u32| -> Result<String, ClassReadError> {
            dex_string(b, &string_ids, string_count, index)
        };
        let proto_reader = |index: u32| -> Result<String, ClassReadError> {
            if index >= proto_count { return Err(ClassReadError::InvalidIndex); }
            proto_signature(b, &string_ids, &types, &protos, string_count, type_count, index)
        };
        for handle in &linkage.method_handles {
            method_handles.push(resolve_method_handle(
                b, handle, handle.index, &string_ids, &types, &protos, &methods, &fields,
                string_count, type_count, &string_reader,
            )?);
        }
        for site in &linkage.call_sites {
            // The encoded array starts with the bootstrap method handle index,
            // then the call-site MethodType, then the static bootstrap args.
            let mut p = usize::try_from(site.encoded_array_offset).map_err(|_| ClassReadError::InvalidClassData)?;
            if p < HEADER || p >= b.len() { return Err(ClassReadError::InvalidClassData); }
            let count = usize::try_from(uleb(b, &mut p)?).map_err(|_| ClassReadError::InvalidClassData)?;
            if count < 2 || count > 1_000_000 { return Err(ClassReadError::InvalidClassData); }
            let mut arguments = Vec::with_capacity(count - 2);
            let mut first: Option<BootstrapValue> = None;
            let mut second: Option<BootstrapValue> = None;
            for i in 0..count {
                let value = decode_bootstrap_value(b, &mut p, &string_reader, &proto_reader, &linkage.method_handles, &method_handles)?;
                if i == 0 { first = Some(value); }
                else if i == 1 { second = Some(value); }
                else { arguments.push(value); }
            }
            let bootstrap = match first {
                Some(BootstrapValue::MethodHandle(handle)) => handle,
                _ => return Err(ClassReadError::InvalidClassData),
            };
            let method_type = match second {
                Some(BootstrapValue::MethodType(proto)) => proto,
                _ => return Err(ClassReadError::InvalidClassData),
            };
            call_sites.push(ResolvedCallSite { index: site.index, bootstrap, method_type, arguments });
        }
    }

    Ok(ClassInventory { classes, method_references, field_references, strings, type_descriptors, proto_references, method_handles, call_sites })
}

/// Strict inspection validates every method body and rejects the DEX on any invalid code item.
pub fn inspect_classes(bytes: &[u8]) -> Result<ClassInventory, ClassReadError> {
    inspect_classes_internal(bytes, true)
}

/// Loader-oriented inspection keeps valid class/method metadata even when an individual
/// method body is unsupported or malformed. The runtime loader then rejects only that body
/// and records a method-specific diagnostic, allowing unrelated methods to remain loadable.
pub fn inspect_classes_for_loading(bytes: &[u8]) -> Result<ClassInventory, ClassReadError> {
    inspect_classes_internal(bytes, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(method_owner: u16) -> Vec<u8> {
        let strings = 0x70usize;
        let types = strings + 8;
        let protos = types + 8;
        let methods = protos + 12;
        let defs = methods + 8;
        let data = defs + 32;
        // One direct method; ACC_PRIVATE makes its direct classification valid.
        let class_data = [0, 0, 1, 0, 0, 2, 0];
        let string_data = [3, b'L', b'x', b';', 0, 3, b'f', b'o', b'o', 0];
        let mut b = vec![0; data + class_data.len() + string_data.len()];
        b[..8].copy_from_slice(b"dex\n039\0");
        let file_size = b.len() as u32;
        b[0x20..0x24].copy_from_slice(&file_size.to_le_bytes());
        b[0x24..0x28].copy_from_slice(&(HEADER as u32).to_le_bytes());
        b[0x28..0x2c].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        for (at, n, off) in [(0x38,2u32,strings),(0x40,2,types),(0x48,1,protos),(0x58,1,methods),(0x60,1,defs)] {
            b[at..at+4].copy_from_slice(&n.to_le_bytes());
            b[at+4..at+8].copy_from_slice(&(off as u32).to_le_bytes());
        }
        let string_data_at = data + class_data.len();
        b[strings..strings+4].copy_from_slice(&(string_data_at as u32).to_le_bytes());
        b[strings+4..strings+8].copy_from_slice(&((string_data_at + 5) as u32).to_le_bytes());
        b[types..types+8].fill(0);
        b[protos..protos+8].fill(0);
        b[methods..methods+2].copy_from_slice(&method_owner.to_le_bytes());
        b[methods+2..methods+4].fill(0);
        b[methods+4..methods+8].copy_from_slice(&1u32.to_le_bytes());
        b[defs..defs+4].fill(0);
        b[defs+8..defs+12].copy_from_slice(&NO_INDEX.to_le_bytes());
        b[defs+24..defs+28].copy_from_slice(&(data as u32).to_le_bytes());
        b[data..data+class_data.len()].copy_from_slice(&class_data);
        b[data+class_data.len()..].copy_from_slice(&string_data);
        b
    }

    #[test]
    fn decodes_calculator_operator_symbols_from_modified_utf8() {
        let string_table_start = HEADER;
        let data_offset = HEADER + 4;
        let mut bytes = vec![0u8; data_offset];
        bytes[string_table_start..string_table_start + 4]
            .copy_from_slice(&(data_offset as u32).to_le_bytes());
        // DEX Modified UTF-8 stores each of these BMP characters as two or three bytes.
        bytes.extend_from_slice(&[
            4,
            0xc3, 0xb7,             // division sign
            0xc3, 0x97,             // multiplication sign
            0xe2, 0x88, 0x92,       // mathematical minus
            0xe2, 0x8c, 0xab,       // erase/backspace symbol
            0,
        ]);
        let decoded = dex_string(&bytes, &(string_table_start..string_table_start + 4), 1, 0)
            .expect("calculator operator symbols should decode from DEX strings");
        assert_eq!(decoded, "÷×−⌫");
    }

    #[test]
    fn decodes_valid_supplementary_character_surrogate_pair() {
        let string_table_start = HEADER;
        let data_offset = HEADER + 4;
        let mut bytes = vec![0u8; data_offset];
        bytes[string_table_start..string_table_start + 4]
            .copy_from_slice(&(data_offset as u32).to_le_bytes());
        // U+1F600 is represented as its UTF-16 surrogate pair in Modified UTF-8.
        bytes.extend_from_slice(&[2, 0xed, 0xa0, 0xbd, 0xed, 0xb8, 0x80, 0]);
        let decoded = dex_string(&bytes, &(string_table_start..string_table_start + 4), 1, 0)
            .expect("a valid surrogate pair must decode");
        assert_eq!(decoded, "😀");
    }

    #[test]
    fn preserves_isolated_high_surrogate_as_replacement_character() {
        let string_table_start = HEADER;
        let data_offset = HEADER + 4;
        let mut bytes = vec![0u8; data_offset];
        bytes[string_table_start..string_table_start + 4]
            .copy_from_slice(&(data_offset as u32).to_le_bytes());
        // The ULEB128 prefix counts UTF-16 code units, not encoded bytes.
        bytes.extend_from_slice(&[1, 0xed, 0xa0, 0x80, 0]);
        assert_eq!(
            dex_string(&bytes, &(string_table_start..string_table_start + 4), 1, 0).unwrap(),
            "\u{fffd}"
        );
    }

    #[test]
    fn preserves_isolated_low_surrogate_as_replacement_character() {
        let string_table_start = HEADER;
        let data_offset = HEADER + 4;
        let mut bytes = vec![0u8; data_offset];
        bytes[string_table_start..string_table_start + 4]
            .copy_from_slice(&(data_offset as u32).to_le_bytes());
        // An isolated low surrogate is also exactly one UTF-16 code unit.
        bytes.extend_from_slice(&[1, 0xed, 0xb0, 0x80, 0]);
        assert_eq!(
            dex_string(&bytes, &(string_table_start..string_table_start + 4), 1, 0).unwrap(),
            "\u{fffd}"
        );
    }

    #[test]
    fn decodes_integer_values_from_static_encoded_arrays() {
        let mut bytes = vec![0u8; HEADER];
        bytes.extend_from_slice(&[
            3,
            0x04, 0xff,
            0x64, 0x00, 0x00, 0x01, 0x00,
            0x3f,
        ]);
        let values = encoded_array_int_values(&bytes, HEADER as u32).unwrap();
        assert_eq!(values, vec![Some(-1), Some(65_536), Some(1)]);
    }

    #[test]
    fn malformed_class_data_reports_owning_class_and_offset() {
        let mut bytes = sample(0);
        let defs = 0x70 + 8 + 8 + 12 + 8;
        bytes[defs + 24..defs + 28].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            inspect_classes_for_loading(&bytes).unwrap_err(),
            ClassReadError::InvalidClassDataAt { class_index: 0, offset: u32::MAX }
        );
    }

    #[test]
    fn reads_class_and_method_metadata() {
        let inventory = inspect_classes(&sample(0)).unwrap();
        let class = &inventory.classes[0];
        assert_eq!(class.class_index, 0);
        assert_eq!(class.descriptor, "Lx;");
        assert_eq!(class.direct_method_count, 1);
        assert_eq!(class.methods[0].method_index, 0);
        assert_eq!(class.methods[0].name, "foo");
        assert_eq!(class.methods[0].prototype, "()Lx;");
        assert_eq!(class.methods[0].code_offset, 0);
        assert!(class.fields.is_empty());
        assert_eq!(inventory.method_references, vec![MethodReference {
            method_index: 0,
            class_descriptor: "Lx;".to_string(),
            name: "foo".to_string(),
            prototype: "()Lx;".to_string(),
        }]);
        assert!(inventory.field_references.is_empty());
        assert_eq!(inventory.strings, vec!["Lx;".to_string(), "foo".to_string()]);
        assert_eq!(inventory.type_descriptors, vec!["Lx;".to_string(), "Lx;".to_string()]);
    }

    fn sample_with_code(opcode: u16) -> (Vec<u8>, usize) {
        let mut b = sample(0);
        let strings = 0x70usize;
        let data = 0xb4usize;
        let string_data = data + 7;

        // Expand the method's code_off ULEB128 from one byte to two bytes.
        b[data + 6] = 0xc8; // low seven bits of aligned code offset 0xc8
        b.insert(data + 7, 0x01);
        let shifted_string_data = string_data + 1;
        b[strings..strings + 4].copy_from_slice(&(shifted_string_data as u32).to_le_bytes());
        b[strings + 4..strings + 8]
            .copy_from_slice(&((shifted_string_data + 5) as u32).to_le_bytes());

        while b.len() < 0xc8 { b.push(0); }
        let code_offset = b.len();
        let mut header = [0u8; 16];
        header[0..2].copy_from_slice(&1u16.to_le_bytes()); // registers_size
        header[2..4].copy_from_slice(&1u16.to_le_bytes()); // one incoming receiver word
        header[12..16].copy_from_slice(&1u32.to_le_bytes()); // one code unit
        b.extend_from_slice(&header);
        b.extend_from_slice(&opcode.to_le_bytes());
        let file_size = b.len() as u32;
        b[0x20..0x24].copy_from_slice(&file_size.to_le_bytes());
        (b, code_offset)
    }

    #[test]
    fn validates_instruction_streams_for_defined_methods() {
        let (bytes, _) = sample_with_code(0x000e); // return-void
        let inventory = inspect_classes(&bytes).unwrap();
        assert_eq!(inventory.classes[0].methods[0].code_offset, 0xc8);
    }

    #[test]
    fn rejects_unsupported_opcode_in_defined_method_with_method_context() {
        let (bytes, code_offset) = sample_with_code(0x0073);
        assert_eq!(inspect_classes(&bytes), Err(ClassReadError::InstructionDecode {
            method_index: 0,
            code_offset: code_offset as u32,
            reason: super::super::DecodeError::InvalidOpcode(0x73),
        }));
    }

    #[test]
    fn rejects_out_of_range_register_operand_in_defined_method_with_method_context() {
        let (bytes, code_offset) = sample_with_code(0x0112); // const/4 references v1, but only v0 exists
        assert_eq!(inspect_classes(&bytes), Err(ClassReadError::RegisterOperandDecode {
            method_index: 0,
            code_offset: code_offset as u32,
            reason: super::super::DecodeError::InvalidRegister,
        }));
    }

    #[test]
    fn rejects_incoming_register_count_mismatch() {
        let (mut bytes, code_offset) = sample_with_code(0x000e);
        bytes[code_offset + 2..code_offset + 4].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(inspect_classes(&bytes), Err(ClassReadError::InvalidRegisterLayoutAt {
            method_index: 0,
            code_offset: code_offset as u32,
        }));
    }

    #[test]
    fn accepts_static_method_without_receiver_word() {
        let (mut bytes, code_offset) = sample_with_code(0x000e);
        bytes[0xb4 + 5] = 0x08; // ACC_STATIC
        bytes[code_offset + 2..code_offset + 4].copy_from_slice(&0u16.to_le_bytes());
        let inventory = inspect_classes(&bytes).unwrap();
        assert_eq!(inventory.classes[0].methods[0].access_flags, 0x08);
    }

    #[test]
    fn validates_wide_and_reference_parameter_word_counts() {
        assert_eq!(parameter_word_count("(JD)V"), Ok(4));
        assert_eq!(parameter_word_count("([JLjava/lang/Object;)V"), Ok(2));
        assert_eq!(parameter_word_count("(Q)V"), Err(ClassReadError::InvalidRegisterLayout));
        assert_eq!(validate_method_register_layout(4, 4, 0x08, "(JD)V"), Ok(()));
        assert_eq!(validate_method_register_layout(5, 5, 0, "(JD)V"), Ok(()));
        assert_eq!(validate_method_register_layout(4, 4, 0, "(JD)V"), Err(ClassReadError::InvalidRegisterLayout));
    }

    #[test]
    fn rejects_virtual_method_with_direct_access_flags() {
        let mut b = sample(0);
        // The method is listed as direct; remove ACC_PRIVATE to make the category inconsistent.
        b[0xb4 + 5] = 0;
        assert_eq!(inspect_classes(&b), Err(ClassReadError::InvalidMethodKind));
    }

    #[test]
    fn rejects_a_method_owned_by_another_class() {
        assert_eq!(inspect_classes(&sample(1)), Err(ClassReadError::InvalidIndex));
    }

    #[test]
    fn rejects_invalid_declared_file_size() {
        let mut b = sample(0);
        b[0x20..0x24].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(inspect_classes(&b), Err(ClassReadError::InvalidFileSize));
    }
}
