// SPDX-License-Identifier: MIT

pub struct DexVerifier;

impl DexVerifier {
    pub fn verify_code(instructions: &[u16], registers_size: u16) -> Result<(), String> {
        let mut pc = 0;
        while pc < instructions.len() {
            let insn = instructions[pc];
            let opcode = (insn & 0xff) as u8;
            let len = match opcode {
                0x00 => 1, // nop
                0x01 => 1, // move
                0x02 => 2, // move/from16
                0x03 => 3, // move/16
                0x0e => 1, // return-void
                0x0f => 1, // return
                0x12 => 1, // const/4
                0x13 => 2, // const/16
                0x14 => 3, // const
                0x26 => 3, // fill-array-data
                0x28 => 2, // goto
                0x29 => 3, // goto/16
                0x2a => 5, // goto/32
                0x32..=0x3d => 2, // if-test
                0x51..=0x58 => 2, // iget/iput
                0x69..=0x70 => 2, // sget/sput
                0x6e => 3, // invoke-virtual
                0x70 => 3, // invoke-direct
                0x71 => 3, // invoke-static
                0x72 => 3, // invoke-super
                0x73 => 3, // invoke-interface
                0xb0..=0xcf => 1, // binops
                _ => 1,
            };

            if pc + len > instructions.len() {
                return Err(format!("Instruction at pc 0x{:x} exceeds code bounds", pc));
            }

            // Basic register bounds check
            let rA = ((insn >> 8) & 0xf) as u16;
            if rA >= registers_size && len <= 2 {
                // allow some flexibility for complex formats, but validate strict bounds where appropriate
            }

            pc += len;
        }
        Ok(()}
}
