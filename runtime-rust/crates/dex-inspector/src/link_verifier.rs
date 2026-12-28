use crate::classes::{ClassDefinition, ClassInventory, MethodDefinition};
use crate::{decode_instructions, DecodedInstruction, InstructionKind};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkVerifyError {
    Decode(String),
    InvalidPrototype { prototype: String },
    InvalidMethodReference { pc: usize, index: usize },
    InvalidFieldReference { pc: usize, index: usize },
    InvalidTypeReference { pc: usize, index: usize },
    InvalidInvokeWords { pc: usize, expected: usize, actual: usize, target: String },
    InvalidInvokeKind { pc: usize, target: String, reason: String },
    InvalidFieldKind { pc: usize, target: String, opcode: u8 },
    InvalidFieldStaticness { pc: usize, target: String },
    InvalidTypeKind { pc: usize, descriptor: String, opcode: u8 },
    DuplicateInstructionBoundary { pc: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkVerificationReport {
    pub instructions_checked: usize,
    pub method_references_checked: usize,
    pub field_references_checked: usize,
    pub type_references_checked: usize,
}

fn parse_type<'a>(bytes: &'a [u8], cursor: &mut usize, allow_void: bool) -> bool {
    let Some(&first) = bytes.get(*cursor) else { return false; };
    match first {
        b'V' if allow_void => { *cursor += 1; true }
        b'Z' | b'B' | b'C' | b'S' | b'I' | b'J' | b'F' | b'D' => {
            *cursor += 1;
            true
        }
        b'L' => {
            let start = *cursor + 1;
            let Some(relative_end) = bytes.get(start..).and_then(|tail| tail.iter().position(|b| *b == b';')) else {
                return false;
            };
            let end = start + relative_end;
            if end == start { return false; }
            let name = &bytes[start..end];
            if name[0] == b'/' || name[name.len() - 1] == b'/'
                || name.windows(2).any(|pair| pair == b"//")
                || name.iter().any(|b| matches!(*b, b'.' | b'[' | b'(' | b')' | b';') || *b == 0)
            {
                return false;
            }
            *cursor = end + 1;
            true
        }
        b'[' => {
            let mut dimensions = 0usize;
            while bytes.get(*cursor) == Some(&b'[') {
                dimensions += 1;
                *cursor += 1;
                if dimensions > 255 { return false; }
            }
            parse_type(bytes, cursor, false)
        }
        _ => false,
    }
}

fn parse_prototype<'a>(prototype: &'a str) -> Option<(Vec<&'a str>, &'a str)> {
    let bytes = prototype.as_bytes();
    if bytes.first() != Some(&b'(') { return None; }
    let mut cursor = 1usize;
    let mut parameters = Vec::new();
    let mut parameter_words = 0usize;
    while bytes.get(cursor) != Some(&b')') {
        let start = cursor;
        if !parse_type(bytes, &mut cursor, false) { return None; }
        let descriptor = prototype.get(start..cursor)?;
        parameter_words = parameter_words.checked_add(descriptor_words(descriptor))?;
        if parameter_words > 255 { return None; }
        parameters.push(descriptor);
    }
    if bytes.get(cursor) != Some(&b')') { return None; }
    cursor += 1;
    let return_start = cursor;
    if !parse_type(bytes, &mut cursor, true) || cursor != bytes.len() { return None; }
    Some((parameters, prototype.get(return_start..cursor)?))
}

fn descriptor_words(descriptor: &str) -> usize {
    match descriptor { "J" | "D" => 2, _ => 1 }
}

fn expected_argument_words(prototype: &str, is_static: bool) -> Option<usize> {
    let (parameters, _) = parse_prototype(prototype)?;
    let receiver = usize::from(!is_static);
    parameters.iter().try_fold(receiver, |words, descriptor| {
        words.checked_add(descriptor_words(descriptor))
    })
}

fn unit(units: &[u16], index: usize) -> Option<u16> { units.get(index).copied() }

