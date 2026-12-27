# Subway Surfers — headless repro + blocker ladder (2026-12-27)

Target: **Subway Surfers 3.73.0 (build 99334, com.kiloo.subwaysurf)**, single-file
APK (278 MB, arm64-v8a + armeabi-v7a merged, 8 DEX files, 4,042 assets,
19 arm64 native modules). Goal: playable at 60 fps under Stride with JIT enabled.

## Running the headless repro (Linux sandbox, JIT-less interpreter)

```bash
cargo run --release --example game_repro -- <path-to-subway.apk> \
  --frames 240 --display 1170x2532 --tap 585,1800 --out repro_out
```

The runner mirrors the iOS host's `ExecutionBackend.launch` exactly (see
`Sources/StrideApp/Runtime/ExecutionBackend.swift`): runtime create, execution
mode, display size, storage dir, all `assets/` entries (bounded to 256 MiB /
64 MiB single, like the host), resource table, root `classes*.dex` only, all
`lib/arm64-v8a/*.so`, `finish_native_loading`, launch, then a 60 Hz guest pump
loop with one injected tap and framebuffer captures written as PPM.

Offline triage helper:

```bash
cargo run --release --example dex_class_dump -- <dex> 'Lcom/unity3d/player/UnityPlayer;' 20
```

prints fields, methods and per-instruction invoke/field targets (the R8-obfuscated
kotlin/Unity internals become readable).

## Where the launch stands (2026-12-27, JIT-less)

| Stage | State |
| --- | --- |
| 19 native modules load + link | PASS — 0 unresolved relocations (libil2cpp: 555,240) |
| 8 DEX files, 65,032 classes | PASS (multidex duplicates now first-wins like ART) |
| ChiliMultidexSupportActivity.onCreate → orientation policy → WindowMetrics chain | PASS |
| MessagingUnityPlayerActivity → UnityPlayerActivity.onCreate | PASS |
| UnityPlayer.<clinit> (Thread defaults, uncaught handler) | PASS |
| UnityPlayer.<init> real constructor (latch, fullscreen flags, ApplicationInfo, System.load) | PASS through PC 200 |
| NativeLoader.load (registered by libunity's JNI_OnLoad) | **BLOCKED** — libunity JNI_OnLoad faults storing through a null pointer (an unimplemented JNI vtable slot returned 0) |
| libil2cpp shared constructor | **BLOCKED** — abort() with std::length_error("vector") after the Firebase currentActivity warning |
| libnms (anti-tamper) constructor | **BLOCKED** — table load with a garbage index |
| Guest frames / pixels | none yet (needs the Unity native render loop) |

## Next steps (in order)

1. **libunity JNI_OnLoad null-deref**: at `str xzr, [x0, #0x50]` with x0=0.
   Add `recent_calls` style tracing to the JNI_OnLoad executor, find which
   unimplemented JNI slot returned the null that gets dereferenced, implement
   that slot. JNI_OnLoad registers `NativeLoader.load` and all
   `UnityPlayer.native*` methods — nothing Unity-side runs until it passes.
2. **libil2cpp constructor abort**: the `std::length_error` follows a
   `vector` resize with a huge count — likely a bad length read through a
   zero-return thunk or a missing libc symbol result.
3. Re-run the repro after each fix; the blocker ladder above regenerates from
   the diagnostics export.

## Device-test checklist (when a build reaches the iPhone)

- Same runner sequence runs on-device via the normal app import; compare the
  session log's `PREFLIGHT_*`, `SHARED_*` and `INTERPRETER_*` lines with the
  sandbox repro's diagnostics.
- JIT mode: `stride_runtime_set_jit_available(1)` + mode JIT/Auto; the block
  JIT (Update 55 on origin/main) must show `JIT_CAPABILITY Available` in the
  session log.
- 60 fps target: `stride_runtime_guest_fps` after the pump loop stabilizes.
