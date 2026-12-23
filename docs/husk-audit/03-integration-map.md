# Integration Map — Next Batches for the Autonomous Agent

This session delivered tested building blocks (`linux-compat`, `arm32` crates)
and specs, but could not push edits into large pre-existing files
(`bionic.rs` 219KB, `launcher.rs` 260KB, `ContentView.swift` 154KB,
`interpreter.rs` 548KB) — this session's GitHub push mechanism requires
whole-file content, which is not feasible for files that size. The autonomous
agent (git on the runner) has no such limit. Each item below is a ready
batch: exact file, exact change, and the validation gate.

Guardrails for every batch: register `linux-compat`/`arm32` behavior behind
the existing `bionic.rs` `register`/`register_abi` pattern; unresolved
symbols stay `unsupported_symbol` (never fake success); no Husk code, no
Husk dependency, no third execution mode, no per-package hacks; run
`cargo check` + full `cargo test --no-fail-fast` before every commit;
never force-push.

## 1. Wire `linux-compat` into `bionic.rs` (one batch)

File: `runtime-rust/crates/dex-runtime/src/bionic.rs`
1. Add `use stride_linux_compat as lc;` and a dependency line in
   `runtime-rust/crates/dex-runtime/Cargo.toml`:
   `stride-linux-compat = { path = "../linux-compat" }`.
2. Instantiate per-runtime state next to the existing `BionicState`
   (or extend it): one `lc::FutexTable`, one `lc::TimerFd` set, one
   `lc::EpollSet`, plus the platform facts + property table.
3. Register the symbols below. Argument marshalling follows the file's
   existing `register_abi` convention (guest u64 registers → native values;
   return value = `i64` errno-or-result per Linux convention 0/-errno):
   `futex`, `epoll_create`, `epoll_create1`, `epoll_ctl`, `epoll_wait`,
   `eventfd`, `eventfd_read`, `eventfd_write`, `timerfd_create`,
   `timerfd_settime`, `timerfd_gettime`, `socket`, `connect`, `bind`,
   `listen`, `accept`, `accept4`, `send`, `recv`, `sendto`, `recvfrom`,
   `shutdown`, `inet_pton`, `inet_ntop`, `htons`, `htonl`, `ntohs`, `ntohl`,
   `getaddrinfo`, `freeaddrinfo`, `gethostbyname`, `getsockname`,
   `getpeername`, `poll`, `select`, `uname`, `getpagesize`.
4. Turn the deliberately-refused network/process arms in `libc_posix.rs`
   (see its test `network_and_process_calls_fail_with_real_errnos`) into
   real behavior via the new registrations, and update that test to assert
   the new successes + the still-honest ENOSYS set.
5. Add the `linux-compat` unit tests' semantics to the workspace suite by
   re-exporting nothing — the crate's own tests run in `cargo test`.

Validation gate: full `cargo test --no-fail-fast` green; a new
`bionic`-level test that calls `futex`/`epoll_ctl` through `call_guest`.

## 2. Wire `arm32` into the native execution path (one batch)

Files: `runtime-rust/crates/dex-runtime/src/native_execution.rs`,
`loader.rs`, `bionic.rs`.
1. When `load_library` yields a module whose `ElfIdentity.architecture ==
   ElfArchitecture::Arm`, route execution to `stride_arm32`'s
   `step_a32/step_t32` loop (T bit from the ELF entry's low bit per the
   standard ARM ELF convention: e_entry & 1 → Thumb).
2. Imports: add a 32-bit intern table for host pointers (guest addresses
   are u32) in `bionic.rs::call_guest`'s existing path — map returned host
   function pointers into a stable u32 slot range; never dereference raw
   guest addresses.
3. `SVC` from arm32 maps to the same runtime-transition contract the arm64
   path already uses (`arm64_guest.rs:653-767` documents it): SVC with
   runtime handler runs; without handler → `UnsupportedInstruction`, no host
   syscall passthrough.
4. Constructors: run `DT_INIT`/`DT_INIT_ARRAY` for arm32 modules through the
   same dependency-first order the arm64 path uses
   (`loader.rs::dependency_initialization_order`).
5. Extend `compatibility_tests.rs` with at least: an arm32 ELF fixture
   built from the crate's test snippets (the crate's tests already encode
   these sequences), a Thumb function call round-trip, and an arm32 import
   resolved through the 32-bit intern table.

## 3. Complete the multi-touch chain (one batch)

1. `runtime-rust/crates/dex-ffi/src/lib.rs`: add
   `stride_runtime_dispatch_touch_multi(runtime, count, actions: *const i32,
   ids: *const i32, xs: *const f32, ys: *const f32) -> i32` building one
   `MotionEvent { pointers: Vec<PointerCoords>, action }` and enqueuing it
   through the existing `input_queue` (keep `stride_runtime_dispatch_touch`
   as the single-pointer convenience wrapper it already is).
2. `launcher.rs::pump_guest_events` (around lines 3730-3930): construct the
   guest MotionEvent object with the full pointers array; expose
   per-index coordinates so `getX(i)/getY(i)/getPointerId(i)` (already
   registered at `jni.rs:2474-2477`) answer real values; keep
   `dispatch_view_touch` single-pointer behavior for the first/active
   pointer until per-view hit-testing needs more.
3. `Sources/StrideApp/ContentView.swift`: collect all active `UITouch`es in
   the gesture handlers, translate to guest coordinates, and call the new
   FFI with derived actions (the encoding functions from `02-specs.md` §C;
   implement them as a small pure module first — they need no other
   runtime access).
4. Tests: FFI-level test in `dex-ffi` (two pointers → queue carries both
   ids); pump-level test in `launcher`/`compatibility_tests` asserting
   guest-visible `getPointerCount()==2` and
   `getAction()==5|1<<8` for the second finger.

## 4. DT_RELR + APS2 packed relocations (one batch, loader.rs + elf-inspector)

Implement per `02-specs.md` §A.4: `DT_RELR`/`DT_ANDROID_RELR` bitmap decode
and `DT_ANDROID_RELA` SLEB128 decode in `bionic.rs::apply_relocations`'s
input pipeline (parsing belongs in `elf-inspector` if that keeps
`dex-runtime` clean). Tests: synthetic ELF fixtures with RELR-only and
APS2-only relocation tables; assert resulting qwords equal hand-computed
relocations.

## 5. AAudio + keyboard + gamepad (later batches, after 1-3)

AAudio: builder/stream over `audio_out.rs`'s pull model (public NDK
`aaudio/AAudio.h` semantics: stream states, data callback, xrun counts).
Keyboard: `AKeyEvent_*` accessors + host FFI for hardware keyboards.
Gamepad: GameController → Android `KeyEvent`/`MotionEvent` axis mapping
(public `InputDevice` semantics; Xbox-style identification is a Husk
product choice — Stride should report its own honest device identity).

## 6. Reporting requirements for each batch

Use the directive's report format (A-E): implementation summary; aggregate
+added/-removed in green/red; tests executed/passed/failed; branch/commit/
push status; remaining work. Separate source-level evidence from
device-level evidence. No compatibility-status changes without physical
session logs.
