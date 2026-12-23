# Independent Functional Specifications

Normative sources (public standards only — no Husk-derived expression):
Linux man-pages `futex(2)`, `epoll(7)`, `epoll_create(2)`, `eventfd(2)`,
`timerfd_create(2)`, `poll(2)`, `select(2)`, `socket(2)`, `bind(2)`,
`connect(2)`, `getaddrinfo(3)`; Android NDK public headers (`android/log.h`,
`asset_manager.h`, `looper.h`); ARM Architecture Reference Manual DDI 0487
(A-profile) for A32/T32 semantics; ELF generic ABI for RELR/APS2.

## A. Crate `linux-compat` (`runtime-rust/crates/linux-compat`)

### A.1 Purpose
Provide the Linux/POSIX kernel-object semantics that Android native libraries
expect (futex, eventfd, timerfd, epoll, poll/select, sockets, /proc facts,
system properties) as pure-Rust, dependency-free building blocks, so
`bionic.rs` can register them as guest-callable symbols and the interpreter's
svc path can dispatch to them. No new external crates; no unsafe code except
bounded, documented interior slices.

### A.2 Responsibilities
1. futex — full userspace wait/wake with bitsets, WAKE_OP atomics, requeue.
2. eventfd — semaphore + non-semaphore read semantics, EFD_SEMAPHORE.
3. timerfd — absolute/relative arms, intervals, 8-byte expiry counters.
4. epoll — level-triggered default, EPOLLET + EPOLLONESHOT, wait timeouts.
5. poll/select — Linux `struct` layouts and timeout semantics.
6. net — sockaddr conversion, TCP/UDP over `std::net`, getaddrinfo/gethostbyname
   shapes (AF_INET/AF_INET6; AF_UNIX reported as unsupported until a policy is
   decided — never fake success).
