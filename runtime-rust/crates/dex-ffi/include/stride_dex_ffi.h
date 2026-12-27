#ifndef STRIDE_DEX_FFI_H
#define STRIDE_DEX_FFI_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct StrideDexSummary {
    uint32_t class_count;
    uint32_t method_count;
} StrideDexSummary;

typedef struct StrideLaunchReport {
    int32_t status_code;
    uint32_t total_classes_loaded;
    uint32_t instructions_executed;
    int32_t lifecycle_state;
    uint32_t missing_apis_count;
    float average_fps;
    uint32_t heap_allocated_bytes;
} StrideLaunchReport;

typedef struct AndroidRuntime AndroidRuntime;

typedef struct StrideAppProfile {
    uint8_t native_weight;   /* 0: light, 1: medium, 2: heavy */
    uint8_t needs_native;
    uint8_t has_arm64;
    uint64_t arm64_native_bytes;
    uint8_t engines[96];     /* NUL-terminated, comma-separated */
} StrideAppProfile;

typedef struct StrideModeStatus {
    uint8_t requested;       /* 0: JIT-less, 1: JIT */
    uint8_t effective;       /* 0: JIT-less, 1: JIT, 255: requested mode cannot run */
    uint8_t native_backend;  /* 0: interpreter, 1: block JIT, 2: unavailable */
    uint8_t jit_available;
    uint8_t fell_back;
    uint8_t reason[160];     /* NUL-terminated blocker description */
} StrideModeStatus;

/*
 * Scan one DEX file and return class/method counts.
 */
int32_t stride_dex_inventory_counts(
    const uint8_t *data,
    size_t len,
    StrideDexSummary *out
);

/*
 * Create an ART-compatible Android runtime instance.
 */
AndroidRuntime *stride_runtime_create(const char *package_name);
/* Match the guest Surface and Android DisplayMetrics to the host screen pixels before launch. */
int32_t stride_runtime_set_display_size(AndroidRuntime *runtime, uint32_t width, uint32_t height);
/* Configure the package-private app data directory before guest launch. */
int32_t stride_runtime_set_storage_dir(AndroidRuntime *runtime, const char *path);
/* Classify an APK from "path<TAB>size" lines. UI hint only. */
int32_t stride_app_profile_classify(const uint8_t *listing, size_t length, StrideAppProfile *out);
/* Select the native execution mode (0 JIT-less, 1 JIT, 2 Auto) for the single runtime. */
int32_t stride_runtime_set_mode(AndroidRuntime *runtime, uint8_t mode, uint8_t allow_jitless_fallback);
/* Record the host JIT capability probe result. */
int32_t stride_runtime_set_jit_available(AndroidRuntime *runtime, uint8_t available);
/* Read requested/effective mode and any blocking reason. */
int32_t stride_runtime_mode_status(const AndroidRuntime *runtime, StrideModeStatus *out);

typedef struct StrideJitCapability {
    uint8_t state;           /* 0 unknown, 1 available, 2 unavailable */
    uint8_t method;          /* 0 none, 1 debugger_attached, 2 entitlement_install, 3 jailbreak, 4 map_jit */
    uint8_t reason;          /* 0 none, 1 not_arm64_host, 2 no_executable_memory, 3 wx_toggle_failed, 4 icache_flush_failed, 5 execution_test_failed, 6 execution_test_wrong_result, 7 disabled_by_mode */
    int32_t errno_value;     /* errno for no_executable_memory, otherwise 0 */
} StrideJitCapability;

/*
 * Record the platform JIT probe result performed by the Swift host adapter
 * (mmap(MAP_JIT) + W^X toggle + executed stub + attribution signals).
 * available: 0 = unavailable, 1 = available, other = unknown.
 * Returns 0 when accepted, 2 when a method/reason code is invalid.
 */