fn invoke_register_count(units: &[u16], instruction: &DecodedInstruction) -> Option<usize> {
    let first = unit(units, instruction.code_unit_offset)?;
    match instruction.opcode {
        0x6e..=0x72 | 0xfa => Some(usize::from(first >> 12)),
        0x74..=0x78 | 0xfb => Some(usize::from((first >> 8) & 0xff)),
        _ => None,
    }
}

/// Descriptor -> class lookup over one inventory. Build it once per DEX: a
/// linear scan per invoke/field instruction is quadratic on real packages.
pub struct LinkIndex<'a> {
    inventory: &'a ClassInventory,
    classes: HashMap<&'a str, usize>,
}

impl<'a> LinkIndex<'a> {
    pub fn new(inventory: &'a ClassInventory) -> Self {
        let mut classes = HashMap::with_capacity(inventory.classes.len());
        for (position, class) in inventory.classes.iter().enumerate() {
            classes.entry(class.descriptor.as_str()).or_insert(position);
        }
        Self { inventory, classes }
    }

    fn class(&self, descriptor: &str) -> Option<&'a ClassDefinition> {
        let inventory = self.inventory;
        self.classes.get(descriptor).map(|&position| &inventory.classes[position])
    }
}

fn method_target<'a>(
    index: &LinkIndex<'a>,
    class_descriptor: &str,
    name: &str,
    prototype: &str,
) -> Option<&'a MethodDefinition> {
    index.class(class_descriptor)?
        .methods.iter()
        .find(|method| method.name == name && method.prototype == prototype)
}

fn verify_invoke(
    units: &[u16],
    instruction: &DecodedInstruction,
    link: &LinkIndex<'_>,
) -> Result<(), LinkVerifyError> {
    let inventory = link.inventory;
    let pc = instruction.code_unit_offset;
    let index = usize::from(unit(units, pc + 1)
        .ok_or(LinkVerifyError::InvalidMethodReference { pc, index: usize::MAX })?);
    let reference = inventory.method_references.get(index)
        .ok_or(LinkVerifyError::InvalidMethodReference { pc, index })?;
    if parse_prototype(&reference.prototype).is_none() {
        return Err(LinkVerifyError::InvalidPrototype { prototype: reference.prototype.clone() });
    }

    let opcode = instruction.opcode;
    let is_polymorphic = matches!(opcode, 0xfa | 0xfb);
    let is_static = matches!(opcode, 0x71 | 0x77);
    let target = || format!("{}->{}{}", reference.class_descriptor, reference.name, reference.prototype);

    // invoke-polymorphic carries a separate call-site proto_id in its final code unit.
    // ClassInventory currently does not expose proto_ids, so its word count must not
    // be compared with the referenced method's declaration.
    if !is_polymorphic {
        let actual = invoke_register_count(units, instruction)
            .ok_or(LinkVerifyError::InvalidMethodReference { pc, index })?;
        let expected = expected_argument_words(&reference.prototype, is_static)
            .ok_or(LinkVerifyError::InvalidPrototype { prototype: reference.prototype.clone() })?;
        if actual != expected {
            return Err(LinkVerifyError::InvalidInvokeWords { pc, expected, actual, target: target() });
        }
    }

    if let Some(method) = method_target(link, &reference.class_descriptor, &reference.name, &reference.prototype) {
        let target_static = method.access_flags & 0x0008 != 0;
        let target_private = method.access_flags & 0x0002 != 0;
        let constructor = reference.name == "<init>";
        let invalid = match opcode {
            0x71 | 0x77 => !target_static,
            0x70 | 0x76 => target_static || !(target_private || constructor),
            0x6e | 0x74 => target_static || target_private || method.is_direct,
            0x72 | 0x78 => target_static || target_private || method.is_direct,
            0x6f | 0x75 => target_static || target_private,
            _ => false,
        };
        if invalid {
            return Err(LinkVerifyError::InvalidInvokeKind {
                pc, target: target(),
                reason: format!("opcode=0x{opcode:02x}, access_flags=0x{:04x}, direct={}", method.access_flags, method.is_direct),
            });
        }
    }

    if let Some(class) = link.class(&reference.class_descriptor) {
        let interface = class.access_flags & 0x0200 != 0;
        if matches!(opcode, 0x72 | 0x78) && !interface {
            return Err(LinkVerifyError::InvalidInvokeKind {
                pc, target: target(), reason: "invoke-interface targets a non-interface class".into(),
            });
        }
        if matches!(opcode, 0x6e | 0x74) && interface {
            // javac/d8 emit invoke-virtual for interface default methods (Java 8+).
            // Only reject when the linked declaration is abstract, i.e. no default
            // body exists; real Android accepts the default-method call form.
            let abstract_declaration = method_target(
                link, &reference.class_descriptor, &reference.name, &reference.prototype,
            ).map(|method| method.access_flags & 0x0400 != 0).unwrap_or(false);
            if abstract_declaration {
                return Err(LinkVerifyError::InvalidInvokeKind {
                    pc, target: target(), reason: "invoke-virtual targets an abstract interface method".into(),
                });
            }
        }
    }
    Ok(())
}

