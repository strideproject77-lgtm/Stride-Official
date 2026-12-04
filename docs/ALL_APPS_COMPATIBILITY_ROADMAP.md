# Stride — All-Apps Compatibility Roadmap

Goal: most Android apps run on Stride automatically, not app by app.
Last updated: 2026-12-03. Status below is from real logs/tests only.

## 0. Honest current state
- Architecture: iOS Swift app + Rust runtime (`runtime-rust/`): `axml`, `dex-inspector`, `elf-inspector`, `native-loader`, `dex-runtime` (DEX interpreter `ArtVm`, JNI-style registry of hand-written framework APIs), `dex-ffi` (C FFI).
- Java-only apps: run through a DEX interpreter + hand-written fake framework. 2048 launches, draws, takes touch. Open bugs: tile numbers not visible; sideload showed no tiles; FPS 15 (interpreter + full-surface redraw).
- Native-code apps (Unity, libgdx, NDK games, Hill Climb, Subway, Beach Buggy, Dr. Driving): FAIL. A bounded AArch64 interpreter (`arm64_guest.rs` + `arm64_ext.rs`, integer/control-flow/memory subset, unknown instructions fail closed) and a Bionic shim (`bionic.rs`) already exist, but real apps stop earlier: hundreds to 1400 unresolved native relocations/symbols per app, and the interpreter is not complete (no full NEON/FP coverage proven on real libs). This is the biggest blocker.
- Rule: never claim an app is supported without a real log showing it rendering and responding.

## 1. Strategy: stop fixing apps one by one
Three engines of "automatic" compatibility:
1. **Real framework code instead of hand-written fakes.** Load real AOSP `framework.jar` + libcore (OpenJDK) DEX and implement only the thin native layer under them. One native method fixed helps every app (the way Android Runtime itself works).
2. **A real ARM64 execution layer** (interpreter first, JIT-less on iOS) + Bionic libc shim + JNI. Needed by every game engine.
3. **Data-driven coverage.** Scan many APKs, count which framework APIs/classes/natives they call, implement by frequency, and gate every change with CI.

## 2. Phases

### Phase A — Measure (done/ongoing)
- `api_coverage` scanner (in repo): static scan of invoke sites vs registry. Use it on 20-50 popular APKs.
- Collect real logs with Developer Mode batch runner (`developer-tests/latest`).
- Deliverable: ranked list of missing APIs; CI step that prints coverage % on a fixed APK corpus.

### Phase B — Java-app compatibility (weeks)
Order by scan frequency. Already done: String/StringBuilder/Math/numbers/Enum/Arrays/StringTokenizer, sandboxed File I/O, Display/WindowManager, getSystemService, SharedPreferences persistence.
Next: 
1. `java.util.regex` (own backtracking engine, no crates available offline) — Pattern/Matcher.
2. Reflection: Class.forName/getMethod/Method.invoke/Constructor.newInstance/Field.get/set, annotations basics.
3. java.nio ByteBuffer/ByteOrder, BufferedReader/Writer, ByteArray streams, DataInput/Output, zip/gzip.
4. Threads: real `Thread`, `ExecutorService`, `Handler/Looper/HandlerThread`, `AsyncTask`, synchronized/wait/notify, `java.util.concurrent` (ConcurrentHashMap, atomics, locks).
5. Collections completeness: LinkedList, ArrayDeque, TreeMap, PriorityQueue, Iterator semantics, Collections.*, Streams (lambdas / invoke-custom, string switch).
6. Interfaces/default methods, inner classes, generics bridges, exceptions with correct stack traces, try/finally, class-init ordering.
7. Android framework: Fragments/AppCompat/Material/RecyclerView/ConstraintLayout inflation, themes/styles, ViewGroup measure/layout, ListView adapters, Dialogs/Toasts, Intents/startActivity between activities, Services/BroadcastReceivers, ContentProvider basic, SQLite (embed sqlite), Network (URLConnection/OkHttp via iOS URLSession), WebView (WKWebView), Notifications, Permissions.
Exit test per item: unit test + a real APK that uses it (NewPipe, Unciv, Termux, Shattered Pixel Dungeon, Signal-like apps are good open-source corpus).

### Phase C — Performance (parallel with B)
- Done (unmeasured on device): idle frames no longer redraw the full surface (was ~25 ms per frame).
- Next: profile first, then: cache method lookups (no string keys in hot path), pre-decoded instruction stream, register-file allocation reuse, inline caches for invoke, avoid `format!` in hot paths, dirty-rect rendering, GPU upload instead of CPU copy (Metal texture), 60 FPS target for simple apps.
- Rule: publish only measured before/after numbers.

### Phase D — Graphics
- Canvas: Skia-like quality (paths, clips, shaders, text layout via CoreText, bitmap fonts, alpha, blend modes).
- Tile-number bug (2048): per-bitmap text diagnostics added (Update 10); fix after next log.
- OpenGL ES 2/3 → Metal translation layer (ANGLE-style or own) for GLSurfaceView apps; Vulkan via MoltenVK later.
- SurfaceView/TextureView, video (AVFoundation) and audio (AudioTrack/SoundPool/MediaPlayer/OpenSL via AVAudioEngine).