int32_t stride_jit_capability_report(uint8_t available, uint8_t method, uint8_t reason, int32_t errno_value, const char *detail);
/* Read the last reported capability. Returns 0 = written. */
int32_t stride_jit_capability_state(StrideJitCapability *out);
/* Canonical "[EVENT] JIT_CAPABILITY ..." session-log line for the last report. */
int32_t stride_jit_capability_event_line(char *out, uint32_t out_len);

/*
 * Block JIT engine. Enable only after the probe reported "available"
 * (debugger_protocol = 1 when the region came from the iOS 26 debug-server protocol).
 */
int32_t stride_jit_engine_enable(uint8_t debugger_protocol, char *out, uint32_t out_len);
void stride_jit_engine_disable(void);
int32_t stride_jit_engine_stats_line(char *out, uint32_t out_len);
int32_t stride_jit_benchmark_line(char *out, uint32_t out_len);

/*
 * iOS 26 TXM/SPTM breakpoint protocol (StikDebug/StikJIT INTEGRATION.md;
 * docs/JIT_ENVIRONMENTS.md 3.6). With a non-NULL address, ask the attached
 * debug server to mark address..address+length executable; with NULL, ask it
 * to allocate an RX region of `length` bytes and return it. Returns NULL when
 * the protocol is unavailable (not Apple silicon, or no debug server handled
 * the breakpoint). The caller must have confirmed CS_DEBUGGED first: without
 * a debug server the brk traps and kills the process.
 */
void *stride_jit_txm_prepare_region(void *address, size_t length);
/* Release the debug server's breakpoint handling for this process. */
void stride_jit_txm_debug_detach(void);


/*
 * Load a DEX binary into the active runtime.
 */
int32_t stride_runtime_load_dex(
    AndroidRuntime *runtime,
    const uint8_t *data,
    size_t len
);

/*
 * Load and link an ELF native library (.so) into the active runtime.
 */
int32_t stride_runtime_load_so(
    AndroidRuntime *runtime,
    const char *soname,
    const uint8_t *data,
    size_t len
);

/*
 * Register one APK assets/ entry with the guest Android AssetManager.
 * The path is relative to assets/. Returns 0 on success.
 */
int32_t stride_runtime_add_asset(
    AndroidRuntime *runtime,
    const char *path,
    const uint8_t *data,
    size_t len
);

/*
 * Apply supported native relocations after all package .so files are loaded.
 * Returns the number of modules with unresolved DT_NEEDED dependencies;
 * UINT32_MAX indicates invalid runtime or a panic.
 */
uint32_t stride_runtime_finish_native_loading(AndroidRuntime *runtime);

/*
 * Read the launch Activity's AndroidManifest.xml screenOrientation enum.
 * Returns 0 on success, 1 for invalid pointers, or 2 for invalid manifest data.
 */
int32_t stride_manifest_screen_orientation(const uint8_t *manifest_data, size_t manifest_len, int32_t *out_orientation);

/* Copy the Android package name into a caller-owned UTF-8 buffer.
 * Returns required capacity including NUL, or 0 when parsing fails. */
size_t stride_manifest_package_name(
    const uint8_t *manifest_data,
    size_t manifest_len,
    char *out_name,
    size_t capacity
);

/*
 * Dispatch the launch Activity lifecycle from AndroidManifest.xml.
 * out_report.status_code: 0=active guest runtime (reserved), 1=finished,
 * 2=uncaught exception, 3=activity not found, 4=manifest error,
 * 5=lifecycle callbacks returned but no persistent guest loop is active.
 */
int32_t stride_runtime_launch_apk(
    AndroidRuntime *runtime,
    const uint8_t *manifest_data,
    size_t manifest_len,
    size_t step_budget,
    StrideLaunchReport *out_report
);

/*
 * Dispatch a touch event to the active runtime input queue.
 */
int32_t stride_runtime_dispatch_touch(
    AndroidRuntime *runtime,
    int32_t action,
    float x,
    float y
);

/*
 * Replace text in the currently focused guest EditText and refresh its frame.
 * Returns 0 on success, 1 for invalid arguments, 2 for guest error,
 * 3 for runtime panic, and 4 when no EditText is focused.
 */
