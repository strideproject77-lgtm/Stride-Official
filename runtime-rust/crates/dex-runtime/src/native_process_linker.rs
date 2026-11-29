//! Fail-closed bridge from the package NativeLinker into one process-wide
//! AArch64 guest address space. This is the shared-memory path; it deliberately
//! does not run constructors or JNI_OnLoad until the caller owns that lifecycle.

use crate::bionic::NativeLinker;
use crate::native_execution::{NativeExecutionError, NativeGuestProcess};

/// Finalize relocations and build one shared guest process for every fully
/// resolved ARM64 module currently loaded by the linker.
///
/// This is intentionally explicit rather than silently falling back to
/// per-library images: a missing dependency or relocation aborts the process
/// build, because executing with a partial address space would make relocated
/// cross-DSO pointers unsafe.
pub fn build_native_guest_process(
    linker: &mut NativeLinker,
) -> Result<NativeGuestProcess, NativeExecutionError> {
    if linker.loaded_order.is_empty() {
        return Err(NativeExecutionError::DynamicInfo(
            "cannot build native process: no native modules are loaded".into(),
        ));
    }

    let relocation_issues = linker.apply_relocations();
    if !relocation_issues.is_empty() {
        return Err(NativeExecutionError::DynamicInfo(format!(
            "cannot build native process: {} relocation issue(s): {}",
            relocation_issues.len(),
            relocation_issues.join("; "),
        )));
    }

    let mut modules = Vec::with_capacity(linker.loaded_order.len());
    for soname in &linker.loaded_order {
        let unresolved = linker.unresolved_dependencies(soname)
            .map_err(NativeExecutionError::DynamicInfo)?;
        if !unresolved.is_empty() {
            return Err(NativeExecutionError::DynamicInfo(format!(
                "cannot build native process: {} has unresolved DT_NEEDED dependencies: {}",
                soname,
                unresolved.join(", "),
            )));
        }
        let module = linker.modules.get(soname)
            .ok_or_else(|| NativeExecutionError::NativeModuleNotFound(soname.clone()))?;
        modules.push(module);
    }

    NativeGuestProcess::from_modules(&modules, linker.bionic.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bionic::NativeLinker;

    #[test]
    fn rejects_empty_linker_instead_of_creating_an_empty_process() {
        let mut linker = NativeLinker::new();
        let error = build_native_guest_process(&mut linker).unwrap_err();
        assert!(matches!(error, NativeExecutionError::DynamicInfo(_)));
    }
}