### Phase E — Native ARM64 layer (hardest, biggest payoff)
Existing base (verified in repo): `arm64_guest.rs`, `arm64_ext.rs`, `bionic.rs`, `mode.rs` (3 execution modes: FullyJitLess, JitLessWithP12, FullyJit). The FullyJit mode only builds an execution *plan*; no JIT/translation backend exists yet (`jit_native_pipeline_ready` is false). So: finish symbol resolution first (works in every mode), then widen the interpreter, then add a block-translating backend only for the External JIT mode.
1. ARM64 interpreter (decoder + executor for integer, FP, NEON/SIMD, atomics, load/store exclusive), threads, TLS, signals minimal. iOS forbids JIT in normal apps, so interpreter (fast-path optimized, later a block-cache "threaded interpreter") is the safe design.
2. Linker: finish relocations (R_AARCH64_RELATIVE/GLOB_DAT/JUMP_SLOT/TLS), init_array, DT_NEEDED resolution, symbol versioning. Current counts: Hill Climb 619 issues, Beach Buggy 1399, Subway 1330, Dr. Driving 52 — group by symbol name; most are Bionic/libc/libm/libdl/liblog/libandroid/libEGL/libGLESv2/libOpenSLES symbols.
3. Bionic shim implemented in Rust, called from the emulated CPU via trap stubs: malloc/free, pthread, stdio/fopen on sandbox FS, dlopen/dlsym, math, string, time, sockets, `__android_log_print`.
4. JNI both directions: `JNIEnv` function table (all ~230 functions), `RegisterNatives`, `JNI_OnLoad`, `System.loadLibrary`.
5. NDK subsystems: `ANativeWindow`, `AAssetManager`, `ALooper`, `AInputQueue`, EGL → Metal, OpenSL ES, `libandroid`.
6. Engines: libgdx, Cocos2d-x, Unity (IL2CPP, large), Unreal later.
Milestones (each needs a real log): lib loads with 0 unresolved → JNI_OnLoad returns → first GL call → first frame → touch → 30 FPS.
Also x86/x86_64 only APKs are out of scope; pick the arm64-v8a split.

### Phase F — Packaging and system
- APK/XAPK/AAB(split) install, multi-DEX, split ABI/density/language selection, obb expansion, signature-agnostic loading.
- Resources: full `resources.arsc` configs (density, locale, night, orientation, sw-dp), 9-patch, vector drawables, StateList, layer-list, animations/animators, styles/attrs/themes inheritance.
- Multiple apps / app switching, lifecycle (pause/stop/restore), orientation, keyboard (IME), clipboard, file picker (SAF → iOS document picker).
- Developer tooling: crash reports, per-app compatibility report, upload logs from device (exists: Developer Mode).

### Phase G — Quality and release
- CI: Rust tests + clippy, Swift build, Codemagic IPA, a corpus run that fails if a previously working app regresses.
- Compatibility database (public list: Works / Partial / Broken, each backed by a log).
- Crash-safety: no guest panic can crash iOS app; memory limits; watchdog for infinite loops.
- Legal: don't ship Google framework blobs; use AOSP (Apache-2.0) and OpenJDK (GPL+CE — verify license of libcore pieces) with attribution.

## 3. Priority order (what to do next, in order)
1. Verify on device: grey-bar fix, redraw gating (FPS), tile text (read new diagnostics).
2. Phase B items 1–5 (regex, reflection, ByteBuffer/IO, threads, collections) — unblocks Java apps broadly.
3. Phase E.1–E.3 (ARM64 interpreter + Bionic shim) — start with a tiny test `.so` built with NDK clang to validate CPU correctness against known results (unit tests per instruction class), then a minimal libgdx/Cocos app.
4. GLES→Metal.
5. Real-framework loading experiment (Phase 1 strategy) on a small app to measure feasibility.

## 4. How to keep working without Claude
- Repo is the source of truth; every change ships with tests (`cargo test --release --workspace` must stay green).
- Use `cargo run --release --example api_coverage -- --top 45 <apk-extracted-dirs>` to pick the next API; implement in `java_lang.rs` / `java_util.rs` style modules using the `define!` macro (registers only if absent) and add a unit test per API.
- Debug loop: run app in Developer Mode → read `[RUNTIME] FIRST FAILURE SIGNALS` → fix the first failure → repeat. The first failure is usually a missing method/class or unresolved native symbol.
- Any coding assistant can take one Phase item at a time. Give it: the item text, the repo, the failing log excerpt, and the rule "no per-app hacks, no fake success, tests required".
- Reference docs: AOSP source (cs.android.com), Dalvik bytecode reference (source.android.com/docs/core/runtime/dalvik-bytecode), ARM Architecture Reference Manual (A64), ELF/AArch64 psABI, Bionic source, OpenJDK/libcore source.

## 5. Risks
- ARM64 interpreter will be slow (expect 20–100x slower than native); heavy 3D games may never reach playable speed without a JIT (not allowed on stock iOS; possible only with JIT-enabled sideload environments).
- Apps needing Google Play Services, DRM, SafetyNet, or server-side licensing will not work.
- "All apps" is not realistic; "most open-source and many simple/medium apps and games" is. Report per-app status honestly.
