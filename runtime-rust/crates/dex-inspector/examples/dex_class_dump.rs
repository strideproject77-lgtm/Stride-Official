//! Dump a class (fields, methods, code) from a DEX file for offline triage.
//! Usage: cargo run --release --example dex_class_dump -- <dex-path> <class-descriptor> [max-methods]

use std::io::Read;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: dex_class_dump <dex-path> <Lkotlin/collections/l;> [max-methods]");
        std::process::exit(2);
    }
    let dex_path = &args[1];
    let want = args[2].trim_matches('"').to_string();
    let max_methods: usize = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(8);

    let mut data = Vec::new();
    std::fs::File::open(dex_path).unwrap().read_to_end(&mut data).unwrap();
    let inventory = stride_dex_inspector::classes::inspect_classes_for_loading(&data).unwrap();
    println!("dex classes: {}", inventory.classes.len());
    let mut found = 0;
    for class_def in &inventory.classes {
        if class_def.descriptor != want {
            continue;
        }
        found += 1;
        println!("class {}", class_def.descriptor);
        if let Some(idx) = class_def.superclass_index {
            println!("  super: {}", inventory.type_descriptors.get(idx as usize).cloned().unwrap_or_default());
        }
        println!("  interfaces: {:?}", class_def.interface_descriptors);
        println!("  access: 0x{:04x}", class_def.access_flags);
        for f in &class_def.fields {
            println!("  field {} static={} init={:?}", f.name, f.is_static, f.initial_int_value);
        }
        for (i, m) in class_def.methods.iter().enumerate() {
            if i >= max_methods {
                println!("  ... {} more methods", class_def.methods.len() - max_methods);
                break;
            }
            println!("  method {}{} direct={} code_offset={}", m.name, m.prototype, m.is_direct, m.code_offset);
            if m.code_offset != 0 {
                if let Ok(item) = stride_dex_inspector::read_code_item(&data, m.code_offset) {
                    println!("    registers={} ins={} outs={} insn_units={}",
                        item.registers_size, item.ins_size, item.outs_size, item.instructions.len() / 2);
                    let units: Vec<u16> = item.instructions.chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                    if let Ok(decoded) = stride_dex_inspector::decode_instructions(item.instructions) {
                        let mut shown = 0;
                        for d in decoded.iter().take(64) {
                            let mut extra = String::new();
                            // 35c/3rc invokes: operand unit at +1 is a method index.
                            if (0x6e..=0x72).contains(&d.opcode) {
                                if let Some(idx) = units.get(d.code_unit_offset + 1) {
                                    if let Some(mref) = inventory.method_references.get(*idx as usize) {
                                        extra = format!("-> {}->{}{}", mref.class_descriptor, mref.name, mref.prototype);
                                    }
                                }
                            }
                            // iget/iput family: operand unit at +1 is a field index.
                            if (0x52..=0x6d).contains(&d.opcode) {
                                if let Some(idx) = units.get(d.code_unit_offset + 1) {
                                    if let Some(fref) = inventory.field_references.get(*idx as usize) {
                                        extra = format!("-> {}:{} {}", fref.class_descriptor, fref.name, fref.field_type);
                                    }
                                }
                            }
                            println!("    pc={:3} opcode=0x{:02x} width={} {}", d.code_unit_offset, d.opcode, d.width, extra);
                            shown += 1;
                        }
                        if decoded.len() > shown {
                            println!("    ... {} insns", decoded.len());
                        }
                    }
                }
            }
        }
    }
    if found == 0 {
        println!("class {} NOT FOUND in this dex", want);
        for class_def in &inventory.classes {
            let d = &class_def.descriptor;
            if d.starts_with("Lkotlin/collections/") && d.len() < 24 {
                println!("  candidate: {}", d);
            }
        }
    }
}
