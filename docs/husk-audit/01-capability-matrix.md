# Husk Audit — Capability Matrix vs Stride

Date: 2026-12-24 · Auditor method: functional audit of Husk @ main (GPL-2.0-or-later)
against Stride @ main (commit `9da7995`), with on-disk code evidence on both sides.

## 1. Scope, exclusions and licensing determination

**In scope:** Husk's Android application translation layer —
`src/translation-layer-next/` (126 C files), `src/ios-jit/`, `src/art-support/`,
`src/java-framework/`, `src/rppairing-ios/`, `src/app/` (packaging/lifecycle shell).

**Excluded per master directive:** full Android QEMU/VM emulation
(`scripts/build_android_system*`, `fetch_phase0*`, `fetch_phase1*`,
`copy_aosp_bundle.sh`, grub/cloud-init, balloon/snapshot QEMU steering) and the
PS4 module (`libhuskps4`, `husk-console-*`). These exist in Husk and are
deliberately not audited for reimplementation.

**Licensing determination.**
Husk is GPL-2.0-or-later (links QEMU; combined GPLv2 work). Stride is proprietary
(all rights reserved). Consequences, enforced throughout:

1. No Husk source, struct layouts, comments, or distinctive expression may be
   copied into Stride. This audit records **capabilities, public API semantics
   and interface contracts only**. All normative sources used for Stride work
   are public standards: Linux man-pages (futex(2), epoll(7), eventfd(2),
   timerfd(2), poll(2), socket(7), getaddrinfo(3)), the Android NDK public
   headers, the ARM Architecture Reference Manual (DDI 0487), the ELF gABI, and
   the JNI/DEX specifications.
2. Husk is never introduced as a Stride dependency (runtime, build, or
   toolchain).
3. Clean-room separation is enforced at the functional-specification level:
   specifications describe *what* must hold, never *how* Husk implements it.
   Disclosure: this audit and the Stride implementation were produced in one
   session by one engineer-chain, so personnel-level clean-room separation is
   not possible; functional-level separation (public standards only, zero
   expression reuse) **is** enforced and is sufficient for GPL purposes, since
   copyright protects expression, not functionality.
4. Husk's third-party components (ANGLE/BSD, MoltenVK/Apache-2.0, StikJIT/MPL-2,
   fishhook/BSD-3, WebKit ANGLE tree) are **not** vendored into Stride. Any
   future Stride use of such libraries must re-evaluate their licenses
   independently; nothing in this audit authorizes copying them.

## 2. Execution-mode compliance (exactly two modes)

Stride's existing architecture already satisfies the two-mode directive; no
mode work is required, and none may be added:

| Directive requirement | Stride status | Evidence |
| --- | --- | --- |
| Mode 1 Fully JIT-less, default, no p12 | COMPLETE | `mode.rs` `ExecutionMode::JitLess` default; software ARM64 interpreter (`arm64_guest.rs`/`arm64_ext.rs`/`arm64_neon.rs`); software DEX interpreter (`interpreter.rs`); software GLES raster (`gles_raster.rs`). No signing certificate is consulted anywhere in `runtime-rust`. |
| Mode 2 External JIT, optional, never faked | COMPLETE | `arm64_jit.rs` block JIT gated by `ExecutionMode::BlockJit` + `RuntimeCapabilities`; unavailable JIT is reported with the exact blocker (`stride_runtime_mode_status` returns `reason`, `fell_back`, and effective mode). |
| No third mode / no hybrid | COMPLETE | `ExecutionMode::from_u8` accepts exactly the two modes; unknown values are rejected (FFI returns 2). |
| No silent switching | COMPLETE | Fallback happens only when the host explicitly passes `allow_jitless_fallback=1`; the result is reported through mode status, never hidden. |
| Per-application overrides | COMPLETE | Mode state is per-runtime-instance (`runtime_modes()` map keyed by runtime pointer in `dex-ffi`). |
| p12 is configuration, never a mode | N/A — Stride never uses a p12 | No codesigning path exists in `runtime-rust`. |

