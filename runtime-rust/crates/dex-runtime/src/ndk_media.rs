//! NDK libandroid_media (AMediaCodec/AMediaExtractor/AMediaFormat) and the
//! libandroid window/looper/sensor entries the device probe still reported
//! unresolved after E2b/E2c.
//!
//! What is real: the entry points exist so the dynamic linker resolves them,
//! AMediaFormat holds a real key/value map in `MediaState`, and every call
//! reports its honest result. The AMEDIAFORMAT_KEY_* constants are exported
//! data objects and live in the shared libc data region (see libc_data), like
//! the SL_IID identity constants.
//!
//! Nothing claims a decode, demux or render happened: there is no codec, no
//! container parser and no sensor device.
//! - AMediaCodec_createDecoderByType returns NULL: no codec backend exists.
//! - Every stateful AMediaCodec/AMediaExtractor call returns
//!   AMEDIA_ERROR_UNSUPPORTED (1008) instead of a fabricated success.
//! - ASensorManager_getDefaultSensor returns NULL (no sensor device exists).
//! - ALooper_acquire/forThread reuse the singleton identity ALooper_prepare
//!   already hands out; release is the matching no-op.

use std::collections::HashMap;

use crate::arm64_guest::{Arm64AbiType as T, Arm64AbiValue, GuestMemory};
use crate::libc_extra::{err, read_cstr, Ret};
use crate::libc_shim::{LibcState, SharedLibcState};

const P: T = T::Pointer;
const I: T = T::I32;
const L: T = T::I64;
const F: T = T::F32;

/// media_status_t from NDK media/NdkMediaError.h.
const AMEDIA_ERROR_UNSUPPORTED: i64 = 1008;

/// Per-environment AMediaFormat state: `(format handle, key) -> value` pairs
/// written by AMediaFormat_setInt32 and read by the getters.
#[derive(Debug, Default)]
pub struct MediaState {
    pub format_int32: HashMap<(u64, Vec<u8>), i32>,
    pub format_float: HashMap<(u64, Vec<u8>), f32>,
    pub format_strings: HashMap<(u64, Vec<u8>), Vec<u8>>,
    pub next_format_handle: u64,
}

pub const NDK_MEDIA_ABI: &[(&str, &[T], T)] = &[
    // AMediaFormat: the one part with a real model.
    ("AMediaFormat_delete", &[P], L),
    ("AMediaFormat_new", &[], P),
    ("AMediaFormat_setFloat", &[P, P, F], T::U64),
    ("AMediaFormat_setString", &[P, P, P], T::U64),
    ("AMediaFormat_toString", &[P], P),
    ("AMediaFormat_getFloat", &[P, P, P], I),
    ("AMediaFormat_getInt32", &[P, P, P], I),
    ("AMediaFormat_getInt64", &[P, P, P], I),
    ("AMediaFormat_getString", &[P, P, P], P),
    ("AMediaFormat_setInt32", &[P, P, I], T::U64),
    // AMediaCodec: no codec backend exists.
    ("AMediaCodec_configure", &[P, P, P, P, I], L),
    ("AMediaCodec_createDecoderByType", &[P], P),
    ("AMediaCodec_createEncoderByType", &[P], P),
    ("AMediaCodec_delete", &[P], L),
    ("AMediaCodec_dequeueInputBuffer", &[P, I], L),
    ("AMediaCodec_dequeueOutputBuffer", &[P, I], L),
    ("AMediaCodec_flush", &[P], L),
    ("AMediaCodec_getInputBuffer", &[P, I, P], P),
    ("AMediaCodec_getOutputBuffer", &[P, I, P], P),
    ("AMediaCodec_getOutputFormat", &[P], P),
    ("AMediaCodec_queueInputBuffer", &[P, I, I, I, T::U32], L),
    ("AMediaCodec_releaseOutputBuffer", &[P, I, I], L),
    ("AMediaCodec_start", &[P], L),
    ("AMediaCodec_stop", &[P], L),
    // AMediaExtractor: no container parser exists.
    ("AMediaMuxer_new", &[P, I, I], P),
    ("AMediaMuxer_delete", &[P], L),
    ("AMediaMuxer_start", &[P], L),
    ("AMediaMuxer_stop", &[P], L),
    ("AMediaMuxer_setOrientationHint", &[P, I], L),
    ("AMediaMuxer_addTrack", &[P, P], I),
    ("AMediaMuxer_writeSampleData", &[P, I, P, P], L),
    ("AMediaExtractor_advance", &[P], L),
    ("AMediaExtractor_delete", &[P], L),
    ("AMediaExtractor_getSampleTime", &[P], L),
    ("AMediaExtractor_getSampleTrackIndex", &[P], L),
    ("AMediaExtractor_getTrackCount", &[P], L),
    ("AMediaExtractor_getTrackFormat", &[P, I], P),
    ("AMediaExtractor_new", &[], L),
    ("AMediaExtractor_readSampleData", &[P, P, P], L),
    ("AMediaExtractor_seekTo", &[P, L, I], L),
    ("AMediaExtractor_selectTrack", &[P, I], L),
    ("AMediaExtractor_setDataSource", &[P, P], L),
    ("AMediaExtractor_setDataSourceFd", &[P, I, L, P], L),
    // Window/looper/sensor entries the probe still listed.
    ("ANativeWindow_acquire", &[P], T::U64),
    ("ALooper_acquire", &[P], P),
    ("ALooper_forThread", &[], P),
    ("ALooper_release", &[P], T::U64),
    ("ASensorEventQueue_hasEvents", &[P], I),
    ("ASensorManager_getDefaultSensor", &[P, I], P),
    ("ASensor_getResolution", &[P], F),
    ("ASensor_getVendor", &[P], P),
    // libjnigraphics surface: no Java heap bitmap backend exists, so every call
    // reports ANDROID_BITMAP_RESULT_BAD_PARAMETER instead of guessing buffers.
    ("AndroidBitmap_getInfo", &[P, P, P], I),
    ("AndroidBitmap_lockPixels", &[P, P, P], I),
    ("AndroidBitmap_unlockPixels", &[P, P], I),
];

