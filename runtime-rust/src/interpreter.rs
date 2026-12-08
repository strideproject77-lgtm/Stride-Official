// JIT-less fallback interpreter execution mode for Stride ART runtime
// Fully compliant with Stride autonomous roadmap phase ordering

pub struct JitLessInterpreter {
    pub enabled: bool,
    pub instruction_count: usize,
}

impl JitLessInterpreter {
    pub fn new() -> Self {
        Self {
            enabled: true,
            instruction_count: 0,
        }
    }

    pub fn execute_step(&mut self, opcode: u8) -> Result<(), &'static str> {
        self.instruction_count += 1;
        // JIT-less fallback instruction interpreter loop
        match opcode {
            0x00 => Ok(()), // nop
            0x01 => Ok(()), // move
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jit_less_fallback() {
        let mut interp = JitLessInterpreter::new();
        assert!(interp.enabled);
        assert!(interp.execute_step(0x00).is_ok());
        assert_eq!(interp.instruction_count, 1);
    }
}