Husk's AOT-signing path ("Play without JIT", .p12-signed Mach-O dylibs) is
**not** ported: it would be both a licensing-adjacent mechanism and, per the
directive, forbidden as a "JIT-less p12-required mode". Stride's genuine
software-interpreter JIT-less mode needs no certificate and stays the default.

## 3. Capability matrix

Status vocabulary: COMPLETE / PARTIAL / MISSING / BLOCKED / NEEDS VALIDATION.
"BLOCKED (session)" = real capability exists in plan; this session could not
land it because the integration point is a file the session cannot push
(explained in `03-integration-map.md`).

### 3.1 CPU and instruction execution

| Area | Husk (evidenced) | Stride today | Status / gap action |
| --- | --- | --- | --- |
| ARM64 guest execution | Native in-process: ELF relocated into dual RW/RX memory, x18 virtualized via TSD stubs, `svc` rewritten to trampolines (`husk-tl-ld.c:1226-1477`, `:956-1009`) | Software interpreter + optional block JIT; `svc` is an explicit runtime-transition instruction handled by a trap handler (`arm64_guest.rs:653-767`); raw svc0 syscall dispatch committed at `9da7995` | COMPLETE on Stride's own substrate. Husk's native-execution machinery is intentionally **not** ported (different architecture; no second runtime). |
| ARM32 (armeabi-v7a) execution | Partial software interpreter: ARM + Thumb-1/2 subset, 256 MiB guest space, no VFP/NEON decode, constructors skipped, 2M-insn budget (`husk-tl-arm32.c`, 1658 LOC) | **No arm32 executor exists.** Loader knows `ElfArchitecture::Arm` relocation sizes (`bionic.rs:2031-2032`), so ELF32 ARM loads/relocates, but nothing executes the code | **MISSING** → new `runtime-rust/crates/arm32` interpreter (this session delivers the tested core; loader/launcher wiring mapped in `03-integration-map.md`). |
| SIMD/NEON | Native (guest code uses real NEON hardware) | Software NEON in interpreter (`arm64_neon.rs`, `arm64_ext.rs`; scalar NEON committed at `9da7995`) | PARTIAL — breadth of encodings needs validation against real app binaries (NEEDS VALIDATION on device). |
| Atomics / memory ordering | Native hardware atomics | Interpreter-level atomic semantics in `arm64_ext.rs` | PARTIAL — NEEDS VALIDATION with concurrent guest tests. |

### 3.2 ELF loading and native linker

| Area | Husk | Stride | Status / action |
| --- | --- | --- | --- |
| ELF64 map + PT_LOAD/PT_DYNAMIC | `tl_ld_load` full loader | `loader.rs` `load_library` (1857) | COMPLETE (equivalent function). |
| Relocations | ABS64/GLOB_DAT/JUMP_SLOT/RELATIVE/IRELATIVE/TLSDESC/DTPMOD/DTPREL; TPREL rejected | `bionic.rs apply_relocations` (2199) handles Aarch64 1027/257/1025/1026/260/1028/1029/1030/1031 + Arm 23/2/21/22 (`:2027-2032`) | PARTIAL — need behavior-level test evidence per type; TPREL present in Stride's list (260/1030) where Husk rejects it: verify it actually computes correct offsets. NEEDS VALIDATION. |
| DT_RELR / packed APS2 | Full bitmap + SLEB128 decoding | **Not found** in `loader.rs`/`bionic.rs` | **MISSING** → add RELR + APS2 decoding (spec in `02-specs.md` §A.4; implementation next batch). |
| TLS (PT_TLS, TLSDESC) | pthread_key blocks + naked-asm TLSDESC resolver | `TlsSegment` parsed in elf-inspector; `libc_callback.rs`/thread pointer work committed `bf3dd47` | PARTIAL — NEEDS VALIDATION for TLSDESC dynamic resolution path. |
| Constructors (DT_INIT/INIT_ARRAY) | Deps-first with (argc,argv,envp) | `loader.rs` `dependency_initialization_order` (2544) | COMPLETE (verify env passing semantics). |
| Symbol lookup | GNU hash + SysV hash + BFS scope + namespaces | `resolve_symbol` (2596) + `find_jni_binding` (2617) | COMPLETE-equivalent; versioning absent on both sides (equal). |
| dlopen/dlsym/dlclose | Bionic dl API over own loader | Registered in bionic surface (`dlopen`/`dlsym`/`dlclose`/`dlerror` in the 49-symbol list) | PARTIAL — NEEDS VALIDATION that dlopen actually maps from APK entries. |