pub fn handles(name: &str) -> bool {
    NDK_MEDIA_ABI.iter().any(|(candidate, _, _)| *candidate == name)
}

pub fn call(
    name: &str,
    args: &[Arm64AbiValue],
    memory: &mut GuestMemory,
    libc: &SharedLibcState,
) -> Result<Ret, String> {
    let int = |k: usize| -> u64 { match args.get(k) { Some(Arm64AbiValue::Integer(v)) => *v, _ => 0 } };
    let ok = |v: u64| Ok(Ret::Int(v));
    let status = |code: i64| ok(code as u64);
    let unsupported = || status(AMEDIA_ERROR_UNSUPPORTED);

    match name {
        // ---- AMediaFormat: real key/value store ----
        "AMediaFormat_setInt32" => {
            let format = int(0);
            let key = read_cstr(memory, int(1))?;
            let value = int(2) as u32 as i32;
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            guard.media.format_int32.insert((format, key), value);
            ok(0)
        }
        "AMediaFormat_getInt32" | "AMediaFormat_getInt64" => {
            let format = int(0);
            let key = read_cstr(memory, int(1))?;
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            let found = guard.media.format_int32.get(&(format, key)).copied();
            let out = int(2);
            if out != 0 {
                match name {
                    "AMediaFormat_getInt64" => memory.write_u64(out, found.unwrap_or(0) as i64 as u64).map_err(err("AMediaFormat_getInt64"))?,
                    _ => memory.write_u32(out, found.unwrap_or(0) as u32).map_err(err("AMediaFormat_getInt32"))?,
                }
            }
            ok(found.is_some() as u64) // bool: the NDK getters report presence
        }
        "AMediaFormat_getFloat" => {
            let format = int(0);
            let key = read_cstr(memory, int(1))?;
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            let found = guard.media.format_float.get(&(format, key)).copied();
            let out = int(2);
            if out != 0 {
                memory.write_u32(out, found.unwrap_or(0.0).to_bits()).map_err(err("AMediaFormat_getFloat"))?;
            }
            ok(found.is_some() as u64)
        }
        "AMediaFormat_getString" => {
            let format = int(0);
            let key = read_cstr(memory, int(1))?;
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            let stored = guard.media.format_strings.get(&(format, key)).cloned();
            let out = int(2);
            match stored {
                Some(bytes) => {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    let pointer = crate::libc_shim::guest_static(&mut guard, memory, &text)?;
                    drop(guard);
                    if out != 0 { memory.write_u64(out, pointer).map_err(err("AMediaFormat_getString"))?; }
                    ok(1)
                }
                None => {
                    drop(guard);
                    if out != 0 { memory.write_u64(out, 0).map_err(err("AMediaFormat_getString"))?; }
                    ok(0)
                }
            }
        }
        "AMediaFormat_new" => {
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            guard.media.next_format_handle += 1;
            ok(guard.media.next_format_handle)
        }
        "AMediaFormat_setFloat" => {
            let format = int(0);
            let key = read_cstr(memory, int(1))?;
            let value = match args.get(2) { Some(Arm64AbiValue::Float32(v)) => *v, _ => 0.0 };
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            guard.media.format_float.insert((format, key), value);
            ok(0)
        }
        "AMediaFormat_setString" => {
            let format = int(0);
            let key = read_cstr(memory, int(1))?;
            let value = read_cstr(memory, int(2))?;
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            guard.media.format_strings.insert((format, key), value);
            ok(0)
        }
        "AMediaFormat_toString" => {
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            Ok(Ret::Int(crate::libc_shim::guest_static(&mut guard, memory, "AMediaFormat")?))
        }
        "AMediaFormat_delete" => {
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            guard.media.format_int32.retain(|(address, _), _| *address != int(0));
            status(0)
        }

        // ---- AMediaCodec: every stateful call fails closed ----
        "AMediaCodec_createDecoderByType" => ok(0), // NULL codec, like ANativeWindow_fromSurface
        "AMediaCodec_createEncoderByType" => ok(0), // NULL codec: no encoder backend exists
        "AMediaCodec_delete" | "AMediaCodec_start" | "AMediaCodec_stop" | "AMediaCodec_flush"
        | "AMediaCodec_configure" | "AMediaCodec_queueInputBuffer" | "AMediaCodec_releaseOutputBuffer"
        | "AMediaCodec_getOutputFormat" | "AMediaCodec_getInputBuffer" | "AMediaCodec_getOutputBuffer"
        | "AMediaCodec_dequeueInputBuffer" | "AMediaCodec_dequeueOutputBuffer" => unsupported(),

        // ---- AMediaExtractor: same honest model ----
        "AMediaExtractor_new" | "AMediaExtractor_delete" | "AMediaExtractor_advance"
        | "AMediaExtractor_getSampleTime" | "AMediaExtractor_getSampleTrackIndex"
        | "AMediaExtractor_getTrackCount" | "AMediaExtractor_getTrackFormat"
        | "AMediaExtractor_readSampleData" | "AMediaExtractor_seekTo" | "AMediaExtractor_selectTrack"
        | "AMediaExtractor_setDataSource" | "AMediaExtractor_setDataSourceFd" => unsupported(),

        // ---- AMediaMuxer: no container writer backend exists ----
        "AMediaMuxer_new" => ok(0), // NULL muxer, like the codec and extractor singletons
        "AMediaMuxer_delete" | "AMediaMuxer_start" | "AMediaMuxer_stop"
        | "AMediaMuxer_setOrientationHint" | "AMediaMuxer_writeSampleData" => unsupported(),
        "AMediaMuxer_addTrack" => Err("AMediaMuxer_addTrack without a muxer backend".to_owned()),

        // ---- libjnigraphics: no Java heap bitmap backend ----
        "AndroidBitmap_getInfo" | "AndroidBitmap_lockPixels" => {
            // ANDROID_BITMAP_RESULT_BAD_PARAMETER: the guest has no Java Bitmap objects.
            if name == "AndroidBitmap_lockPixels" {
                let out = int(2);
                if out != 0 { memory.write_u64(out, 0).map_err(err("AndroidBitmap_lockPixels"))?; }
            }
            ok((-2i64) as u64)
        }
        "AndroidBitmap_unlockPixels" => ok((-2i64) as u64),

        // ---- Window / looper / sensor ----
        "ANativeWindow_acquire" | "ALooper_release" => ok(0), // refcount pairs of the singleton model
        "ALooper_acquire" | "ALooper_forThread" => {
            // Reuse the singleton identity ALooper_prepare hands out.
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            ok(crate::libc_shim::guest_static(&mut guard, memory, "stride-alooper")?)
        }
        "ASensorEventQueue_hasEvents" => ok(0), // no events were ever queued
        "ASensorManager_getDefaultSensor" => ok(0), // NULL: no sensor device exists
        "ASensor_getResolution" => Ok(Ret::F32(0.0)), // no sensor: the honest zero, like getName's NULL
        "ASensor_getVendor" => ok(0),
        _ => Err(format!("ndk_media symbol {name} has no implementation")),
    }
}


