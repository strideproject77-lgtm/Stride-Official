# Stride — All-Apps Compatibility Roadmap

**Goal:** most Android apps run on Stride automatically, not app by app.  
**Last updated:** 2026-12-03. Status below is from real logs/tests only.

> This document is the project execution roadmap and handoff source of truth. Keep it current as work progresses. Every handoff must record what changed, what was verified, remaining blockers, exact next actions, and links/identifiers for relevant commits, builds, and device logs. Update this document at the end of each meaningful batch so another coding assistant can continue without losing context.

## 0. Honest current state

- **Architecture:** iOS Swift app + Rust runtime (`runtime-rust/`): `axml`, `dex-inspector`, `elf-inspector`, `native-loader`, `dex-runtime` (DEX interpreter `ArtVm`, JNI-style registry of hand-written framework APIs), `dex-ffi` (C FFI).
- **Java-only apps:** run through a DEX interpreter + hand-written fake framework. 2048 launches, draws, and accepts touch. Open bugs: tile numbers not visible; sideload showed no tiles; FPS 15 (interpreter + full-surface redraw).
- **Native-code apps** (Unity, libgdx, NDK games, Hill Climb, Subway, Beach Buggy, Dr. Driving): **FAIL**. There is no ARM64 CPU emulation/execution layer; ELF is only parsed/relocated (hundreds to 1400 unresolved relocations per app). This is the biggest blocker and the biggest work item.
- **Rule:** never claim an app is supported without a real log showing it rendering and responding.

## 1. Strategy: stop fixing apps one by one

Three engines of automatic compatibility:

1. **Real framework code instead of hand-written fakes.** Load real AOSP `framework.jar` + libcore (OpenJDK) DEX and implement only the thin native layer underneath. One native method fixed should help every app that uses it, following the general Android Runtime model.
2. **A real ARM64 execution layer** (interpreter first, JIT-less on iOS) + Bionic libc shim + JNI. Needed by every native game engine.
3. **Data-driven coverage.** Scan many APKs, count which framework APIs/classes/natives they call, implement by frequency, and gate every change with CI.

## 2. Phases

### Phase A — Measure (done/ongoing)

- `api_coverage` scanner (in repo): static scan of invoke sites vs registry. Use it on 20–50 popular APKs.
- Collect real logs with Developer Mode batch runner (`developer-tests/latest`).
- **Deliverable:** ranked list of missing APIs; CI step that prints coverage % on a fixed APK corpus.

### Phase B — Java-app compatibility (weeks)

Work in scan-frequency order. Already implemented per current project notes: String/StringBuilder/Math/numbers/Enum/Arrays/StringTokenizer, sandboxed File I/O, Display/WindowManager, getSystemService, SharedPreferences persistence.

Next:

1. `java.util.regex` (own backtracking engine; no crates available offline): `Pattern`/`Matcher`.
2. Reflection: `Class.forName`/`getMethod`/`Method.invoke`/`Constructor.newInstance`/`Field.get`/`set`, basic annotations.
3. `java.nio.ByteBuffer`/`ByteOrder`, BufferedReader/Writer, byte-array streams, DataInput/Output, zip/gzip.
4. Threads: real `Thread`, `ExecutorService`, `Handler`/`Looper`/`HandlerThread`, `AsyncTask`, synchronized/wait/notify, and `java.util.concurrent` (ConcurrentHashMap, atomics, locks).
5. Collections completeness: LinkedList, ArrayDeque, TreeMap, PriorityQueue, Iterator semantics, Collections.*, Streams (lambdas / invoke-custom, string switch).
6. Interfaces/default methods, inner classes, generics bridges, exceptions with correct stack traces, try/finally, class-initialization ordering.
7. Android framework: Fragments/AppCompat/Material/RecyclerView/ConstraintLayout inflation, themes/styles, ViewGroup measure/layout, ListView adapters, Dialogs/Toasts, Intents/startActivity between activities, Services/BroadcastReceivers, basic ContentProvider, SQLite (embed SQLite), Network (URLConnection/OkHttp via iOS URLSession), WebView (WKWebView), Notifications, Permissions.

**Exit test for every item:** unit test + a real APK that uses it. Candidate open-source corpus: NewPipe, Unciv, Termux, Shattered Pixel Dungeon, and comparable apps. Do not claim compatibility from unit tests alone.

### Phase C — Performance (parallel with B)

- Done (not yet measured on device): idle frames no longer redraw the full surface (previously ~25 ms per frame).
- Next: profile first, then cache method lookups (no string keys in hot path), pre-decoded instruction stream, register-file allocation reuse, inline caches for invoke, avoid `format!` in hot paths, dirty-rect rendering, GPU upload instead of CPU copy (Metal texture), 60 FPS target for simple apps.
- **Rule:** publish only measured before/after numbers on the target device.

### Phase D — Graphics

- Canvas: Skia-like quality (paths, clips, shaders, text layout via CoreText, bitmap fonts, alpha, blend modes).
- Tile-number bug (2048): per-bitmap text diagnostics added (Update 10); fix after the next real device log.
- OpenGL ES 2/3 → Metal translation layer (ANGLE-style or own) for GLSurfaceView apps; Vulkan via MoltenVK later.
- SurfaceView/TextureView, video (AVFoundation), and audio (AudioTrack/SoundPool/MediaPlayer/OpenSL via AVAudioEngine).