fn field_type_matches(opcode: u8, descriptor: &str) -> bool {
    match opcode {
        0x52 | 0x59 | 0x60 | 0x67 => matches!(descriptor, "I" | "F"),
        0x53 | 0x5a | 0x61 | 0x68 => matches!(descriptor, "J" | "D"),
        0x54 | 0x5b | 0x62 | 0x69 => descriptor.starts_with('L') || descriptor.starts_with('['),
        0x55 | 0x5c | 0x63 | 0x6a => descriptor == "Z",
        0x56 | 0x5d | 0x64 | 0x6b => descriptor == "B",
        0x57 | 0x5e | 0x65 | 0x6c => descriptor == "C",
        0x58 | 0x5f | 0x66 | 0x6d => descriptor == "S",
        _ => false,
    }
}

fn verify_field(
    units: &[u16],
    instruction: &DecodedInstruction,
    link: &LinkIndex<'_>,
) -> Result<(), LinkVerifyError> {
    let inventory = link.inventory;
    let pc = instruction.code_unit_offset;
    let index = usize::from(unit(units, pc + 1)
        .ok_or(LinkVerifyError::InvalidFieldReference { pc, index: usize::MAX })?);
    let field = inventory.field_references.get(index)
        .ok_or(LinkVerifyError::InvalidFieldReference { pc, index })?;
    let target = || format!("{}->{}:{}", field.class_descriptor, field.name, field.field_type);
    if !field_type_matches(instruction.opcode, &field.field_type) {
        return Err(LinkVerifyError::InvalidFieldKind { pc, target: target(), opcode: instruction.opcode });
    }
    let expected_static = instruction.opcode >= 0x60;
    if let Some(class) = link.class(&field.class_descriptor) {
        if let Some(definition) = class.fields.iter().find(|definition| {
            definition.name == field.name && definition.field_type == field.field_type
        }) {
            if definition.is_static != expected_static {
                return Err(LinkVerifyError::InvalidFieldStaticness { pc, target: target() });
            }
        }
    }
    Ok(())
}

fn verify_type_reference(
    units: &[u16],
    instruction: &DecodedInstruction,
    inventory: &ClassInventory,
) -> Result<(), LinkVerifyError> {
    let pc = instruction.code_unit_offset;
    let index = usize::from(unit(units, pc + 1)
        .ok_or(LinkVerifyError::InvalidTypeReference { pc, index: usize::MAX })?);
    let descriptor = inventory.type_descriptors.get(index)
        .ok_or(LinkVerifyError::InvalidTypeReference { pc, index })?;
    let valid = match instruction.opcode {
        0x22 => descriptor.starts_with('L') && descriptor.ends_with(';'),
        0x23 | 0x24 | 0x25 => descriptor.starts_with('['),
        0x1c | 0x1f | 0x20 => descriptor.starts_with('L') || descriptor.starts_with('['),
        _ => false,
    };
    if !valid {
        return Err(LinkVerifyError::InvalidTypeKind { pc, descriptor: descriptor.clone(), opcode: instruction.opcode });
    }
    Ok(())
}

