//! iOS 26 TXM/SPTM breakpoint protocol — C ABI forwarders (Phase 1B M1).
//!
//! Declared from `jit_capability` via `#[path]` (see the protocol docs in
//! `jit_capability.rs` and docs/JIT_ENVIRONMENTS.md 3.6) so the crate root
//! never needs editing for protocol additions. The symbols are exported to
//! the final staticlib through the dependency objects — the iOS XCFramework
//! links them from there, and `stride_dex_ffi.h` documents the contract.
//! Every host without the protocol fails closed (null / no-op).

use std::os::raw::c_void;

/// C ABI: ask the attached debug server to make `address..address+length`
/// executable, or with a null address to allocate an RX region of `length`
/// bytes and return it. The caller must have confirmed `CS_DEBUGGED` first.
/// Returns null wherever the protocol is unavailable.
#[no_mangle]
pub unsafe extern "C" fn stride_jit_txm_prepare_region(
    address: *mut c_void,
    length: usize,
) -> *mut c_void {
    crate::jit_capability::txm_prepare_region(address, length)
}

/// C ABI: release the debug server's breakpoint handling for this process.
/// No-op wherever the protocol is unavailable.
#[no_mangle]
pub unsafe extern "C" fn stride_jit_txm_debug_detach() {
    crate::jit_capability::txm_debug_detach()
}
