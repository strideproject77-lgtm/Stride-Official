# Stride — Phase 1 prompt: Real JIT (ARM64 guest → ARM64 host)

Copy everything below the line into the AI agent session. This prompt is ONLY Phase 1. Do not start later phases.

---

## Role and repo
You are working on **Stride** (GitHub `strideproject77-lgtm/Stride-Official`, branch `main` only): an iOS Swift app plus a Rust Android-compatibility runtime under `runtime-rust/crates/` (`dex-runtime`, `native-loader`, `elf-inspector`, `dex-ffi`, `linux-compat`, ...). Read `STRIDE_HANDOFF.md`, `COMPATIBILITY.md` and `runtime-rust/crates/dex-runtime/src/arm64_guest.rs` first.

## Standing rules (never break)
- Only existing `main`. Commit + push after every update. No demos, mocks, placeholder or hardcoded successes, no per-app hacks. Keep the workspace buildable.
- Never claim an app works unless a real device session log proves it. CI/IPA build is not proof. Never claim "all apps supported".
- JIT-less mode (the current interpreter) must keep working exactly as today. JIT is an optional accelerator that is probed at runtime and falls back silently-but-logged.
- Write this implementation independently from public ARM Architecture Reference Manual, Apple developer documentation and your own design. Do not copy code from other emulator projects whose licenses differ from this repo's.
- Be honest in the final report: say what was compiled/tested where (Swift cannot be compiled in the Linux sandbox; say so).

## Goal of Phase 1
Make a **real, correct, hybrid JIT** for guest ARM64 code on an ARM64 iOS host, plus a **JIT capability layer** that works with every legitimate way a user can enable JIT. Deliver speed for native guest code (Unity/Unreal/cocos `.so` files) while the interpreter stays the reference and the fallback.

## Part A — JIT capability layer (how JIT becomes available)
Stride cannot grant itself JIT on stock iOS; it must detect what the environment provides and use it. Implement a `jit_capability` module (Rust core + Swift glue) that:
1. **Probes, never assumes.** Order of checks, each logged with result and reason:
   - `mmap(MAP_JIT)` available? (needs `com.apple.security.cs.allow-jit`/dynamic-codesigning style entitlement or a debugger-granted state)
   - Is the process currently being debugged / has `CS_DEBUGGED` (query via `csops`/`sysctl` P_TRACED)? This covers **StikDebug / StikJIT-style external debugger attach** and AltServer-style attach.
   - Entitlement presence (`get-task-allow`, `dynamic-codesigning`) for **TrollStore** installs.
   - Jailbreak environments (rootless/rootful, e.g. Dopamine-class): process flags set by jailbreak daemon.
   - Real execution test: allocate a RWX/MAP_JIT page, write `mov x0,#42; ret`, flush icache (`sys_icache_invalidate`), call it, expect 42. Only a successful execution test sets `JitState::Available`.
2. Handles **W^X toggling** correctly: `pthread_jit_write_protect_np` per-thread write/execute switching, with a RAII writer guard; never leave a page writable while executing.
3. Research the **current** iOS 26/27 behaviour (new memory-protection/TXM changes, how external debugger JIT enablers work now) with web search and document findings in `docs/JIT_ENVIRONMENTS.md`. Do not rely on memory; cite what you found and mark anything unverified.
4. Exposes `JitState { Available(method), Unavailable(reason) }` to Swift and the session log (event `JIT_CAPABILITY`). Add an in-app "JIT status" row in Settings that shows the detected method and a clear help text per method (StikDebug/StikJIT, TrollStore, jailbreak, other debugger attach). No SideStore/Husk references anywhere in UI or docs.
5. Mode selection: Auto (JIT if Available, else interpreter), Force interpreter, Force JIT (refuses with a clear message if unavailable).

## Part B — Translator (guest ARM64 → host ARM64)
Hybrid design, interpreter remains the reference:
- **Basic-block / superblock translation** with a code cache (size-bounded, eviction policy, invalidation on guest memory writes to executable pages and on `munmap`/`mprotect`).
- **Block chaining** (direct branch patching) and an indirect-branch lookup cache. Return-address prediction is optional later.
- **Register model**: guest `x0–x30, sp, pc, NZCV, v0–v31, fpcr/fpsr` held in a context struct; hot registers pinned in host registers inside a block, flushed at exits. Document the mapping.
- **Memory model**: one contiguous guest address-space reservation so guest loads/stores become host loads/stores with a single base-register offset plus a cheap bounds/permission strategy. Faults must map back to the same `Arm64Error` fault records the interpreter produces (pc, insn word, region, registers).
- **Exit paths**: `svc #id` (Stride ABI thunks) and `svc #0` raw syscalls return to the runtime exactly as the interpreter does (reuse `invoke_abi`). Unsupported or rare instructions: end the block and execute that instruction in the interpreter, then resume translation (per-instruction fallback), logged once per encoding class.
- Atomics/exclusives (`ldxr/stxr/ldaxr/casal/ldadd...`), barriers, `dc zva`, `mrs` of `tpidr_el0`/`cntvct_el0`/`ctr_el0`, FP/NEON scalar and vector forms: translate natively where host semantics are identical; otherwise fall back.
- Correctness over speed: first target the integer + load/store + branch + common FP/NEON set that real game `.so` files execute (use `crate::preflight` encoding-class statistics on real libraries to prioritise).

## Part C — Verification (mandatory)
- **Differential tester**: run the same guest instruction streams through the interpreter and the JIT and compare full register/memory state. Include random-instruction fuzzing (reuse `InstructionProbe` to filter encodings), and curated tests for flags, shifts, bitfields, load/store pairs, exclusives, branches, FP edge cases (NaN, denormals, rounding modes).
- The Linux sandbox is not ARM64, so JIT execution tests must be `#[cfg(all(target_arch="aarch64", any(target_os="macos", target_os="ios")))]` and run on a **GitHub Actions `macos-14`/arm64 runner** (add a workflow job that runs them with MAP_JIT). Emitter/encoding tests that don't execute code must run everywhere.
- Add a benchmark (guest loop microbenchmarks: integer loop, memcpy, float kernel) that prints interpreter vs JIT time in the session log when run on device.
- Never mark JIT "working" from CI alone: the Developer Mode log must show `JIT_CAPABILITY Available(method)`, translated block count, cache hit rate, fallback-instruction classes, and the speedup number from the on-device benchmark.

## Deliverables
1. Code, tests, CI job, `docs/JIT_ENVIRONMENTS.md`, `docs/JIT_DESIGN.md`, `STRIDE_HANDOFF.md` update.
2. A short report: what is implemented, what is only designed, what was verified where (Rust tests, macOS-arm64 CI, device), what remains unverified.

## Explicitly NOT in Phase 1 (do not start)
Threads/scheduler, GLES/Vulkan→Metal graphics, audio, engine-specific (Unity/Unreal) work, Play-services stubs, multi-GB asset streaming. These come in later phases, one at a time.

## Notes for later phases (for planning only)
- **Multi-GB games**: lazily committed guest address-space, file-backed `mmap` of APK/OBB assets instead of loading into RAM, request the `increased-memory-limit` entitlement, jetsam-aware residency accounting (already started in the log).
- **Graphics**: GLES→Metal (ANGLE-class approach) and Vulkan→Metal (MoltenVK-class) are the biggest items for 3D games.
- **Threads**: real guest threads mapped to host threads, futex/epoll via `linux-compat`.