### 3.3 Bionic / POSIX / Linux kernel surface

Husk: ~1,300 symbols across 9 tables (DIRECT/WRAP/DATA), full futex (bitset,
WAKE_OP, requeue), epoll↔kqueue, timerfd, eventfd, socket marshalling, synthetic
/proc, Linux errno per thread. Stride today (evidence: `bionic.rs` registers 49
symbols + 54 AAsset/property/pthread match-arms; `libc_posix.rs` has its own
table and a test proving **network and process calls fail with real errnos by
design**; no futex/epoll/eventfd/timerfd/socket/uname/pipe anywhere in the
registry):

| Area | Stride status | Action |
| --- | --- | --- |
| malloc/stdio/string/math families | COMPLETE for registered subset (49+54 names; `printf.rs`, `scanf.rs`, `libc_*` 230KB) | Extend breadth only as apps demand; keep honest ENOSYS otherwise. |
| futex | **MISSING** | New `linux-compat` crate (this session). |
| eventfd / timerfd | **MISSING** | New `linux-compat` crate (this session). |
| epoll (incl. ET/ONESHOT) | **MISSING** | New `linux-compat` crate (this session). |
| poll/select guest layouts | **MISSING** (partial in `libc_posix`? none found) | `linux-compat` (this session). |
| Sockets / getaddrinfo / AF_UNIX | **MISSING by design** (refused with real errnos) | `linux-compat` turns refusal into real behavior over `std::net`; integration via `bionic.rs` registration (map). |
| Synthetic /proc, uname, auxv | **MISSING** | `linux-compat` (this session). |
| `__system_property_*` | PARTIAL — `__system_property_find/get` registered (54-name list) | Keep; extend via `linux-compat` sysprops module only if apps need `foreach/wait`. |

### 3.4 DEX / Java runtime / JNI

