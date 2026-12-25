# Stride — Phase 1B prompt: finish the JIT layer and make native code actually run translated

Copy everything below the line into the AI agent session.

---

## Role, repo, rules
You work on **Stride** (GitHub `strideproject77-lgtm/Stride-Official`, branch `main` only): iOS Swift app + Rust Android-compatibility runtime in `runtime-rust/crates/`.
Read first: `docs/prompts/PHASE1_REAL_JIT_PROMPT.md` (all its rules still apply), `docs/JIT_ENVIRONMENTS.md`, `STRIDE_HANDOFF.md`, `crates/dex-runtime/src/{jit_capability.rs, arm64_jit.rs, arm64_guest.rs, mode.rs, native_execution.rs, preflight.rs}`.

Rules: commit + push after each milestone; no mocks, placeholders or fake success; no per-app hacks; interpreter-only mode must keep working exactly as today; never claim anything works on device without a device session log.

This is a large task. Do the milestones **in order**. Do not start a milestone until the previous one passes its gate. If you run out of budget, stop at a gate with `main` buildable and say exactly where you stopped.

## Verified state at the start (checked at commit 117807b)
- `jit_capability.rs` exists, is registered, has FFI; Rust tests pass on Linux.
- `JitStatusSettingsRow` is defined but **not placed in any screen**.
- `ContentView.beginLaunch` probes only when `mode == .jit`; **Auto never probes**.
- The canonical `[EVENT] JIT_CAPABILITY` line is **not appended to the session log**; `reportDisabledByMode` is never called.
- The execution test calls the generated stub **with no crash protection**, although `JIT_ENVIRONMENTS.md` mentions a guard page.
- `arm64_jit.rs` (block JIT, W^X cache, tiering, differential oracle) exists but **nothing outside it uses it**; `BLOCK_JIT_IMPLEMENTED = false`.
- No `docs/JIT_DESIGN.md`, no handoff entry, no CI job dedicated to JIT.
- The new JIT Swift code has **never been compiled**: the GitHub runs for 2611a32, 15f3067 and 117807b were cancelled because no macOS runner was acquired (not a code error). The last successful iOS compile predates it.

## Milestone 0 — Make it compile
Re-run CI (or use CodeMagic) and fix every Swift and Rust error. Check actor isolation in `JitStatusSettingsRow` (static helper called from `Task.detached`).
Gate: iOS compile job green, with the run URL in your report.

## Milestone 1 — Finish Part A
1. Put `JitStatusSettingsRow` in the Settings "Runtime" group.
2. Probe for both `.auto` and `.jit`; append the canonical event line to the session log in every mode (`disabled_by_mode` for interpreter-only).
3. **Crash-safe probe.** A SIGKILL cannot be caught, so write a persistent "probe in progress" sentinel before executing the stub and clear it after. If it is still set on next launch, report `Unavailable(execution_test_failed)` and do not retry automatically (manual retry in Settings).
4. Research how debugger-enabled JIT must allocate and prepare executable memory on current iOS 26/27 hardware with TXM (the enabler may require an app-side protocol, not only `CS_DEBUGGED`). Verify with primary sources, update the doc, mark anything unverified, and implement the required allocation path.
5. Probe once per process launch per session, not on every SwiftUI redraw; never on the main thread.
Gate: unit tests for the pure logic (including sentinel behaviour), iOS compile green.

## Milestone 2 — Connect the translator to real execution
1. Introduce one `ExecutionEngine` boundary used by the shared native process and isolated images: run(cpu, memory, budget) → the same exit reasons and fault records as the interpreter.
2. Audit `arm64_jit.rs`: list what it really translates and what deopts. Extend it rather than writing a second JIT.
3. Executable memory comes only from the allocator proven in Milestone 1. No RWX page left writable while executing; icache flush after every emit.
4. Hot-path tiering: interpret first, compile after N executions.
5. Exits: `svc #id` ABI calls and `svc #0` syscalls return to the runtime exactly as today. Untranslated instruction → interpreter for that instruction, then resume.
6. Invalidate translated blocks on guest writes to translated pages, `mprotect` and `munmap`.
7. Instruction budget/safepoints preserved so watchdogs and UI stay responsive.
Gate: entire existing test suite passes with JIT off; engine selection tests prove the interpreter is used whenever the capability is not `Available`.

## Milestone 3 — Coverage
Prioritise by real data: use `preflight.rs` encoding-class statistics from real native libraries and device logs. Order: integer data processing; all load/store addressing modes and pairs; branches; flags/conditionals; exclusives and atomics with correct barriers; scalar FP; common NEON. Native loads/stores must keep bounds and permission checks equivalent to the interpreter.
Gate: each added group has differential tests.

## Milestone 4 — Proof on ARM64
1. Differential tester: identical streams through interpreter and JIT, compare all registers, NZCV, SP, PC, vector state, memory and fault record. Random fuzzing with a printed seed, plus curated edge cases (NaN, denormals, rounding, shifts, XZR/SP, exclusives, self-modifying code, cache eviction).
2. A GitHub Actions job on an arm64 macOS runner that really executes translated code. A cancelled or skipped job is **not** a pass.
3. Benchmarks: integer loop, memory copy, float kernel. Print interpreter time, JIT time, ratio.
Gate: job green. Only now set `BLOCK_JIT_IMPLEMENTED = true` (runtime use stays gated by the capability probe).

## Milestone 5 — Device observability
Session log events: capability and method; engine chosen; blocks compiled; cache size/evictions; percentage of instructions run translated vs interpreted; top untranslated encoding classes; on-demand benchmark result; last translated block address on a crash (persisted, so the next launch can report it). Add a "Disable JIT" safety switch that takes effect after a crash.

## Deliverables and report
`docs/JIT_DESIGN.md`, updated `JIT_ENVIRONMENTS.md`, `STRIDE_HANDOFF.md` entry. Final report: milestones finished; CI run URLs; measured speed ratios with where they were measured; what is only compiled, what is tested on macOS, what is verified on an iPhone (nothing, unless there is a log). Exact steps for the owner to test on device.

## Not in this task
Guest threads, GLES/Vulkan graphics, audio, engine-specific work, Play services, asset streaming.
