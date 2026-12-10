# AArch64 guest execution and ELF bridge

Stride now has a bounded AArch64 interpreter and an ELF-backed guest image
materializer in `dex-runtime::arm64_guest` and
`dex-runtime::native_execution`.

## Instruction coverage in this implementation batch

- NOP
- MOVZ and MOVK (32-bit and 64-bit forms)
- ADD/SUB immediate and shifted-register forms
- AND/ORR/EOR/ANDS shifted-register forms
- ADR and ADRP
- B, BL and B.cond
- CBZ and CBNZ
- BR, BLR and RET
- LDR literal and LDRSW literal
- Unsigned-offset integer LDR/STR (32-bit and 64-bit)
- Integer LDP/STP pair forms (offset, pre-index and post-index)


- Logical-immediate AND/ORR/EOR/ANDS forms (including MOV/TST aliases)
- Conditional select family: CSEL, CSINC, CSINV and CSNEG
- Added SBFM/BFM/UBFM bitfield instructions and sign-extending LDRSB/LDRSH/LDRSW unsigned-offset forms.
- Unsigned-offset byte/halfword/word/doubleword LDR/STR
- Unscaled-offset LDUR/STUR byte/halfword/word/doubleword
- System registers: MRS and MSR for TPIDR_EL0 and TPIDRRO_EL0 (Thread ID Register for Bionic libc TLS and stack canary protection)
- 3-source data-processing: MADD, MSUB, MUL, MNEG, SMULH, UMULH, SMADDL, SMSUBL, UMADDL, UMSUBL
- Integer divide: SDIV and UDIV (supporting ARMv8 zero-divisor semantics)
- FP/SIMD vector unsigned-offset loads/stores: LDR and STR for B (8-bit), H (16-bit), S (32-bit), D (64-bit), and Q (128-bit)
- Floating-point register transfers: FMOV between X/W general-purpose registers and D/S vector registers

Native image integration also preserves DT_INIT/DT_INIT_ARRAY metadata and can
run the discovered constructors after relocations. The caller must initialize
dependencies first and invoke this once per module in dependency order.

Unknown or unsupported encodings fail closed with the instruction word. The
interpreter has a hard per-call instruction budget. Guest loads, stores and
instruction fetches are checked against mapped page permissions when strict
protection mode is enabled.

## ELF image integration

`NativeGuestImage::from_elf` parses an ELF64 little-endian AArch64 image,
plans PT_LOAD pages, materializes file and BSS bytes, applies supported
transactional relocations through a caller-provided guest-symbol resolver,
maps ELF page permissions, and allocates a bounded non-executable guest stack.

`NativeGuestImage::from_linked_module` accepts a module produced by the
existing `NativeLinker`. The caller must first run
`NativeLinker::apply_relocations` and check its returned diagnostics. This
path preserves the linker's dependency-aware symbol resolution and exported
symbol table.

The image exposes exported-symbol lookup, JNI short/long symbol candidate resolution, AAPCS64
integer/pointer argument setup (x0-x7), and bounded guest execution for exported
functions. It also parses bounded guest JNINativeMethod arrays for
RegisterNatives-style dispatch, and provides JNI_OnLoad and native entry
invocation helpers when the caller supplies guest JNI handles.

## Explicit limitations

This is not a complete ARMv8-A implementation. SIMD/FP instructions, system
registers, exceptions/interrupts, atomics, exclusive accesses, TLS, syscalls,
signal delivery, dynamic code generation, stack-passed ABI arguments, FP/SIMD
AAPCS64 arguments, and host-to-guest JNI object/reference conversion are not
implemented. The guest stack is a private bounded region; this is not a complete
Android process virtual-memory manager or thread scheduler.

The JNI helpers only prepare guest ABI arguments, parse guest native-method
metadata, and execute the resolved guest symbol. They are not yet wired into a
real JavaVM/JNIEnv function table. A complete JavaVM/JNIEnv object model,
RegisterNatives callback interception, reference conversion and callback bridge
still need to be implemented before ordinary Android JNI code can be considered
compatible.
NativeActivity and Cocos2d-x initialization, EGL/OpenGL ES rendering, and HCR
asset/API integration are not complete. Therefore this work does not establish
that Hill Climb Racing reaches its original loading screen.

