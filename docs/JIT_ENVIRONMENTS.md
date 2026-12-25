# JIT environments on iOS — how executable memory can become available to Stride

Research notes and detection design for the Phase 1 `jit_capability` layer (Part A).
Researched December 2026 from current sources, linked inline; anything not directly
verified is marked **unverified**. This document is the reference for
`runtime-rust/crates/dex-runtime/src/arm64_jit.rs` (probe model, W^X code cache),
`Sources/StrideApp/Services/JitAvailabilityProbe.swift` (platform probe) and the
`JIT_CAPABILITY` session event.

## 1. Scope and stance

Stride is a third-party iOS app. It cannot grant itself the ability to write and
execute generated code: on iOS that ability is enforced by code signing and AMFI at
the kernel level. The only honest design is:

1. Never assume JIT is available.
2. Every launch, ask the OS for an executable page and actually run a stub on it.
3. When it works, attribute *how* it became possible (debugger attach, entitlement
   install, jailbreak) so the UI can tell the user what to do and the session log
   can prove it.
4. Otherwise fall back to the interpreter — silently in the UI, loudly in the log.

Only a successful real execution test may set `JitState::Available(method)`. No
probe result short of executing generated code ever does.

## 2. Why a stock iOS app cannot JIT

- iOS enforces code-signing validation of every executable page (AMFI / code
  signing enforcement). A page is either writable or executable, never both, except
  through the documented JIT mechanisms.
- The documented mechanism is an `mmap(MAP_JIT)` region plus the
  `com.apple.security.cs.allow-jit` entitlement: "You can create memory that's both
  writable and executable by passing the MAP_JIT flag to the mmap() system
  function" ([Apple entitlement docs][allow-jit]).
- That entitlement is not grantable to ordinary third-party iOS apps: it is a
  macOS entitlement (hardened runtime) and, on iOS, an entitlement reserved for
  platform-privileged software. BrowserEngineKit exposes a writable/executable
  toggle for eligible browser engines in the EU ([BrowserEngineKit docs][bek]);
  Stride does not qualify. **Stride never requests, spoofs or self-signs
  entitlements.**
- `pthread_jit_write_protect_np` toggles W^X per thread on Apple silicon but is not
  declared in the iOS SDK headers, so the runtime looks it up with `dlsym` and only
  uses it when the system really exports it (this is what the existing Swift probe
  does).
- `pthread_jit_write_with_callback_np` performs the write inside an allowlisted
  callback ([Apple silicon JIT porting guide][porting-jit]). Documented for Macs;
  availability on iOS: **unverified**. Treated as an optional fast path only.

Consequence: on a stock install (App Store profile or an ordinary sideload with no
JIT enabler), `mmap` refuses the executable mapping and the probe fails closed.
That is the expected, normal case and must never be reported as an error in the UI.

## 3. Environment catalog

| # | Environment | iOS range (source) | How JIT becomes possible | Detectable by Stride |
|---|-------------|--------------------|--------------------------|----------------------|
| 1 | Stock iOS, no enabler | all | not possible | execution test fails; report `Unavailable(no_executable_memory)` |
| 2 | External debugger attach (StikDebug/StikJIT-style) | 17.4+ per [StikDebug][stikdebug]; 17.0–17.3 needs older tools; iOS 26.0–26.5 broken, 26.6/27 partially fixed (see 3.2) | debugger attach sets `CS_DEBUGGED` on the task; kernel then permits unsigned executable pages | `CS_DEBUGGED`/`P_TRACED` flags + execution test |
| 3 | TrollStore install (CoreTrust) | 14.0–16.6.1, 16.7 RC (20H18), 17.0 ([TrollStore wiki][trollstore-wiki], [repo][trollstore]) | install-time entitlement injection (app can be installed with entitlements a normal sideload cannot have) | entitlement introspection + execution test |
| 4 | Jailbreak, rootless (Dopamine-class) | iOS 15.0–17.3.1 (arm64e), 15.0–18.7.1 (arm64), 26.0–26.0.1 (A12/A13) ([Dopamine][dopamine]) | jailbreak relaxes AMFI / spoofed entitlements / enabler tweaks | jailbreak markers + execution test |
| 5 | macOS host (development and CI only) | any Apple silicon Mac | `com.apple.security.cs.allow-jit` is obtainable; `MAP_JIT` works | execution test succeeds; used by the `macos-14` arm64 CI job |

