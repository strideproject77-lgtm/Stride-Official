# Block JIT design (ARM64 guest → ARM64 host)

- `arm64_jit.rs` translates one guest basic block. Guest registers live in a state block; generated
  code uses only X0 and X9–X15.
- `jit_engine.rs` is called by the interpreter at block heads. A head is translated after 16 visits.
- Translated: integer data processing, branches, integer loads/stores (all addressing modes) and pairs.
- Not translated (side exit to the interpreter): SVC, SIMD/FP, atomics/exclusives, system registers,
  literal loads, ADC/SBC.
- Memory safety: a per-4 KiB permission table. Only pages wholly inside one mapping are accessed
  natively; page-crossing accesses and faults are re-executed by the interpreter.
- Code is compiled only from executable, non-writable pages and only with strict protections on.
  Mapping changes drop all translations. A full arena is flushed.
- Executable memory: MAP_JIT, else RW→RX `mprotect` (debugger / jailbreak, pre-iOS 26), else the
  iOS 26 debug-server region with a second writable view.

## Verification
Differential tests run the emitted code inside the interpreter (any host), including fuzzed
loads/stores. `translated_code_runs_on_the_real_cpu` runs only on arm64 Apple hosts.
**Nothing is verified on an iPhone yet.** Evidence = session log lines `JIT_CAPABILITY`,
`JIT_ENGINE status=enabled`, `JIT_BENCHMARK ... results_match=true`, and nonzero
`native_instructions` in the final `JIT_ENGINE` line.

## Not yet done
No block chaining (every block returns to the dispatcher), no SIMD/FP or atomics translation,
single global lock around execution. Java (DEX) code is not affected by this JIT at all.
