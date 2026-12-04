//! Pluggable native execution boundary. The current implementation is the
//! bounded AArch64 interpreter; a block-JIT backend is deliberately unavailable.
use crate::arm64_guest::{run_aarch64_with_trap_handler, Arm64Cpu, Arm64Error, Arm64RunReport, GuestMemory};
use crate::mode::{ExecutionPlan, NativeExecutionBackend};

pub trait NativeExecutor {
    fn run<F>(&self, cpu: &mut Arm64Cpu, memory: &mut GuestMemory, entry: u64, budget: u64, trap: &mut F) -> Result<Arm64RunReport, Arm64Error>
    where F: FnMut(u16, &mut Arm64Cpu, &mut GuestMemory) -> Result<(), Arm64Error>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct InterpreterExecutor;

impl NativeExecutor for InterpreterExecutor {
    fn run<F>(&self, cpu: &mut Arm64Cpu, memory: &mut GuestMemory, entry: u64, budget: u64, trap: &mut F) -> Result<Arm64RunReport, Arm64Error>
    where F: FnMut(u16, &mut Arm64Cpu, &mut GuestMemory) -> Result<(), Arm64Error> {
        run_aarch64_with_trap_handler(cpu, memory, entry, budget, trap)
    }
}

pub fn default_executor() -> InterpreterExecutor { InterpreterExecutor }

pub fn executor_for(plan: ExecutionPlan) -> Result<InterpreterExecutor, String> {
    match plan.native {
        NativeExecutionBackend::Interpreter => Ok(InterpreterExecutor),
        NativeExecutionBackend::BlockJit => Err("Block JIT backend is not implemented".into()),
        NativeExecutionBackend::Unavailable { reason } => Err(reason.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn executor_runs_real_interpreter_path() {
        let mut memory = GuestMemory::new(0x1000, 8).unwrap();
        memory.write_u32(0x1000, 0xD65F03C0).unwrap(); // ret
        let mut cpu = Arm64Cpu::default();
        cpu.pc = 0x1000;
        let mut trap = |_: u16, _: &mut Arm64Cpu, _: &mut GuestMemory| Ok(());
        assert!(InterpreterExecutor.run(&mut cpu, &mut memory, 0x1000, 1, &mut trap).is_ok());
    }
}