### 3.1 Stock iOS, no enabler

The default case. Every probe stage is logged, the runtime reports
`JitState::Unavailable(...)` with the failing stage and errno, and the interpreter
continues as the only backend. The Settings row explains that JIT needs an external
enabler (see 7).

### 3.2 External debugger attach (the `CS_DEBUGGED` route)

This is the mainstream JIT enabler for non-jailbroken devices on iOS 17.4+.

Mechanism, as implemented by [StikJIT][stikjit] (XCFramework) and the
[StikDebug][stikdebug] app built on it:

1. A companion tool talks to the device's RSD tunnel and mounts the Developer Disk
   Image (DDI). StikJIT "handles device preparation, tunnel creation, Developer
   Disk Image (DDI) downloading and mounting, debugger attachment, and JIT script
   execution". Since iOS 26.4 the DDI is a five-file cryptex instead of the older
   three-file personalized image ([StikJIT integration notes][stikjit-integration]).
2. `debugserver` from the DDI attaches to the target process. The target app must
   be installed with a development signature carrying `get-task-allow` (the
   standard requirement for debugger attach).
3. Once a debugger is attached, the kernel marks the task `CS_DEBUGGED`; code
   signing enforcement no longer rejects unsigned (JIT-written) executable pages
   for that task. Stride's own `mmap(MAP_JIT)`/RWX allocation then succeeds.
4. Self-attach (`ptrace(PT_TRACE_ME)`) stopped being usable in iOS 14, which is
   why every current enabler is an *external* attach flow requiring a pairing
   record and a per-boot DDI mount.

State of iOS 26/27 (as of December 2026): iOS 26.0 broke this debugger-attach JIT
path for the emulator community (seen across the UTM tracker and StikDebug issues,
e.g. [UTM iOS 26 reports][utm-ios26]). Reports indicate iOS 26.6 and 27 restore a
JIT path only for apps updated to the new flow, and the StikDebug project shipped a
corresponding fix with per-app support limits; the app list and exact OS cut-ins
keep moving, so **treat iOS 26.x debugger JIT as in flux and re-probe every
launch** — never cache a positive result.

Stride's role here is passive: Stride only needs `get-task-allow` in its sideload
profile and must make the JIT capability probe visible (Settings row + session
log) so a user following a StikDebug guide can confirm attach worked. Stride never
bundles, automates or wraps the attach flow.

### 3.3 TrollStore (CoreTrust route)

[TrollStore][trollstore] installs apps by exploiting the CoreTrust signature
verification bug, supported on iOS 14.0–16.6.1, 16.7 RC (20H18) and 17.0
([wiki][trollstore-wiki]); there is no CoreTrust install path above 17.0. Because
CoreTrust accepts the injected signature, an installed app can carry entitlements
that an ordinary sideload cannot (for example `get-task-allow`, or
codesigning-related entitlements). Two consequences for Stride:

- If the installed IPA carries an entitlement that unlocks `MAP_JIT` directly, the
  execution test succeeds and the method is attributed to the entitlement. Which
  exact entitlement(s) unlock `MAP_JIT` on each iOS version via TrollStore is
  **unverified**; the runtime probes instead of assuming.
- If it only carries `get-task-allow`, the debugger-attach route (3.2) can attach
  to it like any dev-signed app.

### 3.4 Jailbreak (rootless, Dopamine-class)

[Dopamine][dopamine] is a rootless semi-untethered jailbreak for iOS 15.0–17.3.1
(arm64e), iOS 15.0–18.7.1 (arm64) and 26.0–26.0.1 (A12/A13). On a jailbroken
device, AMFI is relaxed or entitlements are spoofed by jailbreak components, so
JIT-written executable pages work (often after running an enabler tweak). Stride
detects jailbreak markers only to *attribute the method* and adjust help text; the
execution test remains the gate. Marker files checked are listed in 5.5.

### 3.5 macOS host (development and CI)

