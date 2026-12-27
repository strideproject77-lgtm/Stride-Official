# Stride — App Compatibility Matrix

Per-app compatibility status with the evidence rule enforced.

**State machine** (per app, per mode JIT-less/JIT):

| State | Meaning |
|---|---|
| `unverified` | No device session log for this app+mode exists yet. Unit tests, CI and IPA builds NEVER advance this. |
| `broken` | A device session exists and shows a hard, named blocker. |
| `launches` | Device log shows the main activity starting and the app surface appearing. |
| `renders` | Device log/observation shows frames being drawn by the app itself. |
| `playable` | Core gameplay loop responds to touch on device. |

Only a **real device session log** moves an app between states. Each row below names the last evidence and the current blockers. A missing row means `unverified` — do not infer from similarity to other apps.

## Verification targets

| App | Package / build | Mode | State | Last evidence | Known blockers |
|---|---|---|---|---|---|
| 2048 | open-source, sideloaded | JIT-less | `renders` | Developer-mode device session logs (roadmap phase-A runs, 2026-11) | Tile numbers not visible on some builds; ~15 FPS from full-surface redraws; touch works |
| Hill Climb Racing (original) | `com.fingersoft.hillclimb` v1.73.2 (1016), arm64-v8a, Cocos2d-x (`libgame.so`) | JIT-less | `broken` | Developer-test device sessions (pre-2026-12-10 logs): native constructor dies with `GuestMemory(MemoryOutOfBounds)` | Root cause not yet isolated; the fault was flattened (Update 28 fixes the reporting — next device run must show pc/insn/region or the exact failing ABI call/reason) |
| Dr. Driving | arm64 build | JIT-less | `broken` | Developer-test device sessions (pre-2026-12-10 logs): same constructor-death `MemoryOutOfBounds` signature | Same as above: awaiting enriched fault record from a new device run |
| Beach Buggy Racing 2 | arm64 build | JIT-less | `broken` | Developer-test device sessions (pre-2026-12-10 logs): same constructor-death `MemoryOutOfBounds` signature | Same as above |
| Subway Surfers | arm64 build | JIT-less | `launches` | Headless repro (2026-12-27, Update 60): all 19 native modules load and link with 0 unresolved relocations, every module constructor + JNI_OnLoad executes (libunity 26,499 instructions; libil2cpp constructor passes after the SADDW/FCVTL/ROR interpreter fixes), UnityPlayer.<init> runs NativeLoader.load through the DEX→native bridge, and the Activity lifecycle reaches Resumed with zero runtime errors; frames pump but are still black (the Unity render loop has not entered yet) | First rendered frame: Unity's GL context creation (eglCreateContext/eglCreateWindowSurface) and the render thread tick from the pump; then re-measure on device |

Tier-ladder targets (docs/APP_TIER_LADDER.md) — all `unverified` until a device session log exists for each:

| App | Package | Tier | Mode | State | Last evidence | Known blockers |
|---|---|---|---|---|---|---|
| Open Sudoku | `org.moire.opensudoku` (F-Droid) | 1 | JIT-less | `broken` | 2026-12-13 device session: crashed in MainActivity `<init>` | `sun.misc.Unsafe` (`theUnsafe` reflection + `getObjectVolatile`), `_state$volatile` field reflection (fixed 2026-12-13: DEX field declarations now link into the hierarchy), `libmediandk.so` DT_NEEDED (fixed), androidx.graphics.path `JNI_OnLoad` null JavaVM table (fixed with SVC trampolines); needs device re-run |
| Antimine | `dev.lucanlm.antimine` (F-Droid) | 1 | JIT-less | `broken` | 2026-12-13 device session: `MainActivity.<clinit>` NPE | Kotlin `ReflectionFactory` bootstrap needs a catchable `ClassNotFoundException` from `Class.forName` (fixed 2026-12-13); needs device re-run |
| Simple Solitaire Collection | `de.tobiasbielefeld.solitaire` (F-Droid) | 1 | JIT-less | `broken` | 2026-12-13 device session: `GameSelector` onCreate crash | R8 dangling `Landroid/support/v7/app/g;->i()V` reference with no declaration (fixed 2026-12-13 as a warned no-op); needs device re-run |
| Lexica | `com.serwylo.lexica` (F-Droid) | 1 | JIT-less | `broken` | 2026-12-13 device session: `MainMenuActivity` onCreate crash | `LinkedHashMap(int,float,boolean)` ctor + `AsyncTask.execute(Runnable)` (both fixed 2026-12-13); needs device re-run |
| 2048 (Privacy Friendly) | `org.secuso.privacyfriendly2048` (F-Droid) | 1 | JIT-less | `unverified` | none | Untested on device |
| Chess (jwtc) | `jwtc.android.chess` (F-Droid) | 1 | JIT-less | `broken` | 2026-12-13 device session: `start` constructor crash | `Collections.synchronizedMap` (fixed 2026-12-13); native `librust-chess-jni.so` constructor memory fault now records PC/registers for the next run; needs device re-run |
| Vector Pinball | `com.dozingcatsoftware.bouncy` (F-Droid) | 2 | JIT-less | `unverified` | none | Untested on device |
| Simon Tatham's Puzzles | `name.boyle.chris.sgtpuzzles` (F-Droid) | 2 | JIT-less | `unverified` | none | Untested on device |
| DroidFish | `org.petero.droidfish` (F-Droid) | 2 | JIT-less | `unverified` | none | Untested on device |
| Shattered Pixel Dungeon | `com.shatteredpixel.shatteredpixeldungeon` (F-Droid) | 3 | JIT-less | `unverified` | none | Untested on device |
| Mindustry | `io.anuke.mindustry` (F-Droid) | 5 | JIT-less | `unverified` | none | Untested on device |
| SuperTuxKart | F-Droid listing (package TBD) | 6 | JIT-less | `unverified` | none | Untested on device |