7. procfs — generators for `/proc/cpuinfo`, `/proc/meminfo`, `/proc/self/maps`,
   `/proc/self/status`, and `uname`/auxv fact structs from a supplied
   platform description (no reading of the host's non-existent /proc on iOS).
8. sysprops — immutable property table with `__system_property_get`-style
   lookup, answering a coherent Pixel-8-class Android 14 profile consistent
   with what Stride's launcher already tells the guest.

### A.3 Interface contracts (public API)
```rust
// futex.rs
pub const FUTEX_WAIT:u32; pub const FUTEX_WAKE:u32; pub const FUTEX_WAIT_BITSET:u32;
pub const FUTEX_WAKE_BITSET:u32; pub const FUTEX_WAKE_OP:u32; pub const FUTEX_REQUEUE:u32;
pub const FUTEX_CMP_REQUEUE:u32; pub const FUTEX_PRIVATE_FLAG:u32;
pub struct FutexTable { /* interior buckets keyed by guest u32 address */ }
impl FutexTable {
    pub fn new() -> Self;
    pub fn op(&mut self, addr: u32, op: u32, val: u32, timeout: Option<Duration>,
              val2: u32, val3: u32) -> Result<i64, FutexError>;
}
pub enum FutexError { Eagain, EagainWouldBlock /*… per futex(2) */ }

// eventfd.rs
pub struct EventFd { pub fn new(init: u32, semaphore: bool, nonblock: bool) -> Result<Self, String>;
    pub fn read(&mut self) -> u64; pub fn write(&mut self, add: u64) -> Result<(), String>; }

// timerfd.rs
pub struct TimerFd { pub fn new() -> Self;
    pub fn arm(&mut self, when: Arm); pub fn expiry_count(&mut self) -> u64; }
pub enum Arm { AbsoluteNs(u64), RelativeMs(u64), IntervalMs { first: u64, period: u64 } }

// epoll.rs
pub struct EpollSet { pub fn new() -> Self;
    pub fn ctl(&mut self, op: EpollOp, fd: i32, event: EpollEvent) -> Result<(), String>;
    pub fn wait(&mut self, max: usize, timeout_ms: i32, ready: &mut Vec<EpollEvent>) -> usize; }

// net.rs
pub fn sockaddr_bytes(family: i32, host: &str, port: u16) -> Vec<u8>;   // guest layout
pub fn parse_getaddrinfo_result(host: &str, port: u16) -> Result<Vec<(i32, Vec<u8>)>, String>;

// procfs.rs
pub struct PlatformFacts { pub hardware: String, pub features: String, pub cores: usize,
    pub total_mem_kb: u64, pub maps: Vec<(u64, u64, String)> }
pub fn cpuinfo(f: &PlatformFacts) -> String; pub fn meminfo(f: &PlatformFacts) -> String;
pub fn self_status(f: &PlatformFacts) -> String;

// sysprops.rs
pub fn default_property_table() -> Vec<(&'static str, &'static str)>;
pub fn get(table: &[(&str, &str)], key: &str) -> Option<&str>;
```

### A.4 Also specified here for the next batch (not implemented this session)
- ELF `DT_RELR` (tag 36) and `DT_ANDROID_RELR` (0x6fffe000): decode the
  relocation-bitmap format defined in the ELF gABI (`SHT_RELR` proposal): a
  base word followed by bitmap words; each set bit marks a RELATIVE
  relocation at `base + (i+1)*wordsize`. `DT_ANDROID_RELA` (0x6fffe001)
  packed relocations: SLEB128 `r_offset` delta, SLEB128 info, SLEB128
  (optional addend with bit-0 flag).
- `uname`/`auxv` wiring constants (AT_PAGESZ 16384, AT_HWCAP from the
  platform facts).

### A.5 Input/output behavior
- futex: WAIT returns EAGAIN when `*addr != expected` (checked atomically under
  the bucket lock); WAKE returns the number of waiters woken; WAKE_OP performs
  the encoded `cmpxchg`-family operation (op 0-4 per futex(2) `FUTEX_OP_*`)
  on `val2`'s target address with old-value comparison, then wakes op-wake or
  op-wake-bitset side; REQUEUE moves up to `val2` waiters to the second
  address; all timeouts return ETIMEDOUT.
- eventfd: non-semaphore read returns and resets the counter; semaphore read
  returns 1 and decrements; write adds, saturating at u64::MAX-1 (EAGAIN on
  nonblocking overflow).
- timerfd: read returns the number of expiries since last read (8 bytes);
  re-arm drops pending expiries exactly as Linux documents.
- epoll: registered fd + interested events; level-triggered re-reports
  readiness while the condition holds; EPOLLET reports once per edge;
  EPOLLONESHOT disables after one report until re-armed.
- sockets: only AF_INET/AF_INET6 via `std::net`; `setsockopt` surface is the
  documented std subset; anything beyond returns the real errno string, never
  a fake success.

### A.6 Data structures
Bucketed waiter lists keyed by guest address (u32); per-waiter waker
(`std::sync::Condvar`-free design using `std::thread::park`/`unpark` is
acceptable; `Mutex<Waiter>` list). Epoll interest tables as `HashMap<i32,
EpollEvent>`. No global statics — one instance per runtime, created by the
integration layer.

### A.7 Error conditions
Every failure maps to Linux errno numbers (`EAGAIN 11`, `EINVAL 22`,
`ETIMEDOUT 110`, `ENOSYS 38`, `EAFNOSUPPORT 97`). Unimplemented operations
fail with ENOSYS + a one-line diagnostic — visible gaps, never fake success.

### A.8 Dependencies
`std` only. No external crates. Consumed by `dex-runtime` (future wiring) and
unit-tested standalone.

### A.9 Integration requirements (see 03-integration-map.md §1)
`bionic.rs` registers: `futex`, `epoll_create`, `epoll_create_create1` correction below,
`epoll_wait`, `eventfd`, `eventfd_read`, `eventfd_write`, `timerfd_create`,
`timerfd_settime`, `timerfd_gettime`, `socket`, `connect`, `bind`, `listen`,
`accept`, `send`, `recv`, `sendto`, `recvfrom`, `shutdown`, `inet_pton`,
`inet_ntop`, `htons`, `htonl`, `ntohs`, `ntohl`, `getaddrinfo`, `freeaddrinfo`,
`gethostbyname`, `uname`, `poll`, `select`. Each entry maps to one
`linux-compat` call with guest-ABI argument marshalling in `bionic.rs`'s
existing `register`/`invoke_abi` pattern.

### A.10 Performance requirements
Futex wake must not hold the bucket lock while waking (copy waiter list).
Epoll wait with 0 timeout must not allocate. No per-operation heap growth in
steady state.

### A.11 Testing strategy
Unit tests in-crate, derived from man-page semantics: waiter wake counts,
WAKE_OP op-table coverage (all 5 ops × both wake sides), requeue accounting,
eventfd semaphore/non-semaphore reads, timerfd interval accumulation, epoll
level vs edge vs oneshot, poll timeout rounding, sockaddr byte layouts vs
Linux `struct sockaddr_in` (little-endian, sin_family offset 0, sin_port
offset 2), getaddrinfo for literals and "localhost", procfs text snapshots,
property lookup precedence.

## B. Crate `arm32` (`runtime-rust/crates/arm32`)

### B.1 Purpose
Execute 32-bit ARM (armeabi-v7a) guest code — ARM (A32) and Thumb (T32)
instruction sets — inside Stride's existing runtime model, so apps shipping
only 32-bit native libraries become runnable. It is an interpreter: the CPU
state is a plain struct, per DDI 0487 semantics.

### B.2 Responsibilities
1. A32 decode+execute: conditional execution on all data-processing; barrel
   shifts; all load/store addressing modes (immediate offset/pre/post-index,
   register, scaled register); LDM/STM (all suffixes); MUL/MLA/UMULL family;
   MOVW/MOVT; SVC as runtime-transition (same contract as arm64's SVC).
2. T32 decode+execute: Thumb-1 complete; Thumb-2 subset: 32-bit
   data-processing with T2 modified immediates, BL/BLX, LDR.W literal,
   LDRD/STRD, DMB/DSB/ISB, PUSH/POP.W, IT blocks.
3. CPSR/NZCV maintenance including the Q flag on saturating ops; exclusive
   load/store as single-step (no MP in-process contender model yet —
   documented).
4. Guest memory access through a `GuestMemory`-shaped trait (borrowed
   semantics matching `dex-runtime`'s memory model at integration time).

### B.3 Interface contracts
```rust
pub struct Arm32Cpu { pub r: [u32; 16], pub cpsr: u32, pub d: [u64; 32] }
pub trait Arm32Bus { fn read8(&self, a: u32) -> u8; fn write8(&mut self, a: u32, v: u8);
    fn read32(&self, a: u32) -> u32; fn write32(&mut self, a: u32, v: u32); }
pub enum StepOutcome { Advanced, SVC(u16), Undefined(encoding), Blocked }
pub fn step_a32(cpu: &mut Arm32Cpu, bus: &mut dyn Arm32Bus) -> StepOutcome;
pub fn step_t32(cpu: &mut Arm32Cpu, bus: &mut dyn Arm32Bus) -> StepOutcome;
```

### B.4 Behavior
Correct conditional-execution semantics (`it`-cond table for A32 per DDI
0487); writeback only when the base register is not in the register list on
LDM/STM; LDR/STR unaligned handling documented as faulting (align check).
VFP/NEON are **not** decoded in this first core — `d[]` storage exists for
the future FPU; executing a coprocessor/VFP instruction returns
`Undefined(encoding)`; that is the honest gap, reported as such.

### B.5 Data structures
CPU state struct above; decode as pure functions returning an operation enum
(easy to unit-test); no allocation in the step loop.

### B.6 Error conditions
`Undefined(encoding)` for anything outside the specified subset;
`Blocked` on guest-internal locks — both surfaced as runtime diagnostics.

### B.7 Dependencies
`std` only, no unsafe, no external crates.

### B.8 Integration requirements
Loader already carries ARM32 ELF types (`ElfArchitecture::Arm`, `bionic.rs`
relocation rows for R_ARM_*); wiring into `native_execution.rs`/`launcher.rs`
is specified in `03-integration-map.md` §2 and is the next batch after this
crate's tests are green. 32-bit host-pointer interning for imports (the
"handle table" pattern) is specified in the map — Stride's `bionic.rs`
`call_guest` path will need a 32-bit wrapper table; do not fake unresolved
imports as success (register as `unsupported_symbol` like today).

### B.9 Performance
Interpreter speed target: correctness first. No budget-based early exit in
this crate (budgets belong to the launcher, as with arm64).

### B.10 Testing strategy
Hand-assembled instruction sequences (constants in tests) asserting: all 15
conditions, shift encodings, pre/post-index writeback, LDM/STM banking for
R13/R14-user-mode forms deferred (documented), MUL semantics, Thumb IT
blocks, BL long-range, literal loads across page boundary, SVC exits.

## C. Multi-touch / input encoding

### C.1 Purpose
Complete Stride's multi-touch chain so N simultaneous pointers reach guest
code with Android-correct action encoding.

### C.2 Required behavior (public Android semantics)
`ACTION_DOWN=0`, `UP=1`, `MOVE=2`, `CANCEL=3`, `POINTER_DOWN=5`,
`POINTER_UP=6`, with the pointer index in bits 8-15 (action |
index<<8) for 5/6. `getAction()` masks `& 0xff` (Stride already does this at
`launcher.rs:1657`); `getActionIndex()` returns `action >> 8`. Pointer
identity is the id in `PointerCoords`; a finger that went down at index 2
keeps index 2 until POINTER_UP of that index.

### C.3 Components
1. `input_events.rs` (in a future `dex-runtime` module or linux-compat-adjacent
   crate — decided at integration): pure functions
   `encode_pointer_action(kind, index) -> i32`,
   `derive_pointer_actions(previous_ids, current_ids) -> Vec<(i32 /*index*/, i32 /*action*/)>)`
   with unit tests. This session: specified here; implementation next batch
   (small, safe).
2. Host FFI `stride_runtime_dispatch_touch_multi(runtime, actions*, ids*,
   xs*, ys*, count)` in `dex-ffi` — spec in map §3.
3. `launcher.rs` pump: build the guest MotionEvent object with the full
   pointers array and per-index coordinates (map §3).
4. `ContentView.swift`: feed all active `UITouch`es (map §3).

### C.4 Testing
Unit tests for encoding derivation from finger sequences (down A, down B →
A stays, B gets index 1 + POINTER_DOWN|1<<8; lift B → POINTER_UP|1<<8; lift A
→ UP). Integration: pump-level tests with two synthetic pointers.

## D. Validation status of this session's work

All code delivered under these specs carries unit tests; `cargo test`
green before every push. No device-level claim is made anywhere; Milestones
1-4 remain **BLOCKED (no iOS device / no APK binaries in this environment)**
and are reported as such. Physical session logs remain the only accepted
evidence for compatibility claims, per the compatibility policy.