On macOS the `com.apple.security.cs.allow-jit` entitlement is obtainable
(Developer ID or ad-hoc hardened runtime), `MAP_JIT` works, and
`pthread_jit_write_protect_np` is public. This is what lets the GitHub Actions
`macos-14` (arm64) runner execute real JIT tests in Part C. macOS 26 additionally
offers `pthread_jit_write_with_callback_np` with an allowlist of permitted writer
callbacks ([porting guide][porting-jit]); Stride uses the simpler explicit-toggle
discipline so one code path serves iOS and macOS.

### 3.6 iOS 26 TXM/SPTM: the app-side breakpoint protocol (Phase 1B Milestone 1)

Where TXM/SPTM hardware is present (it is absent on older Apple silicon, e.g.
M1 iPads), iOS 26 changed what a debugger attach buys: `CS_DEBUGGED` alone no
longer makes plain `mmap(MAP_JIT)` pages executable. Every executable region
must be *prepared through the attached debug server* before it can run
([StikJIT integration guide][stikjit-integration], December 2026 — primary
source for this section):

1. The app confirms `CS_DEBUGGED` first: a `brk` with no debug server attached
   traps and kills the process — the crash sentinel (5.6) exists for exactly
   that case.
2. Selector 1 (`mov x16,#1; brk #0xf00d; ret`), with `x0/x1` =
   region/length, asks the server to mark a region executable; `x0 = null`
   asks the server to allocate the RX region and return it. The engine keeps
   responsibility for writable aliases and W^X.
3. Selector 0 (`mov x16,#0; brk #0xf00d; ret`) detaches the protocol after
   all initial regions are prepared — regions introduced later cannot be
   prepared by the detached script, so everything is preallocated first.

Stride implements the two trampolines as naked `global_asm!` sequences in
`runtime-rust/crates/dex-runtime/src/jit_capability.rs`
(`apple_arm64::txm_protocol`, Apple-silicon-gated) with C ABI forwarders in
`runtime-rust/crates/dex-runtime/src/jit_txm_ffi.rs` (declared in
`stride_dex_ffi.h`, exported through the staticlib dependency objects). The
Swift probe uses them only when the plain `mmap(MAP_JIT)` path is refused
while `CS_DEBUGGED` is set, or on a manual retry after a crash. Every other
host fails closed (null region), and no test ever executes a trampoline —
without a debug server the `brk` traps. Whether a server-allocated region can
be written through the ordinary W^X window on TXM hardware is **unverified**
(no device session yet); the probe attempts it honestly under the crash
sentinel and reports the outcome either way.

## 4. `CS_DEBUGGED` mechanics (method attribution)

- `csops(getpid(), CS_OPS_STATUS, &flags, sizeof(flags))` returns the task's code
  signing flags. When a debugger (debugserver) is attached, the kernel sets
  `CS_DEBUGGED` on the task; unsigned executable pages are then permitted for it.
- `sysctl(KERN_PROC_PID)` exposes `P_TRACED` in `p_flag` — a second, independent
  "is being traced" signal.
- Both flags are *attribution* signals only: they say "a debugger is attached, so
  executable memory plausibly works". Neither ever replaces the execution test,
  and their absence never overrides a successful execution test.

## 5. Stride's detection ladder (ordered, every step logged)

Implemented in the `jit_capability` probe. Order matters: cheap signals first for
attribution, the execution test last as the only gate. Each step appends a line to
the session log with its result and reason.

1. **Platform preconditions.** `target_arch == "aarch64"` and not a simulator;
   otherwise `Unavailable(not_arm64_host)` immediately (no executable-memory call
   is attempted).
2. **Executable mapping.** `mmap(nil, page, PROT_READ|PROT_WRITE|PROT_EXEC,
   MAP_PRIVATE|MAP_ANON|MAP_JIT, -1, 0)`. Failure (errno recorded, typically
   `EPERM`) means no enabler is active; continue to attribution probes for help
   text, but the outcome is already `Unavailable`.
3. **W^X toggle.** `dlsym` lookup of `pthread_jit_write_protect_np`; if exported,
   toggle to writable and back to verify the discipline works end-to-end. Missing
   symbol is tolerated (older OS); the mapping from step 2 still permits the
   two-instruction write.
4. **Stub write + seal + flush.** Write `mov x0, #42; ret`
   (`0xD2800540`, `0xD65F03C0`), restore execute-only protection, then
   `sys_icache_invalidate` over the stub.