/// GuestMemory with a configured heap, as the production linker sets up.
fn memory_with_heap() -> GuestMemory {
    let mut memory = GuestMemory::new(0x1000, 8 << 20).unwrap();
    memory.configure_heap(1 << 20).unwrap();
    memory
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_table_symbol_is_dispatched() {
        let libc = SharedLibcState::default();
        let mut memory = memory_with_heap();
        for (name, _, _) in NDK_MEDIA_ABI {
            let result = call(name, &[], &mut memory, &libc);
            if let Err(message) = result {
                assert!(!message.contains("has no implementation"), "{name}: {message}");
            }
        }
    }

    #[test]
    fn format_set_and_get_round_trip() {
        use crate::arm64_guest::Arm64AbiValue;
        let libc = SharedLibcState::default();
        let mut memory = memory_with_heap();
        let key = memory.heap_allocate(16).unwrap();
        memory.write_bytes(key, b"frame-rate\0").unwrap();
        let out = memory.heap_allocate(8).unwrap();
        let args = |a: [u64; 3]| vec![
            Arm64AbiValue::Integer(a[0]),
            Arm64AbiValue::Integer(a[1]),
            Arm64AbiValue::Integer(a[2]),
        ];
        // Before the set, the getter reports not-found.
        let found = call("AMediaFormat_getInt32", &args([0x3000, key, out]), &mut memory, &libc);
        assert!(matches!(found.unwrap(), Ret::Int(v) if v == 0));
        // setInt32(frame, "frame-rate", 30)
        call("AMediaFormat_setInt32", &args([0x3000, key, 30]), &mut memory, &libc).unwrap();
        let found = call("AMediaFormat_getInt32", &args([0x3000, key, out]), &mut memory, &libc);
        assert!(matches!(found.unwrap(), Ret::Int(v) if v == 1));
        assert_eq!(memory.read_u32(out).unwrap(), 30);
    }
}