## Validation status

Regression tests have been added for the supported execution primitives,
permission enforcement, budget enforcement, ELF input rejection, AAPCS64
argument bounds, and JNI symbol mangling. They have intentionally not been run
in this implementation-only batch.

- Added `NativeLinker::dependency_initialization_order` to expose dependency-first ordering for already-loaded native modules. Missing DT_NEEDED entries remain explicit and must be checked before constructor execution; cross-module guest memory and call bridging are still incomplete.


### JNI validation and registration follow-up

- Added strict JNI method descriptor parsing for primitive, object and array parameter/return types. Malformed descriptors and void parameters are rejected.
- Added checked JNI_OnLoad version negotiation for JNI 1.1, 1.2 and 1.4; unsupported version returns are rejected rather than accepted as success.
- Added class-scoped UnregisterNatives state handling and duplicate-entry rejection inside one RegisterNatives table. Registration remains staged atomically.
- These are validation/state-management foundations, not a real guest JNIEnv/JavaVM function table. Guest-callable JNI trampolines, callback dispatch, managed-object/reference conversion and native-to-managed callbacks remain unimplemented.
- Regression tests were added but not run. No workflow or IPA build was started.


### JNI local-reference lifecycle groundwork
- Added checked local-frame reservation, local-reference creation/deletion, and a root snapshot for managed-heap GC integration.
- Added result-preserving local-frame pop semantics so one returned reference can survive while temporary frame references are released from the JNI root set.
- Invalid handles and frame underflow are reported explicitly. This remains an internal Rust-side JNI environment API: guest `JNIEnv*` function-table callbacks, global references, weak references, and automatic GC-root wiring from native guest execution are still not implemented.
- Regression tests were added but intentionally not run in this implementation-only batch.

### JNI failure-safety follow-up


### Opaque guest JNI reference handles
- Added `JniReferenceTable`, which assigns opaque guest-facing tokens distinct from internal managed-heap object IDs. It tracks local frames, strong globals and weak globals, supports handle cloning/deletion, `IsSameObject`-style identity checks, and `PopLocalFrame(result)` token re-issuance.
- Added strong-root snapshots and weak-reference pruning hooks. Weak references are excluded from strong GC roots; when GC reclaims a referent, the prune hook clears the referent to NULL while keeping the weak JNI handle valid for comparison and deletion.
- This is the reference-token/lifetime layer only. It is not yet wired to a guest `JNIEnv*` function table or machine-code callback trampolines; native guest calls still do not receive callable JNI entrypoints, and GC must explicitly consume the combined root snapshot.
- Added regression tests for handle separation, frame lifetime, weak-root behavior, clone/delete and identity semantics. Tests remain unrun until the single final validation pass.

- Added strong global-reference create/delete operations and GC-root snapshots, plus a combined local+global strong-root snapshot. Global refs are independent of local-frame lifetime; weak globals and automatic collector wiring are still not implemented.
- `PopLocalFrame(result)` now validates the result and reserves parent-frame capacity before mutating frame state, so invalid handles/allocation failures do not partially pop the frame.
- Local-reference vector capacity is reserved before allocating strings and primitive arrays, avoiding an infallible `Vec::push` growth after a managed object has already been allocated.
- `NewLocalRef(NULL)` and `DeleteLocalRef(NULL)` follow JNI null-reference behavior. Regression coverage was updated/added but remains unrun pending the single final test pass.


## JNI guest ABI table groundwork

Stride now defines the AArch64 JNI/JavaVM function-table memory layout primitives:

