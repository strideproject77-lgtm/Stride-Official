# Next task: prove the JIT on device, then make it fast

Repo `strideproject77-lgtm/Stride-Official`, branch `main`. Read `docs/JIT_DESIGN.md`,
`STRIDE_HANDOFF.md` (latest update) and `docs/prompts/PHASE1_REAL_JIT_PROMPT.md` (rules apply:
no fake success, no per-app hacks, interpreter mode unchanged, commit + push each step).

In order:
1. Fix whatever CI / CodeMagic reports for Swift or the arm64 Apple Rust code (never compiled on a
   Mac when this was written). Gate: iOS compile and `cargo test` on the macOS runner green.
2. From the owner's device session log, check `JIT_CAPABILITY`, `JIT_ENGINE`, `JIT_BENCHMARK` and
   `native_instructions`. Fix crashes first. Confirm the iOS version and how JIT was enabled.
3. Count side exits by encoding class (add to the stats line), then translate the biggest classes:
   scalar FP and NEON loads/stores and arithmetic (needs V registers in the state block), atomics /
   exclusives with barriers, literal loads, ADC/SBC, MRS TPIDR_EL0.
4. Block chaining and an inline indirect-branch cache; keep budget safepoints.
5. Every new instruction group gets differential tests (oracle and real-CPU) and fuzzing.
Report measured speedups and where they were measured.