5. **Execute.** Call the stub. Result 42 => `JitState::Available(method)`.
   Anything else (wrong value, crash caught by the guard page, SIGKILL of the
   process before logging) => `Unavailable(execution_test_failed)`.

Attribution probes (run alongside, all logged, never gating by themselves):

- 5.1 `csops` `CS_DEBUGGED` => method `debugger_attached`.
- 5.2 `sysctl` `P_TRACED` => method `debugger_attached`.
- 5.3 Entitlement introspection (`SecTaskCopyValueForEntitlement`):
  `get-task-allow` => dev-signed install (attachable); `dynamic-codesigning` /
  `com.apple.security.cs.allow-jit` => method `entitlement_install` (TrollStore or
  equivalent).
- 5.4 Jailbreak markers: `/var/jb` (rootless Dopamine-class prefix),
  `/bootstrapped` (procursus marker), `/Applications/Cydia.app`,
  `/var/lib/dpkg/`, `/private/var/db/stash` (rootful legacy). Marker found =>
  method `jailbreak`. Marker checks are read-only `stat`s; they never execute
  jailbreak binaries and never modify the system.
- 5.5 Method precedence when several signals fire: `debugger_attached` >
  `entitlement_install` > `jailbreak` > `map_jit` (unknown reason it worked).

Reason codes (session event + Settings): `not_arm64_host`,
`no_executable_memory(errno)`, `wx_toggle_failed`, `icache_flush_failed`,
`execution_test_failed`, `execution_test_wrong_result`, `disabled_by_mode`.

5.6 Crash sentinel, once-per-launch probing and the TXM/SPTM stage
(Phase 1B Milestone 1):

- The Swift probe brackets every dangerous operation with a persistent
  `jit-probe-in-progress.sentinel` file in the app container. A SIGKILL during
  the execution test cannot be caught; the file still being present on the
  next launch is the only witness. Automatic probes then report
  `Unavailable(execution_test_failed)` and do not retry on their own; the
  Settings row's tap is the documented manual retry.
- Probing happens at most once per process launch per session, always off the
  main thread; a SwiftUI redraw never probes.
- When the `mmap(MAP_JIT)` mapping is refused while `CS_DEBUGGED` is set (or on
  a manual retry after a crash), the probe asks the attached debug server to
  prepare or allocate the executable region through the iOS 26 TXM/SPTM
  breakpoint protocol (3.6) before executing the stub.

## 6. W^X discipline (non-negotiable invariants)

1. A code page is never writable and executable at the same time.
2. All writes go through a single RAII writer guard per thread that:
   looks up `pthread_jit_write_protect_np` once, flips to writable on
   construction, flips back on drop (even on panic path), and records every
   toggle in debug builds.
3. After each write batch and before any execution: `sys_icache_invalidate`
   over the exact byte range written.
4. Code cache eviction, block patching (chaining) and invalidation take the same
   guard; there is no second write path.
5. On non-Apple-silicon hosts no W^X call is made at all; the whole layer is
   inert and the interpreter runs.

## 7. Session logging, Settings UI and mode selection

- Session log event `JIT_CAPABILITY` with the full ladder result:
  `status`, `method` or `reason`, per-stage outcomes, errno values, page size,
  and (when available) translated-block count / cache stats once the translator
  runs. One event per app launch; no spam.
- Settings gains a "JIT" row under Developer/diagnostics showing:
  - `Available (debugger attach)` — "JIT is active via an attached debugger
    (e.g. StikDebug). Keep the debugger attached while playing."
  - `Available (entitlement install)` — "This install of Stride carries an
    entitlement that permits JIT."
  - `Available (jailbreak)` — "JIT is active because this device is jailbroken."
  - `Available (MAP_JIT)` — "Executable memory works on this device; method
    unidentified."
  - `Unavailable` — "Stock iOS does not allow JIT. Stride is running the
    interpreter. To enable JIT: attach a debugger with a StikDebug-style tool
    (iOS 17.4+, app must be sideloaded with get-task-allow), install via
    TrollStore (iOS 14–17.0), or use a jailbreak."
