# STRIDE — APP TIER LADDER (easy → hard), with requirements per tier

> Status note (2026-12-11): recorded verbatim from the 2026-12-11 review as the
> working tier ladder. Everything under "Expected requirements" is an engineering
> expectation, not a verified fact — per this file's own rule 3, only a device
> session log moves an app in `COMPATIBILITY.md`. Nothing in this file has been
> device-verified; rows stay `unverified` until then.

Audience: any AI engineer/agent working on Stride. Read together with `runtime-rust/STRIDE_HANDOFF.md`, `COMPATIBILITY.md` and the master prompt rules (no stubs, no fake success, no per-app hacks, JIT-less default, only a real device session log moves an app's status).

## How to use this file
1. Work tier by tier. Do not start tier N+1 work for an app until tier N's apps reach at least `launches` on device (see COMPATIBILITY.md states: unverified → launches → renders → playable).
2. For each app: run it on device in JIT-less mode, collect the session log, run `python3 scripts/analyze_session_log.py <log>`, implement the NAMED blocker (missing symbol / class / method / fault) generically, add a Rust test with real inputs, re-run.
3. Everything marked "expected" below is an engineering expectation from the app type, NOT a verified fact. The log decides. Never implement something just because it is listed here without evidence it is hit, unless it is a generic capability needed by the tier's gate.
4. All fixes must be generic Android/Bionic/JNI/GLES behavior. No package-name checks.

Code map (crate `runtime-rust/crates/dex-runtime/src/` unless noted): `interpreter.rs` (Dalvik), `jni.rs` + `java_lang.rs` + `framework_core.rs` (Java/framework APIs), `launcher.rs` (activity start, native load), `native_process_linker.rs`/`native_loader` crate (ELF/linking), `arm64_guest.rs` + `native_execution.rs` (ARM64 execution, faults), `bionic.rs` + `libc_more.rs` + `libc_data.rs` + `libc_shim.rs` + `zlib.rs` (libc/NDK symbols), `gles_api.rs` (GLES). `dex-ffi` crate = bridge to iOS/Swift.

---

## TIER 1 — Java/Kotlin apps, standard Views or Canvas, no native code
Apps (F-Droid; use the "Download APK" link in the Versions section, arm64):
- Open Sudoku — https://f-droid.org/packages/org.moire.opensudoku/
- Antimine (Minesweeper) — https://f-droid.org/en/packages/dev.lucanlm.antimine/
- Simple Solitaire Collection — https://f-droid.org/en/packages/de.tobiasbielefeld.solitaire/
- Lexica (word game) — https://f-droid.org/en/packages/com.serwylo.lexica/
- 2048 (Privacy Friendly) — https://f-droid.org/packages/org.secuso.privacyfriendly2048/
- Chess (jwtc) — https://f-droid.org/en/packages/jwtc.android.chess/
- 2048 (existing validation app): currently `renders`; known bugs: tile numbers not visible on some builds, ~15 FPS from full-surface redraws.

Expected requirements (verify from logs):
- Activity/Application lifecycle, `setContentView` with inflated XML layouts, resources (strings, colors, dimens, drawables, styles/themes), AppCompat/Material classes as bundled in the APK's DEX.
- Standard widgets: TextView (text measuring/layout), Button, LinearLayout/RelativeLayout/ConstraintLayout/FrameLayout, GridLayout, RecyclerView/ListView, Dialogs, Menus, Toast.
- Custom `View.onDraw(Canvas)`: Canvas drawRect/drawText/drawPath/drawBitmap/drawRoundRect, Paint, Typeface/font metrics, Bitmap, `invalidate()` loop, `Choreographer`/Handler/Looper timers.
- Touch: MotionEvent (DOWN/MOVE/UP), click/long-click, GestureDetector/swipe.
- Storage: SharedPreferences, SQLite (some apps), assets, internal files.
- Common Java: collections, String/StringBuilder/format, Random, Math, Locale, java.util.concurrent basics, reflection light use, enums, inner classes, lambdas/invoke-custom.
- Correctness of text rendering (fix 2048 missing numbers) and drawing performance (dirty-rect redraw instead of full-surface).

Implement in: `framework_core.rs`, `jni.rs`, `java_lang.rs` (missing classes/methods), Canvas/Text path (find where views are drawn; make text rasterization real, not placeholder), `interpreter.rs` speed paths.
Gate (device log evidence): `launches` → main activity shown; `renders` → app's own frames; `playable` → touch changes state visibly, no fatal error for 5 minutes of play, state survives pause/resume.
JIT required: NO. JIT-less must be sufficient. Target ≥30 FPS on 2048-class draw loops.

---

## TIER 2 — Canvas/SurfaceView animation, audio, small native libraries
Apps:
- Vector Pinball — https://f-droid.org/en/packages/com.dozingcatsoftware.bouncy/ (physics, continuous Canvas animation)
- Simon Tatham's Puzzles — https://f-droid.org/en/packages/name.boyle.chris.sgtpuzzles/ (native C games via JNI: first real arm64 native test)
- DroidFish (chess) — https://f-droid.org/packages/org.petero.droidfish/ (native chess engine, background threads/processes; UCI engine process may need process support or fail with explicit diagnostic)
- (Archived on F-Droid, find in archive if wanted: Frozen Bubble, Blockinger.)

Expected requirements:
- Everything from Tier 1 plus SurfaceView/SurfaceHolder.lockCanvas/unlockCanvasAndPost, steady frame pacing (16 ms), `System.nanoTime`, threads (game loop thread), `synchronized`, `wait/notify`, `Handler` on background Looper.
- Audio: SoundPool, MediaPlayer, AudioTrack (real PCM output through FFI to iOS audio; decode WAV/OGG at minimum).
- Native: `System.loadLibrary`, `JNI_OnLoad`, JNI calls both ways (FindClass/GetMethodID/Call*Method/NewStringUTF/arrays), libc/libm basics (malloc, memcpy, math, snprintf, qsort, pthread, time), `liblog`.
- Vibrator, display metrics, screen orientation changes, back button.
- Process/threads: pthread create/join/mutex/cond, TLS (already added), `fork/exec` NOT supported → return explicit error, document.

Implement in: audio module (new, with FFI hook), `bionic.rs`/`libc_more.rs` symbols reported missing by logs, `native_process_linker.rs` DT_NEEDED handling, `launcher.rs` native init, Canvas path performance, threading in interpreter.
Gate: Vector Pinball `playable` with sound; Tatham puzzles launch and play at least 5 different puzzles (proves native JNI path); DroidFish: board draws and engine either runs or fails with an explicit named reason.
JIT required: NO. Interpreter speed matters (pre-decoded cache, inline caches) for physics loops.

---

## TIER 3 — libGDX/OpenGL ES 2 (first real graphics tier)
Apps:
- Shattered Pixel Dungeon — package `com.shatteredpixel.shatteredpixeldungeon` (F-Droid; search it; libGDX, mostly Java, 2D via GLES)

Expected requirements:
- Real GLES2: `GLSurfaceView`/EGL (display, config, context, surface, swap), `libEGL.so`, `libGLESv2.so` symbols, shader compile/link (GLSL ES 1.00), uniforms/attributes, textures (RGBA, PNG decode, NPOT), VBO/IBO, blending, scissor, viewport, framebuffer ops as used.
- Current state: GLES layer is state-only (no GLSL compiler, no rasterizer). Required work (see master prompt section D): GLSL ES parser/translator → internal IR or Metal shading, rasterizer or Metal presentation path, golden-image tests in headless mode, present to iOS via `dex-ffi`.
- Audio (OpenAL/AudioTrack via libGDX android backend), input (touch + back), file I/O for assets (AssetManager), preferences, zlib (exists), `java.nio` buffers (direct ByteBuffer/FloatBuffer must have real backing memory shared with native/GL).
- Threads: GL thread + game thread, `Looper`, `SystemClock`.

Implement in: `gles_api.rs` + new renderer module(s), EGL layer, direct-buffer support in `jni.rs`/`java_lang.rs`, texture decoding (PNG/JPEG via Rust), FFI presentation.
Gate: `renders` = the game's own GLES frames visible; `playable` = can start a new game, move, interact.
JIT required: NO (but game-loop speed will show whether interpreter is enough; record FPS).

---

## TIER 4 — Cocos2d-x / native 2D commercial games
Apps (Play Store packages; user obtains APK themselves; arm64):
- Hill Climb Racing — `com.fingersoft.hillclimb` (v1.73.2, `libgame.so`, Cocos2d-x). Status `broken`: native constructor dies with MemoryOutOfBounds (cause unknown; get enriched fault line from new log).
- Dr. Driving — `com.ansangha.drdriving` (package from memory; verify). Same signature as Hill Climb.

Expected requirements:
- Everything in Tiers 1–3 plus a large native library: full ELF load with all DT_NEEDED (libc, libm, libdl, liblog, libandroid, libEGL, libGLESv2, libOpenSLES, libz, libstdc++/libc++), C++ exceptions/RTTI/`__cxa_*`, TLS, init_array, symbol versioning, `JNI_OnLoad`, `RegisterNatives`.
- Root-cause the constructor MemoryOutOfBounds: use the fault record (pc, instruction, region, registers, or ABI call id). Fix the real unsupported instruction/ABI call/mapping. Add regression test.
- `libandroid.so` NDK: ANativeWindow, AAssetManager, ALooper, AInputQueue, sensors, `android_native_app_glue` if used.
- OpenSL ES audio (`libOpenSLES.so` objects/interfaces; data symbols `SL_IID_*` already exist) with real PCM mixing/output.
- Ads/analytics SDKs inside the APK (Java side): they must fail gracefully with explicit errors (no network → exceptions handled), not crash the app; never fake success.
- Shared native process + memory budget (jetsam): avoid duplicate images; lazy mapping.
- Real GLES2 renderer from Tier 3 required (Cocos2d-x uses shaders heavily).
Gate: `launches` → `renders` → `playable` with touch and sound, 10-minute sustained session.
JIT required: PROBABLY HELPFUL, not mandatory for launch. Measure FPS; if physics games are <20 FPS in JIT-less, JIT becomes the next priority.

---

## TIER 5 — Heavier 2D / larger Java engines
Apps:
- Mindustry — F-Droid package `io.anuke.mindustry` (libGDX, large Java codebase, needs Java 17-level class library behavior; heavy memory)
- Subway Surfers — `com.kiloo.subwaysurf` (Unity-based per common knowledge; verify from APK `lib/` contents before planning). Status `broken`: iOS jetsam kill during native load; unresolved DT_NEEDED names.

Expected requirements:
- Strict memory discipline: lazy DEX/ELF, shared immutable code, release staging buffers, hard budget with diagnostic. Report `guest_resident_bytes` high-water in logs.
- Large DEX files (multi-dex), big class counts: fast class loading/verification, lazy `<clinit>`.
- If the APK contains Unity (`libunity.so`, `libil2cpp.so`/Mono, `libmain.so`): that is Tier 7 work (IL2CPP code is huge ARM64; needs fast execution). Decide by inspecting the APK first; do not assume.
- Networking via host (HTTP/TLS, DNS), SQLite, WebView avoided (explicit error), IAP/ads SDK graceful failure.
- Audio: mixing many sources, streaming decode (OGG/MP3/AAC).
Gate: Mindustry reaches `launches`+`renders` at minimum; Subway Surfers: first resolve jetsam + DT_NEEDED, then follow its log.
JIT required: YES in practice for acceptable speed (record measured FPS in JIT-less first; claim nothing without numbers).

---

## TIER 6 — 3D games (native)
Apps:
- SuperTuxKart — https://f-droid.org/categories/sport-game/ (listed there; assets are downloaded at runtime → needs network/storage)
- Beach Buggy Racing 2 — Play Store (package unverified: search by name). Status `broken`: constructor MemoryOutOfBounds.

Expected requirements:
- GLES2/GLES3: complex shaders (multiple lights/skinning), depth/stencil, FBOs/render-to-texture, mipmaps, compressed textures (ETC1/ETC2/ASTC/PVRTC as used), instancing/VAO if GLES3, `glReadPixels` where used. Needs real GLSL ES translator + GPU path (Metal) or very fast software rasterizer. Software-only will be too slow for 3D → plan Metal backend via `dex-ffi`.
- SDL2 or custom engine init (BB2 reported SDL path): SDL audio/video/input/threads, `SDL_*` JNI glue.
- Heavy math: NEON/ASIMD instruction coverage and speed in `arm64_guest.rs`.
- Large asset I/O, memory budget as Tier 5.
Gate: 3D scene visibly rendered correctly (compare golden images from headless renderer tests), touch/tilt steering, sound, sustained session.
JIT required: YES (block JIT for ARM64 guest code + Dalvik JIT). Without it expect single-digit FPS.

---

## TIER 7 — Unity / Unreal / large online games
Apps (names only; no verified links): Among Us, Brawl Stars, Minecraft PE, PUBG Mobile, Genshin Impact, Call of Duty Mobile.
Requirements: IL2CPP/Mono or UE native with enormous ARM64 code, Vulkan or advanced GLES3, huge memory (iOS limits make several impossible), anti-cheat/DRM/Play Integrity, mandatory Google services/online servers, obfuscation. Many are out of reach; do not promise them.
JIT required: YES, plus Metal-backed graphics, plus much more memory efficiency. Treat as research, after Tiers 1–5 are `playable`.

---

## CROSS-CUTTING WORK (needed by several tiers)
1. Session log analyzer in the loop: every blocker must come from a log line.
2. `COMPATIBILITY.md`: add one row per app above, state `unverified`, update only with device evidence.
3. Memory: lazy/shared DEX+ELF, idempotent finalization, budget guard, resident-byte reporting.
4. Graphics pipeline (Tiers 3–6): GLSL ES → IR → (software or Metal) → presentation, with headless golden-image tests.
5. Audio pipeline (Tiers 2–6): OpenSL ES / AudioTrack / SoundPool / MediaPlayer → PCM mixer → FFI audio out.
6. Input/sensors/lifecycle: touch, multitouch, back/IME, accelerometer/gyro, pause/resume, memory warnings.
7. JIT (optional, gated): capability probe at every launch; enabling routes are external (debugger attach enablers such as StikDebug, jailbreak, TrollStore-type entitlements, or newer iOS if it provides it — verify by probe only); differential tests vs interpreter; automatic fallback to interpreter; claim nothing without a device log. Needed from Tier 5 onward in practice.
8. Honest status: never write "supported" in docs/UI unless COMPATIBILITY.md shows `playable` with evidence.

## DEFINITION OF DONE PER APP
- Device session log attached; analyzer output shows no fatal fault; app reaches target state (launches/renders/playable) in JIT-less mode; tests added for each fix; handoff Update appended; `cargo test --offline --workspace` green; Swift/iOS build status stated truthfully (compiled or not).
