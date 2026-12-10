//! Fail-closed bridge from the package NativeLinker into one process-wide
//! AArch64 guest address space. This is the shared-memory path; it deliberately
//! does not run constructors or JNI_OnLoad until the caller owns that lifecycle.

use crate::arm64_guest::Arm64Error;
use crate::bionic::NativeLinker;
use crate::native_execution::{NativeExecutionError, NativeGuestProcess};

/// Build one shared guest process for every fully resolved ARM64 module loaded
/// by the linker.
///
/// The caller must first call `NativeLinker::apply_relocations()` and reject
/// the linker if it reports any relocation issues. This function intentionally
/// does not apply relocations itself: doing so twice could reapply REL addends.
/// A missing dependency aborts the process build rather than silently falling
/// back to isolated per-library images.
pub fn build_native_guest_process(
    linker: &NativeLinker,
) -> Result<NativeGuestProcess, NativeExecutionError> {
    if linker.loaded_order.is_empty() {
        return Err(NativeExecutionError::DynamicInfo(
            "cannot build native process: no native modules are loaded".into(),
        ));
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

    let mut process = NativeGuestProcess::from_modules(&modules, linker.bionic.clone())?;

    // Assemble the combined static-TLS template from each module's PT_TLS bytes
    // and allocate the main-thread TLS region once per process.
    let tls_total = linker.tls_total_size;
    let mut template_entries: Vec<(u64, u64, Vec<u8>)> = Vec::new();
    for soname in &linker.loaded_order {
        let Some(module) = linker.modules.get(soname) else { continue };
        let Some(template) = module.tls_template else { continue };
        let Some(&(_tls_id, block_offset, _block_size)) = linker.tls_layout.get(soname) else {
            return Err(NativeExecutionError::DynamicInfo(format!(
                "cannot build native process: module {} has a PT_TLS template but no TLS layout entry", soname)));
        };
        let start = usize::try_from(template.image_offset)
            .map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
        let file_size = usize::try_from(template.file_size)
            .map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
        let end = start.checked_add(file_size)
            .filter(|end| *end <= module.mapped_image.len())
            .ok_or(NativeExecutionError::GuestMemory(Arm64Error::MemoryOutOfBounds))?;
        template_entries.push((block_offset, template.memory_size, module.mapped_image[start..end].to_vec()));
    }
    process.initialize_tls(&template_entries, tls_total)?;
    Ok(process)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bionic::NativeLinker;

    #[test]
    fn rejects_empty_linker_instead_of_creating_an_empty_process() {
        let linker = NativeLinker::new();
        let error = build_native_guest_process(&linker).unwrap_err();
        assert!(matches!(error, NativeExecutionError::DynamicInfo(_)));
    }
}