### Phase E — Native ARM64 layer (hardest, biggest payoff)

1. ARM64 interpreter (decoder + executor for integer, FP, NEON/SIMD, atomics, load/store exclusive), threads, TLS, minimal signals. iOS forbids JIT in normal apps, so interpreter (fast-path optimized, later a block-cache/threaded interpreter) is the safe baseline.
2. Linker: finish relocations (`R_AARCH64_RELATIVE/GLOB_DAT/JUMP_SLOT/TLS`), `init_array`, `DT_NEEDED` resolution, symbol versioning. Current unresolved counts from recorded app scans: Hill Climb 619, Beach Buggy 1399, Subway 1330, Dr. Driving 52. Group by symbol name; likely families include Bionic/libc/libm/libdl/liblog/libandroid/libEGL/libGLESv2/libOpenSLES.
3. Bionic shim in Rust, called from emulated CPU via trap stubs: malloc/free, pthread, stdio/fopen on sandbox FS, dlopen/dlsym, math, string, time, sockets, `__android_log_print`.
4. JNI both directions: `JNIEnv` function table (roughly 230 functions), `RegisterNatives`, `JNI_OnLoad`, `System.loadLibrary`.
5. NDK subsystems: `ANativeWindow`, `AAssetManager`, `ALooper`, `AInputQueue`, EGL → Metal, OpenSL ES, `libandroid`.
6. Engines: libgdx, Cocos2d-x, Unity (IL2CPP; large scope), Unreal later.

**Milestones (each needs a real device log):** library loads with 0 unresolved symbols → JNI_OnLoad returns → first GL call → first frame → touch works → sustained 30 FPS.

x86/x86_64-only APKs are out of scope for this roadmap; select the `arm64-v8a` split when available.

### Phase F — Packaging and system

- APK/XAPK/AAB (split) install, multi-DEX, split ABI/density/language selection, OBB expansion, signature-agnostic loading.
- Resources: full `resources.arsc` configurations (density, locale, night, orientation, sw-dp), 9-patch, vector drawables, StateList, layer-list, animations/animators, styles/attrs/themes inheritance.
- Multiple apps/app switching, lifecycle (pause/stop/restore), orientation, keyboard (IME), clipboard, file picker (SAF → iOS document picker).
- Developer tooling: crash reports, per-app compatibility report, upload logs from device (Developer Mode exists).

### Phase G — Quality and release

- CI: Rust tests + clippy, Swift build, Codemagic IPA, and a corpus run that fails if a previously working app regresses.
- Compatibility database (public list: Works / Partial / Broken), each status backed by a real log.
- Crash safety: guest panic must not crash the iOS app; memory limits; watchdog for infinite loops.
- Legal: do not ship Google framework blobs; use AOSP (Apache-2.0) and OpenJDK/libcore components only after verifying the exact license obligations, including GPL+CE implications, and include required attribution.

## 3. Priority order

1. Verify on device: grey-bar fix, redraw gating/FPS, tile text (read the new diagnostics).
2. Phase B items 1–5 (regex, reflection, ByteBuffer/I/O, threads, collections) to unblock Java apps broadly.
3. Phase E.1–E.3 (ARM64 interpreter + Bionic shim). Start with a tiny test `.so` built with NDK clang to validate CPU correctness against known results (unit tests per instruction class), then a minimal libgdx/Cocos app.
4. GLES → Metal.
5. Real-framework loading experiment on a small app to measure feasibility.

## 4. Working and handoff protocol

- Repository is the source of truth. Work on **`main` only**; do not create extra branches.
- Every meaningful batch ships with tests. Required baseline: `cargo test --release --workspace` must stay green.
- Use `cargo run --release --example api_coverage -- --top 45 <apk-extracted-dirs>` to choose the next API; implement in `java_lang.rs`/`java_util.rs`-style modules using the `define!` macro (register only if absent), and add a unit test per API.
- Debug loop: run app in Developer Mode → read `[RUNTIME] FIRST FAILURE SIGNALS` → fix the first failure → repeat. The first failure is usually a missing method/class or unresolved native symbol.
- **Handoff is continuous, not just at the end.** At every handoff/update, append or refresh:
  - current phase and exact task in progress;
  - files/modules changed and the overall line additions/removals for the batch;
  - tests/builds actually run, with pass/fail/pending status;
  - real device apps tested and the relevant log/build/commit links;
  - verified outcomes, remaining failures, and known regressions;
  - next concrete actions and any environment/tooling blockers.
- Never invent test results, build success, device output, line counts, or compatibility status. Mark unverified work as **not run**, **pending**, or **unverified**.
- Any coding assistant can take one phase item at a time. Give it the item text, repository, failing log excerpt, and the rule: **no per-app hacks, no fake success, tests required**.
- Keep this roadmap and handoff record updated as work advances so a new assistant can resume from the latest verified state.

## 5. Risks and limits

- ARM64 interpreter will be slow; a 20–100× slowdown is a planning risk estimate, not a measured Stride benchmark. Heavy 3D games may never reach playable speed without JIT (not available in normal stock-iOS apps; JIT-enabled sideload environments are a separate execution mode).
- Apps needing Google Play Services, DRM, SafetyNet, or server-side licensing may not work.
- “All apps” is not a realistic guarantee. Target: most open-source and many simple/medium apps and games, with per-app status reported honestly.