- Stable JNI native-interface prefix slot indices (reserved slots 0–3, GetVersion 4, FindClass 6, exception and local/global-reference operations through EnsureLocalCapacity 26).
- JavaVM invocation-interface slot indices for DestroyJavaVM, AttachCurrentThread, DetachCurrentThread, GetEnv and daemon attach.
- A bounded, checked guest-address table builder that rejects null/misaligned callback addresses, validates required slots, and serializes 64-bit little-endian guest pointers.
- Correct two-level environment-cell encoding: a guest JNIEnv*/JavaVM* points to a cell containing the function-table address.

This is ABI layout infrastructure only. It does **not** create executable callback trampolines, populate callbacks, or make native JNI calls callable yet. Zero table slots remain unsupported and must not be treated as implemented.


## AArch64 exclusive atomics (initial single-interpreter support)

The bounded guest interpreter now recognizes AArch64 LDXR/LDAXR and STXR/STLXR integer forms for 8-, 16-, 32- and 64-bit values. It tracks a per-CPU reservation address/width, returns the architectural status value from store-exclusive, and performs permission-checked guest-memory accesses. This supports a useful subset of compiler-emitted atomic sequences.

**Known limitation:** reservations are currently per interpreter CPU, not globally arbitrated across concurrent guest threads. This is not yet sufficient to claim correct pthread synchronization or multi-threaded Cocos2d-x execution. The guest-thread scheduler/shared-memory reservation model remains outstanding.

## Extended coverage and decoder fixes (2026-11-30, source-only)

`arm64_ext::execute_extended` is called only when the base interpreter does not
recognise an instruction, so existing behaviour is unchanged. It adds HINT/PAC
NOPs and barriers, TBZ/TBNZ, MOVN, variable shifts, RBIT/REV/CLZ/CLS, ADC/SBC,
CCMP/CCMN, EXTR, extended-register ADD/SUB, LDAR/STLR, pre/post-index and
register-offset loads/stores (GPR and FP/SIMD), FP/SIMD LDP/STP/LDNP/STNP,
scalar FP arithmetic/compare/convert/FMOV-immediate/FMADD family.

Decoder bugs fixed in `arm64_guest.rs`:

- LDXR/LDAXR/LDAR matched the STXR constant (the `exclusive_class` mask compared
  against a constant containing bits outside the mask), so exclusive loads never
  loaded and every STXR loop retried until the instruction budget ended.
- FP/SIMD unsigned-offset LDR/STR used an impossible mask (dead code), treated
  Q stores as loads, and capped the immediate at 2047 elements.

Not implemented: NEON vector arithmetic/permutes/DUP/INS/MOVI, LSE atomics,
half-precision FP, PAC-authenticated returns. No local compile or test run was
possible for this change; it is unverified until the Rust workspace tests pass in CI.

### LSE atomics (2026-12-09)

Implemented in `arm64_ext.rs` (executed only after every existing decoder
failed to match, so no previously-working instruction can change behaviour):

- Atomic memory operations: LDADD, LDCLR, LDEOR, LDSET, LDSMAX, LDSMIN,
  LDUMAX, LDUMIN and SWP, each in B/H/W/X sizes with the optional A / L / AL
  ordering suffixes.
- CAS family: CAS, CASA, CASL, CASAL in B/H/W/X.
- Semantics: the destination register always receives the OLD memory value,
  zero-extended from the access size. Signed min/max compare sign-extended
  values at the access size; the returned value is still zero-extended (per
  the architectural pseudocode, as confirmed by QEMU's upstream fix for
  8/16-bit LDSMIN/LDSMAX writeback). CAS writes Rt's low bits back only when
  memory equals Rs truncated to the access size, and Rt always receives the
  old value.
- Acquire (bit 23) and release (bit 22) bits are accepted but do not change
  single-interpreter execution ordering, matching the TCG model where atomic
  primitives are full barriers.
- Encodings were taken from the LLVM armv8.1a-lse.s test-suite encodings and
  cross-verified with Capstone and Unicorn where those tools support them;
  all regression tests use those exact instruction words.
- Still failing closed: CASP (128-bit pair compare-and-swap), LDAPR/LDAPRB/
  LDAPRH (RCpc loads, o3_opc = 1100), LDRAA/LDRAB, and the undefined
  o3_opc slots.