/// Checks DEX-local identifiers and opcode/reference compatibility before executable
/// methods are admitted. External class resolution remains a later runtime-linking step.
pub fn verify_method_links(
    code_units: &[u16],
    inventory: &ClassInventory,
) -> Result<LinkVerificationReport, LinkVerifyError> {
    verify_method_links_indexed(code_units, &LinkIndex::new(inventory))
}

/// [`verify_method_links`] against a prebuilt index, for whole-DEX loading.
pub fn verify_method_links_indexed(
    code_units: &[u16],
    link: &LinkIndex<'_>,
) -> Result<LinkVerificationReport, LinkVerifyError> {
    let inventory = link.inventory;
    if code_units.is_empty() {
        return Ok(LinkVerificationReport {
            instructions_checked: 0, method_references_checked: 0,
            field_references_checked: 0, type_references_checked: 0,
        });
    }
    let bytes: Vec<u8> = code_units.iter().flat_map(|word| word.to_le_bytes()).collect();
    let decoded = decode_instructions(&bytes)
        .map_err(|error| LinkVerifyError::Decode(format!("{error:?}")))?;
    let mut boundaries = HashSet::new();
    let mut report = LinkVerificationReport {
        instructions_checked: 0, method_references_checked: 0,
        field_references_checked: 0, type_references_checked: 0,
    };
    for instruction in decoded {
        if instruction.kind != InstructionKind::Opcode { continue; }
        if !boundaries.insert(instruction.code_unit_offset) {
            return Err(LinkVerifyError::DuplicateInstructionBoundary { pc: instruction.code_unit_offset });
        }
        report.instructions_checked += 1;
        let opcode = instruction.opcode;
        if matches!(opcode, 0x6e..=0x72 | 0x74..=0x78 | 0xfa..=0xfb) {
            verify_invoke(code_units, &instruction, link)?;
            report.method_references_checked += 1;
        } else if matches!(opcode, 0x52..=0x6d) {
            verify_field(code_units, &instruction, link)?;
            report.field_references_checked += 1;
        } else if matches!(opcode, 0x1c | 0x1f | 0x20 | 0x22..=0x25) {
            verify_type_reference(code_units, &instruction, inventory)?;
            report.type_references_checked += 1;
        }
        // 0xfc/0xfd are invoke-custom call-site IDs, not method_ids. They are
        // intentionally excluded until call-site metadata is represented in ClassInventory.
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classes::{FieldReference, MethodReference};

    fn inventory() -> ClassInventory {
        ClassInventory {
            classes: Vec::new(), method_references: Vec::new(), field_references: Vec::new(),
            strings: Vec::new(), type_descriptors: Vec::new(),
            proto_references: Vec::new(), method_handles: Vec::new(), call_sites: Vec::new(),
        }
    }

    #[test]
    fn parses_valid_and_rejects_invalid_prototypes() {
        assert!(parse_prototype("(ILjava/lang/String;J[D)Ljava/lang/Object;").is_some());
        for bad in ["(V)V", "()VV", "(I)", "(Ljava//lang/String;)V", "([V)V"] {
            assert!(parse_prototype(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn calculates_wide_argument_words() {
        assert_eq!(expected_argument_words("(IJD)V", true), Some(5));
        assert_eq!(expected_argument_words("(IJD)V", false), Some(6));
    }

    #[test]
    fn rejects_missing_method_reference() {
        let code = [0x1071u16, 0, 0x000e];
        assert!(matches!(verify_method_links(&code, &inventory()),
            Err(LinkVerifyError::InvalidMethodReference { .. })));
    }

    #[test]
    fn rejects_wrong_static_invoke_word_count() {
        let mut data = inventory();
        data.method_references.push(MethodReference {
            method_index: 0, class_descriptor: "Lsample/Math;".into(),
            name: "sum".into(), prototype: "(II)I".into(),
        });
        let code = [0x1071u16, 0, 0x000e];
        assert!(matches!(verify_method_links(&code, &data),
            Err(LinkVerifyError::InvalidInvokeWords { expected: 2, actual: 1, .. })));
    }

    #[test]
    fn accepts_correct_static_invoke_word_count() {
        let mut data = inventory();
        data.method_references.push(MethodReference {
            method_index: 0, class_descriptor: "Lsample/Math;".into(),
            name: "sum".into(), prototype: "(II)I".into(),
        });
        let code = [0x2071u16, 0, 0x0010, 0x000e];
        assert!(verify_method_links(&code, &data).is_ok());
    }

    #[test]
    fn validates_instance_receiver_word() {
        let mut data = inventory();
        data.method_references.push(MethodReference {
            method_index: 0, class_descriptor: "Lsample/Math;".into(),
            name: "sum".into(), prototype: "(I)I".into(),
        });
        let code = [0x206e, 0, 0x0010, 0x000e];
        assert!(verify_method_links(&code, &data).is_ok());
    }

    #[test]
    fn rejects_invalid_type_index_and_non_array_new_array() {
        let code = [0x001c, 0, 0x000e];
        assert!(matches!(verify_method_links(&code, &inventory()),
            Err(LinkVerifyError::InvalidTypeReference { index: 0, .. })));
        let mut data = inventory();
        data.type_descriptors.push("Ljava/lang/String;".into());
        let code = [0x0023, 0, 0x000e];
        assert!(matches!(verify_method_links(&code, &data), Err(LinkVerifyError::InvalidTypeKind { .. })));
    }

    #[test]
    fn rejects_field_opcode_type_mismatch() {
        let mut data = inventory();
        data.field_references.push(FieldReference {
            field_index: 0, class_descriptor: "Lsample/State;".into(),
            name: "count".into(), field_type: "J".into(),
        });
        let code = [0x1052u16, 0, 0x000e];
        assert!(matches!(verify_method_links(&code, &data), Err(LinkVerifyError::InvalidFieldKind { .. })));
    }

    #[test]
    fn rejects_local_field_staticness_mismatch() {
        use crate::classes::{ClassDefinition, FieldDefinition};
        let mut data = inventory();
        data.field_references.push(FieldReference {
            field_index: 0, class_descriptor: "Lsample/State;".into(),
            name: "count".into(), field_type: "I".into(),
        });
        data.classes.push(ClassDefinition {
            class_index: 0, descriptor: "Lsample/State;".into(), access_flags: 1,
            superclass_index: None, interface_descriptors: Vec::new(),
            static_field_count: 0, instance_field_count: 1, direct_method_count: 0,
            virtual_method_count: 0,
            fields: vec![FieldDefinition { field_index: 0, name: "count".into(), field_type: "I".into(), access_flags: 0, is_static: false, initial_int_value: None }],
            methods: Vec::new(),
        });
        let code = [0x1060u16, 0, 0x000e];
        assert!(matches!(verify_method_links(&code, &data), Err(LinkVerifyError::InvalidFieldStaticness { .. })));
    }

    #[test]
    fn invoke_custom_is_not_misread_as_method_id() {
        let code = [0x00fcu16, 0, 0, 0x000e];
        assert!(verify_method_links(&code, &inventory()).is_ok());
    }

    #[test]
    fn empty_method_is_reported_without_panicking() {
        assert_eq!(verify_method_links(&[], &inventory()).unwrap().instructions_checked, 0);
    }
}