int32_t stride_runtime_set_focused_text(
    AndroidRuntime *runtime,
    const uint8_t *text,
    size_t length
);

/*
 * Pump queued Android touch events into the active Activity callback.
 * Returns 0 on success, 1 for invalid arguments, 2 for guest callback error,
 * and 3 for a runtime panic. out_delivered receives the delivered event count.
 */
int32_t stride_runtime_pump_guest_events(
    AndroidRuntime *runtime,
    uint32_t max_events,
    size_t step_budget,
    uint32_t *out_delivered
);

/* Latest queue-to-render touch processing time in milliseconds; negative if unavailable. */
float stride_runtime_last_touch_processing_ms(const AndroidRuntime *runtime);

/* Successful guest OpenGL swaps observed in this runtime session. */
uint64_t stride_runtime_guest_frame_count(const AndroidRuntime *runtime);

/* Pulls interleaved stereo 44.1 kHz int16 guest audio (OpenSL ES output); returns real frames written, rest is silence. */
uint32_t stride_runtime_pull_audio(int16_t *out, uint32_t frames);

/* Host sensor feed: enable before launching the guest, then push accelerometer samples (Android axes, m/s^2). */
void stride_runtime_set_sensor_support(uint8_t supported);
void stride_runtime_set_accelerometer(float x, float y, float z, int64_t timestamp_ns);

/* Guest-only rolling FPS; negative until at least two guest frames are observed. */
float stride_runtime_guest_fps(const AndroidRuntime *runtime);

/*
 * Record a completed frame duration (ms) and return current rolling FPS.
 */
float stride_runtime_record_frame(AndroidRuntime *runtime, float duration_ms);

/*
 * Swap active OpenGL ES buffers into presentation surface.
 */
int32_t stride_runtime_gl_swap_buffers(AndroidRuntime *runtime);

/*
 * Set the OpenGL ES viewport.
 */
int32_t stride_runtime_gl_viewport(
    AndroidRuntime *runtime,
    int32_t x,
    int32_t y,
    int32_t width,
    int32_t height
);

/*
 * Clear the OpenGL ES color buffer.
 */
int32_t stride_runtime_gl_clear(
    AndroidRuntime *runtime,
    float r,
    float g,
    float b,
    float a
);

/*
 * Export a UTF-8 diagnostics report. Returns required capacity including NUL.
 * Call with out=NULL/capacity=0 to query size, then provide a buffer.
 */
size_t stride_runtime_diagnostics_export(
    const AndroidRuntime *runtime,
    char *out,
    size_t capacity
);

/*
 * Destroy the runtime instance and free its resources.
 */
void stride_runtime_destroy(AndroidRuntime *runtime);


int32_t stride_runtime_copy_framebuffer(const AndroidRuntime *runtime, uint32_t *out_width, uint32_t *out_height, uint32_t *out_pixels, size_t capacity_pixels);
int32_t stride_runtime_load_resource_table(AndroidRuntime *runtime, const uint8_t *data, size_t len);
size_t stride_runtime_resource_file_count(const AndroidRuntime *runtime);
size_t stride_runtime_resource_file_entry(const AndroidRuntime *runtime, size_t index, uint32_t *out_id, uint8_t *out_path, size_t capacity);
int32_t stride_runtime_set_resource_image(AndroidRuntime *runtime, uint32_t id, uint32_t width, uint32_t height, const uint32_t *pixels, size_t count);

/* Unity game bridge */
int32_t stride_runtime_unity_step_frame(AndroidRuntime *runtime);
int32_t stride_runtime_unity_send_message(AndroidRuntime *runtime, const char *game_object, const char *method_name, const char *message);
int32_t stride_runtime_unity_resume(AndroidRuntime *runtime);
int32_t stride_runtime_unity_pause(AndroidRuntime *runtime);

#ifdef __cplusplus
}
#endif

#endif