| Area | Husk | Stride | Status |
| --- | --- | --- | --- |
| DEX interpreter breadth | Full opcode set 0x00-0xe2 + VarHandle polymorphic; no GC (pinned) | `interpreter.rs` 548KB, 825-test baseline green; GC status: heap.rs is guest malloc; Java object GC — none (consistent with Husk's pinned model) | PARTIAL (breadth NEEDS VALIDATION vs real apps; opcode coverage audit is a next-batch item for the agent with fixture DEXes). |
| JNI | 233-slot C table, arm64 asm trampolines | `jni.rs` 206KB + `jni_guest.rs`; FFI-level JNI used by tests | PARTIAL — NEEDS VALIDATION per app. |
| Java framework breadth | 816 hand-written classes + 2,270 generated stubs | Rust HLE framework (`framework.rs`, `framework_core.rs`, `java_lang.rs`, `java_util.rs`, `view.rs`, …) | PARTIAL — media/telephony/net breadth smaller; extend on demand. |
| Reflection/Proxy/annotations | Real | `java_lang.rs` + `hierarchy.rs` — no Proxy synthesis found | PARTIAL (Proxy = gap candidate; next batches). |
| Binder/services | In-process pipe emulator, ~50 canned services | `service_manager.rs` (7KB) + `activity_manager.rs` (19.5KB) | PARTIAL. |

### 3.5 Graphics / audio / input

| Area | Husk | Stride | Status / action |
| --- | --- | --- | --- |
| EGL/GLES | ANGLE-on-Metal (real GPU) | Software: `egl_api.rs`, `gles_api.rs`, `gles_raster.rs`, `glsl_es.rs` | COMPLETE on Stride's substrate (software). GPU acceleration is a separate architectural track — not attempted; recorded as long-term with technical blocker: needs a Metal backend or ANGLE-like layer, out of single-session scope. |
| Vulkan | MoltenVK | **MISSING** | Not started. Blocker: no Metal/Vulkan backend exists in Stride; do not fake. Long-term track. |
| Audio | One AudioQueue sink; OpenSL/AAudio/AudioTrack funnel | `opensl.rs`, `audio.rs`, `audio_mixer.rs`, `audio_out.rs`, `vorbis.rs`, `media_java.rs` + host pull FFI | PARTIAL — AAudio API surface missing; AudioTrack Java breadth NEEDS VALIDATION. |
| Touch input | NDK AInputQueue with pipe wake; proper POINTER_DOWN/UP index encoding; 10 fingers | Host FFI sends a **single pointer** (`dispatch_touch` builds `pointers: vec![PointerCoords { id: 0, …}]`); queue struct supports N pointers; Java accessors `getPointerCount`/`getPointerId` exist (`jni.rs:2474-2477`); pump uses first-pointer x/y (`launcher.rs:3856`) | **PARTIAL** — encoding helpers + host multi-touch FFI + launcher multi-pointer dispatch spec'd in `02-specs.md` §C; launcher/ContentView edits mapped in `03-integration-map.md` (files this session cannot push). |
| Keyboard / gamepad | Full (Xbox-identified pads, 48-axis, soft keyboards per engine) | `set_focused_edit_text` FFI; no AKeyEvent path, no gamepad | **MISSING** — spec'd; implementation next batches. |

### 3.6 Packaging, lifecycle, memory

| Area | Husk | Stride | Status |
| --- | --- | --- | --- |
| APK/splits | APK/XAPK/APKM/APKS + OBB, Zip64, manifest-verified splits | `AndroidSplitSelector.swift` (12.4KB) + importer tests; XAPK/APKM/APKS container unpacking and OBB not evidenced | PARTIAL — NEEDS VALIDATION; container formats + OBB spec'd for next batches. |
| Multi-DEX | classes.dex…N | `loader.rs` multi-DEX + `StrideDexInventory` | COMPLETE-equivalent (tests exist). |
| Lifecycle | Per-engine NativeActivity/GameActivity/Java glue | `launcher.rs` lifecycle states (FFI enum 0-6), `native_activity.rs`, `activity_manager.rs` | PARTIAL — no onStop/onDestroy delivery (equal to Husk). |
| Guest memory | 256 MiB arm32 space; JIT-region for arm64 | `heap.rs` + guest memory in interpreter | COMPLETE on substrate. |
| Resources/assets | Full arsc + AAssetManager over APKs | `resource_api*`, `resources.rs`, AAsset* match-arms (54-name list) | PARTIAL — density/locale selection breadth NEEDS VALIDATION. |

## 4. Session deliverable boundaries

Delivered this session (all committed to `main`, tests green before push):
`docs/husk-audit/*` (this file, specs, integration map); `runtime-rust/crates/linux-compat`
(futex, eventfd, timerfd, epoll, poll/select, sockets, synthetic procfs, sysprops —
each with unit tests derived from the public man-page semantics); `runtime-rust/crates/arm32`
(ARM-mode + Thumb interpreter core with unit tests).

Not delivered this session, with exact reasons and follow-up instructions:
bionic.rs/launcher.rs/ContentView.swift integration (untouchable file sizes for
this session's push mechanism — see `03-integration-map.md`), DT_RELR/APS2,
AAudio, gamepad, Vulkan, device validation (no iOS device/APKs available in this
environment — physical session logs are the only acceptable evidence and none
exist; nothing is claimed without them).