- Mode selection (stored, default Auto):
  - **Auto**: JIT if `Available`, else interpreter. Fallback logged.
  - **Force interpreter**: JIT never probed beyond a disabled-by-mode log line.
  - **Force JIT**: refuses with a clear message if the probe is not
    `Available`; never silently falls back.

## 8. Honest-reporting rules

1. `Available` requires the real execution test result in this very process
   lifetime. Never cached across launches, never inferred from OS version,
   jailbreak markers or entitlements alone.
2. CI green (including the macOS-arm64 JIT test job) is not device proof. A
   device claim needs a session log showing `JIT_CAPABILITY
   Available(method)` plus translator stats from a real run.
3. Anything in this document marked **unverified** must not become a code path
   assumption; it only shapes help text.

## 9. Verification status

| Claim | Status |
|-------|--------|
| `MAP_JIT` + `com.apple.security.cs.allow-jit` is the documented Apple JIT mechanism | verified ([Apple docs][allow-jit]) |
| Entitlement not grantable to ordinary third-party iOS apps | verified (platform policy; BrowserEngineKit is the only iOS exception and does not apply) |
| `pthread_jit_write_protect_np` absent from iOS SDK headers (dlsym needed) | verified in-repo (Swift probe) |
| `pthread_jit_write_with_callback_np` allowlist behaviour | verified on Macs ([Apple guide][porting-jit]); iOS availability **unverified** |
| StikDebug/StikJIT DDI + debugserver attach flow, iOS 17.4+ | verified ([StikDebug][stikdebug], [StikJIT][stikjit], [integration notes][stikjit-integration]) |
| DDI format change at iOS 26.4 (three-file personalized -> five-file cryptex) | verified ([StikJIT notes][stikjit-integration]) |
| iOS 26.0 broke debugger-attach JIT; 26.6/27 partial fix, limited apps | reported across UTM/StikDebug trackers ([example][utm-ios26]); exact per-app status **in flux, re-probed every launch** |
| `CS_DEBUGGED` set on debug attach permits unsigned executable pages | verified by design of the attach flow (StikJIT exists because of it); kernel flag values **unverified against headers** |
| `PT_TRACE_ME` self-attach unusable since iOS 14 | verified (all current enablers are external-attach; StikJIT architecture) |
| TrollStore ranges (14.0–16.6.1, 16.7 RC, 17.0) | verified ([wiki][trollstore-wiki]) |
| Dopamine ranges (15.0–17.3.1 arm64e; 15.0–18.7.1 arm64; 26.0–26.0.1 A12/A13) | verified ([repo][dopamine]) |
| iOS 26 TXM/SPTM requires the prepare-region breakpoint protocol (StikJIT INTEGRATION.md) | verified (primary guide, Dec 2026); on-device behaviour **unverified** |
| Server-allocated TXM regions writable through the ordinary W^X window | **unverified** — the probe attempts it honestly under the crash sentinel |
| Jailbreak marker paths current | best-effort; **re-check per release** |

## 10. References

[allow-jit]: https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.security.cs.allow-jit "Allow execution of JIT-compiled code entitlement"
[bek]: https://developer.apple.com/documentation/browserenginekit/protecting-code-compiled-just-in-time "BrowserEngineKit: Protecting code compiled just in time"
[porting-jit]: https://developer.apple.com/documentation/apple-silicon/porting-just-in-time-compilers-to-apple-silicon "Porting just-in-time compilers to Apple silicon"
[stikdebug]: https://github.com/StikDebug/StikDebug "StikDebug — on-device debugger/JIT enabler for iOS 17.4+"
[stikjit]: https://github.com/StikDebug/StikJIT "StikJIT — XCFramework that enables JIT for another process over the RSD tunnel"
[stikjit-integration]: https://github.com/StikDebug/StikJIT/blob/main/INTEGRATION.md "StikJIT integration notes (DDI formats)"
[utm-ios26]: https://github.com/utmapp/UTM/issues "UTM issue tracker (iOS 26 JIT reports)"
[trollstore]: https://github.com/opa334/TrollStore "TrollStore — jailed iOS app that can install IPAs (CoreTrust)"
[trollstore-wiki]: https://theapplewiki.com/wiki/TrollStore "TrollStore supported versions"
[dopamine]: https://github.com/opa334/dopamine "Dopamine — rootless semi-untethered jailbreak"
