# Native process address-space design audit

**Status:** partial process-memory foundation implemented; integration and lifecycle work remain  
**Branch:** main  
**Initial audit revision:** 57696329aa01b51e66e05421e58156369e77a5ef  
**Follow-up implementation:** NativeGuestProcess added in 84341df3; PT_LOAD mapping hardening added in 6cd1d700

## Why this work is required

The current native linker can resolve symbols exported by another loaded module, but executable images are materialized into independent `GuestMemory` instances.

Evidence in the current source:

- `NativeGuestImage::from_native_linker()` selects one `LoadedNativeModule` and delegates to `from_linked_module()`.
- `from_linked_module()` copies only that module's `mapped_image` into a new `GuestMemory`, then appends a private stack and heap.
- `NativeGuestImage::run_address()` passes only that image's memory to `run_aarch64_with_trap_handler()`.
- The interpreter fetches instructions and performs every guest load/store through that one `GuestMemory`.
- Linker exports and relocations are process-like/global in scope, but the backing guest mappings are image-local.
- `BionicEnvironment` also contains a separate allocation-only `GuestAddressSpace` for its non-ABI value handlers. The native ABI path instead uses the active `GuestMemory` heap. These are distinct address stores and must not be confused or silently mixed.

This meant a relocation could contain a dependency module's address even though the calling image's interpreter memory could not read or execute that address. A first process-level foundation has since been added as `NativeGuestProcess`: it accepts already-linked modules, builds one shared `GuestMemory`, maps their segment permissions, keeps process-wide export tables, and runs addresses through the shared interpreter memory. This is a new opt-in execution path; it does not automatically replace the older `NativeGuestImage::from_native_linker()` single-module path or wire itself into Android app launch.

## Required architecture

### 1. Guest process address space

Introduce a process-owned address-space abstraction with:

- Multiple non-overlapping mapped regions at their actual guest virtual addresses.
- Per-region read, write and execute permissions.
- Shared mutable backing for every module, so writes through one module's pointer are visible to all other modules.
- Bounded allocation and checked address arithmetic.
- Explicit mapping/unmapping and overlap rejection.
- Guest heap allocation from process-owned memory rather than one heap per library.
- Separate stack and TLS mappings per guest thread. The current process object has one process stack and no guest thread scheduler.
- A single source of truth for guest pointers used by ELF relocations, Bionic data symbols, JNI structures and guest instructions.

Do not implement this by cloning each dependency's bytes into every image. That would create divergent copies of writable globals and break pointer identity.

### 2. Interpreter integration

The interpreter still takes `&mut GuestMemory` and assumes one contiguous backing allocation. `NativeGuestProcess` currently creates a bounded dense span from the lowest module address through the stack, while strict per-segment protections make unmapped gaps inaccessible. This is a useful first step, but it is not a sparse region-map implementation. Future work must update or deliberately retain this model while addressing:

- Instruction fetch to find an executable mapped region containing PC.
- Scalar and vector loads/stores to validate the full access against one mapped region and its permissions.
- Pair and exclusive accesses to use the same mapping and protection checks.
- SVC handlers to receive the same process memory view used by ordinary guest instructions.
- Entry-point validation to test executable mapping membership rather than `base..base+len`.

All unsupported or cross-region accesses must fail closed. Host pointers must never be exposed.

### 3. Native module loading

A process loader must:

1. Discover the complete DT_NEEDED dependency graph.
2. Assign non-overlapping guest virtual ranges to all modules.
3. Map every PT_LOAD segment into the same process address space.
4. Apply segment-level permissions without accidentally creating RWX mappings.
5. Resolve relocations against the process-wide symbol scope.
6. Preserve exact symbol ownership and version/visibility rules where present.
7. Run dependency constructors before dependent-module constructors, with cycle handling and exactly-once state.
8. Keep module lifetime and mapping ownership explicit.

### 4. Bionic data and APIs

Only after process memory exists should native data symbols be implemented. In particular:

- `__sF`: provide the correct Android ABI FILE object layout and lifetime.
- `optarg`: provide a real guest global pointer variable with correct update semantics.
- `_ctype_`: provide the correct guest-visible table/pointer representation for the target Bionic ABI.
- `malloc/calloc/realloc/free`: allocate from process-owned guest memory and preserve pointer identity across modules.

Do not return plausible but unmapped addresses or substitute host C library structures.

### 5. Guest threads

A guest scheduler must own thread records and provide:

- AAPCS64 register context and independent PC/SP.
- Per-thread stack and TLS/TPIDR_EL0.
- Cooperative execution slices initially, with explicit scheduling points and bounded instruction budgets.
- Correct `pthread_create`, `pthread_join`, detach and exit state transitions.
- Mutexes, condition variables, once, keys and thread-local destructors as required by observed imports.
- Defined synchronization semantics for shared guest memory.
- Cross-thread exclusive-monitor arbitration before claiming atomic primitives are supported.