## How to advance a row

1. Run one app on device with session logging enabled (Developer Mode). The session log is the only accepted evidence.
2. Run `python3 scripts/analyze_session_log.py <session-log>` — it extracts the last fault record (pc/insn/region/registers), missing symbols/classes/methods, DT_NEEDED lists, resident-byte high-water and jetsam indicators, then suggests the next state.
3. Update this file: set the state, paste the one-line evidence reference (log file + the decisive lines) and refresh the blockers list. Never delete blocker history; move it under a dated "resolved" note when a new log shows it gone.

## Evidence lines that count

- State `launches`: `SHARED_NATIVE_PROCESS_READY` + first activity lifecycle diagnostics in the same session.
- State `renders`: frame/render diagnostics from the app's own drawing path (not the runtime's splash).
- State `playable`: touch events reaching the app and visible gameplay response in the same session log.
- State `broken`: the exact fault record. Since Update 28 the fault line is one line with variant + stable label (e.g. `[MEMORY_OUT_OF_BOUNDS]`, `[PROCESS_ABI_CALL_FAILED]`) + pc + instruction word + region/permission + registers. A bare `MemoryOutOfBounds` without that detail means the log predates Update 28 — re-run.

## Explicitly not claimed

- Everything under `runtime-rust/src` and `runtime-rust/tests` is dead code and proves nothing.
- Cargo tests and CI prove compilation and unit behavior only; they never move a row above `unverified`.
- Planning percentages in `docs/ALL_APPS_COMPATIBILITY_ROADMAP.md` are engineering estimates, not device states.


## 2026-12-11 — native import surface complete (E2b/E2c/E2d + B2)

| Surface | State | Evidence |
| --- | --- | --- |
| libc process/sched/fortified | complete for the probe set | probe: 670/670 RESOLVED |
| libm additions | real (Rust correctly-rounded) | `hypot/logb/log2` in libc_more |
| wide-char/collation | real | `wcscoll/wcsxfrm/iswblank/iswxdigit` |
| fscanf | real via shared engine | dedicated FILE* stream test: re-pend + EOF |
| EGL (20 entries) | fail-closed honest errors | `eglInitialize` -> EGL_NOT_INITIALIZED |
| AMediaCodec/Extractor | AMEDIA_ERROR_UNSUPPORTED | no codec backend exists |
| AMediaFormat | real key/value store | set/get round-trip test |
| AMEDIAFORMAT_KEY_* | data symbols (addresses) | shared libc data region |
| looper/window/sensor | singleton/null model | probe RESOLVED, 0 NO_THUNK |
| concat float/double/object | Java formatting | 2.5 -> "2.5" (0.5f -> "0.5") |
| MethodHandles.asType | both directions | (J)J handle on (I)I target: 7 -> 14 |
| field method handles | real stores + boxing | StaticGet/InstanceGet tests |

Workspace: 737 passed / 0 failed / 6 ignored. iOS check: 0 errors.

## 2026-12-11 — fscanf dedicated FILE* stream test (follow-up)

| Item | State | Evidence |
| --- | --- | --- |
| fscanf on a real stream | tested end-to-end | fopen/fwrite/fclose + three fscanf calls |
| unread-tail re-pend | byte order verified | fgetc/fgets continue where %s stopped |
| position + EOF semantics | ftell hides read-ahead; -1 + feof latch | `libc_more::tests::fscanf_scans_a_real_stream_and_re_pends_the_unread_tail` |

Workspace: 738 passed / 0 failed / 6 ignored. iOS check: 0 errors.