A `pthread_create` call must not report success until the new guest context is registered and can actually execute.

### 6. Android process startup

Implement `__libc_init` only as part of an explicit process startup sequence:

- Initialize process memory, stack, environment and TLS.
- Complete dependency relocation and constructor ordering.
- Establish the guest JavaVM/JNIEnv boundary required by the target.
- Invoke the Android entry/startup callback with the exact ABI expected by the target.
- Propagate startup failure without marking the module initialized.

## Incremental acceptance gates

1. **Memory mapping:** two modules at distinct virtual addresses can read/write shared data with correct permissions; cross-module writes are immediately visible.
2. **Execution:** module A can call a function in module B through a relocated address, and the callee can access its own data mapping.
3. **Relocation:** dependency graph, symbol ownership, weak/strong resolution and initializer order have regression tests.
4. **Bionic:** data symbols and allocator pointers are readable/writable from every module in the process.
5. **Threads:** a guest-created thread executes a real guest entry function, exits, and can be joined with correct result/state.
6. **Startup:** process startup runs constructors and target entry in the required order.
7. **Game validation:** only after automated tests pass should a native game be attempted on device. CI success alone is not gameplay compatibility.

## Current scope and honesty rules

This document records a source-level architecture finding, not an implementation claim. The current interpreter and image APIs are still image-local. Do not mark shared process memory, Bionic data symbols, pthread support, Android startup, HCR, Subway Surfers or any other native game as supported until their acceptance gates pass.

## Implemented foundation and remaining gaps

- `NativeGuestProcess::from_modules()` now maps multiple already-linked ARM64 modules into one mutable guest memory allocation.
- It records per-module exports and executable ranges, installs per-segment permissions, adds one process stack and a process heap, and routes execution through the same memory used by SVC/Bionic handlers.
- Regression coverage now checks multi-module mapping, executable-address classification, and rejection of overlapping segment ranges.
- A follow-up fix copies only each PT_LOAD segment from the staging image. This prevents a second DSO's zero-filled staging-buffer gap from overwriting another DSO's real segment when their overall image spans overlap but their actual PT_LOAD ranges do not.

## 2026-11-29 — shared process integration batch

Implemented on `main`:

- `AndroidRuntime.finish_native_loading()` now attempts to build one `NativeGuestProcess` after relocation and dependency validation. The complete graph is required; incomplete graphs retain the guarded per-library fallback rather than mixing address spaces.
- Shared process memory now owns module constructor metadata and runs `DT_INIT` / `DT_INIT_ARRAY` in dependency order with process-owned exactly-once state.
- `JNI_OnLoad` is invoked from the shared process address space and its returned JNI version is checked. Startup failure blocks dependent modules.
- Bionic ABI calls made while running shared process code receive the same `GuestMemory`, so native heap allocations are process-wide rather than private to each library image.
- Added process-wide `JNINativeMethod` table validation/registration storage, unregister support, and a shared JNI native invocation entry point. The guest JavaVM/JNIEnv function table remains a limited stub boundary; this is not full JNI callback or managed-reference marshalling.
- Added cooperative guest-thread contexts with independent AArch64 register state, heap-backed stack and TLS blocks, `TPIDR_EL0`, bounded instruction slices, exit state, join-result handling, and detach state.
- Added a regression fixture that executes a guest thread entry, observes its return value, and joins it.

Explicit limitations:

- `pthread_create` / `pthread_join` Bionic ABI calls are not yet wired to the cooperative scheduler; the scheduler is a real runtime primitive, not a claim of POSIX pthread compatibility.
- Mutexes, condition variables, TLS destructors, thread-key APIs, cross-thread exclusive-monitor arbitration, and concurrent execution are not implemented.
- The current JavaVM/JNIEnv table is still a limited compatibility boundary. Guest-callable JNI function-table callbacks, correct `RegisterNatives` callback dispatch, and managed-object/reference conversion remain incomplete.
- Android `__libc_init` and the target-specific Android process entry ABI are not yet implemented. Constructor/JNI startup is not equivalent to full Android process startup.
- The address space is still a bounded dense span with protected gaps, not a fully sparse region map.
- `__sF`, `optarg`, and `_ctype_` ABI data objects remain outstanding.
- Physical-device validation against an actual native APK has not been performed.

Do not mark pthread support, full Android startup, HCR, Subway Surfers, or any native game as supported from this batch. The next acceptance work is to connect the scheduler to Bionic pthread entry points, implement real JNI callbacks and process startup, then run the Rust test suite and device validation.
